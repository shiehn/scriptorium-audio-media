//! The tap neither allocates nor frees, whichever half is dropped first.
//!
//! A counting allocator cannot be written without `unsafe`. This one only
//! counts, and passes everything on to the system's allocator.
#![cfg(not(target_family = "wasm"))]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::fs;

use scriptorium_record::{Disk, Ended, Origin, Pushed, TakeOptions, start};

thread_local! {
    static CALLS: Cell<u64> = const { Cell::new(0) };
}

fn count() {
    let _ = CALLS.try_with(|calls| calls.set(calls.get() + 1));
}

struct Counting;

// SAFETY: every call goes unchanged to `System`, which keeps the contract.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count();
        // SAFETY: the caller keeps `alloc`'s contract.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        count();
        // SAFETY: `at` came from `System` with this layout.
        unsafe { System.dealloc(at, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn calls_during(work: impl FnOnce()) -> u64 {
    let before = CALLS.with(Cell::get);
    work();
    CALLS.with(Cell::get) - before
}

#[test]
fn the_tap_never_allocates_or_frees() {
    let name = format!("scriptorium-{}-alloc", std::process::id());
    let folder = std::env::temp_dir().join(name);
    fs::create_dir_all(&folder).expect("a temporary folder");
    let block = [[0.5_f32; 128]; 2];
    for writer_first in [false, true] {
        let options = TakeOptions::new(&folder, "Take", Origin([1; 16]), 2, 48_000);
        let (mut tap, writer) = start(Disk, &options).expect("start");
        let monitor = writer.monitor();
        let used = calls_during(|| {
            tap.start_after(5);
            // More than the buffer holds.
            for _ in 0..5_000 {
                let _ = tap.push(&block);
            }
            tap.lost(10);
            assert_eq!(tap.push(&block[..1]), Pushed::Rejected);
            tap.stop_after(1_000);
        });
        assert_eq!(used, 0);
        if writer_first {
            drop(monitor);
            drop(writer);
            assert_eq!(calls_during(|| drop(tap)), 0);
        } else {
            let used = calls_during(|| {
                tap.end(Ended::Normal);
                drop(tap);
            });
            assert_eq!(used, 0);
            drop(writer);
            drop(monitor);
        }
    }
    let _ = fs::remove_dir_all(folder);
}
