//! Sounds in memory the app provides.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, ThreadId};

use scriptorium_store::{Sound, SoundError, Storage, Store};

/// Planar samples, and a record of where they were dropped.
struct Tracked {
    samples: Box<[f32]>,
    drops: Arc<AtomicUsize>,
    dropped_on: Arc<Mutex<Option<ThreadId>>>,
}

impl Storage for Tracked {
    fn samples(&self) -> &[f32] {
        &self.samples
    }
}

impl Drop for Tracked {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::SeqCst);
        *self.dropped_on.lock().unwrap() = here();
    }
}

/// The current thread, where there are threads. The web build has none.
fn here() -> Option<ThreadId> {
    if cfg!(target_family = "wasm") {
        None
    } else {
        Some(thread::current().id())
    }
}

fn tracked(samples: &[f32]) -> (Tracked, Arc<AtomicUsize>, Arc<Mutex<Option<ThreadId>>>) {
    let drops = Arc::new(AtomicUsize::new(0));
    let on = Arc::new(Mutex::new(None));
    let t = Tracked {
        samples: samples.into(),
        drops: Arc::clone(&drops),
        dropped_on: Arc::clone(&on),
    };
    (t, drops, on)
}

#[test]
fn provided_samples_are_read_in_place() {
    let (t, _, _) = tracked(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0]);
    let at = t.samples.as_ptr();
    let sound = Sound::from_storage(t, 2, 44_100.0).unwrap();
    assert_eq!(sound.channel(0), Some(&[1.0, 2.0, 3.0][..]));
    assert_eq!(sound.channel(1), Some(&[4.0, 5.0, 6.0][..]));
    assert_eq!(sound.channel(2), None);
    assert_eq!(
        (sound.channel_count(), sound.frames(), sound.bytes()),
        (2, 3, 24)
    );
    assert_eq!(sound.channel(0).unwrap().as_ptr(), at, "no copy");
}

#[test]
fn a_refused_sound_drops_its_storage_at_once() {
    let (t, drops, _) = tracked(&[1.0, 2.0, 3.0]);
    assert_eq!(
        Sound::from_storage(t, 2, 48_000.0).unwrap_err(),
        SoundError::UnequalLengths
    );
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    let (t, drops, _) = tracked(&[1.0]);
    assert!(matches!(
        Sound::from_storage(t, 9, 48_000.0),
        Err(SoundError::Channels(9))
    ));
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}

/// The last handle goes on another thread; the storage is dropped by the store, on the thread that
/// collects, never on the one that dropped the handle.
#[test]
#[cfg(not(target_family = "wasm"))] // needs threads
fn storage_is_dropped_where_the_store_frees_it() {
    let store: Store<&str> = Store::new(None);
    let (t, drops, on) = tracked(&[0.5; 64]);
    let handle = store
        .insert("a", Sound::from_storage(t, 1, 48_000.0).unwrap())
        .unwrap()
        .into_handle();
    assert!(store.remove("a"));
    assert_eq!(drops.load(Ordering::SeqCst), 0, "still held");
    let player = thread::spawn(move || {
        assert_eq!(handle.channel(0).unwrap()[63], 0.5);
        drop(handle);
        thread::current().id()
    })
    .join()
    .unwrap();
    assert_eq!(
        drops.load(Ordering::SeqCst),
        0,
        "a dropped handle frees nothing"
    );
    store.collect();
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    let freed_on = on.lock().unwrap().unwrap();
    assert_eq!(freed_on, thread::current().id());
    assert_ne!(freed_on, player);
}

#[test]
fn provided_bytes_count_towards_the_limit() {
    let store: Store<u32> = Store::new(Some(100));
    let (t, drops, _) = tracked(&[0.0; 20]); // 80 bytes
    store
        .insert(1, Sound::from_storage(t, 1, 48_000.0).unwrap())
        .unwrap();
    assert_eq!(store.stats().bytes_used, 80);
    let (t2, _, _) = tracked(&[0.0; 10]); // 40 more: the first must go
    store
        .insert(2, Sound::from_storage(t2, 1, 48_000.0).unwrap())
        .unwrap();
    store.collect();
    assert!(!store.contains(&1) && store.contains(&2));
    assert_eq!(drops.load(Ordering::SeqCst), 1, "evicted and freed");
}
