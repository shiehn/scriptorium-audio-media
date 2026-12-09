//! A crash-safe audio recorder.
//!
//! **What you played is on the disk, and you are told if something went
//! wrong.**
//!
//! - [`start`] makes a [`Tap`] for the audio thread and a [`Writer`] for any
//!   other thread. The crate starts no thread itself.
//! - [`recover`] runs when the app starts, and finishes takes that a crash
//!   interrupted.
//!
//! While recording, the sound is in `Name.<take>.<origin>.wavpart`, with a
//! small log beside it. The one ordering rule is: write sound, flush it, and
//! only then write a header that claims it.
#![deny(unsafe_code)]
#![cfg_attr(not(feature = "fs"), forbid(unsafe_code))]

mod finish;
mod log;
mod mutant;
mod names;
mod options;
mod recover;
mod report;
mod ring;
mod storage;
mod sync;
mod wav;
mod writer;

#[cfg(all(feature = "fs", any(unix, windows)))]
mod disk;
#[cfg(all(feature = "fs", any(unix, windows)))]
#[allow(unsafe_code)]
mod sys;

#[cfg(all(test, not(loom)))]
mod crash_tests;
#[cfg(all(test, loom))]
mod loom_tests;
#[cfg(all(test, not(loom)))]
mod model_tests;
#[cfg(all(test, not(loom)))]
mod sim;

#[cfg(all(feature = "fs", any(unix, windows)))]
pub use disk::{Disk, DiskFile};
pub use options::{FlushPolicy, Origin, StartError, TakeFormat, TakeOptions};
pub use recover::{Doubt, Found, discard_empty, recover, recover_confirmed};
pub use report::{Ended, FinishError, Gap, GapCause, Report};
pub use ring::{Pushed, Tap, free_unused};
pub use storage::{ClaimError, FlushKind, Flushed, Storage, StorageFile};
pub use writer::{Monitor, Status, Step, Writer, room_for, start};
