use std::borrow::Borrow;
use std::collections::HashMap;
use std::fmt;
use std::hash::Hash;
use std::mem;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::decode::Plan;
use crate::flight::{Flight, Outcome};
use crate::handle::NIL;
use crate::orphans;
use crate::sync::lock;
use crate::table::{Bodies, Table, free};
use crate::{FileError, Handle, InsertError, LoadError, NoRoom, Sound, collect_orphans};

/// Sounds in memory, shared by key. `Send + Sync`.
///
/// Its methods lock and may allocate or free. Do not call them, or drop
/// the store (or the last `Arc` to it), on the audio thread.
///
/// Every method except [`get`](Self::get) and [`contains`](Self::contains)
/// also frees forgotten sounds that nobody holds. **A program that only calls
/// `get` should call [`collect`](Self::collect) now and then.**
///
/// Sounds still held when the store is dropped are freed later; see
/// [`collect_orphans`]. A plug-in should call that before it unloads.
///
/// The limit counts sample data only. Bookkeeping, a few hundred bytes per
/// sound plus its key, is extra. The key's `Hash`, `Eq` and `Clone` may run
/// while the store is locked, so they must not call the store.
pub struct Store<K> {
    state: Mutex<State<K>>,
    /// Only `collect` frees sample data ([`Store::with_deferred_free`]).
    deferred: bool,
}

struct State<K> {
    map: HashMap<K, u32>,
    /// The key of each slot, for dropping sounds by slot.
    keys: Vec<Option<K>>,
    flights: HashMap<K, Arc<Flight>>,
    table: Table,
    limit: Option<u64>,
    dropped: u64,
    /// With deferred freeing: bodies waiting for `collect`, and their sample
    /// bytes, which still count towards the limit.
    pending: Bodies,
    /// With deferred freeing: sounds a method was given but did not store
    /// (a key already taken, no room), waiting for `collect` too.
    pending_sounds: Vec<Sound>,
    pending_bytes: u64,
}

/// Things to drop after unlocking. Declare it before the guard. With
/// deferred freeing, its bodies go onto the store's pending list instead.
struct Trash<'a, K> {
    bodies: Bodies,
    keys: Vec<K>,
    /// Sounds given to a method and not stored.
    sounds: Vec<Sound>,
    defer_to: Option<&'a Mutex<State<K>>>,
}

impl<'a, K> Trash<'a, K> {
    fn new(store: &'a Store<K>) -> Self {
        Self {
            bodies: Bodies::new(),
            keys: Vec::new(),
            sounds: Vec::new(),
            defer_to: store.deferred.then_some(&store.state),
        }
    }
}

impl<K> Drop for Trash<'_, K> {
    fn drop(&mut self) {
        if let Some(state) = self.defer_to
            && !(self.bodies.is_empty() && self.sounds.is_empty())
        {
            let mut state = lock(state);
            state.pending_bytes += self.bodies.iter().map(|b| b.sound.bytes()).sum::<u64>();
            state.pending_bytes += self.sounds.iter().map(Sound::bytes).sum::<u64>();
            state.pending.append(&mut self.bodies);
            state.pending_sounds.append(&mut self.sounds);
        }
    }
}

impl<K: Eq + Hash> State<K> {
    fn slot<Q>(&self, key: &Q) -> Option<u32>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.map.get(key).copied()
    }

    fn lookup<Q>(&mut self, key: &Q) -> Option<Handle>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        let slot = self.slot(key)?;
        self.table.lease(slot)
    }

    /// Drops unused sounds until `needed` more bytes fit. Drops nothing if
    /// even dropping all of them would not be enough.
    fn make_room(&mut self, needed: u64, trash: &mut Trash<'_, K>) -> Result<(), NoRoom> {
        if needed == 0 {
            return Ok(());
        }
        let limit = self.limit.unwrap_or(u64::MAX);
        let free = limit.saturating_sub(self.table.fixed() + self.pending_bytes);
        // `u64::MAX` stands for a size that overflows, so it never fits.
        if needed > free || needed == u64::MAX {
            return Err(NoRoom { needed, free });
        }
        if self.shrink(limit - needed - self.pending_bytes, trash) {
            return Ok(());
        }
        // Some unused sounds were caught in the middle of a last drop.
        let free = limit.saturating_sub(self.table.total() + self.pending_bytes);
        Err(NoRoom { needed, free })
    }

    /// Drops unused sounds, oldest first, until at most `target` bytes are
    /// used. Returns whether it got there.
    fn shrink(&mut self, target: u64, trash: &mut Trash<'_, K>) -> bool {
        let mut slot = self.table.first_unused();
        while self.table.total() > target {
            if slot == NIL {
                return false;
            }
            let next = self.table.after(slot);
            if self.table.is_sole(slot) {
                // The map goes first: if the key's `Hash` or `Eq` panics,
                // nothing has changed yet.
                let key = &mut self.keys[slot as usize];
                if let Some((stored, _)) = key.as_ref().and_then(|key| self.map.remove_entry(key)) {
                    trash.keys.push(stored);
                }
                trash.keys.extend(key.take());
                trash.bodies.extend(self.table.vacate(slot));
                self.dropped += 1;
            }
            slot = next;
        }
        true
    }
}

