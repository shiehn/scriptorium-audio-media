//! Writes WAV files, as RIFF or, when they are too long for that, as RF64.
//!
//! [`encode_wav`] makes a whole file in memory. [`WavStream`] writes a file
//! whose length is not known in advance.

use crate::Encoding;

const MAX_CHANNELS: usize = 8;
const MAX_SAMPLE_RATE: u32 = 1_536_000;

/// At most 32 bytes per frame, so the sound stays within 2^63 bytes and no
/// size in a header can overflow a `u64`.
const MAX_FRAMES: u64 = 1 << 58;

/// Body of a `ds64` chunk with an empty table, and of the `JUNK` chunk that
/// holds its place.
const DS64_BODY: u32 = 28;
const DS64_CHUNK: u64 = 8 + DS64_BODY as u64;

/// RIFF header, `ds64`, extensible `fmt `, `fact`, and the `data` header.
const MAX_HEADER: usize = 12 + 36 + 48 + 12 + 8;

const TAG_PCM: u16 = 1;
const TAG_FLOAT: u16 = 3;
const TAG_EXTENSIBLE: u16 = 0xFFFE;

/// What follows the 16-bit format tag in an extensible sub-format GUID.
const GUID_TAIL: [u8; 14] = [
    0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

/// 1.5 * 2^52. Doubles of this size are whole numbers, so adding it rounds to
/// nearest, ties to even, and leaves the result in the low bits.
const ROUND: f64 = 6_755_399_441_055_744.0;

/// How samples are stored in the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SampleFormat {
    /// 8-bit unsigned, with 128 as silence.
    U8,
    /// 16-bit signed, little-endian.
    I16,
    /// 24-bit signed, little-endian, in three bytes.
    I24,
    /// 32-bit float, little-endian.
    F32,
}

impl SampleFormat {
    fn bytes(self) -> usize {
        match self {
            Self::U8 => 1,
            Self::I16 => 2,
            Self::I24 => 3,
            Self::F32 => 4,
        }
    }
}

/// Picks the format that stores a decoded file at its own depth.
impl TryFrom<Encoding> for SampleFormat {
    type Error = EncodeError;

    fn try_from(encoding: Encoding) -> Result<Self, EncodeError> {
        match encoding {
            Encoding::U8 => Ok(Self::U8),
            Encoding::I16 => Ok(Self::I16),
            Encoding::I24 => Ok(Self::I24),
            Encoding::F32 => Ok(Self::F32),
            Encoding::I8 | Encoding::I32 | Encoding::F64 => Err(EncodeError::UnsupportedEncoding),
        }
    }
}

/// Why a WAV file could not be written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum EncodeError {
    /// The number of channels, given here, is not 1 to 8.
    ChannelCount(usize),
    /// The sample rate, given here, is not 1 to 1,536,000 Hz.
    SampleRate(u32),
    /// The writer has no format for this [`Encoding`].
    UnsupportedEncoding,
    /// A block does not have the stream's number of channels.
    ChannelMismatch {
        /// Channels in the stream.
        expected: usize,
        /// Channels in the block.
        given: usize,
    },
    /// The channels are not all the same length.
    LengthMismatch {
        /// Index of the first channel that differs from channel 0.
        channel: usize,
        /// Samples in channel 0.
        expected: usize,
        /// Samples in the channel that differs.
        given: usize,
    },
    /// The output buffer cannot hold the block.
    BufferTooSmall {
        /// Bytes the block takes.
        needed: usize,
        /// Bytes in the buffer.
        given: usize,
    },
    /// The result is too long for this platform's memory or for the format.
    TooLong,
    /// Memory for the file could not be allocated.
    OutOfMemory,
}

impl std::fmt::Display for EncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ChannelCount(n) => write!(f, "{n} channels; expected 1 to {MAX_CHANNELS}"),
            Self::SampleRate(hz) => {
                write!(f, "sample rate {hz} Hz; expected 1 to {MAX_SAMPLE_RATE}")
            }
            Self::UnsupportedEncoding => write!(f, "the WAV writer does not support this encoding"),
            Self::ChannelMismatch { expected, given } => {
                write!(f, "block has {given} channels; the stream has {expected}")
            }
            Self::LengthMismatch {
                channel,
                expected,
                given,
            } => write!(
                f,
                "channel {channel} has {given} samples; channel 0 has {expected}"
            ),
            Self::BufferTooSmall { needed, given } => {
                write!(
                    f,
                    "output buffer has {given} bytes; the block takes {needed}"
                )
            }
            Self::TooLong => write!(f, "the audio is too long"),
            Self::OutOfMemory => write!(f, "not enough memory for the file"),
        }
    }
}

impl std::error::Error for EncodeError {}

/// Everything in a WAV file that comes before the sound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WavHeader {
    bytes: [u8; MAX_HEADER],
    len: usize,
}

