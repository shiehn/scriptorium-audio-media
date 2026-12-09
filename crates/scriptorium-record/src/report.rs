//! What is told about a take.
#![forbid(unsafe_code)]

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use crate::log::{Log, Phase};
use crate::names::Id;
use crate::storage::{ClaimError, Storage};

/// Why a take ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Ended {
    /// The caller ended it.
    Normal,
    /// The input device disappeared.
    DeviceLost,
    /// The tap was dropped without ending the take.
    TapDropped,
    /// The disk was full, or the file system allows no larger file.
    DiskFull,
    /// A write or a flush failed.
    WriteFailed,
    /// More than 60 seconds were lost in one place.
    GapTooLong,
    /// The app or the system stopped. Found by recovery.
    Interrupted,
}

impl Ended {
    const ALL: [Self; 7] = [
        Self::Normal,
        Self::DeviceLost,
        Self::TapDropped,
        Self::DiskFull,
        Self::WriteFailed,
        Self::GapTooLong,
        Self::Interrupted,
    ];

    /// Never zero.
    pub(crate) const fn code(self) -> u32 {
        self as u32 + 1
    }

    pub(crate) fn from_code(code: u32) -> Option<Self> {
        Self::ALL.into_iter().find(|e| e.code() == code)
    }
}

/// Why frames are missing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GapCause {
    /// The caller said so with [`Tap::lost`](crate::Tap::lost).
    Device,
    /// The buffer was full.
    Overflow,
    /// A block had the wrong shape.
    Rejected,
}

impl GapCause {
    pub(crate) const ALL: [Self; 3] = [Self::Device, Self::Overflow, Self::Rejected];

    pub(crate) const fn index(self) -> usize {
        self as usize
    }
}

/// A stretch of silence that stands for lost frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gap {
    /// The first silent frame, counted from the start of the file.
    pub at: u64,
    /// How many frames.
    pub frames: u64,
    /// Why they are missing.
    pub cause: GapCause,
}

/// The report after a take or a recovery.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Report {
    /// Where the file is.
    pub path: PathBuf,
    /// The wanted name was taken, so another was chosen.
    pub renamed: bool,
    /// This disk has no safe way to rename, so the finished take still has its
    /// temporary name. It is a complete WAV file.
    pub kept_temporary_name: bool,
    /// The length of the file's sound.
    pub frames: u64,
    /// Frames per second.
    pub sample_rate: u32,
    /// The start time given by the caller. `None` if the log was lost.
    pub started_unix_ms: Option<i64>,
    /// Why the take ended.
    pub ended: Ended,
    /// Where frames were lost, in order.
    pub gaps: Vec<Gap>,
    /// False if a gap might be missing from the list: the log was lost,
    /// damaged or full, or a power cut left it behind the sound.
    pub gaps_complete: bool,
    /// Highest absolute finite sample as it came in. Above 1.0, 16 and 24-bit
    /// files clipped. After a recovery it may include the last moment before
    /// the crash, and is `None` if the log does not cover the whole file.
    pub peak: Option<f32>,
    /// NaN or infinite samples. `None` in the same cases as `peak`.
    pub non_finite: Option<u64>,
    /// Frames known to have been captured that are not in the file.
    pub missing_frames: u64,
    /// With [`Ended::GapTooLong`], the gap that ended the take. It is not in
    /// the file.
    pub final_gap_frames: u64,
    /// Bytes kept after the WAV's declared end because they are unproven.
    pub unproven_bytes: u64,
    /// False if the log could not be written or read.
    pub log_ok: bool,
    pub(crate) log: PathBuf,
}

impl Report {
    /// The user has seen this: removes the log file. Never touches sound.
    ///
    /// Until then, every [`recover`](crate::recover) reports the take again.
    /// If the take kept its temporary name, the log stays, marked as seen.
    pub fn acknowledge<S: Storage>(&self, storage: &S) -> io::Result<()> {
        let file = match storage.claim(&self.log, true) {
            Ok(file) => file,
            Err(ClaimError::Gone) => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        if !self.kept_temporary_name {
            return storage.remove(file, &self.log);
        }
        let name = self.log.file_name().and_then(|n| n.to_str());
        let Some(id) = name.and_then(Id::from_log) else {
            return Ok(());
        };
        let mut old = Log::read(file, id.take)?;
        if let Some(mut state) = old.state {
            state.phase = Phase::Acknowledged;
            old.log.put_state(&state)?;
            old.log.flush(crate::FlushKind::Full)?;
        }
        Ok(())
    }
}

/// A take could not be finished. Nothing was deleted.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct FinishError {
    /// What kind of error the disk gave.
    pub kind: io::ErrorKind,
    /// The disk's own words.
    pub message: String,
    /// Where the sound is now.
    pub path: PathBuf,
    /// Frames proven to be on the disk.
    pub safe_frames: u64,
}

impl FinishError {
    pub(crate) fn new(error: &io::Error, path: &Path, safe_frames: u64) -> Self {
        Self {
            kind: error.kind(),
            message: error.to_string(),
            path: path.to_path_buf(),
            safe_frames,
        }
    }
}

impl fmt::Display for FinishError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "could not finish {}: {} ({} frames are safe)",
            self.path.display(),
            self.message,
            self.safe_frames
        )
    }
}

impl std::error::Error for FinishError {}