impl<K> Store<K> {
    fn lock(&self) -> MutexGuard<'_, State<K>> {
        lock(&self.state)
    }

    /// Locks, after taking in returns and gathering what can be freed.
    fn enter(&self, trash: &mut Trash<'_, K>) -> MutexGuard<'_, State<K>> {
        if !self.deferred {
            collect_orphans();
        }
        let mut state = self.lock();
        state.table.collect_into(&mut trash.bodies);
        state
    }
}

impl<K: Eq + Hash + Clone> Store<K> {
    /// Stores a sound, swapping `reserved` bytes for its real size under one
    /// lock so that nobody else can take the room in between.
    fn place(&self, key: K, sound: Sound, reserved: &mut u64) -> Result<Inserted, InsertError> {
        let mut trash = Trash::new(self);
        let spare = key.clone();
        let mut guard = self.enter(&mut trash);
        let state = &mut *guard;
        state.table.unreserve(mem::take(reserved));
        if let Some(handle) = state.lookup(&key) {
            trash.sounds.push(sound);
            return Ok(Inserted::Existing(handle));
        }
        if let Err(no_room) = state.make_room(sound.bytes(), &mut trash) {
            return Err(InsertError { sound, no_room });
        }
        // The map goes first, as in `shrink`.
        let slot = state.table.next_slot();
        state.map.insert(key, slot);
        let index = slot as usize;
        if state.keys.len() <= index {
            state.keys.resize_with(index + 1, || None);
        }
        state.keys[index] = Some(spare);
        Ok(Inserted::New(state.table.fill(sound)))
    }

    /// Finds the sound, waits for another thread's load, or starts one.
    fn begin<'a, E>(&'a self, key: &'a K) -> Result<Begin<'a, K>, LoadError<E>> {
        loop {
            let flight = {
                let mut trash = Trash::new(self);
                let mut state = self.enter(&mut trash);
                if let Some(handle) = state.lookup(key) {
                    return Ok(Begin::Ready(handle));
                }
                let current = state.flights.get(key).cloned();
                match current {
                    Some(flight) => flight,
                    None => {
                        let flight = Arc::new(Flight::new());
                        state.flights.insert(key.clone(), Arc::clone(&flight));
                        return Ok(Begin::Load(Ticket {
                            store: self,
                            key,
                            flight,
                            reserved: 0,
                            outcome: Outcome::Retry,
                        }));
                    }
                }
            };
            match flight.wait() {
                Some(Outcome::Stored(handle)) => return Ok(Begin::Ready(handle)),
                Some(Outcome::NoRoom(no_room)) => return Err(LoadError::NoRoom(no_room)),
                Some(Outcome::Retry) => {}
                None => return Err(LoadError::Cycle),
            }
        }
    }
}

enum Begin<'a, K: Eq + Hash + Clone> {
    Ready(Handle),
    Load(Ticket<'a, K>),
}

/// The right to load one key. Dropping it, even in a panic, gives back its
/// reserved room and wakes the waiters with `outcome`.
struct Ticket<'a, K: Eq + Hash + Clone> {
    store: &'a Store<K>,
    key: &'a K,
    flight: Arc<Flight>,
    reserved: u64,
    /// `Retry` until the load succeeds or does not fit.
    outcome: Outcome,
}

impl<K: Eq + Hash + Clone> Ticket<'_, K> {
    fn reserve(&mut self, needed: u64) -> Result<(), NoRoom> {
        let mut trash = Trash::new(self.store);
        let mut state = self.store.enter(&mut trash);
        match state.make_room(needed, &mut trash) {
            Ok(()) => {
                state.table.reserve(needed);
                self.reserved = needed;
                Ok(())
            }
            Err(no_room) => {
                self.outcome = Outcome::NoRoom(no_room);
                Err(no_room)
            }
        }
    }

    fn commit(mut self, sound: Sound) -> Result<Handle, NoRoom> {
        match self
            .store
            .place(self.key.clone(), sound, &mut self.reserved)
        {
            Ok(inserted) => {
                let handle = inserted.into_handle();
                self.outcome = Outcome::Stored(handle.clone());
                Ok(handle)
            }
            Err(error) => {
                self.outcome = Outcome::NoRoom(error.no_room);
                let mut trash = Trash::new(self.store);
                trash.sounds.push(error.sound);
                Err(error.no_room)
            }
        }
    }
}

