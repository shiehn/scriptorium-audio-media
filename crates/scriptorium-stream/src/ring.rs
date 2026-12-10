//! The lanes' sample memory: plain `f32`, read and written only here.
//!
//! This is the crate's one module with `unsafe` code. Its functions are safe
//! to call, but they are only sound because the rest of the crate keeps the
//! publish protocol, which puts the reader and the feeder on disjoint samples,
//! ordered by atomics:
//!
//! * **P1:** the feeder writes only plan times in `[written, clock + cap)`,
//!   with `clock` taken from a report it loaded with Acquire;
//! * **P2:** the reader reads only plan times in `[t, written)` with
//!   `t >= clock`, with `written` loaded with Acquire, plus a fade-out tail
//!   from a lane the feeder does not write while the reader holds it;
//! * **P3:** the feeder writes samples, then publishes `written` with Release;
//!   the reader copies samples, then publishes its report with Release.
//!
//! So a sample is never written while it may be read, and every write and read
//! of one sample are ordered by happens-before. Under `loom` each sample is a
//! `loom::cell::UnsafeCell`, so the models report any two accesses to a sample
//! that this order does not separate.
#![allow(unsafe_code)]

use std::cell::UnsafeCell;
use std::ptr::NonNull;

/// Memory for one lane's samples that the app provides, for example memory it
/// has locked so that it is never paged out. The crate keeps samples as plain
/// `f32`, `channels * frames` of them, channel-major.
///
/// It is dropped with the stream's shared part: where the second half is
/// dropped, or in [`collect`](crate::collect) if the reader went last. Never on
/// the audio thread, as long as the reader is not the last half dropped there.
///
/// An app that brings no memory of its own uses `Box<[SampleCell]>`, which
/// implements this trait, and writes no `unsafe`.
///
/// # Safety
///
/// The implementer guarantees, for the value's whole life:
///
/// * `region()` returns the same pointer every time, aligned for `f32` and
///   valid for reads and writes of `len()` `f32`s;
/// * `len()` returns the same number every time;
/// * nothing but the stream reads or writes that memory while the value lives:
///   no other reference to it, no other thread or process using it, no `&` or
///   `&mut` that aliases it;
/// * the memory stays valid until the value drops.
pub unsafe trait RingMemory: Send + Sync + 'static {
    /// The first sample.
    fn region(&self) -> NonNull<f32>;
    /// How many samples there are, at least as many as
    /// [`stream_in`](crate::stream_in) asked for.
    fn len(&self) -> usize;
    /// True with no samples.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// One sample of the crate's own lane memory. Only the stream touches it.
#[repr(transparent)]
#[derive(Default)]
pub struct SampleCell(UnsafeCell<f32>);

// SAFETY: a `SampleCell` has no API: it is only read and written through
// `RingMemory`, by the stream, under the protocol in this module's doc.
unsafe impl Sync for SampleCell {}

// SAFETY: a boxed slice keeps its address until dropped and is aligned for
// `f32` (`SampleCell` is `repr(transparent)` over `UnsafeCell<f32>`, which has
// `f32`'s layout). The pointer comes from `UnsafeCell::raw_get`, so writes
// through it are allowed. Nothing outside the stream can reach the cells: the
// type has no accessors, and the box moves into the stream.
unsafe impl RingMemory for Box<[SampleCell]> {
    fn region(&self) -> NonNull<f32> {
        let cells = self.as_ptr().cast::<UnsafeCell<f32>>();
        // A boxed slice's pointer is never null, even when empty (dangling).
        NonNull::new(UnsafeCell::raw_get(cells)).expect("a box is never null")
    }

    fn len(&self) -> usize {
        <[SampleCell]>::len(self)
    }
}

/// A lane's samples: `rows` rows of `cap`, one row per channel.
#[cfg(not(all(loom, test)))]
pub(crate) struct Ring {
    base: NonNull<f32>,
    cap: usize,
    rows: usize,
    // Keeps the memory alive. Dropped last (after `base` is no longer used).
    _memory: Box<dyn RingMemory>,
}

// SAFETY: `Ring` shares the memory between the stream's reader and feeder
// threads. Each sample is accessed by one side at a time, in an order the
// protocol's Release/Acquire edges fix (P1-P3 in the module doc). The memory
// itself is `Send + Sync` by `RingMemory`'s bounds.
#[cfg(not(all(loom, test)))]
unsafe impl Send for Ring {}
// SAFETY: as for `Send`.
#[cfg(not(all(loom, test)))]
unsafe impl Sync for Ring {}

#[cfg(not(all(loom, test)))]
impl Ring {
    /// `memory` must hold `rows * cap` samples; the caller checked it.
    pub fn new(memory: Box<dyn RingMemory>, cap: usize) -> Self {
        let len = memory.len();
        let rows = len.checked_div(cap).unwrap_or(0);
        Self {
            base: memory.region(),
            cap,
            rows,
            _memory: memory,
        }
    }

    /// The first sample of a run, checked in every build: a run never passes
    /// the end of its row.
    fn start(&self, channel: usize, index: usize, n: usize) -> usize {
        assert!(
            channel < self.rows && index <= self.cap && n <= self.cap - index,
            "a ring run past its row"
        );
        channel * self.cap + index
    }

