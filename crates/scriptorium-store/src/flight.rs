//! One load in progress, and the threads waiting for it.

use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, ThreadId};

use crate::sync::lock;
use crate::{Handle, NoRoom};

/// Every waiting thread in the process, with what it waits for.
/// Lock order: this, then one flight's `outcome` at a time.
static WAITS: Mutex<Vec<Wait>> = Mutex::new(Vec::new());

struct Wait {
    thread: ThreadId,
    flight: Arc<Flight>,
}

#[derive(Clone)]
pub(crate) enum Outcome {
    /// The handle keeps the sound in memory until every waiter has woken.
    Stored(Handle),
    NoRoom(NoRoom),
    /// The load failed or panicked: each waiter tries for itself.
    Retry,
}

pub(crate) struct Flight {
    owner: ThreadId,
    outcome: Mutex<Option<Outcome>>,
    done: Condvar,
}

impl Flight {
    /// A load run by the current thread.
    pub(crate) fn new() -> Self {
        Self {
            owner: thread::current().id(),
            outcome: Mutex::new(None),
            done: Condvar::new(),
        }
    }

    pub(crate) fn finish(&self, outcome: Outcome) {
        *lock(&self.outcome) = Some(outcome);
        self.done.notify_all();
    }

    fn is_done(&self) -> bool {
        lock(&self.outcome).is_some()
    }

    /// Waits for the outcome. `None` if the wait would never end.
    pub(crate) fn wait(self: &Arc<Self>) -> Option<Outcome> {
        let me = thread::current().id();
        {
            let mut waits = lock(&WAITS);
            // Follow who waits for whom. This ends, because no wait that
            // closes a loop is ever added. A finished flight blocks nobody,
            // even if its waiters have not woken yet.
            let mut flight: &Flight = self;
            while !flight.is_done() {
                if flight.owner == me {
                    return None;
                }
                match waits.iter().find(|wait| wait.thread == flight.owner) {
                    Some(wait) => flight = &wait.flight,
                    None => break,
                }
            }
            waits.push(Wait {
                thread: me,
                flight: Arc::clone(self),
            });
        }

        let mut outcome = lock(&self.outcome);
        while outcome.is_none() {
            outcome = self
                .done
                .wait(outcome)
                .unwrap_or_else(PoisonError::into_inner);
        }
        let result = outcome.clone();
        drop(outcome);

        lock(&WAITS).retain(|wait| wait.thread != me);
        result
    }
}
