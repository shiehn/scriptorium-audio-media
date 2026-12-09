//! The memory side of a store, without keys. Always used by one thread at a
//! time: under the store's lock, or under the orphan list's.
//!
//! Two rules keep frees off the audio thread:
//!
//! 1. The `Weak` to a lease is kept until that lease's return arrives.
//! 2. The `Arc` to a body is let go only when no return is outstanding and
//!    its strong count is 1. Only the table makes new references, so the
//!    count cannot rise again.

use std::mem;
use std::sync::atomic::Ordering::Relaxed;

use crate::Sound;
use crate::handle::{Body, Handle, Lease, NIL, Returns};
use crate::sync::{Arc, AtomicU32, Mutant, Weak, mutant};

/// Bodies on their way out, to be dropped once no lock is held.
pub(crate) type Bodies = Vec<Arc<Body>>;

/// Frees bodies and returns their size in sample bytes.
pub(crate) fn free(bodies: Bodies) -> u64 {
    bodies.iter().map(|body| body.sound.bytes()).sum()
}

enum LeaseState {
    /// No lease, and no return outstanding.
    Idle,
    /// One lease, alive or dying. Its return will arrive.
    Out(Weak<Lease>),
    /// `old` was dying when the sound was asked for again. Holding `new` until
    /// the old return arrives keeps the slot from being pushed twice.
    Renewed { old: Weak<Lease>, new: Arc<Lease> },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Queue {
    /// Stored, idle and not pinned. Least recently used first.
    Unused,
    /// Forgotten and idle: ready to be freed.
    Dead,
}

struct Ends {
    head: u32,
    tail: u32,
}

impl Ends {
    const EMPTY: Self = Self {
        head: NIL,
        tail: NIL,
    };
}

struct Slot {
    /// `None` if the slot is vacant.
    body: Option<Arc<Body>>,
    lease: LeaseState,
    /// Whether a key leads here.
    stored: bool,
    pinned: bool,
    queue: Option<Queue>,
    prev: u32,
    next: u32,
}

impl Slot {
    fn is_idle(&self) -> bool {
        matches!(self.lease, LeaseState::Idle)
    }

    fn bytes(&self) -> u64 {
        self.body.as_ref().map_or(0, |body| body.sound.bytes())
    }
}

pub(crate) struct Table {
    slots: Vec<Slot>,
    vacant: Vec<u32>,
    returns: std::sync::Arc<Returns>,
    unused: Ends,
    dead: Ends,
    /// Sample bytes in all bodies.
    used: u64,
    /// Sample bytes promised to loads in progress.
    reserved: u64,
    /// The part of `used` in the unused queue.
    unused_bytes: u64,
}

impl Table {
    pub(crate) fn new() -> Self {
        Self {
            slots: Vec::new(),
            vacant: Vec::new(),
            returns: std::sync::Arc::new(Returns::new()),
            unused: Ends::EMPTY,
            dead: Ends::EMPTY,
            used: 0,
            reserved: 0,
            unused_bytes: 0,
        }
    }

    /// Whether no sounds are left, stored or forgotten.
    pub(crate) fn is_empty(&self) -> bool {
        self.vacant.len() == self.slots.len()
    }

    /// Bytes that count towards the limit.
    pub(crate) fn total(&self) -> u64 {
        self.used + self.reserved
    }

    /// Bytes that dropping unused sounds cannot give back.
    pub(crate) fn fixed(&self) -> u64 {
        self.total() - self.unused_bytes
    }

    pub(crate) fn reserve(&mut self, bytes: u64) {
        self.reserved += bytes;
    }

    pub(crate) fn unreserve(&mut self, bytes: u64) {
        self.reserved -= bytes;
    }

    /// The slot that the next `fill` will use.
    pub(crate) fn next_slot(&mut self) -> u32 {
        if let Some(&slot) = self.vacant.last() {
            return slot;
        }
        let slot = u32::try_from(self.slots.len())
            .ok()
            .filter(|slot| *slot != NIL)
            .expect("a store holds fewer than 2^32 - 1 sounds");
        self.slots.push(Slot {
            body: None,
            lease: LeaseState::Idle,
            stored: false,
            pinned: false,
            queue: None,
            prev: NIL,
            next: NIL,
        });
        self.vacant.push(slot);
        slot
    }

