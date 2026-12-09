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

use shared::{Shared, Words};
use sync::Arc;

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
}

impl Default for Config {
    fn default() -> Self {
        Self {
            seconds: 1.0,
            start: Place::default(),
        }
    }
}

/// Makes a stream. Allocates the lanes, but reads nothing yet.
///
/// For an exact start, call [`Feeder::fill`] until [`Reader::is_ready`].
pub fn stream<S: Frames>(source: S, config: Config) -> Result<(Reader, Feeder<S>), StreamError> {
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
    collect();
    let cap = (config.seconds * info.sample_rate).ceil() as usize;
    // 5 ms. Dividing by 200 is exact where multiplying by 0.005 is not.
    let fade = (info.sample_rate / 200.0).ceil() as u32;
    let shared = Arc::new(Shared::new(info.channels, cap));
    let words = Words {
        plan: config.start,
        ..Words::default()
    };
    shared.report.store(&words.pack());
    let reader = Reader::new(Arc::clone(&shared), info, fade, words);
    Ok((reader, Feeder::new(shared, source, info, fade, words)))
}

/// Frees the memory of streams whose reader was dropped after its feeder.
/// Returns how many still have a living reader. Not for the audio thread.
pub fn collect() -> usize {
    graves::GRAVES.sweep()
}
