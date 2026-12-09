//! Tests with several threads. Also for Miri:
//! `cargo +nightly miri test --test threads --test audio_alloc`
#![cfg(not(target_family = "wasm"))] // needs threads

use std::convert::Infallible;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::{Barrier, mpsc};
use std::thread;
use std::time::Duration;

use scriptorium_store::{Handle, LoadError, Sound, Store};

const THREADS: u32 = 8;

fn sound(value: f32, frames: usize) -> Sound {
    Sound::from_planar(vec![value; frames], 1, 48_000.0).unwrap()
}

/// Gives the other threads time to start waiting.
fn pause() {
    thread::sleep(Duration::from_millis(50));
}

/// Runs `work` on several threads at once and returns the results.
fn together<T: Send>(work: impl Fn(u32) -> T + Sync) -> Vec<T> {
    let barrier = Barrier::new(THREADS as usize);
    thread::scope(|scope| {
        let threads: Vec<_> = (0..THREADS)
            .map(|id| {
                let (barrier, work) = (&barrier, &work);
                scope.spawn(move || {
                    barrier.wait();
                    work(id)
                })
            })
            .collect();
        threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect()
    })
}

#[test]
fn one_thread_loads_and_the_others_share_it() {
    let store = Store::new(None);
    let loads = AtomicU32::new(0);
    let handles = together(|_| {
        store
            .get_or_load(&"a", || {
                loads.fetch_add(1, Relaxed);
                pause();
                Ok::<_, Infallible>(sound(1.0, 8))
            })
            .unwrap()
    });
    assert_eq!(loads.load(Relaxed), 1);
    let address = |handle: &Handle| handle.channel(0).unwrap().as_ptr();
    assert!(handles.iter().all(|h| address(h) == address(&handles[0])));
}

#[test]
fn a_load_does_not_block_other_sounds() {
    let store = Store::new(None);
    store.insert("stored", sound(1.0, 1)).unwrap();
    let loaded = store.get_or_load(&"slow", || {
        // This load cannot finish until another thread has used the store.
        thread::scope(|scope| {
            scope.spawn(|| {
                assert!(store.get("stored").is_some());
                assert!(store.get("slow").is_none());
                store
                    .get_or_load(&"other", || Ok::<_, Infallible>(sound(2.0, 1)))
                    .unwrap();
            });
        });
        Ok::<_, Infallible>(sound(3.0, 1))
    });
    assert!(loaded.is_ok() && store.contains("other"));
}

#[test]
fn after_a_failed_load_each_waiter_tries_for_itself() {
    let store = Store::new(None);
    let results = together(|id| {
        let result = store.get_or_load(&"a", || {
            thread::sleep(Duration::from_millis(5));
            Err(id)
        });
        matches!(result, Err(LoadError::Load(error)) if error == id)
    });
    assert!(results.into_iter().all(|own_error| own_error));
}

#[test]
fn after_a_panic_nobody_waits_for_ever() {
    let store = Store::new(None);
    let loading = Barrier::new(2);
    thread::scope(|scope| {
        let panics = scope.spawn(|| {
            store.get_or_load(&"a", || -> Result<Sound, Infallible> {
                loading.wait();
                pause();
                panic!("expected by this test")
            })
        });
        loading.wait();
        let waiter = store.get_or_load(&"a", || Ok::<_, Infallible>(sound(1.0, 1)));
        assert!(waiter.is_ok());
        assert!(panics.join().is_err());
    });
}

#[test]
fn waiters_share_the_no_room_error() {
    let store = Store::new(Some(4));
    let results = together(|_| {
        let result = store.get_or_load(&"a", || {
            pause();
            Ok::<_, Infallible>(sound(1.0, 2))
        });
        matches!(result, Err(LoadError::NoRoom(no_room)) if no_room.needed == 8)
    });
    assert!(results.into_iter().all(|no_room| no_room));
}

#[test]
fn two_loads_that_want_each_other_do_not_hang() {
    let store = Store::new(None);
    let both_loading = Barrier::new(2);
    let cycles = AtomicU32::new(0);
    let load = |mine: &'static str, other: &'static str| {
        store
            .get_or_load(&mine, || {
                both_loading.wait();
                let result = store.get_or_load(&other, || Ok::<_, Infallible>(sound(0.0, 1)));
                if matches!(result, Err(LoadError::Cycle)) {
                    cycles.fetch_add(1, Relaxed);
                }
                Ok::<_, Infallible>(sound(1.0, 1))
            })
            .unwrap()
    };
    thread::scope(|scope| {
        scope.spawn(|| load("a", "b"));
        scope.spawn(|| load("b", "a"));
    });
    assert_eq!(cycles.load(Relaxed), 1);
}

#[test]
fn many_threads_load_drop_and_collect() {
    const KEYS: u32 = 32;
    const FRAMES: usize = 64;
    let rounds = if cfg!(miri) { 60 } else { 20_000 };
    let store = Store::new(Some(12 * FRAMES as u64 * 4));
    let shared = &store;

    thread::scope(|scope| {
        let (to_audio, from_loaders) = mpsc::channel::<Handle>();
        scope.spawn(move || {
            for handle in from_loaders {
                let copy = handle.clone();
                drop(handle);
                assert_eq!(copy.frames(), FRAMES);
            }
        });
        for id in 1..=THREADS {
            let to_audio = to_audio.clone();
            scope.spawn(move || {
                let mut random = id.wrapping_mul(0x9E37_79B9) | 1;
                for _ in 0..rounds {
                    random ^= random << 13;
                    random ^= random >> 17;
                    random ^= random << 5;
                    let key = (random >> 8) % KEYS;
                    let value = key as f32;
                    let handle = match random % 16 {
                        0 => {
                            shared.remove(&key);
                            None
                        }
                        1 => {
                            shared.collect();
                            None
                        }
                        2 => {
                            shared.pin(&key);
                            shared.unpin(&key);
                            None
                        }
                        3..=8 => shared.get(&key),
                        _ => {
                            let load = || Ok::<_, Infallible>(sound(value, FRAMES));
                            match shared.get_or_load(&key, load) {
                                Ok(handle) => Some(handle),
                                Err(LoadError::NoRoom(_)) => None,
                                Err(error) => panic!("{error}"),
                            }
                        }
                    };
                    if let Some(handle) = handle {
                        let samples = handle.channel(0).unwrap();
                        assert!(samples.iter().all(|sample| *sample == value));
                        if random & 0x10_0000 == 0 {
                            to_audio.send(handle).unwrap();
                        }
                    }
                }
            });
        }
    });

    // Every handle is gone, so everything can go.
    store.set_limit(Some(0));
    let stats = store.stats();
    assert_eq!((stats.bytes_used, stats.sounds), (0, 0));
}
