//! Handles, and the return list that carries released sounds to the store.

use std::fmt;
use std::ops::Deref;
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};

use crate::Sound;
use crate::sound::EMPTY;
use crate::sync::{Arc, AtomicU32, Mutant, mutant};

/// "No slot": the end of every list.
pub(crate) const NIL: u32 = u32::MAX;

/// A stored sound. The table holds one `Arc` to it and each lease another.
pub(crate) struct Body {
    pub(crate) sound: Sound,
    pub(crate) slot: u32,
    /// The slot below this one in the return list.
    pub(crate) next: AtomicU32,
    /// A plain `std` Arc: its count changes only when a body is made or freed.
    pub(crate) returns: std::sync::Arc<Returns>,
}

/// Shared by all handles to a sound. Has no `Drop`: the last handle takes it
/// out of its `Arc` and calls `release`.
pub(crate) struct Lease {
    pub(crate) body: Arc<Body>,
}

impl Lease {
    fn release(self) {
        let body = self.body;
        body.returns.push(body.slot, &body.next);
        // `body` drops here. This is never the last reference, because the
        // table keeps its own until it sees a count of one.
    }
}

/// A stack of slot numbers. Any thread pushes; the table takes everything.
/// A slot is on it at most once.
pub(crate) struct Returns {
    head: AtomicU32,
}

impl Returns {
    pub(crate) fn new() -> Self {
        Self {
            head: AtomicU32::new(NIL),
        }
    }

    /// Lock-free, not wait-free.
    fn push(&self, slot: u32, next: &AtomicU32) {
        // The list is usually empty. A wrong guess costs one more try. Guessing
        // instead of reading also lets loom see every race with `take`.
        let mut head = NIL;
        loop {
            next.store(head, Relaxed);
            if mutant(Mutant::LosePush) {
                self.head.store(slot, Release);
                return;
            }
            // Release publishes `next`, and the end of this thread's use of
            // the lease allocation, to `take`.
            match self
                .head
                .compare_exchange_weak(head, slot, Release, Relaxed)
            {
                Ok(_) => return,
                Err(current) => head = current,
            }
        }
    }

    /// Empties the list and returns its newest slot, or `NIL`.
    pub(crate) fn take(&self) -> u32 {
        if self.head.load(Relaxed) == NIL {
            return NIL;
        }
        self.head.swap(NIL, Acquire)
    }
}

/// Shared access to a stored sound. `Send + Sync`.
///
/// Reading, cloning and dropping are safe on the audio thread, even after
/// the store has forgotten the sound or has itself been dropped. They never
/// allocate, free, lock, make a system call or panic.
///
/// Dropping the last handle to a sound pushes it onto the store's return
/// list. That push is lock-free, not wait-free: it retries if another push,
/// or the store emptying the list, lands at the same instant.
///
/// As with any `Arc`, leaking more than `isize::MAX` clones with
/// `mem::forget` aborts the process.
#[derive(Clone)]
pub struct Handle {
    /// `None` only inside `drop`.
    lease: Option<Arc<Lease>>,
}

impl Handle {
    pub(crate) fn new(lease: Arc<Lease>) -> Self {
        Self { lease: Some(lease) }
    }
}

impl Deref for Handle {
    type Target = Sound;

    #[inline]
    fn deref(&self) -> &Sound {
        match &self.lease {
            Some(lease) => &lease.body.sound,
            None => &EMPTY,
        }
    }
}

impl Drop for Handle {
    #[inline]
    fn drop(&mut self) {
        // `into_inner` gives the lease to exactly one thread, and has finished
        // with the allocation by the time it returns. Only then is the slot
        // pushed, so the table's `Weak` always outlives our use of it.
        if let Some(lease) = self.lease.take().and_then(Arc::into_inner) {
            lease.release();
        }
    }
}

impl fmt::Debug for Handle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Handle").field(&**self).finish()
    }
}
