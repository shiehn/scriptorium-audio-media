//! What a take should be like.
#![forbid(unsafe_code)]

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use crate::names;
use crate::ring::MAX_CHANNELS;

/// A gap longer than this ends the take.
const LONGEST_GAP_SECONDS: u64 = 60;

/// Set aside from `at_risk` for polling and for the flush itself.
const MARGIN: Duration = Duration::from_millis(200);

/// A random number identifying this installation.
///
/// Create it once and keep it in local settings that are **not** synced
/// between computers. It keeps recovery away from takes that a sync service
/// copied here while another computer was still recording them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Origin(pub [u8; 16]);

impl Origin {
    /// The form used in file names.
    pub(crate) fn short(self) -> u64 {
        let (words, _) = self.0.as_chunks::<8>();
        words.first().map_or(0, |word| u64::from_be_bytes(*word))
    }
}

/// How samples are stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TakeFormat {
    /// 16-bit whole numbers.
    I16,
    /// 24-bit whole numbers.
    I24,
    /// 32-bit float. NaN and infinity become silence.
    F32,
}

/// How the sound is made safe while recording.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlushPolicy {
    /// Every flush reaches permanent storage. The default.
    Full,
    /// Apple systems: ordered but cheaper flushes between full ones. Elsewhere
    /// the same as `Full`.
    Barrier {
        /// The time between full flushes. A power cut can cost this much plus
        /// `at_risk`.
        full_every: Duration,
    },
}

/// What a take should be like. Make one with [`TakeOptions::new`] and change
/// its fields.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct TakeOptions {
    /// Where the file goes. It must exist.
    pub folder: PathBuf,
    /// Wanted name without ".wav". If taken, " (2)" and so on is added. It
    /// must be allowed on every system: no `/ \ : * ? " < > |`, for example.
    pub name: String,
    /// This installation.
    pub origin: Origin,
    /// 1 to 8.
    pub channels: u16,
    /// 1,000 to 768,000.
    pub sample_rate: u32,
    /// Default 24-bit.
    pub format: TakeFormat,
    /// Largest block the tap will be given, in frames. Default 8192.
    pub max_block: usize,
    /// 1 to 30 s. Default 10 s.
    pub buffer: Duration,
    /// Sound at risk while the disk keeps up. 0.5 to 30 s. Default 1 s.
    pub at_risk: Duration,
    /// Default [`FlushPolicy::Full`].
    pub flush: FlushPolicy,
    /// Copied to the report. Milliseconds since 1970, UTC. Default 0.
    pub started_unix_ms: i64,
}

/// The options in frames.
pub(crate) struct Plan {
    pub capacity: usize,
    /// Always even.
    pub period: usize,
    pub gap_limit: u64,
}

impl TakeOptions {
    /// 24-bit, with the defaults given at each field.
    pub fn new(
        folder: impl Into<PathBuf>,
        name: impl Into<String>,
        origin: Origin,
        channels: u16,
        sample_rate: u32,
    ) -> Self {
        Self {
            folder: folder.into(),
            name: name.into(),
            origin,
            channels,
            sample_rate,
            format: TakeFormat::I24,
            max_block: 8192,
            buffer: Duration::from_secs(10),
            at_risk: Duration::from_secs(1),
            flush: FlushPolicy::Full,
            started_unix_ms: 0,
        }
    }

    pub(crate) fn frames(&self, time: Duration) -> u64 {
        let frames = time.as_nanos() * u128::from(self.sample_rate) / 1_000_000_000;
        u64::try_from(frames).unwrap_or(u64::MAX)
    }

    pub(crate) fn plan(&self) -> Result<Plan, StartError> {
        let need = |good: bool, what| {
            if good {
                Ok(())
            } else {
                Err(StartError::InvalidOption(what))
            }
        };
        let seconds = Duration::from_secs;
        need(names::is_good(&self.name), "name")?;
        need(
            (1..=MAX_CHANNELS as u16).contains(&self.channels),
            "channels",
        )?;
        need((1_000..=768_000).contains(&self.sample_rate), "sample_rate")?;
        need((seconds(1)..=seconds(30)).contains(&self.buffer), "buffer")?;
        let risk = Duration::from_millis(500)..=seconds(30);
        need(risk.contains(&self.at_risk), "at_risk")?;
        let capacity = self.frames(self.buffer) as usize;
        need((1..=capacity).contains(&self.max_block), "max_block")?;
        let period = self.frames((self.at_risk - MARGIN) / 2) as usize;
        Ok(Plan {
            capacity,
            period: (period & !1).max(2),
            gap_limit: LONGEST_GAP_SECONDS * u64::from(self.sample_rate),
        })
    }
}

/// A take could not be started. No sound was taken.
#[derive(Debug)]
#[non_exhaustive]
pub enum StartError {
    /// The text names the option that is out of range.
    InvalidOption(&'static str),
    /// The disk is full.
    NotEnoughSpace,
    /// Anything else the disk said.
    Io(io::Error),
}

impl fmt::Display for StartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidOption(what) => write!(f, "the option `{what}` is out of range"),
            Self::NotEnoughSpace => f.write_str("the disk is full"),
            Self::Io(error) => write!(f, "could not create the take: {error}"),
        }
    }
}

impl std::error::Error for StartError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}
