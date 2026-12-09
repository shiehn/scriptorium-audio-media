use std::fmt;

use crate::SoundError;

/// Most channels a sound can have.
pub const MAX_CHANNELS: usize = 8;

/// Highest sample rate, in Hz. The lowest is 1.
pub const MAX_RATE: f64 = 1_536_000.0;

/// Memory for a sound's samples that the app provides, for example memory it
/// has locked so that it is never paged out.
///
/// The store drops it where it frees the sound: in a `Store` method or in
/// [`Store::collect`](crate::Store::collect), never on the audio thread, since
/// a [`Handle`](crate::Handle) dropped there only returns the sound to its
/// store.
pub trait Storage: Send + Sync + 'static {
    /// All samples, planar: all of channel 0, then channel 1, and so on. Must
    /// return the same slice every time.
    fn samples(&self) -> &[f32];
}

/// Where the samples live.
enum Data {
    Owned(Vec<f32>),
    Provided(Box<dyn Storage>),
}

impl Data {
    #[inline]
    fn samples(&self) -> &[f32] {
        match self {
            Data::Owned(v) => v,
            Data::Provided(s) => s.samples(),
        }
    }
}

/// Decoded planar audio that never changes.
pub struct Sound {
    /// Exactly `channels * frames` samples.
    samples: Data,
    channels: usize,
    frames: usize,
    rate: f64,
}

/// What a handle without a lease would read. No caller can see one, but this
/// leaves `Handle::deref` without a panic path.
pub(crate) static EMPTY: Sound = Sound {
    samples: Data::Owned(Vec::new()),
    channels: 1,
    frames: 0,
    rate: 1.0,
};

/// Checks the limits on channels and rate.
pub(crate) fn check(channels: usize, rate: f64) -> Result<(), SoundError> {
    if !(1..=MAX_CHANNELS).contains(&channels) {
        return Err(SoundError::Channels(channels));
    }
    if !(1.0..=MAX_RATE).contains(&rate) {
        return Err(SoundError::Rate(rate));
    }
    Ok(())
}

impl Sound {
    /// Takes planar samples: all of channel 0, then channel 1, and so on.
    /// May reallocate once to trim spare capacity.
    pub fn from_planar(
        mut samples: Vec<f32>,
        channels: usize,
        rate: f64,
    ) -> Result<Self, SoundError> {
        check(channels, rate)?;
        if !samples.len().is_multiple_of(channels) {
            return Err(SoundError::UnequalLengths);
        }
        samples.shrink_to_fit();
        let frames = samples.len() / channels;
        Ok(Self {
            samples: Data::Owned(samples),
            channels,
            frames,
            rate,
        })
    }

    /// Uses samples in memory the app provides, without copying them. The
    /// storage is dropped where the store frees the sound, or here if the
    /// sound is refused.
    pub fn from_storage(
        storage: impl Storage,
        channels: usize,
        rate: f64,
    ) -> Result<Self, SoundError> {
        check(channels, rate)?;
        let len = storage.samples().len();
        if !len.is_multiple_of(channels) {
            return Err(SoundError::UnequalLengths);
        }
        Ok(Self {
            samples: Data::Provided(Box::new(storage)),
            channels,
            frames: len / channels,
            rate,
        })
    }

    /// Copies separate channels of equal length.
    pub fn from_channels(channels: &[&[f32]], rate: f64) -> Result<Self, SoundError> {
        check(channels.len(), rate)?;
        if channels
            .windows(2)
            .any(|pair| pair[0].len() != pair[1].len())
        {
            return Err(SoundError::UnequalLengths);
        }
        Self::from_planar(channels.concat(), channels.len(), rate)
    }

    /// One channel, or `None` if there is no such channel. Never panics.
    ///
    /// Fetch the slice once per block; after that it is an ordinary `&[f32]`.
    #[inline]
    pub fn channel(&self, index: usize) -> Option<&[f32]> {
        if index >= self.channels {
            return None;
        }
        let start = index.checked_mul(self.frames)?;
        self.samples.samples().get(start..)?.get(..self.frames)
    }

    /// Number of channels, 1 to 8.
    #[inline]
    pub fn channel_count(&self) -> usize {
        self.channels
    }

    /// Samples per channel. May be 0.
    #[inline]
    pub fn frames(&self) -> usize {
        self.frames
    }

    /// Sample rate in Hz.
    #[inline]
    pub fn rate(&self) -> f64 {
        self.rate
    }

    /// Bytes of sample data, as counted towards the limit.
    pub fn bytes(&self) -> u64 {
        size_of_val(self.samples.samples()) as u64
    }
}

impl fmt::Debug for Sound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sound")
            .field("channels", &self.channels)
            .field("frames", &self.frames)
            .field("rate", &self.rate)
            .finish_non_exhaustive()
    }
}