impl WavHeader {
    /// The bytes to write at the start of the file.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }

    fn put(&mut self, bytes: &[u8]) {
        let end = self.len + bytes.len();
        self.bytes[self.len..end].copy_from_slice(bytes);
        self.len = end;
    }

    fn put_u16(&mut self, value: u16) {
        self.put(&value.to_le_bytes());
    }

    fn put_u32(&mut self, value: u32) {
        self.put(&value.to_le_bytes());
    }

    fn put_u64(&mut self, value: u64) {
        self.put(&value.to_le_bytes());
    }
}

/// Makes a whole WAV file in memory.
///
/// `channels` holds one slice of samples per channel, all the same length.
/// Full scale is -1.0 to 1.0. Whole-number formats limit what lies outside it;
/// float keeps it. NaN is stored as silence. Infinity is stored as full scale
/// in whole-number formats and as silence in float.
///
/// # Errors
///
/// Fails if the channel count or sample rate is out of range, if the channels
/// differ in length, or if the file does not fit in memory.
pub fn encode_wav<C: AsRef<[f32]>>(
    channels: &[C],
    sample_rate: u32,
    format: SampleFormat,
) -> Result<Vec<u8>, EncodeError> {
    let spec = Spec::new(channels.len(), sample_rate, format)?;
    let planar = Planar::new(channels)?;
    if planar.frames as u64 > MAX_FRAMES {
        return Err(EncodeError::TooLong);
    }
    let header = spec.header(planar.frames as u64, false);
    let data_len = spec.data_len(planar.frames)?;
    let data_end = header
        .len
        .checked_add(data_len)
        .ok_or(EncodeError::TooLong)?;
    let total = data_end
        .checked_add(data_len & 1)
        .ok_or(EncodeError::TooLong)?;

    let mut file = Vec::new();
    file.try_reserve_exact(total)
        .map_err(|_| EncodeError::OutOfMemory)?;
    file.extend_from_slice(header.as_bytes());
    // The closing byte, if there is one, is the last of these zeros.
    file.resize(total, 0);
    write_samples(planar.channels(), format, &mut file[header.len..data_end]);
    Ok(file)
}

/// Writes a WAV file whose length is not known in advance.
///
/// Every header from one stream has the same length, so a later one can be
/// written over the first. Samples are stored as in [`encode_wav`].
///
/// ```
/// use scriptorium_codec::{SampleFormat, WavStream};
/// use std::io::{Cursor, Seek, SeekFrom, Write};
///
/// let mut file = Cursor::new(Vec::new());
/// let mut stream = WavStream::new(2, 48_000, SampleFormat::I24)?;
/// let mut buffer = vec![0; 512 * stream.bytes_per_frame()];
///
/// file.write_all(stream.header().as_bytes())?;
/// for _ in 0..10 {
///     let n = stream.encode(&[[0.0_f32; 512], [0.0_f32; 512]], &mut buffer)?;
///     file.write_all(&buffer[..n])?;
/// }
/// let (header, closing) = stream.finish();
/// file.write_all(closing)?;
/// file.seek(SeekFrom::Start(0))?;
/// file.write_all(header.as_bytes())?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug)]
pub struct WavStream {
    spec: Spec,
    frames: u64,
}

impl WavStream {
    /// Starts a stream with no frames in it.
    ///
    /// # Errors
    ///
    /// Fails unless there are 1 to 8 channels and the sample rate is 1 to
    /// 1,536,000 Hz.
    pub fn new(channels: u16, sample_rate: u32, format: SampleFormat) -> Result<Self, EncodeError> {
        let spec = Spec::new(usize::from(channels), sample_rate, format)?;
        Ok(Self { spec, frames: 0 })
    }

    /// Bytes that one frame, a sample for every channel, takes in the file.
    pub fn bytes_per_frame(&self) -> usize {
        self.spec.bytes_per_frame()
    }

    /// Frames encoded so far.
    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// The header for the frames encoded so far. Does not allocate.
    ///
    /// To keep a recording safe from a crash, write this over the start of
    /// the file now and then, after the blocks it counts have been written.
    /// Then return to the end of the file for the next block.
    ///
    /// If the sound so far has an odd number of bytes, the file size in this
    /// header already counts the closing byte.
    pub fn header(&self) -> WavHeader {
        self.spec.header(self.frames, true)
    }

    /// The header for a file of `frames` frames, whatever has been encoded. For a program that encodes and writes at
    /// different times, or repairs a file.
    pub fn header_for(&self, frames: u64) -> WavHeader {
        self.spec.header(frames.min(MAX_FRAMES), true)
    }

