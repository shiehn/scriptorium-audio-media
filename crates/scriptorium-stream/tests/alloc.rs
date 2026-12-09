//! The reader neither allocates nor frees, in either order of dropping.
#![cfg(not(target_family = "wasm"))]

use scriptorium_stream::*;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    static CALLS: Cell<usize> = const { Cell::new(0) };
}

fn count() {
    let _ = CALLS.try_with(|c| c.set(c.get() + 1));
}

struct Counting;

// SAFETY: every call goes to `System` unchanged. Counting does not allocate.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count();
        // SAFETY: the caller keeps the contract of `alloc`.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        count();
        // SAFETY: the caller keeps the contract of `dealloc`.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn calls<T>(f: impl FnOnce() -> T) -> (usize, T) {
    let before = CALLS.with(Cell::get);
    let value = f();
    (CALLS.with(Cell::get) - before, value)
}

struct Quiet;

impl Frames for Quiet {
    fn info(&self) -> Info {
        Info {
            channels: 2,
            sample_rate: 1000.0,
            frames: 1000,
        }
    }
    fn preferred(&self) -> usize {
        16
    }
    fn read(&mut self, _: u64, outs: &mut [&mut [f32]]) -> Result<(), StreamError> {
        outs.iter_mut().for_each(|o| o.fill(0.5));
        Ok(())
    }
}

#[test]
fn the_reader_never_touches_the_heap() {
    for feeder_first in [false, true] {
        let (mut reader, mut feeder) = stream(Quiet, Config::default()).unwrap();
        let place = Place {
            frame: 300,
            looped: Loop::new(200, 400),
        };
        for round in 0..200 {
            let (n, ()) = calls(|| {
                let (mut a, mut b) = ([0.0f32; 37], [0.0f32; 37]);
                reader.read(&mut [&mut a[..], &mut b[..]]);
                match round % 10 {
                    3 => reader.prepare(place).unwrap(),
                    5 => assert!(reader.seek(place).is_ok()),
                    6 => reader.set_loop(None).unwrap(),
                    8 => assert!(reader.seek(Place::default()).is_ok()),
                    _ => reader.paused(),
                }
                let _ = (reader.state(), reader.position(), reader.is_prepared(place));
                let _ = (reader.buffered(), reader.fullness(), reader.counters());
            });
            assert_eq!(n, 0, "round {round}");
            let (n, _) = calls(|| feeder.fill().unwrap());
            assert_eq!(n, 0, "`fill` must not allocate either");
        }
        if feeder_first {
            drop(feeder);
            assert_eq!(calls(|| drop(reader)).0, 0);
            assert!(calls(collect).0 > 0, "the memory is freed here");
        } else {
            assert_eq!(calls(|| drop(reader)).0, 0);
            assert!(calls(|| drop(feeder)).0 > 0);
        }
    }
}
