//! Decoded sounds in memory, shared by key.
//!
//! A [`Store`] keeps one copy of each [`Sound`] and gives out [`Handle`]s.
//! It opens no files and starts no threads.
//!
//! # The audio thread
//!
//! A [`Handle`] can be read, cloned and dropped on the audio thread. None of
//! these allocates, frees, locks, makes a system call or panics.
//!
//! Dropping the last handle to a sound pushes it onto a return list. The push
//! is **lock-free, not wait-free**: it retries if another push, or the store
//! emptying the list, lands at the same instant. Some thread always makes
//! progress, but one push has no fixed upper bound on retries.
//!
//! [`Store`] methods and [`collect_orphans`] are for ordinary threads.
//!
//! # When memory is freed
//!
//! * Every `Store` method except `get` and `contains` frees forgotten sounds
//!   that nobody holds. **A program that only calls `get` should call
//!   [`Store::collect`] now and then**, for example once per frame.
//! * Sounds still held when their store is dropped become orphans. Once their
//!   last handle is gone, they are freed by those same methods of any store,
//!   by [`Store::new`], by dropping any store, or by [`collect_orphans`]. If
//!   none of these runs again, the memory stays until the process exits.
//! * **A plug-in should call [`collect_orphans`] before it unloads**, after
//!   its stores and handles are gone.
//!
//! # Web
//!
//! With one thread the store never waits: every wait would be a
//! [`LoadError::Cycle`]. With shared-memory threads, call the store from
//! workers, because browsers forbid blocking on the main thread.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod decode;
mod error;
mod flight;
mod handle;
#[cfg(all(test, loom))]
mod loom_tests;
mod orphans;
mod sound;
mod store;
mod sync;
mod table;

pub use error::{FileError, InsertError, LoadError, NoRoom, SoundError};
pub use handle::Handle;
pub use orphans::collect_orphans;
pub use sound::{MAX_CHANNELS, MAX_RATE, Sound};
pub use store::{Inserted, Stats, Store};

#[cfg(doctest)]
#[doc = include_str!("../../../README.md")]
struct Readme;