    /// Encodes a block into the start of `out` and returns its length in
    /// bytes: frames times [`bytes_per_frame`](Self::bytes_per_frame).
    ///
    /// Blocks may be of any length. Does not allocate. After an error, `out`
    /// and the stream are as they were.
    ///
    /// # Errors
    ///
    /// Fails if the block has the wrong number of channels, if its channels
    /// differ in length, if `out` is too small, or if the stream is too long.
    pub fn encode<C: AsRef<[f32]>>(
        &mut self,
        channels: &[C],
        out: &mut [u8],
    ) -> Result<usize, EncodeError> {
        if channels.len() != self.spec.channels {
            return Err(EncodeError::ChannelMismatch {
                expected: self.spec.channels,
                given: channels.len(),
            });
        }
        let planar = Planar::new(channels)?;
        let frames = self
            .frames
            .checked_add(planar.frames as u64)
            .filter(|&frames| frames <= MAX_FRAMES)
            .ok_or(EncodeError::TooLong)?;
        let needed = self.spec.data_len(planar.frames)?;
        let given = out.len();
        let out = out
            .get_mut(..needed)
            .ok_or(EncodeError::BufferTooSmall { needed, given })?;
        write_samples(planar.channels(), self.spec.format, out);
        self.frames = frames;
        Ok(needed)
    }

    /// Ends the stream. Returns the final header, to write over the first
    /// one, and the closing bytes, to write after the last block: a single
    /// zero if the sound has an odd number of bytes, otherwise nothing.
    pub fn finish(self) -> (WavHeader, &'static [u8]) {
        let odd = self.frames & self.spec.bytes_per_frame() as u64 & 1 == 1;
        (self.header(), if odd { &[0] } else { &[] })
    }
}

/// A checked channel count, sample rate and format.
#[derive(Debug, Clone, Copy)]
struct Spec {
    channels: usize,
    sample_rate: u32,
    format: SampleFormat,
}

impl Spec {
    fn new(channels: usize, sample_rate: u32, format: SampleFormat) -> Result<Self, EncodeError> {
        if !(1..=MAX_CHANNELS).contains(&channels) {
            return Err(EncodeError::ChannelCount(channels));
        }
        if !(1..=MAX_SAMPLE_RATE).contains(&sample_rate) {
            return Err(EncodeError::SampleRate(sample_rate));
        }
        Ok(Self {
            channels,
            sample_rate,
            format,
        })
    }

    fn bytes_per_frame(&self) -> usize {
        self.channels * self.format.bytes()
    }

    fn data_len(&self, frames: usize) -> Result<usize, EncodeError> {
        frames
            .checked_mul(self.bytes_per_frame())
            .ok_or(EncodeError::TooLong)
    }

    /// Builds the header for `frames`, which is at most `MAX_FRAMES`. With
    /// `reserve`, a RIFF header keeps room for a `ds64` chunk.
    fn header(&self, frames: u64, reserve: bool) -> WavHeader {
        let float = self.format == SampleFormat::F32;
        let extensible = self.channels > 2;
        let fmt_body: u32 = match (extensible, float) {
            (true, _) => 40,
            (false, true) => 18,
            (false, false) => 16,
        };
        let fact_chunk = if float { 12 } else { 0 };

        let data_size = frames * self.bytes_per_frame() as u64;
        // "WAVE", `fmt `, `fact`, the `data` header, then the padded sound.
        let short_size = 4 + 8 + u64::from(fmt_body) + fact_chunk + 8 + data_size + (data_size & 1);
        let long_size = short_size + DS64_CHUNK;
        let riff_size = if reserve { long_size } else { short_size };

        let mut h = WavHeader {
            bytes: [0; MAX_HEADER],
            len: 0,
        };
        // The data size and frame count are below the RIFF size, so if that
        // fits in 32 bits they do too.
        let (data_field, fact_field) = if let Ok(size) = u32::try_from(riff_size) {
            h.put(b"RIFF");
            h.put_u32(size);
            h.put(b"WAVE");
            if reserve {
                h.put(b"JUNK");
                h.put_u32(DS64_BODY);
                h.put(&[0; DS64_BODY as usize]);
            }
            (data_size as u32, frames as u32)
        } else {
            h.put(b"RF64");
            h.put_u32(u32::MAX);
            h.put(b"WAVE");
            h.put(b"ds64");
            h.put_u32(DS64_BODY);
            h.put_u64(long_size);
            h.put_u64(data_size);
            h.put_u64(frames);
            h.put_u32(0); // No table of other long chunks.
            (u32::MAX, u32::MAX)
        };

        let tag = if float { TAG_FLOAT } else { TAG_PCM };
        let bits = self.format.bytes() as u16 * 8;
        let frame_bytes = self.bytes_per_frame() as u16;
        h.put(b"fmt ");
        h.put_u32(fmt_body);
        h.put_u16(if extensible { TAG_EXTENSIBLE } else { tag });
        h.put_u16(self.channels as u16);
        h.put_u32(self.sample_rate);
        h.put_u32(self.sample_rate * u32::from(frame_bytes));
        h.put_u16(frame_bytes);
        h.put_u16(bits);
        if extensible {
            h.put_u16(22); // Bytes that follow in this chunk.
            h.put_u16(bits);
            h.put_u32(0); // No speaker positions.
            h.put_u16(tag);
            h.put(&GUID_TAIL);
        } else if float {
            h.put_u16(0); // No bytes follow in this chunk.
        }

        if float {
            h.put(b"fact");
            h.put_u32(4);
            h.put_u32(fact_field);
        }
        h.put(b"data");
        h.put_u32(data_field);
        h
    }
}

