//! Makes sure that the audio thread never frees the shared memory.
//!
//! A feeder that goes away moves its `Arc` into a list. A sweep removes an
//! entry only if `Arc::get_mut` succeeds, which proves that the reader's
//! reference is gone. So the reader's reference is never the last one.

use crate::shared::Shared;
use crate::sync::{Arc, Mutant, mutant};
use std::ops::Deref;
use std::sync::{Mutex, MutexGuard, TryLockError};

pub(crate) static GRAVES: Graveyard<Shared> = Graveyard::new();

pub(crate) struct Graveyard<T> {
    list: Mutex<Vec<Arc<T>>>,
}

impl<T> Graveyard<T> {
    pub const fn new() -> Self {
        Self {
            list: Mutex::new(Vec::new()),
        }
    }

    /// A browser's main thread may not block, so this tries until it succeeds.
    fn lock(&self) -> MutexGuard<'_, Vec<Arc<T>>> {
        loop {
            match self.list.try_lock() {
                Ok(guard) => return guard,
                Err(TryLockError::Poisoned(e)) => return e.into_inner(),
                Err(TryLockError::WouldBlock) => std::thread::yield_now(),
            }
        }
    }

    /// Leaks every entry. Only for the loom models: an execution that loom
    /// stops with a panic (a data race it found) can leave its objects here,
    /// and they must not reach the next execution's sweep.
    #[cfg(all(loom, test))]
    pub fn forget_all(&self) {
        self.lock().drain(..).for_each(std::mem::forget);
    }

    /// Gives up the feeder's reference.
    pub fn part(&self, arc: Arc<T>) {
        if mutant(Mutant::DropInstead) {
            drop(arc);
            return;
        }
        self.lock().push(arc);
        self.sweep();
    }

    /// Frees what no reader uses any more. Returns how many entries are left.
    pub fn sweep(&self) -> usize {
        let mut free = Vec::new();
        let mut list = self.lock();
        let mut i = 0;
        while i < list.len() {
            if Arc::get_mut(&mut list[i]).is_some() {
                free.push(list.swap_remove(i));
            } else {
                i += 1;
            }
        }
        let left = list.len();
        drop(list);
        drop(free); // after unlocking
        left
    }
}

/// The feeder's reference. Dropping it moves the `Arc` into the list.
pub(crate) struct Keep(Option<Arc<Shared>>);

impl Keep {
    pub fn new(shared: Arc<Shared>) -> Self {
        Self(Some(shared))
    }
}

impl Deref for Keep {
    type Target = Shared;
    fn deref(&self) -> &Shared {
        self.0.as_deref().expect("held until drop")
    }
}

impl Drop for Keep {
    fn drop(&mut self) {
        if let Some(arc) = self.0.take() {
            GRAVES.part(arc);
        }
    }
}
