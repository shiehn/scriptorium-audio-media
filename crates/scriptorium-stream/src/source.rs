//! Where samples come from, and what can go wrong.

use scriptorium_codec::DecodeError;
use std::fmt;
use std::io::ErrorKind;

/// The shape of a recording.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Info {
    /// Channels, 1 to 8.
    pub channels: usize,
    /// Frames per second.
    pub sample_rate: f64,
    /// Length in frames.
    pub frames: u64,
}

/// Samples by frame number. Implement it to stream something else.
pub trait Frames {
    /// Must not change. 1 to 8 channels, 1 kHz to 768 kHz.
    fn info(&self) -> Info;
    /// Frames per read that suit the source.
    fn preferred(&self) -> usize;
    /// Fills every slice from `frame` on, or fails. The slices have equal
    /// lengths and stay within `info().frames`.
    ///
    /// With [`StreamError::FaultAt`], the slices must be filled and good up to
    /// the bad frame.
    fn read(&mut self, frame: u64, outs: &mut [&mut [f32]]) -> Result<(), StreamError>;
}

/// Why a stream could not be made or loaded.
#[derive(Debug)]
#[non_exhaustive]
pub enum StreamError {
    /// Not a fault: the bytes have not arrived. `fill` reports it as
    /// `Again::NotYet`, not as an error.
    NotYet,
    /// The file is not what it was when it was opened.
    Changed,
    /// The codec or the byte source failed.
    Codec(DecodeError),
    /// A setting, format or start place is out of range.
    Invalid(&'static str),
    /// From [`Frames::read`]: the frames from file frame `frame` on are bad.
    ///
    /// The frames before it in the slices are good. They are loaded and
    /// played, and the sound ends exactly at `frame`. Frames from `frame` on
    /// are never played.
    FaultAt {
        /// The first bad frame of the file.
        frame: u64,
        /// What is wrong with it.
        fault: Fault,
    },
}

impl From<DecodeError> for StreamError {
    /// `Read(WouldBlock)` means "not yet" and `Read(InvalidData)` means
    /// "changed". Any byte source may use them.
    fn from(e: DecodeError) -> Self {
        match e {
            DecodeError::Read(ErrorKind::WouldBlock) => Self::NotYet,
            DecodeError::Read(ErrorKind::InvalidData) => Self::Changed,
            e => Self::Codec(e),
        }
    }
}

impl fmt::Display for StreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotYet => f.write_str("the bytes have not arrived yet"),
            Self::Changed => f.write_str("the file changed after it was opened"),
            Self::Codec(e) => e.fmt(f),
            Self::Invalid(what) => f.write_str(what),
            Self::FaultAt { frame, fault } => {
                write!(f, "the frames from {frame} on are bad ({fault:?})")
            }
        }
    }
}

impl std::error::Error for StreamError {}

/// Why the reader went silent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Fault {
    /// The file ends before its header says so.
    CutShort,
    /// The file changed after it was opened.
    Changed,
    /// The bytes could not be read.
    Read,
    /// The bytes could not be decoded.
    Decode,
    /// The feeder was dropped before everything was loaded.
    FeederGone,
}

impl Fault {
    pub(crate) fn from_error(e: &StreamError) -> Self {
        match e {
            StreamError::FaultAt { fault, .. } => *fault,
            StreamError::Changed => Self::Changed,
            StreamError::Codec(DecodeError::UnexpectedEof { .. }) => Self::CutShort,
            StreamError::Codec(DecodeError::Read(_)) => Self::Read,
            _ => Self::Decode,
        }
    }

    /// Never 0, which means "no fault".
    pub(crate) fn code(self) -> u64 {
        match self {
            Self::CutShort => 1,
            Self::Changed => 2,
            Self::Read => 3,
            Self::Decode => 4,
            Self::FeederGone => 5,
        }
    }

    pub(crate) fn from_code(code: u64) -> Option<Self> {
        match code {
            1 => Some(Self::CutShort),
            2 => Some(Self::Changed),
            3 => Some(Self::Read),
            4 => Some(Self::Decode),
            5 => Some(Self::FeederGone),
            _ => None,
        }
    }
}
