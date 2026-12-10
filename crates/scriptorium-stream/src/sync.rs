//! Atomics from `std`, or from `loom` while its models run.

pub(crate) use std::sync::atomic::Ordering;

#[cfg(all(loom, test))]
pub(crate) use loom::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, fence},
};
#[cfg(not(all(loom, test)))]
pub(crate) use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, fence},
};

/// Deliberate mistakes that the loom models must catch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mutant {
    /// `written` is published with Relaxed.
    RelaxedWritten,
    /// The feeder withdraws an offer with a plain store.
    PlainWithdraw,
    /// The report has no fences.
    NoFences,
    /// The feeder drops its `Arc` instead of listing it.
    DropInstead,
    /// With one lane, the feeder trusts a report that says "waiting" without
    /// checking that the count of lanes taken matches its own.
    ResetWithoutRelease,
    /// With one lane, the feeder resets the lane while the reader still plays
    /// an old place out of it.
    ResetDuringTail,
    /// The feeder stores a fault's code before its frame.
    FaultFrameLate,
    /// The feeder stores a fault's code before its time.
    FaultTimeLate,
    /// The reader adopts the feeder's request again at every block.
    RequestTwice,
    /// The feeder's room reaches one frame past the reported clock plus a
    /// lane, so it may write the sample the reader is reading (P1 broken).
    RoomPastClock,
}

/// The mutant under test.
#[cfg(all(loom, test))]
pub(crate) static ACTIVE: std::sync::Mutex<Option<Mutant>> = std::sync::Mutex::new(None);

/// Held for the whole of one model run, real or mutant, by every loom module.
/// `ACTIVE` is one global for the whole test binary, so two models running at
/// once on the test harness's threads would see each other's mutant.
#[cfg(all(loom, test))]
pub(crate) static MODELS: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(all(loom, test))]
pub(crate) fn mutant(m: Mutant) -> bool {
    *ACTIVE.lock().unwrap() == Some(m)
}

/// Always false outside the loom models.
#[cfg(not(all(loom, test)))]
#[inline]
pub(crate) const fn mutant(_: Mutant) -> bool {
    false
}
