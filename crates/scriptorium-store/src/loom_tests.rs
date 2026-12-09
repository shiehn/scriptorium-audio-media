//! Loom models of the return protocol, and mutants that must fail them.
//!
//! ```text
//! RUSTFLAGS="--cfg loom" cargo test --release --lib loom
//! ```
//!
//! Faults are counted, not asserted, inside a model: a panic there would
//! unwind through destructors that use loom atomics.

use std::cell::Cell;
use std::ops::Deref;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use std::sync::{Arc as StdArc, Mutex};

use loom::sync::atomic::AtomicUsize;
use loom::thread::{JoinHandle, spawn};

use crate::sync::{Mutant, lock};
use crate::table::{Bodies, Table, free};
use crate::{Handle, Sound};

// Loom runs all its threads on one OS thread, so these are shared by a model.
std::thread_local! {
    static ACTIVE: Cell<Option<Mutant>> = const { Cell::new(None) };
    static AUDIO_FREES: Cell<u32> = const { Cell::new(0) };
    static LOST: Cell<u32> = const { Cell::new(0) };
    static YIELD: Cell<bool> = const { Cell::new(false) };
}

// This one belongs to each loom thread.
loom::thread_local! {
    static AUDIO: Cell<bool> = Cell::new(false);
}

pub(crate) fn mutant(which: Mutant) -> bool {
    ACTIVE.get() == Some(which)
}

fn note_free() {
    if AUDIO.with(|audio| audio.get()) {
        AUDIO_FREES.set(AUDIO_FREES.get() + 1);
    }
}

// --- std's Arc and Weak, with the same counts and orderings ---

struct Inner<T> {
    strong: AtomicUsize,
    /// All strong references together count as one weak reference.
    weak: AtomicUsize,
    value: Mutex<Option<StdArc<T>>>,
}

impl<T> Inner<T> {
    fn release_weak(&self) {
        if self.weak.fetch_sub(1, Release) == 1 {
            self.weak.load(Acquire);
            note_free();
        }
    }
}

pub(crate) struct Arc<T> {
    /// `None` once this reference has been given up.
    value: Option<StdArc<T>>,
    inner: StdArc<Inner<T>>,
}

pub(crate) struct Weak<T> {
    inner: StdArc<Inner<T>>,
}

impl<T> Arc<T> {
    pub(crate) fn new(value: T) -> Self {
        let value = StdArc::new(value);
        Self {
            value: Some(StdArc::clone(&value)),
            inner: StdArc::new(Inner {
                strong: AtomicUsize::new(1),
                weak: AtomicUsize::new(1),
                value: Mutex::new(Some(value)),
            }),
        }
    }

    pub(crate) fn strong_count(this: &Self) -> usize {
        this.inner.strong.load(Relaxed)
    }

    pub(crate) fn downgrade(this: &Self) -> Weak<T> {
        this.inner.weak.fetch_add(1, Relaxed);
        Weak {
            inner: StdArc::clone(&this.inner),
        }
    }

    pub(crate) fn into_inner(mut this: Self) -> Option<T> {
        let value = this.leave()?;
        this.inner.release_weak();
        Some(value)
    }

    /// Gives up this reference. The last one gets the value.
    fn leave(&mut self) -> Option<T> {
        drop(self.value.take()?);
        if self.inner.strong.fetch_sub(1, Release) != 1 {
            return None;
        }
        self.inner.strong.load(Acquire);
        let value = lock(&self.inner.value).take()?;
        StdArc::into_inner(value)
    }
}

impl<T> Clone for Arc<T> {
    fn clone(&self) -> Self {
        self.inner.strong.fetch_add(1, Relaxed);
        Self {
            value: self.value.clone(),
            inner: StdArc::clone(&self.inner),
        }
    }
}

impl<T> Deref for Arc<T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.value.as_deref().expect("a live reference")
    }
}

impl<T> Drop for Arc<T> {
    fn drop(&mut self) {
        if let Some(value) = self.leave() {
            note_free();
            drop(value);
            self.inner.release_weak();
        }
    }
}

impl<T> Weak<T> {
    pub(crate) fn upgrade(&self) -> Option<Arc<T>> {
        let mut count = self.inner.strong.load(Relaxed);
        loop {
            if count == 0 {
                return None;
            }
            match self
                .inner
                .strong
                .compare_exchange(count, count + 1, Acquire, Relaxed)
            {
                Ok(_) => break,
                Err(current) => count = current,
            }
        }
        Some(Arc {
            value: lock(&self.inner.value).clone(),
            inner: StdArc::clone(&self.inner),
        })
    }
}

impl<T> Drop for Weak<T> {
    fn drop(&mut self) {
        self.inner.release_weak();
    }
}

// --- Models ---