    /// Puts a sound in `next_slot`, as stored and held by the returned handle.
    pub(crate) fn fill(&mut self, sound: Sound) -> Handle {
        let slot = self.next_slot();
        self.vacant.pop();
        self.used += sound.bytes();
        let body = Arc::new(Body {
            sound,
            slot,
            next: AtomicU32::new(NIL),
            returns: std::sync::Arc::clone(&self.returns),
        });
        let lease = Arc::new(Lease {
            body: Arc::clone(&body),
        });
        let entry = &mut self.slots[slot as usize];
        entry.body = Some(body);
        entry.lease = LeaseState::Out(Arc::downgrade(&lease));
        entry.stored = true;
        Handle::new(lease)
    }

    /// A handle to the sound in a slot, or `None` if the slot is vacant.
    pub(crate) fn lease(&mut self, slot: u32) -> Option<Handle> {
        let entry = &mut self.slots[slot as usize];
        let body = entry.body.as_ref()?;
        let fresh = || {
            Arc::new(Lease {
                body: Arc::clone(body),
            })
        };
        let (lease, state) = match mem::replace(&mut entry.lease, LeaseState::Idle) {
            LeaseState::Idle => {
                let lease = fresh();
                let weak = Arc::downgrade(&lease);
                (lease, LeaseState::Out(weak))
            }
            LeaseState::Out(weak) => match weak.upgrade() {
                Some(lease) => (lease, LeaseState::Out(weak)),
                None => {
                    let new = fresh();
                    let old = if mutant(Mutant::DropOldWeak) {
                        Arc::downgrade(&new)
                    } else {
                        weak
                    };
                    (Arc::clone(&new), LeaseState::Renewed { old, new })
                }
            },
            LeaseState::Renewed { old, new } => {
                (Arc::clone(&new), LeaseState::Renewed { old, new })
            }
        };
        entry.lease = state;
        self.unlink(slot);
        Some(Handle::new(lease))
    }

    /// Takes in every slot on the return list. Frees no sample data.
    pub(crate) fn drain(&mut self) {
        let mut next = self.returns.take();
        // The list runs from newest to oldest, so each slot is queued in front
        // of the one before it.
        let mut newer = NIL;
        while next != NIL {
            let slot = next;
            let entry = &mut self.slots[slot as usize];
            let Some(body) = &entry.body else { break };
            // Read before the lease changes: after that, the slot may be
            // pushed again and `next` overwritten.
            next = body.next.load(Relaxed);
            let (state, before) = match mem::replace(&mut entry.lease, LeaseState::Idle) {
                LeaseState::Out(_) => (LeaseState::Idle, newer),
                LeaseState::Renewed { old, new } => {
                    drop(old);
                    let weak = Arc::downgrade(&new);
                    match Arc::into_inner(new) {
                        // Nobody else holds it. Its last use came after its
                        // place in this list, so it goes to the back.
                        Some(_) => (LeaseState::Idle, NIL),
                        // Another thread will push it later.
                        None => (LeaseState::Out(weak), NIL),
                    }
                }
                // Not reachable: an idle slot has no return outstanding.
                LeaseState::Idle => continue,
            };
            entry.lease = state;
            if entry.is_idle() && self.enqueue(slot, before) && (before != NIL || newer == NIL) {
                newer = slot;
            }
        }
    }

    /// Drains, then moves every dead body that nobody holds to `out`.
    pub(crate) fn collect_into(&mut self, out: &mut Bodies) {
        self.drain();
        let mut slot = self.dead.head;
        while slot != NIL {
            let next = self.after(slot);
            if self.is_sole(slot) {
                out.extend(self.vacate(slot));
            }
            slot = next;
        }
    }

