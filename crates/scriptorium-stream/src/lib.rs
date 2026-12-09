//! Plays long audio files without loading them whole.
//!
//! [`stream`] makes two halves joined by a fixed buffer. The [`Reader`] plays
//! on the audio thread and never waits. The [`Feeder`] loads on any other
//! thread, whenever the caller runs [`Feeder::fill`].
//!
//! # How the halves share the buffer
//!
//! There are two equal lanes. The reader uses one. The feeder loads the other
//! and *offers* it. The reader takes an offer, or the feeder withdraws it, by
//! compare-exchange, so exactly one of them owns the lane afterwards.
//!
//! Samples are `f32` bits in `AtomicU32` slots. The feeder writes slots first
//! and then publishes `written`. The reader reads only below `written`.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod fade;
mod feeder;
mod file;
#[cfg(feature = "fs")]
mod fs;
mod graves;
mod pieces;
mod place;
mod reader;
mod schedule;
mod shared;
mod source;
mod sync;

#[cfg(all(test, loom))]
mod loom_tests;
#[cfg(all(test, not(loom)))]
mod model_tests;

pub use feeder::Feeder;
pub use file::{DEFAULT_READ_BYTES, FileFrames};
#[cfg(feature = "fs")]
pub use fs::FsSource;
pub use pieces::{OutOfOrder, Pieces};
pub use place::{Loop, OutOfRange, Place};
pub use reader::{Block, Counters, Reader, Seek, State};
pub use schedule::{Again, Need, Next, next_up};
pub use source::{Fault, Frames, Info, StreamError};

use shared::{Lane, Shared, Words};
use sync::{Arc, AtomicU32};

/// Compiles the README's examples.
#[cfg(all(doctest, feature = "fs"))]
#[doc = include_str!("../../../README.md")]
struct Readme;

/// Settings for [`stream`].
#[derive(Clone, Copy, Debug)]
pub struct Config {
    /// Length of each of the two lanes, 0.1 to 10 seconds. Default 1.0.
    /// Memory: `2 * channels * ceil(seconds * rate) * 4` bytes.
    pub seconds: f64,
    /// Where playback starts. Default: frame 0, no loop.
    pub start: Place,
    /// The fades at a late disk, a fault and an unprepared seek.
    pub fade: Fade,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            seconds: 1.0,
            start: Place::default(),
            fade: Fade::default(),
        }
    }
}

/// The fades the reader plays when data is late, at a fault, and when it
/// leaves one place for another that was not prepared.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Fade {
    /// Length in frames, 1 to 65,536. `None`: 5 ms, rounded up.
    pub frames: Option<u32>,
    /// The shape.
    pub curve: FadeCurve,
}

/// The shape of a fade, by level from 0 to 1.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FadeCurve {
    /// Smoothstep, `3x² − 2x³`: no corner at either end. The default.
    #[default]
    Smooth,
    /// A straight line.
    Linear,
}

/// Memory for a stream's two lanes that the app provides, for example memory
/// it has locked so that it is never paged out. Samples are kept as `f32`
/// bits.
///
/// It is dropped with the stream's shared part: where the second half is
/// dropped, or in [`collect`] if the reader went last. Never on the audio
/// thread, as long as the reader is not the last half dropped there.
pub trait RingMemory: Send + Sync + 'static {
    /// At least as many slots as [`stream_in`] asked for. Must return the same
    /// slice every time.
    fn slots(&self) -> &[AtomicU32];
}

impl RingMemory for Box<[AtomicU32]> {
    fn slots(&self) -> &[AtomicU32] {
        self
    }
}

/// Makes a stream. Allocates the lanes, but reads nothing yet.
///
/// For an exact start, call [`Feeder::fill`] until [`Reader::is_ready`].
pub fn stream<S: Frames>(source: S, config: Config) -> Result<(Reader, Feeder<S>), StreamError> {
    stream_in(source, config, |slots| -> Box<[AtomicU32]> {
        (0..slots).map(|_| AtomicU32::new(0)).collect()
    })
}

/// Like [`stream`], with each lane's memory from `memory`, which is called
/// twice with the number of slots one lane needs.
pub fn stream_in<S: Frames, M: RingMemory>(
    source: S,
    config: Config,
    mut memory: impl FnMut(usize) -> M,
) -> Result<(Reader, Feeder<S>), StreamError> {
    let info = source.info();
    if !(1..=8).contains(&info.channels) {
        return Err(StreamError::Invalid("channels must be 1 to 8"));
    }
    if !(1_000.0..=768_000.0).contains(&info.sample_rate) {
        return Err(StreamError::Invalid("sample rate must be 1 kHz to 768 kHz"));
    }
    if !(0.1..=10.0).contains(&config.seconds) {
        return Err(StreamError::Invalid("seconds must be 0.1 to 10"));
    }
    if config.start.check(info.frames).is_err() {
        return Err(StreamError::Invalid("the start lies beyond the end"));
    }
    // 5 ms. Dividing by 200 is exact where multiplying by 0.005 is not.
    let fade = config
        .fade
        .frames
        .unwrap_or((info.sample_rate / 200.0).ceil() as u32);
    if !(1..=65_536).contains(&fade) {
        return Err(StreamError::Invalid("a fade must be 1 to 65,536 frames"));
    }
    collect();
    let cap = (config.seconds * info.sample_rate).ceil() as usize;
    let slots = info.channels * cap;
    let mut lane = || {
        let m = memory(slots);
        if m.slots().len() < slots {
            return Err(StreamError::Invalid("the ring memory is too small"));
        }
        Ok(Lane::with_memory(Box::new(m), cap))
    };
    let lanes = [lane()?, lane()?];
    let shared = Arc::new(Shared::with_lanes(lanes));
    let words = Words {
        plan: config.start,
        ..Words::default()
    };
    shared.report.store(&words.pack());
    let reader = Reader::new(Arc::clone(&shared), info, fade, config.fade.curve, words);
    Ok((reader, Feeder::new(shared, source, info, fade, words)))
}

/// Frees the memory of streams whose reader was dropped after its feeder.
/// Returns how many still have a living reader. Not for the audio thread.
pub fn collect() -> usize {
    graves::GRAVES.sweep()
}
