//! Proves that using handles neither allocates nor frees, and that released
//! sounds are freed later. The `unsafe` here is only the test's allocator.
#![cfg(not(target_family = "wasm"))] // needs threads

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicIsize, Ordering::SeqCst};
use std::sync::{Barrier, Mutex, MutexGuard, PoisonError};
use std::thread;

use scriptorium_store::{Handle, Sound, Store, collect_orphans};

/// An unusual size, so that sample data can be told from other allocations.
const FRAMES: usize = 4_099;
const SOUND_BYTES: usize = FRAMES * 4;

thread_local! {
    /// Allocations and frees made by this thread.
    static EVENTS: Cell<u64> = const { Cell::new(0) };
}

/// Blocks of sample data now in memory.
static LIVE: AtomicIsize = AtomicIsize::new(0);

struct Counting;

fn note(layout: Layout, change: isize) {
    let _ = EVENTS.try_with(|events| events.set(events.get() + 1));
    if layout.size() == SOUND_BYTES {
        LIVE.fetch_add(change, SeqCst);
    }
}

// SAFETY: every call goes to `System` unchanged, and `note` never allocates.
// The default `realloc` and `alloc_zeroed` go through these two methods.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note(layout, 1);
        // SAFETY: the caller keeps `alloc`'s contract.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        note(layout, -1);
        // SAFETY: the caller keeps `dealloc`'s contract.
        unsafe { System.dealloc(pointer, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Orphans and `LIVE` belong to the whole process: one test at a time.
fn serial() -> MutexGuard<'static, ()> {
    static SERIAL: Mutex<()> = Mutex::new(());
    SERIAL.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Allocations and frees made by this thread during `work`.
fn events(work: impl FnOnce()) -> u64 {
    let before = EVENTS.get();
    work();
    EVENTS.get() - before
}

fn put(store: &Store<u32>, key: u32) -> Handle {
    let sound = Sound::from_planar(vec![0.25; FRAMES], 1, 48_000.0).unwrap();
    store.insert(key, sound).unwrap().into_handle()
}

#[test]
fn the_counter_counts() {
    let _serial = serial();
    assert_eq!(events(|| drop(std::hint::black_box(Box::new(1_u64)))), 2);
}

#[test]
fn reading_and_cloning() {
    let _serial = serial();
    let store = Store::new(None);
    let handle = put(&store, 1);
    let count = events(|| {
        for _ in 0..100 {
            let copy = handle.clone();
            assert_eq!(copy.channel(0).map(<[f32]>::len), Some(FRAMES));
        }
    });
    assert_eq!(count, 0);
}

#[test]
fn last_drop_with_the_store_alive() {
    let _serial = serial();
    let live = LIVE.load(SeqCst);
    let store = Store::new(None);
    let stored = put(&store, 1);
    let forgotten = put(&store, 2);
    store.remove(&2);

    assert_eq!(events(|| drop(stored)), 0);
    assert_eq!(events(|| drop(forgotten)), 0);
    assert_eq!(LIVE.load(SeqCst), live + 2);

    assert_eq!(store.collect(), SOUND_BYTES as u64);
    assert_eq!(LIVE.load(SeqCst), live + 1);
    drop(store);
    assert_eq!(LIVE.load(SeqCst), live);
}

#[test]
fn last_drop_with_the_store_gone() {
    let _serial = serial();
    let live = LIVE.load(SeqCst);
    let store = Store::new(None);
    let handle = put(&store, 1);
    put(&store, 2);
    drop(store);
    assert_eq!(LIVE.load(SeqCst), live + 1, "the unheld sound goes at once");

    assert_eq!(events(|| drop(handle)), 0);
    assert_eq!(LIVE.load(SeqCst), live + 1);
    assert_eq!(collect_orphans(), SOUND_BYTES as u64);
    assert_eq!(LIVE.load(SeqCst), live);
}

#[test]
fn last_drop_with_the_store_going() {
    let _serial = serial();
    let live = LIVE.load(SeqCst);
    let rounds = if cfg!(miri) { 30 } else { 5_000 };
    let barrier = Barrier::new(2);
    for _ in 0..rounds {
        let store = Store::new(None);
        let handle = put(&store, 1);
        let count = thread::scope(|scope| {
            let audio = scope.spawn(|| {
                barrier.wait();
                events(move || drop(handle))
            });
            barrier.wait();
            drop(store);
            audio.join().unwrap()
        });
        assert_eq!(count, 0);
    }
    collect_orphans();
    assert_eq!(LIVE.load(SeqCst), live);
}

#[test]
fn last_drop_while_the_store_is_in_use() {
    let _serial = serial();
    let rounds = if cfg!(miri) { 30 } else { 5_000 };
    let barrier = Barrier::new(2);
    let store = Store::new(None);
    for _ in 0..rounds {
        let handle = put(&store, 1);
        let count = thread::scope(|scope| {
            let audio = scope.spawn(|| {
                barrier.wait();
                events(move || drop(handle))
            });
            barrier.wait();
            drop(store.get(&1));
            store.remove(&1);
            audio.join().unwrap()
        });
        assert_eq!(count, 0);
    }
    store.collect();
    assert_eq!(store.stats().bytes_used, 0);
}