    /// Whether the table has the only reference to an idle slot's body. False
    /// while a thread is between its push and its last decrement.
    pub(crate) fn is_sole(&self, slot: u32) -> bool {
        self.slots[slot as usize]
            .body
            .as_ref()
            .is_some_and(|body| Arc::strong_count(body) == 1 || mutant(Mutant::IgnoreCount))
    }

    /// Empties a slot. The caller has checked `is_sole`.
    pub(crate) fn vacate(&mut self, slot: u32) -> Option<Arc<Body>> {
        self.unlink(slot);
        let entry = &mut self.slots[slot as usize];
        let bytes = entry.bytes();
        let body = entry.body.take()?;
        entry.stored = false;
        entry.pinned = false;
        self.used -= bytes;
        self.vacant.push(slot);
        Some(body)
    }

    /// The least recently used sound that nobody holds, or `NIL`.
    pub(crate) fn first_unused(&self) -> u32 {
        self.unused.head
    }

    /// The slot after this one in its queue, or `NIL`.
    pub(crate) fn after(&self, slot: u32) -> u32 {
        self.slots[slot as usize].next
    }

    pub(crate) fn pin(&mut self, slot: u32) {
        self.slots[slot as usize].pinned = true;
        self.unlink(slot);
    }

    pub(crate) fn unpin(&mut self, slot: u32) {
        let entry = &mut self.slots[slot as usize];
        if mem::take(&mut entry.pinned) && entry.is_idle() {
            self.enqueue(slot, NIL);
        }
    }

    /// Notes that no key leads to this slot any more.
    pub(crate) fn forget(&mut self, slot: u32) {
        self.unlink(slot);
        let entry = &mut self.slots[slot as usize];
        entry.stored = false;
        entry.pinned = false;
        if entry.is_idle() {
            self.enqueue(slot, NIL);
        }
    }

    pub(crate) fn forget_all(&mut self) {
        for slot in 0..self.slots.len() {
            if self.slots[slot].stored {
                self.forget(slot as u32);
            }
        }
    }

    /// Puts an idle slot in the queue it belongs to. Returns whether that is
    /// the unused queue, where it goes in front of `before`.
    fn enqueue(&mut self, slot: u32, before: u32) -> bool {
        let entry = &self.slots[slot as usize];
        if !entry.stored {
            self.link(Queue::Dead, slot, NIL);
            return false;
        }
        if entry.pinned {
            return false;
        }
        self.link(Queue::Unused, slot, before);
        true
    }

    fn ends(&mut self, queue: Queue) -> &mut Ends {
        match queue {
            Queue::Unused => &mut self.unused,
            Queue::Dead => &mut self.dead,
        }
    }

    /// Links a slot in front of `before`, or at the back if that is `NIL`.
    fn link(&mut self, queue: Queue, slot: u32, before: u32) {
        let prev = if before == NIL {
            self.ends(queue).tail
        } else {
            self.slots[before as usize].prev
        };
        let entry = &mut self.slots[slot as usize];
        entry.queue = Some(queue);
        entry.prev = prev;
        entry.next = before;
        let bytes = entry.bytes();
        self.join(queue, prev, slot);
        self.join(queue, slot, before);
        if queue == Queue::Unused {
            self.unused_bytes += bytes;
        }
    }

    /// Takes a slot out of its queue, if it is in one.
    fn unlink(&mut self, slot: u32) {
        let entry = &mut self.slots[slot as usize];
        let Some(queue) = entry.queue.take() else {
            return;
        };
        let (prev, next) = (entry.prev, entry.next);
        entry.prev = NIL;
        entry.next = NIL;
        let bytes = entry.bytes();
        self.join(queue, prev, next);
        if queue == Queue::Unused {
            self.unused_bytes -= bytes;
        }
    }

    /// Makes two slots neighbours. `NIL` stands for the end of the queue.
    fn join(&mut self, queue: Queue, left: u32, right: u32) {
        if left == NIL {
            self.ends(queue).head = right;
        } else {
            self.slots[left as usize].next = right;
        }
        if right == NIL {
            self.ends(queue).tail = left;
        } else {
            self.slots[right as usize].prev = left;
        }
    }
}