fn add(table: &mut Table) -> (u32, Handle) {
    let slot = table.next_slot();
    let sound = Sound::from_planar(vec![0.5], 1, 48_000.0).expect("a valid sound");
    (slot, table.fill(sound))
}

fn drop_on_audio_thread(handle: Handle) -> JoinHandle<()> {
    spawn(move || {
        AUDIO.with(|audio| audio.set(true));
        drop(handle);
    })
}

/// Loom 0.7 can miss orderings when one thread reads an atomic and another
/// reads it and then writes it: it forgets the first read. A yield here makes
/// it find those, but can hide others. So `run` checks every model both ways.
fn at_any_moment() {
    if YIELD.get() {
        loom::thread::yield_now();
    }
}

/// With every handle gone, the table must be able to free everything.
fn finish(mut table: Table) {
    let mut bodies = Bodies::new();
    table.forget_all();
    table.collect_into(&mut bodies);
    if !table.is_empty() {
        LOST.set(LOST.get() + 1);
    }
    free(bodies);
}

/// Two sounds have their last drops while the store gets one of them again
/// and drains the list.
fn get_during_last_drop() {
    let mut table = Table::new();
    let (slot, first) = add(&mut table);
    let (_, second) = add(&mut table);
    let first = drop_on_audio_thread(first);
    let second = drop_on_audio_thread(second);
    at_any_moment();
    let again = table.lease(slot);
    table.drain();
    drop(again);
    first.join().unwrap();
    second.join().unwrap();
    finish(table);
}

/// Two pushes and a drain compete for the head of the list.
fn two_pushes_and_a_drain() {
    let mut table = Table::new();
    let (_, first) = add(&mut table);
    let (_, second) = add(&mut table);
    let first = drop_on_audio_thread(first);
    let second = drop_on_audio_thread(second);
    at_any_moment();
    table.drain();
    first.join().unwrap();
    second.join().unwrap();
    finish(table);
}

/// Two threads race to be the last holder of one sound.
fn two_droppers_of_one_sound() {
    let mut table = Table::new();
    let (_, handle) = add(&mut table);
    let first = drop_on_audio_thread(handle.clone());
    let second = drop_on_audio_thread(handle);
    at_any_moment();
    table.drain();
    first.join().unwrap();
    second.join().unwrap();
    finish(table);
}

/// The store goes away during a last drop. These are the steps of
/// `orphans::adopt`, then a later `collect_orphans`.
fn store_dropped_during_last_drop() {
    let mut table = Table::new();
    let (_, handle) = add(&mut table);
    let audio = drop_on_audio_thread(handle);
    at_any_moment();
    let mut bodies = Bodies::new();
    table.forget_all();
    table.collect_into(&mut bodies);
    free(bodies);
    audio.join().unwrap();
    finish(table);
}

/// Runs a model, with and without yields. Returns how often the audio thread
/// freed memory, and how often a sound was lost.
fn run(mutant: Option<Mutant>, model: fn()) -> (u32, u32) {
    ACTIVE.set(mutant);
    AUDIO_FREES.set(0);
    LOST.set(0);
    for yields in [false, true] {
        YIELD.set(yields);
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(4);
        let orderings = StdArc::new(AtomicU64::new(0));
        let count = StdArc::clone(&orderings);
        builder.check(move || {
            count.fetch_add(1, Relaxed);
            model();
        });
        // A model that explores next to nothing proves nothing.
        assert!(orderings.load(Relaxed) > 5);
    }
    ACTIVE.set(None);
    (AUDIO_FREES.get(), LOST.get())
}

#[test]
fn loom_get_during_last_drop() {
    assert_eq!(run(None, get_during_last_drop), (0, 0));
}

#[test]
fn loom_mutant_drop_old_weak_is_caught() {
    let (audio_frees, _) = run(Some(Mutant::DropOldWeak), get_during_last_drop);
    assert!(audio_frees > 0);
}

#[test]
fn loom_two_pushes_and_a_drain() {
    assert_eq!(run(None, two_pushes_and_a_drain), (0, 0));
}

#[test]
fn loom_mutant_lose_push_is_caught() {
    let (_, lost) = run(Some(Mutant::LosePush), two_pushes_and_a_drain);
    assert!(lost > 0);
}

#[test]
fn loom_two_droppers_of_one_sound() {
    assert_eq!(run(None, two_droppers_of_one_sound), (0, 0));
}

#[test]
fn loom_store_dropped_during_last_drop() {
    assert_eq!(run(None, store_dropped_during_last_drop), (0, 0));
}

#[test]
fn loom_mutant_ignore_count_is_caught() {
    let (audio_frees, _) = run(Some(Mutant::IgnoreCount), store_dropped_during_last_drop);
    assert!(audio_frees > 0);
}
