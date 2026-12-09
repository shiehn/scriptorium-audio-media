//! Loom models of the buffer.
//!
//! `RUSTFLAGS="--cfg loom" cargo test --release --lib loom_tests`
//!
//! Each model runs with and without a yield after the last spawn. The real
//! code must pass both; each mutant must fail at least one.
#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use loom::thread::{self, ThreadId};

use crate::report::Ended;
use crate::ring::{Graveyard, Piece, Pushed, Reader, RingConfig, RingMutant, Tap, ring, sum};

/// Notes which thread freed the buffer.
#[derive(Default)]
pub(crate) struct FreedBy(Arc<Mutex<Option<ThreadId>>>);

impl Drop for FreedBy {
    fn drop(&mut self) {
        if !std::thread::panicking()
            && let Ok(mut by) = self.0.lock()
        {
            *by = Some(thread::current().id());
        }
    }
}

type Model = fn(bool, Option<RingMutant>);

/// Returns how many orderings were explored, or `None` if one failed.
fn explore(model: Model, yields: bool, mutant: Option<RingMutant>) -> Option<usize> {
    let count = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&count);
    // A thread of its own, so that a failed model leaves nothing behind.
    let result = std::thread::spawn(move || {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(move || {
            counter.fetch_add(1, Ordering::Relaxed);
            model(yields, mutant);
        });
    })
    .join();
    result.ok().map(|()| count.load(Ordering::Relaxed))
}

fn judge(model: Model, mutant: RingMutant) {
    let without = explore(model, false, None).expect("the real code, without a yield");
    let with = explore(model, true, None).expect("the real code, with a yield");
    println!("{mutant:?}: {without} orderings without a yield, {with} with one");
    assert!(without.max(with) > 5, "too few orderings to mean anything");
    let caught = explore(model, false, Some(mutant)).is_none()
        || explore(model, true, Some(mutant)).is_none();
    assert!(caught, "{mutant:?} was not caught");
}

fn small(capacity: usize, mutant: Option<RingMutant>) -> (Tap, Reader) {
    ring(&RingConfig {
        channels: 1,
        capacity,
        max_block: 2,
        gap_limit: 100,
        marks: 1,
        mutant,
    })
}

fn pause(yields: bool) {
    if yields {
        thread::yield_now();
    }
}

/// Reads up to `tries` pieces. True at the end of the take.
fn read(reader: &mut Reader, tries: usize, out: &mut Vec<f32>) -> bool {
    let mut scratch = vec![vec![0.0; 2]];
    for _ in 0..tries {
        match reader.next(&mut scratch, 2) {
            Piece::Nothing => {}
            Piece::Samples(n) => out.extend(&scratch[0][..n]),
            Piece::Lost(lost) => out.resize(out.len() + sum(&lost) as usize, 0.0),
            Piece::End(_) => return true,
        }
    }
    false
}

fn samples_model(yields: bool, mutant: Option<RingMutant>) {
    let (mut tap, mut reader) = small(2, mutant);
    let audio = thread::spawn(move || {
        assert_eq!(tap.push(&[[1.0]]), Pushed::Stored);
        assert_eq!(tap.push(&[[2.0]]), Pushed::Stored);
    });
    pause(yields);
    let mut out = Vec::new();
    read(&mut reader, 2, &mut out);
    audio.join().unwrap();
    assert!(read(&mut reader, 8, &mut out));
    assert_eq!(out, [1.0, 2.0]);
}

/// One slot, used twice.
fn reuse_model(yields: bool, mutant: Option<RingMutant>) {
    let (mut tap, mut reader) = small(1, mutant);
    let audio = thread::spawn(move || {
        assert_eq!(tap.push(&[[1.0]]), Pushed::Stored);
        tap.push(&[[2.0]])
    });
    pause(yields);
    let mut out = Vec::new();
    read(&mut reader, 2, &mut out);
    let second = audio.join().unwrap();
    assert!(read(&mut reader, 8, &mut out));
    match second {
        Pushed::Stored => assert_eq!(out, [1.0, 2.0]),
        _ => assert_eq!(out, [1.0, 0.0]),
    }
}

fn gap_model(yields: bool, mutant: Option<RingMutant>) {
    let (mut tap, mut reader) = small(2, mutant);
    let audio = thread::spawn(move || {
        assert_eq!(tap.push(&[[1.0]]), Pushed::Stored);
        tap.lost(1);
        assert_eq!(tap.push(&[[2.0]]), Pushed::Stored);
    });
    pause(yields);
    let mut out = Vec::new();
    read(&mut reader, 3, &mut out);
    audio.join().unwrap();
    assert!(read(&mut reader, 8, &mut out));
    assert_eq!(out, [1.0, 0.0, 2.0]);
}

/// Whoever sees the end also sees everything before it.
fn end_model(yields: bool, mutant: Option<RingMutant>) {
    let (mut tap, mut reader) = small(2, mutant);
    let audio = thread::spawn(move || {
        assert_eq!(tap.push(&[[1.0]]), Pushed::Stored);
        tap.lost(1);
        tap.end(Ended::Normal);
    });
    pause(yields);
    let mut out = Vec::new();
    if !read(&mut reader, 3, &mut out) {
        audio.join().unwrap();
        assert!(read(&mut reader, 8, &mut out));
    } else {
        audio.join().unwrap();
    }
    assert_eq!(out, [1.0, 0.0]);
}

/// Ended by the reader while the tap is busy: what is kept is a true
/// beginning of the take.
fn stop_model(yields: bool, mutant: Option<RingMutant>) {
    let (mut tap, mut reader) = small(2, mutant);
    let audio = thread::spawn(move || {
        let _ = tap.push(&[[5.0]]);
        tap.lost(1);
    });
    pause(yields);
    reader.close(Ended::DeviceLost);
    let mut out = Vec::new();
    assert!(read(&mut reader, 8, &mut out));
    audio.join().unwrap();
    let truth = [5.0, 0.0];
    assert!(truth.starts_with(&out), "{out:?}");
}

fn free_model(yields: bool, mutant: Option<RingMutant>) {
    let (mut tap, mut reader) = small(2, mutant);
    let freed = Arc::clone(&reader.shared().freed.0);
    let audio = thread::spawn(move || {
        let _ = tap.push(&[[1.0]]);
        drop(tap);
    });
    let audio_id = audio.thread().id();
    pause(yields);
    read(&mut reader, 1, &mut Vec::new());
    let grave = Graveyard::new();
    reader.retire(&grave);
    audio.join().unwrap();
    assert_eq!(grave.sweep(), 0);
    let by = *freed.lock().unwrap();
    assert!(by.is_some(), "never freed");
    assert_ne!(by, Some(audio_id), "freed on the audio thread");
}

#[test]
fn samples_arrive_whole() {
    judge(samples_model, RingMutant::WrittenRelaxed);
}

#[test]
fn a_slot_is_reused_only_after_it_was_read() {
    judge(reuse_model, RingMutant::ReadBeforeCopy);
}

#[test]
fn a_gap_arrives_before_the_sound_after_it() {
    judge(gap_model, RingMutant::MarkAfterWritten);
}

#[test]
fn the_end_comes_last() {
    judge(end_model, RingMutant::EndedRelaxed);
}

#[test]
fn stopping_from_outside_keeps_a_true_beginning() {
    judge(stop_model, RingMutant::WrittenBeforeTotals);
}

#[test]
fn the_tap_never_frees() {
    judge(free_model, RingMutant::FreeFromTap);
}