impl<K: Eq + Hash + Clone> Drop for Ticket<'_, K> {
    fn drop(&mut self) {
        let mut state = self.store.lock();
        state.table.unreserve(mem::take(&mut self.reserved));
        let removed = state.flights.remove_entry(self.key);
        drop(state);
        self.flight
            .finish(mem::replace(&mut self.outcome, Outcome::Retry));
        drop(removed);
    }
}

impl<K: Eq + Hash + Clone + Send + Sync + 'static> Store<K> {
    /// An empty store. `limit` is in bytes of sample data; `None` is no limit.
    pub fn new(limit: Option<u64>) -> Self {
        collect_orphans();
        Self::make(limit, false)
    }

    /// An empty store whose methods never free sample data: only
    /// [`collect`](Self::collect) does. Call `collect` on the thread where
    /// memory should be freed, for example a loading thread, and every
    /// sound's memory (see [`Storage`](crate::Storage)) is freed there.
    ///
    /// Forgotten sounds wait in memory until then and still count towards the
    /// limit, so a sound dropped to make room for another is freed only at the
    /// next `collect`: until then, memory use may exceed the limit. Dropping
    /// the store frees what nobody holds where it is dropped.
    /// Orphans of other dropped stores are freed only by `collect` here.
    pub fn with_deferred_free(limit: Option<u64>) -> Self {
        Self::make(limit, true)
    }

    fn make(limit: Option<u64>, deferred: bool) -> Self {
        Self {
            state: Mutex::new(State {
                map: HashMap::new(),
                keys: Vec::new(),
                flights: HashMap::new(),
                table: Table::new(),
                limit,
                dropped: 0,
                pending: Bodies::new(),
                pending_sounds: Vec::new(),
                pending_bytes: 0,
            }),
            deferred,
        }
    }

    /// The stored sound, if any. Counts as use. Never waits for a load.
    ///
    /// Never frees sample data: a program that only calls `get` should call
    /// [`collect`](Self::collect) now and then. It does note which sounds
    /// were released since the last call, at a small cost for each.
    pub fn get<Q>(&self, key: &Q) -> Option<Handle>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        let mut state = self.lock();
        state.table.drain();
        state.lookup(key)
    }

    /// Whether the key is stored. Does not count as use.
    pub fn contains<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.lock().slot(key).is_some()
    }

    /// Stores a sound, or returns the one already there.
    ///
    /// If it does not fit, the error gives the sound back. If this happens
    /// while the key is being loaded, this sound wins and the loader gets it.
    pub fn insert(&self, key: K, sound: Sound) -> Result<Inserted, InsertError> {
        self.place(key, sound, &mut 0)
    }

    /// Returns the stored sound, or runs `load` and stores the result.
    ///
    /// One thread loads a key while others wait. If `load` fails or panics,
    /// each waiting call tries for itself, one at a time. If the sound does
    /// not fit, the waiting calls get the same [`NoRoom`].
    ///
    /// The size is known only after loading, so memory can pass the limit by
    /// the sounds being loaded at that moment.
    ///
    /// `load` may use the store. Asking for the same key inside it is a
    /// [`LoadError::Cycle`], as is any other loop of loads that wait for each
    /// other. The store cannot see other kinds of waiting: a `load` that joins
    /// a thread which wants the same key hangs.
    pub fn get_or_load<E>(
        &self,
        key: &K,
        load: impl FnOnce() -> Result<Sound, E>,
    ) -> Result<Handle, LoadError<E>> {
        let ticket = match self.begin(key)? {
            Begin::Ready(handle) => return Ok(handle),
            Begin::Load(ticket) => ticket,
        };
        let sound = load().map_err(LoadError::Load)?;
        ticket.commit(sound).map_err(LoadError::NoRoom)
    }

    /// Like [`get_or_load`](Self::get_or_load), for WAV or AIFF bytes.
    ///
    /// `read` runs only if the sound is missing. Keeps at most `keep`
    /// channels, and never more than 8. Room is reserved from the header
    /// before samples are allocated. The file bytes are not counted.
    /// If the system has no memory for the samples, the error is
    /// [`FileError::OutOfMemory`].
    ///
    /// `keep` is not part of the key: a stored sound is returned as it is.
    pub fn get_or_decode<B: AsRef<[u8]>, E>(
        &self,
        key: &K,
        keep: usize,
        read: impl FnOnce() -> Result<B, E>,
    ) -> Result<Handle, LoadError<FileError<E>>> {
        let mut ticket = match self.begin(key)? {
            Begin::Ready(handle) => return Ok(handle),
            Begin::Load(ticket) => ticket,
        };
        let file = read().map_err(|error| LoadError::Load(FileError::Read(error)))?;
        let bytes = file.as_ref();
        let plan = Plan::new(bytes, keep).map_err(LoadError::Load)?;
        ticket.reserve(plan.needed).map_err(LoadError::NoRoom)?;
        let sound = plan.run(bytes).map_err(LoadError::Load)?;
        ticket.commit(sound).map_err(LoadError::NoRoom)
    }

    /// Forgets a key, pinned or not. Returns whether it was stored.
    ///
    /// Existing handles keep working, and their memory still counts. Does not
    /// cancel a load in progress.
    pub fn remove<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        let mut trash = Trash::new(self);
        let mut guard = self.enter(&mut trash);
        let state = &mut *guard;
        let Some((stored, slot)) = state.map.remove_entry(key) else {
            return false;
        };
        trash.keys.push(stored);
        trash.keys.extend(state.keys[slot as usize].take());
        state.table.forget(slot);
        state.table.collect_into(&mut trash.bodies);
        true
    }

    /// Keeps a sound stored even when nobody holds it. Pins are not counted:
    /// one `unpin` undoes any number of `pin` calls.
    /// Returns `false` if the key is not stored.
    pub fn pin<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        let mut trash = Trash::new(self);
        let mut state = self.enter(&mut trash);
        let slot = state.slot(key);
        if let Some(slot) = slot {
            state.table.pin(slot);
        }
        slot.is_some()
    }

    /// Undoes `pin`, and counts as use if the sound was pinned.
    /// Returns `false` if the key is not stored.
    pub fn unpin<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        let mut trash = Trash::new(self);
        let mut state = self.enter(&mut trash);
        let slot = state.slot(key);
        if let Some(slot) = slot {
            state.table.unpin(slot);
        }
        slot.is_some()
    }

    /// Changes the limit, dropping unused sounds if needed.
    ///
    /// Held and pinned sounds stay, even if they exceed the new limit. Until
    /// they fit, storing any sound that is not empty fails.
    pub fn set_limit(&self, limit: Option<u64>) {
        let mut trash = Trash::new(self);
        let mut state = self.enter(&mut trash);
        state.limit = limit;
        let target = limit
            .unwrap_or(u64::MAX)
            .saturating_sub(state.pending_bytes);
        state.shrink(target, &mut trash);
    }

    /// Frees forgotten sounds that nobody holds, and orphans of dropped
    /// stores. Keeps sounds that are still stored. Returns the bytes freed.
    ///
    /// With [`with_deferred_free`](Self::with_deferred_free), also frees the
    /// sounds that earlier calls were given and did not store.
    ///
    /// Most other methods do this too. A program that only calls
    /// [`get`](Self::get) should call this now and then.
    pub fn collect(&self) -> u64 {
        let orphans = collect_orphans();
        let bodies = {
            let mut state = self.lock();
            let mut bodies = mem::take(&mut state.pending);
            let sounds = mem::take(&mut state.pending_sounds);
            state.pending_bytes = 0;
            state.table.collect_into(&mut bodies);
            (bodies, sounds)
        };
        let (bodies, sounds) = bodies;
        let unstored: u64 = sounds.iter().map(Sound::bytes).sum();
        drop(sounds);
        orphans + free(bodies) + unstored
    }

    /// Current figures.
    pub fn stats(&self) -> Stats {
        let mut trash = Trash::new(self);
        let state = self.enter(&mut trash);
        Stats {
            bytes_used: state.table.total() + state.pending_bytes,
            limit: state.limit,
            sounds: state.map.len(),
            dropped: state.dropped,
        }
    }
}

impl<K> Drop for Store<K> {
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        orphans::adopt(mem::replace(&mut state.table, Table::new()));
        collect_orphans();
    }
}

impl<K> fmt::Debug for Store<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Store").finish_non_exhaustive()
    }
}

/// What `insert` did.
#[derive(Debug)]
pub enum Inserted {
    /// The new sound was stored.
    New(Handle),
    /// The key was taken. This is the old sound; the new one was discarded
    /// (with deferred freeing, it is freed by the next `collect`).
    Existing(Handle),
}

impl Inserted {
    /// The handle, in either case.
    pub fn into_handle(self) -> Handle {
        match self {
            Self::New(handle) | Self::Existing(handle) => handle,
        }
    }
}

/// Figures from [`Store::stats`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Stats {
    /// Stored sounds, forgotten sounds still held, and room reserved
    /// by `get_or_decode`.
    pub bytes_used: u64,
    /// The limit, if any.
    pub limit: Option<u64>,
    /// Sounds stored under a key.
    pub sounds: usize,
    /// Sounds dropped to make room since creation. Excludes `remove`.
    pub dropped: u64,
}
