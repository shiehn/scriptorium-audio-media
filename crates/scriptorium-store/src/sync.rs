//! The shared-memory types used by the return protocol. Loom tests replace
//! them with checked models, so the models run the real protocol code.

use std::sync::{Mutex, MutexGuard, PoisonError};

#[cfg(all(test, loom))]
pub(crate) use crate::loom_tests::{Arc, Weak, mutant};
#[cfg(all(test, loom))]
pub(crate) use loom::sync::atomic::AtomicU32;
#[cfg(not(all(test, loom)))]
pub(crate) use std::sync::{Arc, Weak, atomic::AtomicU32};

/// Deliberate faults that the loom tests switch on to prove they are caught.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mutant {
    /// Push with a plain store instead of a compare-and-swap.
    LosePush,
    /// Drop the `Weak` to a dying lease before its return arrives.
    DropOldWeak,
    /// Let go of a body without checking that nobody else holds it.
    IgnoreCount,
}

/// Always false outside the loom tests.
#[cfg(not(all(test, loom)))]
#[inline(always)]
pub(crate) const fn mutant(_: Mutant) -> bool {
    false
}

/// Locks, ignoring poison. Code that runs under our locks keeps the data
/// consistent even if a caller's `Hash`, `Eq` or `Clone` panics.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