    /// Feeder: writes one run, which does not wrap.
    pub fn write_run(&self, channel: usize, index: usize, samples: &[f32]) {
        let start = self.start(channel, index, samples.len());
        // SAFETY: `start + len <= rows * cap <= memory.len()` (checked above and
        // at construction), and the region is valid for writes (`RingMemory`).
        // P1: the feeder writes only times the reader will not read until it
        // acquires the `written` that this write precedes, and the reader's
        // last reads of these slots happened before the report the feeder
        // acquired. `samples` is the feeder's own buffer, so it does not
        // overlap the ring.
        unsafe {
            let to = self.base.as_ptr().add(start);
            std::ptr::copy_nonoverlapping(samples.as_ptr(), to, samples.len());
        }
    }

    /// Reader: copies one run, which does not wrap.
    pub fn read_run(&self, channel: usize, index: usize, out: &mut [f32]) {
        let start = self.start(channel, index, out.len());
        // SAFETY: in bounds as for `write_run`, and valid for reads. P2 and P3a:
        // the reader copies only times below a `written` it acquired, which the
        // feeder wrote before publishing it and will not write again until the
        // reader's report says the clock has passed them. `out` is the
        // reader's own buffer.
        unsafe {
            let from = self.base.as_ptr().add(start);
            std::ptr::copy_nonoverlapping(from, out.as_mut_ptr(), out.len());
        }
    }

    /// Reader: one sample.
    pub fn get(&self, channel: usize, index: usize) -> f32 {
        let at = self.start(channel, index, 1);
        // SAFETY: as for `read_run`, for one sample.
        unsafe { self.base.as_ptr().add(at).read() }
    }
}

/// Under `loom`: the same ring, with a `loom` cell per sample, so that the
/// models check that every two accesses to a sample are ordered.
#[cfg(all(loom, test))]
pub(crate) struct Ring {
    cells: Box<[loom::cell::UnsafeCell<f32>]>,
    cap: usize,
    rows: usize,
}

// SAFETY: as for the real `Ring`; here loom checks the claim, failing a model
// on any access to a cell that the protocol does not order.
#[cfg(all(loom, test))]
unsafe impl Send for Ring {}
// SAFETY: as for `Send`.
#[cfg(all(loom, test))]
unsafe impl Sync for Ring {}

#[cfg(all(loom, test))]
impl Ring {
    pub fn new(memory: Box<dyn RingMemory>, cap: usize) -> Self {
        let len = memory.len();
        Self {
            cells: (0..len).map(|_| loom::cell::UnsafeCell::new(0.0)).collect(),
            cap,
            rows: len.checked_div(cap).unwrap_or(0),
        }
    }

    fn start(&self, channel: usize, index: usize, n: usize) -> usize {
        assert!(
            channel < self.rows && index <= self.cap && n <= self.cap - index,
            "a ring run past its row"
        );
        channel * self.cap + index
    }

    pub fn write_run(&self, channel: usize, index: usize, samples: &[f32]) {
        let start = self.start(channel, index, samples.len());
        for (cell, s) in self.cells[start..].iter().zip(samples) {
            // SAFETY: loom checks the protocol here: an access it cannot order
            // against another fails the model.
            cell.with_mut(|p| unsafe { p.write(*s) });
        }
    }

    pub fn read_run(&self, channel: usize, index: usize, out: &mut [f32]) {
        let start = self.start(channel, index, out.len());
        for (o, cell) in out.iter_mut().zip(&self.cells[start..]) {
            // SAFETY: as for `write_run`.
            *o = cell.with(|p| unsafe { p.read() });
        }
    }

    pub fn get(&self, channel: usize, index: usize) -> f32 {
        let at = self.start(channel, index, 1);
        // SAFETY: as for `write_run`.
        self.cells[at].with(|p| unsafe { p.read() })
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    fn ring(rows: usize, cap: usize) -> Ring {
        let cells: Box<[SampleCell]> = (0..rows * cap).map(|_| SampleCell::default()).collect();
        Ring::new(Box::new(cells), cap)
    }

    #[test]
    fn runs_read_back_what_was_written() {
        let r = ring(2, 8);
        r.write_run(0, 2, &[1.0, 2.0, 3.0]);
        r.write_run(1, 0, &[-1.0; 8]);
        let mut out = [0.0; 3];
        r.read_run(0, 2, &mut out);
        assert_eq!(out, [1.0, 2.0, 3.0]);
        assert_eq!(r.get(1, 7), -1.0);
        assert_eq!(r.get(0, 1), 0.0, "rows and neighbours are untouched");
        // Bits survive, including a NaN payload and negative zero.
        let odd = [f32::from_bits(0x7fc0_1234), -0.0];
        r.write_run(0, 6, &odd);
        let mut back = [0.0; 2];
        r.read_run(0, 6, &mut back);
        assert_eq!(back.map(f32::to_bits), odd.map(f32::to_bits));
    }

    // The panic tests need unwinding: wasm32 aborts on a panic, which would stop the whole test program there.
    #[test]
    #[cfg(not(target_family = "wasm"))]
    #[should_panic(expected = "a ring run past its row")]
    fn a_run_past_its_row_panics() {
        ring(2, 8).write_run(0, 6, &[0.0; 3]);
    }

    #[test]
    #[cfg(not(target_family = "wasm"))]
    #[should_panic(expected = "a ring run past its row")]
    fn a_row_past_the_memory_panics() {
        ring(2, 8).get(2, 0);
    }

    #[test]
    #[cfg(not(target_family = "wasm"))]
    fn empty_memory_has_no_rows() {
        assert!(std::panic::catch_unwind(|| ring(0, 8).get(0, 0)).is_err());
    }
}
