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
//! With [`Lanes::One`] there is a single lane, and every switch must take it
//! away from the reader. The reader gives it up by reporting that it waits.
//! The feeder resets the lane only when all three of these hold:
//!
//! * its snapshot of that report says the reader waits;
//! * the reader's count of lanes taken matches the feeder's;
//! * the reader does not still play an old place out of the lane.
//!
//! It then offers the same lane back. A seek from the feeder becomes a request
//! that the reader adopts at its next block.
//!
//! Samples are `f32` bits in `AtomicU32` slots. The feeder writes slots first
//! and then publishes `written`. The reader reads only below `written`, and
//! below a fault.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod envelope;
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
mod loom_play;
#[cfg(all(test, loom))]
mod loom_tests;
#[cfg(all(test, not(loom)))]
mod model_tests;

pub use feeder::Feeder;
pub use file::{DEFAULT_READ_BYTES, FileFrames};
#[cfg(feature = "fs")]
pub use fs::FsSource;
pub use pieces::{OutOfOrder, Pieces};
pub use place::{Loop, LoopError, OutOfRange, Place};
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
    /// Length of each lane, 0.1 to 10 seconds. Default 1.0.
    ///
    /// Memory: `lanes * channels * ceil(seconds * rate) * 4` bytes, where
    /// `lanes` is 2, or 1 with [`Lanes::One`].
    pub seconds: f64,
    /// Where playback starts. Default: frame 0, no loop.
    pub start: Place,
    /// The fades at a late disk, a fault and a switch. Per-block decisions use
    /// its length and curve as well; [`FadeCurve::Linear`] gives straight lines.
    pub fade: Fade,
    /// How fades and switches are decided, and how many lanes there are.
    /// Default: the behaviour of earlier versions.
    pub play: Play,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            seconds: 1.0,
            start: Place::default(),
            fade: Fade::default(),
            play: Play::default(),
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

/// How the reader decides its fades and switches, and how many lanes the
/// stream keeps. The default is the behaviour of earlier versions.
///
/// Build it from the default:
///
/// ```
/// use scriptorium_stream::{Decide, Lanes, Play, Switch};
///
/// let play = Play::default()
///     .decide(Decide::PerBlock)
///     .switch(Switch::Cut)
///     .lanes(Lanes::One);
/// assert_eq!(play.lanes, Lanes::One);
/// ```
///
/// Every combination works. Without a second lane, some behaviour is lost:
///
/// * **`Lanes::One` with `Switch::Crossfade`.** The old place cannot play on
///   while the new one loads. A seek fades the old place out of the ring over
///   at most one fade length. Only then does the new place load and start.
/// * **`Lanes::One` with `prepare`.** There is no room for a prepared place.
///   `is_prepared` is always false, and `seek` always returns
///   [`Seek::Loading`].
/// * **`Lanes::One` and loop changes.** A loop cannot change while the reader
///   plays. [`Reader::try_set_loop`] and [`Feeder::try_set_loop`] return
///   [`LoopError::Playing`] then. `set_loop` on either half reports the same
///   refusal as `Err(OutOfRange)`, so use `try_set_loop` to tell the two
///   cases apart.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Play {
    /// When fades are decided.
    pub decide: Decide,
    /// How the reader leaves one place for another.
    pub switch: Switch,
    /// How many lanes the stream keeps.
    pub lanes: Lanes,
}

impl Play {
    /// The same, with fades decided by `decide`.
    pub const fn decide(self, decide: Decide) -> Self {
        Self { decide, ..self }
    }

    /// The same, with switches made by `switch`.
    pub const fn switch(self, switch: Switch) -> Self {
        Self { switch, ..self }
    }

    /// The same, with `lanes` lanes.
    pub const fn lanes(self, lanes: Lanes) -> Self {
        Self { lanes, ..self }
    }
}

/// When the reader decides how to fade.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Decide {
    /// Frame by frame, by a level that follows the loaded frames. The default.
    #[default]
    PerFrame,
    /// Once per [`Reader::read`], at its start.
    ///
    /// A block of `n` frames plays normally when the frames loaded ahead of the
    /// clock are more than 0, and at least `n` plus the fade length, or
    /// everything up to the end. Fades are straight lines with
    /// [`FadeCurve::Linear`].
    ///
    /// **The output depends on the caller's block sizes.** The same file and
    /// the same loading, read in other block sizes, can fade at other frames.
    ///
    /// The fade length must be at most a quarter of a lane. A block can be
    /// normal only if `n` plus the fade length fits in the lane, or reaches the
    /// end.
    PerBlock,
}

/// How the reader leaves one place for another.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Switch {
    /// The old place plays on and fades out, and a prepared place starts
    /// exactly. The default.
    #[default]
    Crossfade,
    /// The old place stops at once, with no fade.
    ///
    /// With per-block decisions, the new place then starts as a stream does.
    /// It plays at full gain if its first block is normal. Otherwise it stays
    /// silent while keeping time, and fades in once a block is normal.
    Cut,
}

/// How many lanes the stream keeps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Lanes {
    /// Two lanes: one plays while the other loads. The default.
    #[default]
    Two,
    /// One lane of [`Config::seconds`], so half the memory. A switch empties
    /// the lane and loads the new place into it. See [`Play`] for what this
    /// gives up.
    One,
}

/// Memory for a stream's lanes that the app provides, for example memory it
/// has locked so that it is never paged out. Samples are kept as `f32` bits.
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
/// For an exact start, call [`Feeder::fill`] until [`Reader::is_ready`]. With
/// per-block decisions, call it until [`Reader::is_ready_for`] holds for the
/// first block's size.
pub fn stream<S: Frames>(source: S, config: Config) -> Result<(Reader, Feeder<S>), StreamError> {
    stream_in(source, config, |slots| -> Box<[AtomicU32]> {
        (0..slots).map(|_| AtomicU32::new(0)).collect()
    })
}

/// Like [`stream`], with each lane's memory from `memory`. It is called once
/// per lane, with the number of slots one lane needs: twice by default, once
/// with [`Lanes::One`].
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
    let cap = (config.seconds * info.sample_rate).ceil() as usize;
    let play = config.play;
    if play.decide == Decide::PerBlock && fade as usize > cap / 4 {
        return Err(StreamError::Invalid(
            "with per-block decisions a fade must be at most a quarter of a lane",
        ));
    }
    collect();
    let slots = info.channels * cap;
    let mut lane = || {
        let m = memory(slots);
        if m.slots().len() < slots {
            return Err(StreamError::Invalid("the ring memory is too small"));
        }
        Ok(Lane::with_memory(Box::new(m), cap))
    };
    let lanes = match play.lanes {
        Lanes::Two => [lane()?, lane()?],
        Lanes::One => [lane()?, Lane::empty()],
    };
    let shared = Arc::new(Shared::with_lanes(lanes));
    let words = Words {
        plan: config.start,
        ..Words::default()
    };
    shared.report.store(&words.pack());
    let mut reader = Reader::new(Arc::clone(&shared), info, fade, config.fade.curve, words);
    reader.set_play(play);
    let mut feeder = Feeder::new(shared, source, info, fade, words);
    feeder.set_play(play);
    Ok((reader, feeder))
}

/// Frees the memory of streams whose reader was dropped after its feeder.
/// Returns how many still have a living reader. Not for the audio thread.
pub fn collect() -> usize {
    graves::GRAVES.sweep()
}
