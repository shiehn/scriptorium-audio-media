//! From file bytes to a `Sound`, checking the size before allocating.

use scriptorium_codec::{DataDecoder, DecodeError, Header, SliceSource, parse_header};

use crate::sound::check;
use crate::{FileError, MAX_CHANNELS, Sound};

/// What the header says, before any samples are allocated.
pub(crate) struct Plan {
    header: Header,
    keep: usize,
    channels: usize,
    /// Bytes of sample data. `u64::MAX` if the size overflows.
    pub(crate) needed: u64,
}

impl Plan {
    pub(crate) fn new<E>(bytes: &[u8], keep: usize) -> Result<Self, FileError<E>> {
        let keep = keep.min(MAX_CHANNELS);
        let header = parse_header(&mut SliceSource(bytes)).map_err(FileError::Decode)?;
        let channels = header.kept_channels(keep);
        check(channels, header.format.sample_rate).map_err(FileError::Sound)?;
        let needed = header.decoded_bytes(keep).unwrap_or(u64::MAX);
        Ok(Self {
            header,
            keep,
            channels,
            needed,
        })
    }

    pub(crate) fn run<E>(&self, bytes: &[u8]) -> Result<Sound, FileError<E>> {
        let frames = usize::try_from(self.header.frames).map_err(|_| FileError::OutOfMemory)?;
        let len = frames
            .checked_mul(self.channels)
            .ok_or(FileError::OutOfMemory)?;
        let mut samples: Vec<f32> = Vec::new();
        samples
            .try_reserve_exact(len)
            .map_err(|_| FileError::OutOfMemory)?;
        samples.resize(len, 0.0);
        fill(&self.header, self.keep, bytes, &mut samples).map_err(FileError::Decode)?;
        Sound::from_planar(samples, self.channels, self.header.format.sample_rate)
            .map_err(FileError::Sound)
    }
}

/// Decodes the whole sound into `samples`, or fails.
fn fill(
    header: &Header,
    keep: usize,
    bytes: &[u8],
    samples: &mut [f32],
) -> Result<(), DecodeError> {
    let start = usize::try_from(header.data_offset).unwrap_or(usize::MAX);
    let len = usize::try_from(header.data_len).unwrap_or(usize::MAX);
    let data = bytes.get(start..).unwrap_or_default();
    let data = data.get(..len).unwrap_or(data);
    let mut decoder = DataDecoder::new(header, keep)?;
    decoder.push(data, samples)?;
    decoder.finish()?;
    Ok(())
}