/// Channels of equal length. Each `as_ref` is called once, so one that
/// changes its answer cannot cause a panic later.
struct Planar<'a> {
    slots: [&'a [f32]; MAX_CHANNELS],
    count: usize,
    frames: usize,
}

impl<'a> Planar<'a> {
    /// The caller has checked that there are 1 to `MAX_CHANNELS` channels.
    fn new<C: AsRef<[f32]>>(channels: &'a [C]) -> Result<Self, EncodeError> {
        let mut slots: [&'a [f32]; MAX_CHANNELS] = [&[]; MAX_CHANNELS];
        for (slot, channel) in slots.iter_mut().zip(channels) {
            *slot = channel.as_ref();
        }
        let count = channels.len().min(MAX_CHANNELS);
        let frames = slots[0].len();
        if let Some(channel) = slots[..count].iter().position(|s| s.len() != frames) {
            return Err(EncodeError::LengthMismatch {
                channel,
                expected: frames,
                given: slots[channel].len(),
            });
        }
        Ok(Self {
            slots,
            count,
            frames,
        })
    }

    fn channels(&self) -> &[&'a [f32]] {
        &self.slots[..self.count]
    }
}

fn write_samples(channels: &[&[f32]], format: SampleFormat, out: &mut [u8]) {
    match format {
        SampleFormat::U8 => interleave(channels, out, |s| [(quantize::<8>(s) + 128) as u8]),
        SampleFormat::I16 => {
            interleave(channels, out, |s| (quantize::<16>(s) as i16).to_le_bytes())
        }
        SampleFormat::I24 => interleave(channels, out, |s| {
            let [a, b, c, _] = quantize::<24>(s).to_le_bytes();
            [a, b, c]
        }),
        SampleFormat::F32 => interleave(channels, out, |s| finite_bits(s).to_le_bytes()),
    }
}

fn interleave<const N: usize>(
    channels: &[&[f32]],
    out: &mut [u8],
    convert: impl Fn(f32) -> [u8; N],
) {
    if let [left, right] = channels {
        // Stereo gets its own loop: with a frame size known at compile time,
        // the bounds checks go away.
        for ((frame, &l), &r) in out.chunks_exact_mut(2 * N).zip(*left).zip(*right) {
            let (a, b) = frame.split_at_mut(N);
            a.copy_from_slice(&convert(l));
            b.copy_from_slice(&convert(r));
        }
        return;
    }
    let frame_bytes = N * channels.len();
    for (index, channel) in channels.iter().enumerate() {
        let start = index * N;
        for (frame, &sample) in out.chunks_exact_mut(frame_bytes).zip(*channel) {
            frame[start..start + N].copy_from_slice(&convert(sample));
        }
    }
}

/// The nearest whole number to `sample * 2^(BITS - 1)`, ties to even, limited
/// to the range of a signed `BITS`-bit number. NaN gives 0.
#[inline]
fn quantize<const BITS: u32>(sample: f32) -> i32 {
    let full_scale = f64::from(1_u32 << (BITS - 1));
    let sample = if sample.is_nan() { 0.0 } else { sample };
    let scaled = (f64::from(sample) * full_scale).clamp(-full_scale, full_scale - 1.0);
    (scaled + ROUND).to_bits() as u32 as i32
}

/// The sample's own bits, or those of 0.0 for NaN and infinity.
#[inline]
fn finite_bits(sample: f32) -> u32 {
    const EXPONENT: u32 = 0x7F80_0000;
    let bits = sample.to_bits();
    if bits & EXPONENT == EXPONENT { 0 } else { bits }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Container, DecodeError, Decoded, Source, decode, parse_header};

    const FORMATS: [SampleFormat; 4] = [
        SampleFormat::U8,
        SampleFormat::I16,
        SampleFormat::I24,
        SampleFormat::F32,
    ];

    fn u16_at(bytes: &[u8], at: usize) -> u16 {
        u16::from_le_bytes(bytes[at..at + 2].try_into().unwrap())
    }

    fn u32_at(bytes: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
    }

    fn u64_at(bytes: &[u8], at: usize) -> u64 {
        u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
    }

    fn decoded(bytes: &[u8]) -> Decoded {
        match decode(bytes, MAX_CHANNELS) {
            Ok(d) => d,
            Err(_) => panic!("the decoder refused the file"),
        }
    }

