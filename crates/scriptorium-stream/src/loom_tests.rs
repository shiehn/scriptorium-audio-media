//! Loom models. Each one runs the real code, then a mutant that must fail.
//!
//! A model returns true if it saw a violation. Violations are counted instead
//! of panicking, so a mutant's failure is an ordinary number.
//!
//! Both sides run in spawned threads.

use crate::graves::Graveyard;
use crate::shared::{Kind, Lane, NONE, Offer, Report, token};
use crate::sync::{ACTIVE, Arc, AtomicU64, MODELS, Mutant, Ordering::*};
use loom::thread;
use std::sync::atomic::{AtomicBool as StdBool, AtomicUsize as StdUsize};
use std::sync::{Arc as StdArc, Mutex as StdMutex, PoisonError};

static YIELD: StdBool = StdBool::new(false);

/// Returns the number of orderings and the number of violations.
fn explore(mutant: Option<Mutant>, yields: bool, model: fn() -> bool) -> (usize, usize) {
    let _gate = MODELS.lock().unwrap_or_else(PoisonError::into_inner);
    *ACTIVE.lock().unwrap() = mutant;
    YIELD.store(yields, SeqCst);
    let counts = StdArc::new((StdUsize::new(0), StdUsize::new(0)));
    let inner = StdArc::clone(&counts);
    let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        loom::model(move || {
            let bad = model();
            inner.0.fetch_add(1, SeqCst);
            inner.1.fetch_add(usize::from(bad), SeqCst);
        })
    }));
    *ACTIVE.lock().unwrap() = None;
    crate::graves::GRAVES.forget_all();
    match run {
        Ok(()) => (counts.0.load(SeqCst), counts.1.load(SeqCst)),
        // Loom stops a model on a data race (two accesses to a ring sample
        // that the protocol does not order). A mutant may be caught that way;
        // the real code never may.
        Err(race) if mutant.is_some() => {
            drop(race);
            (counts.0.load(SeqCst), 1)
        }
        Err(race) => std::panic::resume_unwind(race),
    }
}

/// Loom 0.7 can miss orderings when one thread reads an atomic and another
/// reads it and then writes it. A yield after the last spawn finds those, but
/// can hide others. So every model runs both ways.
fn at_any_moment() {
    if YIELD.load(SeqCst) {
        thread::yield_now();
    }
}

/// The real code must pass both ways. A mutant must be caught by at least one.
fn check(mutant: Mutant, model: fn() -> bool) {
    let real = [false, true].map(|yields| explore(None, yields, model));
    let broken = [false, true].map(|yields| explore(Some(mutant), yields, model));
    println!("{mutant:?}: real {real:?}, mutant {broken:?}");
    assert!(real.iter().all(|(_, bad)| *bad == 0));
    assert!(
        real.iter().any(|(orderings, _)| *orderings > 5),
        "too few orderings"
    );
    assert!(
        broken.iter().any(|(_, bad)| *bad > 0),
        "the mutant {mutant:?} was not caught"
    );
}

/// The feeder offers a lane, withdraws it, rewrites it and offers it again.
fn hand_over() -> bool {
    let s = Arc::new((Offer::new(), AtomicU64::new(0), AtomicU64::new(0)));
    let f = Arc::clone(&s);
    let feeder = thread::spawn(move || {
        let (offer, a, b) = &*f;
        a.store(1, Relaxed);
        b.store(1, Relaxed);
        offer.put(token(1, Kind::Jump));
        if offer.withdraw(token(1, Kind::Jump)) {
            a.store(2, Relaxed);
            b.store(2, Relaxed);
            offer.put(token(2, Kind::Jump));
        }
    });
    let reader = thread::spawn(move || {
        let (offer, a, b) = &*s;
        let seen = offer.peek();
        if seen == NONE || !offer.take(seen) {
            return false;
        }
        let (a, b) = (a.load(Relaxed), b.load(Relaxed));
        a != seen >> 2 || b != seen >> 2
    });
    at_any_moment();
    feeder.join().unwrap();
    reader.join().unwrap()
}

#[test]
fn an_offer_has_one_owner() {
    check(Mutant::PlainWithdraw, hand_over);
}

/// A snapshot must be one whole report.
fn snapshot() -> bool {
    let report = Arc::new(Report::<2>::new());
    let r = Arc::clone(&report);
    let reader = thread::spawn(move || {
        r.store(&[1, 1]);
        r.store(&[2, 2]);
    });
    let feeder = thread::spawn(move || report.try_load().is_some_and(|[a, b]| a != b));
    at_any_moment();
    reader.join().unwrap();
    feeder.join().unwrap()
}

#[test]
fn a_snapshot_is_whole() {
    check(Mutant::NoFences, snapshot);
}

/// Samples below `written` must be there. The reader reads only below
/// `written` (P2): reading a sample the feeder may still write is a data race,
/// which loom reports.
fn samples() -> bool {
    let lane = Arc::new(Lane::new(1, 2));
    let l = Arc::clone(&lane);
    let feeder = thread::spawn(move || {
        l.write(0, 0, &[1.0]);
        l.publish(1);
        l.write(0, 1, &[2.0]);
        l.publish(2);
    });
    let reader = thread::spawn(move || {
        let mut bad = false;
        for _ in 0..2 {
            let written = lane.written();
            bad |= written >= 1 && lane.get(0, 0) != 1.0;
            bad |= written >= 2 && lane.get(0, 1) != 2.0;
        }
        bad
    });
    at_any_moment();
    feeder.join().unwrap();
    reader.join().unwrap()
}

#[test]
fn published_samples_are_there() {
    check(Mutant::RelaxedWritten, samples);
}

/// Notes whether the reader's thread was the one that freed it.
struct Payload {
    steps: AtomicU64,
    reader: StdArc<StdMutex<Option<thread::ThreadId>>>,
    freed_by_reader: StdArc<StdBool>,
}

impl Drop for Payload {
    fn drop(&mut self) {
        if *self.reader.lock().unwrap() == Some(thread::current().id()) {
            self.freed_by_reader.store(true, SeqCst);
        }
    }
}

/// Both halves go at once.
fn both_dropped() -> bool {
    let id = StdArc::new(StdMutex::new(None));
    let freed_by_reader = StdArc::new(StdBool::new(false));
    let graves = StdArc::new(Graveyard::new());
    let for_reader = Arc::new(Payload {
        steps: AtomicU64::new(0),
        reader: StdArc::clone(&id),
        freed_by_reader: StdArc::clone(&freed_by_reader),
    });
    let for_feeder = Arc::clone(&for_reader);
    let yard = StdArc::clone(&graves);
    let reader = thread::spawn(move || {
        *id.lock().unwrap() = Some(thread::current().id());
        for_reader.steps.fetch_add(1, AcqRel);
        for_reader.steps.fetch_add(1, AcqRel);
        drop(for_reader);
    });
    let feeder = thread::spawn(move || {
        for_feeder.steps.fetch_add(1, AcqRel);
        for_feeder.steps.fetch_add(1, AcqRel);
        yard.part(for_feeder);
    });
    at_any_moment();
    reader.join().unwrap();
    feeder.join().unwrap();
    let left = graves.sweep();
    freed_by_reader.load(SeqCst) || left != 0
}

#[test]
fn the_reader_never_frees() {
    check(Mutant::DropInstead, both_dropped);
}
