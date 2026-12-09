use std::error::Error;
use std::fmt;

use crate::Sound;

/// A sound does not fit, even after dropping everything unused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoRoom {
    /// Bytes the sound needs. `u64::MAX` if the size overflows.
    pub needed: u64,
    /// The largest sound that would fit now, counting unused sounds as free.
    pub free: u64,
}

impl fmt::Display for NoRoom {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the sound needs {} bytes but only {} are free",
            self.needed, self.free
        )
    }
}

impl Error for NoRoom {}

/// `insert` failed.
#[derive(Debug)]
pub struct InsertError {
    /// The sound that was not stored.
    pub sound: Sound,
    /// Why it did not fit.
    pub no_room: NoRoom,
}

impl fmt::Display for InsertError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.no_room.fmt(f)
    }
}

impl Error for InsertError {}

/// `get_or_load` or `get_or_decode` failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum LoadError<E> {
    /// This call's own closure, or its decoding, failed.
    Load(E),
    /// The sound does not fit.
    NoRoom(NoRoom),
    /// Waiting would never end: this thread is already loading the key,
    /// or the key's loader is waiting for this thread.
    Cycle,
}

impl<E> fmt::Display for LoadError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Load(_) => f.write_str("the sound could not be loaded"),
            Self::NoRoom(no_room) => no_room.fmt(f),
            Self::Cycle => f.write_str("waiting for this sound would never end"),
        }
    }
}

impl<E: Error + 'static> Error for LoadError<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Load(error) => Some(error),
            Self::NoRoom(_) | Self::Cycle => None,
        }
    }
}

/// Why `get_or_decode` could not produce a sound.
#[derive(Debug)]
#[non_exhaustive]
pub enum FileError<E> {
    /// `read` failed.
    Read(E),
    /// The bytes could not be decoded.
    Decode(scriptorium_codec::DecodeError),
    /// The file decodes, but is not a valid [`Sound`].
    Sound(SoundError),
    /// The sound is within the limit, but the system has no memory for it.
    OutOfMemory,
}

impl<E> fmt::Display for FileError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Read(_) => "the file could not be read",
            Self::Decode(_) => "the file could not be decoded",
            Self::Sound(_) => "the file is not a valid sound",
            Self::OutOfMemory => "out of memory for the decoded sound",
        })
    }
}

impl<E: Error + 'static> Error for FileError<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Read(error) => Some(error),
            Self::Decode(error) => Some(error),
            Self::Sound(error) => Some(error),
            Self::OutOfMemory => None,
        }
    }
}

/// Samples that do not make a valid sound.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum SoundError {
    /// Not 1 to 8 channels.
    Channels(usize),
    /// Not a rate from 1 to 1,536,000 Hz.
    Rate(f64),
    /// Channels of different lengths.
    UnequalLengths,
}

impl fmt::Display for SoundError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Channels(count) => write!(f, "{count} channels; expected 1 to 8"),
            Self::Rate(rate) => write!(f, "sample rate {rate} Hz; expected 1 to 1536000"),
            Self::UnequalLengths => f.write_str("channels have different lengths"),
        }
    }
}

impl Error for SoundError {}