    fn stream_at(channels: u16, format: SampleFormat, frames: u64) -> WavStream {
        let mut stream = WavStream::new(channels, 48_000, format).unwrap();
        stream.frames = frames;
        stream
    }

    /// A header followed by zeros, up to any length.
    struct HugeFile {
        header: WavHeader,
        len: u64,
    }

    impl Source for HugeFile {
        fn len(&self) -> u64 {
            self.len
        }

        fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), DecodeError> {
            let end = offset.checked_add(buf.len() as u64);
            if end.is_none_or(|end| end > self.len) {
                // Borrows a real error, whatever its variants are called.
                return Err(decode(&[], 1).err().unwrap());
            }
            for (i, byte) in buf.iter_mut().enumerate() {
                let at = usize::try_from(offset + i as u64).unwrap_or(usize::MAX);
                *byte = self.header.as_bytes().get(at).copied().unwrap_or(0);
            }
            Ok(())
        }
    }

    // ---- Samples ----

    fn every_value_round_trips(bits: u32, format: SampleFormat) {
        let full = 1_i32 << (bits - 1);
        let samples: Vec<f32> = (-full..full).map(|v| v as f32 / full as f32).collect();
        let mut expected = Vec::new();
        for v in -full..full {
            let stored = if bits == 8 { v + 128 } else { v };
            expected.extend_from_slice(&stored.to_le_bytes()[..format.bytes()]);
        }

        let first = encode_wav(&[samples], 44_100, format).unwrap();
        assert!(first[44..] == expected[..], "wrong bytes at {bits} bits");

        let d = decoded(&first);
        let same_format = SampleFormat::try_from(d.header.format.encoding).unwrap();
        assert_eq!(same_format, format);
        let second = encode_wav(&[d.channel(0)], 44_100, same_format).unwrap();
        assert!(first == second, "{bits}-bit round trip changed the file");
    }

    #[test]
    fn every_8_bit_value_round_trips() {
        every_value_round_trips(8, SampleFormat::U8);
    }

    #[test]
    fn every_16_bit_value_round_trips() {
        every_value_round_trips(16, SampleFormat::I16);
    }

    #[test]
    fn every_24_bit_value_round_trips() {
        every_value_round_trips(24, SampleFormat::I24);
    }

    #[test]
    fn ties_go_to_even() {
        for (scaled, expected) in [
            (0.5, 0),
            (1.5, 2),
            (2.5, 2),
            (-0.5, 0),
            (-1.5, -2),
            (-2.5, -2),
            (0.75, 1),
            (0.25, 0),
        ] {
            assert_eq!(quantize::<8>((scaled / 128.0) as f32), expected);
            assert_eq!(quantize::<16>((scaled / 32_768.0) as f32), expected);
            assert_eq!(quantize::<24>((scaled / 8_388_608.0) as f32), expected);
        }
        // The largest 24-bit values that can still fall on a tie.
        let q = |scaled: f64| quantize::<24>((scaled / 8_388_608.0) as f32);
        assert_eq!(q(4_194_304.5), 4_194_304);
        assert_eq!(q(4_194_305.5), 4_194_306);
        assert_eq!(q(-8_388_606.5), -8_388_606);
        assert_eq!(q(8_388_607.5), 8_388_607);
    }

    fn slow_quantize(sample: f32, bits: u32) -> i32 {
        if sample.is_nan() {
            return 0;
        }
        let full = f64::from(1_u32 << (bits - 1));
        let x = (f64::from(sample) * full).max(-full).min(full - 1.0);
        let floor = x.floor();
        let below = floor as i32;
        let part = x - floor;
        if part > 0.5 || (part == 0.5 && below & 1 != 0) {
            below + 1
        } else {
            below
        }
    }

    #[test]
    fn rounding_matches_a_plain_version_across_all_floats() {
        for bits in (0..=u32::MAX).step_by(9_973) {
            let s = f32::from_bits(bits);
            assert_eq!(quantize::<8>(s), slow_quantize(s, 8), "{s:e}");
            assert_eq!(quantize::<16>(s), slow_quantize(s, 16), "{s:e}");
            assert_eq!(quantize::<24>(s), slow_quantize(s, 24), "{s:e}");
        }
    }

    #[test]
    fn special_and_loud_samples() {
        let input = [
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            1.0,
            -1.0,
            9.0,
            -9.0,
        ];
        let data =
            |format, start: usize| encode_wav(&[input], 48_000, format).unwrap()[start..].to_vec();

        // Seven data bytes, then the closing zero.
        assert_eq!(data(SampleFormat::U8, 44), [128, 255, 0, 255, 0, 255, 0, 0]);

        let (hi, lo) = (i16::MAX, i16::MIN);
        let expected: Vec<u8> = [0, hi, lo, hi, lo, hi, lo]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        assert_eq!(data(SampleFormat::I16, 44), expected);

        let (hi, lo) = ([0xFF, 0xFF, 0x7F], [0, 0, 0x80]);
        let mut expected = [[0; 3], hi, lo, hi, lo, hi, lo].concat();
        expected.push(0);
        assert_eq!(data(SampleFormat::I24, 44), expected);

        let expected: Vec<u8> = [0.0_f32, 0.0, 0.0, 1.0, -1.0, 9.0, -9.0]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        assert_eq!(data(SampleFormat::F32, 58), expected);
    }

    #[test]
    fn finite_floats_keep_their_bits() {
        let mut samples: Vec<f32> = (0..=u32::MAX)
            .step_by(99_991)
            .map(f32::from_bits)
            .filter(|s| s.is_finite())
            .collect();
        samples.extend([0.0, -0.0, f32::MAX, f32::MIN, f32::MIN_POSITIVE]);
        samples.extend([f32::from_bits(1), f32::from_bits(0x8000_0001)]);

        let file = encode_wav(&[&samples], 48_000, SampleFormat::F32).unwrap();
        let d = decoded(&file);
        assert_eq!(d.frames, samples.len());
        for (i, (a, b)) in samples.iter().zip(d.channel(0)).enumerate() {
            assert_eq!(u32_at(&file, 58 + i * 4), a.to_bits());
            assert_eq!(a.to_bits(), b.to_bits());
        }
    }

    // ---- Files ----

    #[test]
    fn stereo_16_bit_file_is_exact() {
        let file = encode_wav(&[[0.5_f32], [-0.5]], 44_100, SampleFormat::I16).unwrap();
        let mut expected = Vec::new();
        expected.extend_from_slice(b"RIFF\x28\0\0\0WAVEfmt \x10\0\0\0\x01\0\x02\0");
        expected.extend_from_slice(&44_100_u32.to_le_bytes());
        expected.extend_from_slice(&176_400_u32.to_le_bytes());
        expected.extend_from_slice(b"\x04\0\x10\0data\x04\0\0\0\x00\x40\x00\xC0");
        assert_eq!(file, expected);
    }

    #[test]
    fn float_file_has_fact() {
        let file = encode_wav(&[[0.25_f32, 0.5]], 48_000, SampleFormat::F32).unwrap();
        assert_eq!(file.len(), 58 + 8);
        assert_eq!(u32_at(&file, 4), 58);
        assert_eq!(u32_at(&file, 16), 18);
        assert_eq!(u16_at(&file, 20), TAG_FLOAT);
        assert_eq!(u16_at(&file, 36), 0);
        assert_eq!(&file[38..42], b"fact");
        assert_eq!(u32_at(&file, 42), 4);
        assert_eq!(u32_at(&file, 46), 2);
        assert_eq!(&file[50..54], b"data");
        assert_eq!(u32_at(&file, 54), 8);
    }

    #[test]
    fn more_than_two_channels_are_extensible() {
        for (format, tag, header_len) in [
            (SampleFormat::I24, TAG_PCM, 68),
            (SampleFormat::F32, TAG_FLOAT, 80),
        ] {
            let file = encode_wav(&[[0.0_f32; 2]; 6], 48_000, format).unwrap();
            assert_eq!(file.len(), header_len + 12 * format.bytes());
            assert_eq!(u32_at(&file, 16), 40);
            assert_eq!(u16_at(&file, 20), TAG_EXTENSIBLE);
            assert_eq!(u16_at(&file, 22), 6);
            assert_eq!(u16_at(&file, 36), 22);
            assert_eq!(usize::from(u16_at(&file, 38)), format.bytes() * 8);
            assert_eq!(u32_at(&file, 40), 0);
            assert_eq!(u16_at(&file, 44), tag);
            assert_eq!(file[46..60], GUID_TAIL);
        }
    }

    #[test]
    fn odd_data_gets_one_zero_byte() {
        let file = encode_wav(&[[1.0_f32; 3]], 8_000, SampleFormat::U8).unwrap();
        assert_eq!(file.len(), 48);
        assert_eq!(u32_at(&file, 4), 40);
        assert_eq!(u32_at(&file, 40), 3);
        assert_eq!(file[44..], [255, 255, 255, 0]);
    }

    #[test]
    fn every_format_and_channel_count_decodes() {
        for format in FORMATS {
            for count in 1..=MAX_CHANNELS {
                let input: Vec<Vec<f32>> = (0..count)
                    .map(|c| (0..5).map(|i| (c * 5 + i) as f32 / 64.0).collect())
                    .collect();
                let file = encode_wav(&input, 96_000, format).unwrap();
                let d = decoded(&file);
                assert!(matches!(d.header.format.container, Container::Wav));
                assert_eq!((d.channels, d.frames), (count, 5));
                assert_eq!(d.header.format.sample_rate, 96_000.0);
                assert!(!d.header.notes.container_size_mismatch);
                assert!(!d.header.notes.block_align_mismatch);
                for (c, samples) in input.iter().enumerate() {
                    assert_eq!(d.channel(c), &samples[..]);
                }
            }
        }
    }

    // ---- Streams ----

    #[test]
    fn stream_matches_one_call_and_survives_a_crash() {
        for format in FORMATS {
            for count in [1_u16, 2, 3] {
                let input: Vec<Vec<f32>> = (0..count)
                    .map(|c| (0..101).map(|i| (i + c) as f32 / 128.0).collect())
                    .collect();
                let mut stream = WavStream::new(count, 48_000, format).unwrap();
                let first = stream.header();
                let start = first.as_bytes().len();
                let mut file = first.as_bytes().to_vec();
                let mut buffer = vec![0; 64 * stream.bytes_per_frame()];

                let mut at = 0;
                for block in [1, 0, 7, 64, 29] {
                    let part: Vec<&[f32]> = input.iter().map(|c| &c[at..at + block]).collect();
                    let n = stream.encode(&part, &mut buffer).unwrap();
                    assert_eq!(n, block * stream.bytes_per_frame());
                    file.extend_from_slice(&buffer[..n]);
                    at += block;

                    // What a crash would leave just after a header update.
                    let mut crashed = file.clone();
                    crashed[..start].copy_from_slice(stream.header().as_bytes());
                    assert_eq!(decoded(&crashed).frames, at);
                }
                assert_eq!(stream.frames(), 101);

                let (header, closing) = stream.finish();
                assert_eq!(header.as_bytes().len(), start);
                file.extend_from_slice(closing);
                file[..start].copy_from_slice(header.as_bytes());
                assert_eq!(u32_at(&file, 4) as usize, file.len() - 8);
                assert_eq!(&file[12..16], b"JUNK");

                let whole = encode_wav(&input, 48_000, format).unwrap();
                let sound = file.len() - start;
                assert_eq!(file[start..], whole[whole.len() - sound..]);
                assert_eq!(decoded(&file).frames, 101);
            }
        }
    }

    #[test]
    fn stream_turns_into_rf64_exactly_when_it_must() {
        // Mono 8-bit: 72 bytes besides the sound count towards the size.
        let last = u64::from(u32::MAX) - 1 - 72;
        for frames in [last - 1, last] {
            let header = stream_at(1, SampleFormat::U8, frames).header();
            let h = header.as_bytes();
            assert_eq!(&h[..4], b"RIFF");
            assert_eq!(u32_at(h, 4), u32::MAX - 1);
            assert_eq!(u64::from(u32_at(h, 76)), frames);
        }

        let (header, closing) = stream_at(1, SampleFormat::U8, last + 1).finish();
        let h = header.as_bytes();
        assert_eq!(h.len(), 80);
        assert_eq!(closing, [0]);
        assert_eq!(&h[..4], b"RF64");
        assert_eq!(u32_at(h, 4), u32::MAX);
        assert_eq!(&h[12..16], b"ds64");
        assert_eq!(u32_at(h, 16), 28);
        assert_eq!(u64_at(h, 20), 72 + last + 2);
        assert_eq!(u64_at(h, 28), last + 1);
        assert_eq!(u64_at(h, 36), last + 1);
        assert_eq!(u32_at(h, 44), 0);
        assert_eq!(u32_at(h, 76), u32::MAX);
    }

    #[test]
    fn one_call_turns_into_rf64_exactly_when_it_must() {
        let spec = Spec::new(1, 48_000, SampleFormat::U8).unwrap();
        let last = u64::from(u32::MAX) - 1 - 36;
        let riff = spec.header(last, false);
        assert_eq!(riff.as_bytes().len(), 44);
        assert_eq!(u32_at(riff.as_bytes(), 4), u32::MAX - 1);

        let rf64 = spec.header(last + 1, false);
        assert_eq!(rf64.as_bytes().len(), 80);
        assert_eq!(&rf64.as_bytes()[..4], b"RF64");
        assert_eq!(u64_at(rf64.as_bytes(), 20), 72 + last + 2);
    }

    #[test]
    fn rf64_float_leaves_the_frame_count_to_ds64() {
        let header = stream_at(1, SampleFormat::F32, 1 << 31).header();
        let h = header.as_bytes();
        assert_eq!(&h[74..78], b"fact");
        assert_eq!(u32_at(h, 82), u32::MAX);
        assert_eq!(u64_at(h, 36), 1 << 31);
    }

    #[test]
    fn decoder_reads_headers_on_both_sides_of_the_boundary() {
        for format in FORMATS {
            for channels in [1_u16, 2, 8] {
                let frame = u64::from(channels) * format.bytes() as u64;
                let edge = (1_u64 << 32) / frame;
                for (frames, rf64) in [(edge - 200, false), (edge + 1, true), (edge * 5, true)] {
                    let stream = stream_at(channels, format, frames);
                    let (header, closing) = stream.finish();
                    let start = header.as_bytes().len() as u64;
                    let len = start + frames * frame + closing.len() as u64;
                    let Ok(parsed) = parse_header(&mut HugeFile { header, len }) else {
                        panic!("the decoder refused {frames} frames of {format:?}");
                    };
                    assert_eq!(matches!(parsed.format.container, Container::Rf64), rf64);
                    assert_eq!(parsed.frames, frames);
                    assert_eq!(parsed.data_offset, start);
                    assert_eq!(parsed.data_len, frames * frame);
                    assert!(parsed.notes.data_clamped.is_none());
                    assert!(!parsed.notes.container_size_mismatch);
                }
            }
        }
    }

    // ---- Errors and limits ----

    #[test]
    fn bad_settings_are_errors() {
        let f = SampleFormat::I16;
        let none: [&[f32]; 0] = [];
        assert_eq!(
            encode_wav(&none, 48_000, f),
            Err(EncodeError::ChannelCount(0))
        );
        assert_eq!(
            encode_wav(&[[0.0_f32]; 9], 48_000, f),
            Err(EncodeError::ChannelCount(9))
        );
        for rate in [0, MAX_SAMPLE_RATE + 1, u32::MAX] {
            assert_eq!(
                encode_wav(&[[0.0_f32]], rate, f),
                Err(EncodeError::SampleRate(rate))
            );
        }
        assert!(WavStream::new(0, 48_000, f).is_err());
        assert!(WavStream::new(u16::MAX, 48_000, f).is_err());
        assert!(WavStream::new(8, MAX_SAMPLE_RATE, SampleFormat::F32).is_ok());
        assert!(WavStream::new(1, 1, f).is_ok());
        for encoding in [Encoding::I8, Encoding::I32, Encoding::F64] {
            assert_eq!(
                SampleFormat::try_from(encoding),
                Err(EncodeError::UnsupportedEncoding)
            );
        }
    }

    #[test]
    fn a_failed_block_changes_nothing() {
        let mut stream = WavStream::new(2, 48_000, SampleFormat::I16).unwrap();
        let mut out = [7_u8; 7];
        let (one, two) = ([0.0_f32; 1], [0.0_f32; 2]);
        assert_eq!(
            stream.encode(&[two], &mut out),
            Err(EncodeError::ChannelMismatch {
                expected: 2,
                given: 1
            })
        );
        assert_eq!(
            stream.encode(&[&two[..], &one[..]], &mut out),
            Err(EncodeError::LengthMismatch {
                channel: 1,
                expected: 2,
                given: 1
            })
        );
        assert_eq!(
            stream.encode(&[two, two], &mut out),
            Err(EncodeError::BufferTooSmall {
                needed: 8,
                given: 7
            })
        );
        assert_eq!(stream.frames(), 0);
        assert_eq!(out, [7; 7]);

        // A larger buffer is fine, and the rest of it is left alone.
        assert_eq!(stream.encode(&[one, one], &mut out), Ok(4));
        assert_eq!(out, [0, 0, 0, 0, 7, 7, 7]);
    }

    #[test]
    fn the_longest_stream_does_not_overflow() {
        let mut stream = stream_at(8, SampleFormat::F32, MAX_FRAMES);
        assert_eq!(u64_at(stream.header().as_bytes(), 28), 1 << 63);
        let mut out = [0; 32];
        assert_eq!(
            stream.encode(&[[0.0_f32]; 8], &mut out),
            Err(EncodeError::TooLong)
        );
        assert_eq!(stream.frames(), MAX_FRAMES);
    }

    /// `cargo test --release speed -- --ignored --nocapture`
    #[test]
    #[ignore = "a measurement; run it in a release build"]
    fn speed() {
        use std::hint::black_box;
        const BLOCKS: u32 = 200_000;
        let left: Vec<f32> = (0..512).map(|i| (i as f32 * 0.05).sin()).collect();
        let right: Vec<f32> = (0..512).map(|i| (i as f32 * 0.07).cos()).collect();
        for format in FORMATS {
            let mut stream = WavStream::new(2, 48_000, format).unwrap();
            let mut out = vec![0; 512 * stream.bytes_per_frame()];
            let start = std::time::Instant::now();
            for _ in 0..BLOCKS {
                let block = black_box([&left[..], &right[..]]);
                stream.encode(&block, &mut out).unwrap();
                black_box(&mut out);
            }
            let ns = start.elapsed().as_secs_f64() * 1e9 / (f64::from(BLOCKS) * 512.0);
            println!("{format:?}: {ns:.2} ns per stereo frame");
        }
    }
}
