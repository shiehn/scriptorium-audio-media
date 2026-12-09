//! A store whose methods never free sample data: only `collect` does.

use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, ThreadId};

use scriptorium_store::{Sound, Storage, Store, collect_orphans};

/// Counts its drops and notes the thread of the last one.
#[derive(Clone, Default)]
struct Log {
    drops: Arc<AtomicUsize>,
    on: Arc<Mutex<Option<ThreadId>>>,
}

impl Log {
    fn drops(&self) -> usize {
        self.drops.load(Ordering::SeqCst)
    }
    #[cfg_attr(target_family = "wasm", allow(dead_code))] // read only by the threaded test
    fn on(&self) -> Option<ThreadId> {
        *self.on.lock().unwrap()
    }
}

struct Tracked {
    samples: Box<[f32]>,
    log: Log,
}

impl Storage for Tracked {
    fn samples(&self) -> &[f32] {
        &self.samples
    }
}

impl Drop for Tracked {
    fn drop(&mut self) {
        self.log.drops.fetch_add(1, Ordering::SeqCst);
        *self.log.on.lock().unwrap() = here();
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

/// A mono sound of `frames` samples (4 bytes each) that writes to `log`.
fn sound(frames: usize, log: &Log) -> Sound {
    let storage = Tracked {
        samples: vec![0.25; frames].into(),
        log: log.clone(),
    };
    Sound::from_storage(storage, 1, 48_000.0).unwrap()
}

#[test]
fn methods_never_free_only_collect_does() {
    let store: Store<u32> = Store::with_deferred_free(Some(1_000));
    let log = Log::default();
    for key in 0..5 {
        store.insert(key, sound(10, &log)).unwrap();
    }
    store
        .get_or_load(&9, || Ok::<_, Infallible>(sound(10, &log)))
        .unwrap();
    assert!(store.remove(&0));
    store.pin(&4);
    store.unpin(&4);
    store.set_limit(Some(80)); // drops unused sounds to fit
    let _ = store.stats();
    assert_eq!(log.drops(), 0, "no method freed anything");
    let freed = store.collect();
    assert!(freed > 0);
    assert_eq!(log.drops(), freed as usize / 40);
}

#[test]
#[cfg(not(target_family = "wasm"))] // needs threads
fn memory_is_freed_on_the_collecting_thread() {
    let store = Arc::new(Store::<&str>::with_deferred_free(None));
    let log = Log::default();
    let handle = store.insert("a", sound(64, &log)).unwrap().into_handle();
    let control = Arc::clone(&store);
    let control_thread = thread::spawn(move || {
        assert!(control.remove("a"));
        thread::current().id()
    })
    .join()
    .unwrap();
    drop(handle);
    assert_eq!(log.drops(), 0);
    let loader = Arc::clone(&store);
    let loader_thread = thread::spawn(move || {
        assert_eq!(loader.collect(), 256);
        thread::current().id()
    })
    .join()
    .unwrap();
    assert_eq!(log.drops(), 1);
    assert_eq!(log.on(), Some(loader_thread));
    assert_ne!(log.on(), Some(control_thread));
}

#[test]
fn waiting_sounds_still_count_until_collected() {
    let store: Store<u32> = Store::with_deferred_free(Some(100));
    let log = Log::default();
    store.insert(1, sound(20, &log)).unwrap(); // 80 bytes, unused
    store.insert(2, sound(10, &log)).unwrap(); // 40 bytes: 1 is dropped to make room
    assert!(!store.contains(&1) && store.contains(&2));
    assert_eq!(log.drops(), 0, "dropped from the store, not yet freed");
    assert_eq!(
        store.stats().bytes_used,
        120,
        "still in memory, still counted"
    );
    let refused = store.insert(3, sound(10, &log)).unwrap_err();
    assert_eq!(
        refused.no_room.free, 20,
        "the waiting 80 bytes still take room"
    );
    drop(refused);
    assert_eq!(log.drops(), 1, "the refused sound is the caller's to drop");
    assert_eq!(store.collect(), 80);
    assert_eq!(store.stats().bytes_used, 40);
    assert!(store.insert(3, sound(10, &log)).is_ok());
}

#[test]
fn a_dropped_store_frees_what_nobody_holds_and_orphans_the_rest() {
    let log = Log::default();
    let held = {
        let store: Store<u32> = Store::with_deferred_free(None);
        store.insert(1, sound(4, &log)).unwrap();
        let held = store.insert(2, sound(4, &log)).unwrap().into_handle();
        assert!(store.remove(&1));
        held
    };
    assert_eq!(log.drops(), 1, "the store's drop freed the waiting sound");
    assert_eq!(held.channel(0).unwrap()[3], 0.25);
    drop(held);
    collect_orphans();
    assert_eq!(log.drops(), 2);
}

/// A sound a method was given but did not store waits for `collect` too: a second insert under a
/// key already taken, and a load that does not fit.
#[test]
fn sounds_given_but_not_stored_wait_for_collect() {
    let store: Store<u32> = Store::with_deferred_free(Some(100));
    let log = Log::default();
    store.insert(1, sound(10, &log)).unwrap();
    let again = store.insert(1, sound(10, &log)).unwrap();
    assert!(matches!(again, scriptorium_store::Inserted::Existing(_)));
    drop(again);
    assert_eq!(log.drops(), 0, "the discarded duplicate is not freed yet");

    let refused = store.get_or_load(&2, || Ok::<_, Infallible>(sound(100, &log)));
    assert!(matches!(
        refused,
        Err(scriptorium_store::LoadError::NoRoom(_))
    ));
    assert_eq!(log.drops(), 0, "nor the load that did not fit");

    assert_eq!(store.collect(), 40 + 400);
    assert_eq!(log.drops(), 2);
    assert!(store.contains(&1));
}
