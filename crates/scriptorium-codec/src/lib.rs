//! Reads WAV (RIFF, RF64, BW64), AIFF and AIFF-C, and writes WAV. Bytes and planar `f32` samples only: no files.
//!
//! [`decode`] takes a whole file in memory. For larger files, [`parse_header`] finds the sound data, then
//! [`DataDecoder`] (pieces of any size) or [`decode_frames`] (whole frames) converts it.
//!
//! [`encode_wav`] makes a whole WAV file in memory, and [`WavStream`] writes one as it grows.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::fmt;
use std::io::ErrorKind;

mod wav_write;
pub use wav_write::{EncodeError, SampleFormat, WavHeader, WavStream, encode_wav};

/// The most channels a file may have.
pub const MAX_CHANNELS: u16 = 8;
/// The most chunks read while looking for the format and the sound.
pub const MAX_CHUNKS: usize = 4096;
/// The lowest sample rate accepted, in Hz.
pub const MIN_RATE: f64 = 1.0;
/// The highest sample rate accepted, in Hz.
pub const MAX_RATE: f64 = 1_536_000.0;
/// Exactly 2^-31: scales a full-range `i32` to [-1, 1].
pub const FIXED_TO_FLOAT: f32 = 1.0 / 2_147_483_648.0;

/// The widest frame a valid format can have: 8 channels of 8 bytes.
const MAX_FRAME_BYTES: usize = MAX_CHANNELS as usize * 8;

/// Where the first chunk's header starts, in every container.
const FIRST_CHUNK: u64 = 12;

const TAG_PCM: u16 = 1;
const TAG_FLOAT: u16 = 3;
const TAG_EXTENSIBLE: u16 = 0xFFFE;
/// The last 14 bytes of the PCM and IEEE-float sub-format GUIDs.
const SUBTYPE_TAIL: [u8; 14] = [
    0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];
/// A 32-bit `data` size that defers to `ds64`.
const SIZE_IN_DS64: u64 = 0xFFFF_FFFF;

// ---------------------------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------------------------

/// The kind of file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Container {
    /// `RIFF`.
    Wav,
    /// `RF64` or `BW64`: WAV with 64-bit sizes.
    Rf64,
    /// `AIFF`.
    Aiff,
    /// `AIFC`.
    Aifc,
}

/// How one sample is stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoding {
    /// 8-bit, offset by 128 (WAV).
    U8,
    /// 8-bit, signed (AIFF).
    I8,
    /// 16-bit.
    I16,
    /// 24-bit, in three bytes.
    I24,
    /// 32-bit integer.
    I32,
    /// 32-bit float.
    F32,
    /// 64-bit float.
    F64,
}

impl Encoding {
    /// Bytes per sample.
    pub const fn bytes(self) -> usize {
        match self {
            Encoding::U8 | Encoding::I8 => 1,
            Encoding::I16 => 2,
            Encoding::I24 => 3,
            Encoding::I32 | Encoding::F32 => 4,
            Encoding::F64 => 8,
        }
    }

    /// Whether samples are stored as floats.
    pub const fn is_float(self) -> bool {
        matches!(self, Encoding::F32 | Encoding::F64)
    }
}

/// Byte order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Endian {
    /// Least significant byte first.
    Little,
    /// Most significant byte first.
    Big,
}

/// What a file holds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Format {
    /// The kind of file.
    pub container: Container,
    /// How one sample is stored.
    pub encoding: Encoding,
    /// The samples' byte order.
    pub endian: Endian,
    /// 1 to [`MAX_CHANNELS`].
    pub channels: u16,
    /// In Hz.
    pub sample_rate: f64,
    /// The declared significant bits. Recorded only: samples are never masked.
    pub valid_bits: u16,
}

impl Format {
    /// Channels × bytes per sample.
    pub const fn frame_bytes(&self) -> usize {
        self.channels as usize * self.encoding.bytes()
    }
}

/// Oddities that were tolerated while reading a header.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HeaderNotes {
    /// (declared bytes, present bytes), when the file holds less than it declares.
    pub data_clamped: Option<(u64, u64)>,
    /// The sound ended partway through a frame, which is ignored.
    pub partial_frame: bool,
    /// The declared size of the whole file is wrong.
    pub container_size_mismatch: bool,
    /// WAV's declared frame size is wrong. The real one is used.
    pub block_align_mismatch: bool,
}

/// A file's format, and where its sound is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Header {
    /// What the file holds.
    pub format: Format,
    /// Whole frames present.
    pub frames: u64,
    /// Where the sound starts, in bytes from the start of the file.
    pub data_offset: u64,
    /// The bytes of the whole frames: `frames` × the frame size.
    pub data_len: u64,
    /// What was odd about the file.
    pub notes: HeaderNotes,
}

impl Header {
    /// How many channels a decode keeps: at most `keep`, and at least one.
    pub fn kept_channels(&self, keep: usize) -> usize {
        usize::from(self.format.channels).min(keep.max(1))
    }

    /// The size of the decoded `f32` samples, or `None` on overflow.
    pub fn decoded_bytes(&self, keep: usize) -> Option<u64> {
        let kept = u64::try_from(self.kept_channels(keep)).ok()?;
        self.frames.checked_mul(kept)?.checked_mul(4)
    }
}

/// Why a file was refused, or a call failed.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DecodeError {
    /// Not a WAV, RF64, BW64, AIFF or AIFF-C file.
    NotAudio,
    /// The file ends too early.
    UnexpectedEof {
        /// Where the failed read started.
        offset: u64,
    },
    /// More than [`MAX_CHUNKS`] chunks.
    TooManyChunks,
    /// No `fmt ` or `COMM` chunk.
    MissingFormat,
    /// No `data` or `SSND` chunk.
    MissingData,
    /// A chunk that must be unique appears twice.
    DuplicateChunk([u8; 4]),
    /// A chunk breaks its format's rules.
    BadChunk {
        /// The chunk's id.
        id: [u8; 4],
        /// What is wrong with it.
        why: &'static str,
    },
    /// A compressed format, or an unusual sample size.
    UnsupportedEncoding {
        /// WAV's format tag, or AIFF-C's compression type as a big-endian number.
        tag: u32,
        /// Bits per sample.
        bits: u16,
    },
    /// No channels, or more than [`MAX_CHANNELS`].
    UnsupportedChannels(u16),
    /// A sample rate outside [`MIN_RATE`] to [`MAX_RATE`].
    BadSampleRate,
    /// The decoded sound would not fit in memory.
    Overflow,
    /// A [`Source`] could not read.
    Read(ErrorKind),
    /// [`DataDecoder::finish`] was called before all the sound had arrived.
    Truncated {
        /// Frames the header promised.
        expected_frames: u64,
        /// Frames decoded.
        decoded_frames: u64,
    },
    /// The output buffer has the wrong length.
    OutputSize {
        /// The length needed.
        expected: usize,
        /// The length given.
        got: usize,
    },
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAudio => f.write_str("not a WAV or AIFF file"),
            Self::UnexpectedEof { offset } => {
                write!(f, "the file ends too early, at byte {offset}")
            }
            Self::TooManyChunks => write!(f, "more than {MAX_CHUNKS} chunks"),
            Self::MissingFormat => f.write_str("no format chunk"),
            Self::MissingData => f.write_str("no sound data chunk"),
            Self::DuplicateChunk(id) => write!(f, "two '{}' chunks", id.escape_ascii()),
            Self::BadChunk { id, why } => write!(f, "bad '{}' chunk: {why}", id.escape_ascii()),
            Self::UnsupportedEncoding { tag, bits } => {
                write!(f, "unsupported encoding {tag:#x} with {bits} bits")
            }
            Self::UnsupportedChannels(n) => {
                write!(f, "{n} channels; 1 to {MAX_CHANNELS} are supported")
            }
            Self::BadSampleRate => f.write_str("sample rate out of range"),
            Self::Overflow => f.write_str("too large to decode into memory"),
            Self::Read(kind) => write!(f, "read failed: {kind}"),
            Self::Truncated {
                expected_frames,
                decoded_frames,
            } => write!(
                f,
                "only {decoded_frames} of {expected_frames} frames arrived"
            ),
            Self::OutputSize { expected, got } => {
                write!(f, "the output holds {got} samples and needs {expected}")
            }
        }
    }
}

impl std::error::Error for DecodeError {}

// ---------------------------------------------------------------------------------------------
// Sources
// ---------------------------------------------------------------------------------------------

/// Random access to a file's bytes.
pub trait Source {
    /// The file's length in bytes.
    fn len(&self) -> u64;

    /// Whether the file has no bytes.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Fills `buf` from `offset`, or fails with `UnexpectedEof` if that runs past the end.
    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), DecodeError>;
}

/// A file already in memory.
pub struct SliceSource<'a>(pub &'a [u8]);

impl Source for SliceSource<'_> {
    fn len(&self) -> u64 {
        self.0.len() as u64
    }

    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), DecodeError> {
        let found = usize::try_from(offset)
            .ok()
            .and_then(|start| Some(start..start.checked_add(buf.len())?))
            .and_then(|range| self.0.get(range))
            .ok_or(DecodeError::UnexpectedEof { offset })?;
        buf.copy_from_slice(found);
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// Field readers. Callers pass fixed-size buffers and offsets inside them.
// ---------------------------------------------------------------------------------------------

fn take<const N: usize>(b: &[u8], at: usize) -> [u8; N] {
    let mut out = [0u8; N];
    out.copy_from_slice(&b[at..at + N]);
    out
}

fn u16_at(b: &[u8], at: usize, endian: Endian) -> u16 {
    match endian {
        Endian::Little => u16::from_le_bytes(take(b, at)),
        Endian::Big => u16::from_be_bytes(take(b, at)),
    }
}

fn u32_at(b: &[u8], at: usize, endian: Endian) -> u32 {
    match endian {
        Endian::Little => u32::from_le_bytes(take(b, at)),
        Endian::Big => u32::from_be_bytes(take(b, at)),
    }
}

/// An 80-bit IEEE 754 extended value (sign and 15-bit exponent, then a 64-bit mantissa, big-endian) as `f64`.
///
/// The mantissa is taken at face value, with no integer bit assumed, and is rounded once. Infinities and
/// NaNs give NaN. Results beyond `f64`'s normal range give ±infinity or 0.
pub fn extended_to_f64(b: &[u8; 10]) -> f64 {
    const FRACTION: u64 = (1 << 52) - 1;

    let head = u16::from_be_bytes(take(b, 0));
    let mantissa = u64::from_be_bytes(take(b, 2));
    let exponent = i32::from(head & 0x7FFF);
    if exponent == 0x7FFF {
        return f64::NAN;
    }
    if mantissa == 0 {
        return 0.0;
    }

    // The only rounding: nearest, ties to even. The result is a normal f64 in [1, 2^64].
    let rounded = (mantissa as f64).to_bits();
    // Re-bias its exponent directly, so that the power of two is exact.
    let biased = (rounded >> 52) as i32 + exponent - 16383 - 63;
    if biased <= 0 {
        return 0.0;
    }
    let magnitude = if biased >= 0x7FF {
        f64::INFINITY
    } else {
        f64::from_bits(((biased as u64) << 52) | (rounded & FRACTION))
    };
    if head & 0x8000 != 0 {
        -magnitude
    } else {
        magnitude
    }
}

fn checked_rate(rate: f64) -> Result<f64, DecodeError> {
    // A NaN is in no range.
    if (MIN_RATE..=MAX_RATE).contains(&rate) {
        Ok(rate)
    } else {
        Err(DecodeError::BadSampleRate)
    }
}

fn checked_channels(channels: u16) -> Result<u16, DecodeError> {
    if (1..=MAX_CHANNELS).contains(&channels) {
        Ok(channels)
    } else {
        Err(DecodeError::UnsupportedChannels(channels))
    }
}

// ---------------------------------------------------------------------------------------------
// The chunk walk
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Chunk {
    id: [u8; 4],
    size: u64,
    /// Where the body starts; never past the container's end.
    body: u64,
}

impl Chunk {
    fn bad(&self, why: &'static str) -> DecodeError {
        DecodeError::BadChunk { id: self.id, why }
    }

    /// Reads the body's first bytes into `buf`, which must all lie before the container's end.
    fn read_start(
        &self,
        src: &mut impl Source,
        end: u64,
        buf: &mut [u8],
    ) -> Result<(), DecodeError> {
        if buf.len() as u64 > end.saturating_sub(self.body) {
            return Err(DecodeError::UnexpectedEof { offset: self.body });
        }
        src.read_exact_at(self.body, buf)
    }
}

struct Walker {
    next: u64,
    end: u64,
    walked: usize,
    endian: Endian,
    /// The `ds64` data size, for RF64 / BW64.
    long_data: Option<u64>,
}

impl Walker {
    fn new(end: u64, endian: Endian, long_data: Option<u64>) -> Walker {
        Walker {
            next: FIRST_CHUNK,
            end,
            walked: 0,
            endian,
            long_data,
        }
    }

    /// The next chunk, or `None` once no chunk header fits before the container's end.
    fn step(&mut self, src: &mut impl Source) -> Result<Option<Chunk>, DecodeError> {
        let body = match self.next.checked_add(8) {
            Some(body) if body <= self.end => body,
            _ => return Ok(None),
        };
        if self.walked == MAX_CHUNKS {
            return Err(DecodeError::TooManyChunks);
        }
        self.walked += 1;

        let mut head = [0u8; 8];
        src.read_exact_at(self.next, &mut head)?;
        let id: [u8; 4] = take(&head, 0);
        let short = u64::from(u32_at(&head, 4, self.endian));
        let size = match self.long_data {
            Some(long) if id == *b"data" && short == SIZE_IN_DS64 => long,
            _ => short,
        };
        // On overflow, park at the top: no header fits there, so the walk ends.
        self.next = body
            .checked_add(size)
            .and_then(|at| at.checked_add(size & 1))
            .unwrap_or(u64::MAX);
        Ok(Some(Chunk { id, size, body }))
    }
}

/// The container's end, clamped to the file, and whether its declared size disagrees with the file's.
fn container_end(declared: u64, file_len: u64) -> (u64, bool) {
    match declared.checked_add(8) {
        Some(end) => (end.min(file_len), end != file_len),
        None => (file_len, true),
    }
}

/// Reads a WAV or AIFF header, choosing by the first 12 bytes.
pub fn parse_header(src: &mut impl Source) -> Result<Header, DecodeError> {
    if src.len() < FIRST_CHUNK {
        return Err(DecodeError::NotAudio);
    }
    let mut head = [0u8; 12];
    src.read_exact_at(0, &mut head)?;
    let magic: [u8; 4] = take(&head, 0);
    let kind: [u8; 4] = take(&head, 8);
    match (&magic, &kind) {
        (b"RIFF", b"WAVE") => {
            let size = u64::from(u32_at(&head, 4, Endian::Little));
            parse_wav(src, Container::Wav, size, None)
        }
        (b"RF64" | b"BW64", b"WAVE") => {
            let (riff_size, data_size) = read_ds64(src)?;
            parse_wav(src, Container::Rf64, riff_size, Some(data_size))
        }
        (b"FORM", b"AIFF") => parse_aiff(src, Container::Aiff, u32_at(&head, 4, Endian::Big)),
        (b"FORM", b"AIFC") => parse_aiff(src, Container::Aifc, u32_at(&head, 4, Endian::Big)),
        _ => Err(DecodeError::NotAudio),
    }
}

// ---------------------------------------------------------------------------------------------
// WAV
// ---------------------------------------------------------------------------------------------

/// The 64-bit RIFF and data sizes from the `ds64` chunk, which must come first.
///
/// The walk then starts over from this chunk, so it counts towards `MAX_CHUNKS`.
fn read_ds64(src: &mut impl Source) -> Result<(u64, u64), DecodeError> {
    // The container's real end isn't known yet, so the file's end is the bound.
    let file_len = src.len();
    let first = Walker::new(file_len, Endian::Little, None)
        .step(src)?
        .ok_or(DecodeError::MissingFormat)?;
    // A wrong first chunk is reported as a fault of the missing `ds64`.
    let bad = |why| DecodeError::BadChunk { id: *b"ds64", why };
    if first.id != *b"ds64" {
        return Err(bad("the first chunk must be ds64"));
    }
    if first.size < 24 {
        return Err(bad("ds64 is shorter than 24 bytes"));
    }
    let mut body = [0u8; 24];
    first.read_start(src, file_len, &mut body)?;
    Ok((
        u64::from_le_bytes(take(&body, 0)),
        u64::from_le_bytes(take(&body, 8)),
    ))
}

fn parse_wav(
    src: &mut impl Source,
    container: Container,
    declared: u64,
    long_data: Option<u64>,
) -> Result<Header, DecodeError> {
    let (end, container_size_mismatch) = container_end(declared, src.len());
    let mut walker = Walker::new(end, Endian::Little, long_data);
    let mut found_format: Option<(Format, bool)> = None;
    let mut found_data: Option<Chunk> = None;

    while found_format.is_none() || found_data.is_none() {
        let Some(chunk) = walker.step(src)? else {
            break;
        };
        match &chunk.id {
            b"fmt " => {
                if found_format.is_some() {
                    return Err(DecodeError::DuplicateChunk(chunk.id));
                }
                found_format = Some(read_fmt(src, &chunk, end, container)?);
            }
            b"data" => {
                if found_data.is_some() {
                    return Err(DecodeError::DuplicateChunk(chunk.id));
                }
                found_data = Some(chunk);
            }
            _ => {}
        }
    }

    let (format, block_align_mismatch) = found_format.ok_or(DecodeError::MissingFormat)?;
    let data = found_data.ok_or(DecodeError::MissingData)?;

    let present = data.size.min(end.saturating_sub(data.body));
    let frame = format.frame_bytes() as u64;
    let frames = present / frame;
    let data_len = frames * frame;
    Ok(Header {
        format,
        frames,
        data_offset: data.body,
        data_len,
        notes: HeaderNotes {
            data_clamped: (data.size > present).then_some((data.size, present)),
            partial_frame: present > data_len,
            container_size_mismatch,
            block_align_mismatch,
        },
    })
}

/// The format in a `fmt ` chunk, and whether its block align disagrees with the frame size.
fn read_fmt(
    src: &mut impl Source,
    chunk: &Chunk,
    end: u64,
    container: Container,
) -> Result<(Format, bool), DecodeError> {
    const LE: Endian = Endian::Little;

    if chunk.size < 16 {
        return Err(chunk.bad("fmt is shorter than 16 bytes"));
    }
    // Only these bytes must be present: a longer declared size may run past the end.
    let mut body = [0u8; 40];
    let have = chunk.size.min(40) as usize;
    chunk.read_start(src, end, &mut body[..have])?;

    let mut tag = u16_at(&body, 0, LE);
    let channels = checked_channels(u16_at(&body, 2, LE))?;
    let sample_rate = checked_rate(f64::from(u32_at(&body, 4, LE)))?;
    let block_align = u16_at(&body, 12, LE);
    let bits = u16_at(&body, 14, LE);
    let mut valid_bits = bits;

    if tag == TAG_EXTENSIBLE {
        if have < 40 {
            return Err(chunk.bad("extensible fmt is shorter than 40 bytes"));
        }
        if u16_at(&body, 16, LE) < 22 {
            return Err(chunk.bad("extensible cbSize is under 22"));
        }
        valid_bits = u16_at(&body, 18, LE);
        if valid_bits > bits {
            return Err(chunk.bad("more valid bits than bits per sample"));
        }
        if body[26..40] != SUBTYPE_TAIL {
            return Err(DecodeError::UnsupportedEncoding {
                tag: u32::from(TAG_EXTENSIBLE),
                bits,
            });
        }
        tag = u16_at(&body, 24, LE);
    }

    let encoding = match (tag, bits) {
        (TAG_PCM, 8) => Encoding::U8,
        (TAG_PCM, 16) => Encoding::I16,
        (TAG_PCM, 24) => Encoding::I24,
        (TAG_PCM, 32) => Encoding::I32,
        (TAG_FLOAT, 32) => Encoding::F32,
        (TAG_FLOAT, 64) => Encoding::F64,
        _ => {
            return Err(DecodeError::UnsupportedEncoding {
                tag: u32::from(tag),
                bits,
            });
        }
    };
    let format = Format {
        container,
        encoding,
        endian: LE,
        channels,
        sample_rate,
        valid_bits,
    };
    Ok((format, usize::from(block_align) != format.frame_bytes()))
}

// ---------------------------------------------------------------------------------------------
// AIFF and AIFF-C
// ---------------------------------------------------------------------------------------------

/// The sound data of an `SSND` chunk, after its `offset`.
struct SoundData {
    start: u64,
    declared: u64,
    present: u64,
}

fn parse_aiff(
    src: &mut impl Source,
    container: Container,
    declared: u32,
) -> Result<Header, DecodeError> {
    let (end, container_size_mismatch) = container_end(u64::from(declared), src.len());
    let mut walker = Walker::new(end, Endian::Big, None);
    let mut found_comm: Option<(Format, u64)> = None;
    let mut found_sound: Option<SoundData> = None;

    while found_comm.is_none() || found_sound.is_none() {
        let Some(chunk) = walker.step(src)? else {
            break;
        };
        match &chunk.id {
            b"COMM" => {
                if found_comm.is_some() {
                    return Err(DecodeError::DuplicateChunk(chunk.id));
                }
                found_comm = Some(read_comm(src, &chunk, end, container)?);
            }
            b"SSND" => {
                if found_sound.is_some() {
                    return Err(DecodeError::DuplicateChunk(chunk.id));
                }
                found_sound = Some(read_ssnd(src, &chunk, end)?);
            }
            _ => {}
        }
    }

    let (format, count) = found_comm.ok_or(DecodeError::MissingFormat)?;
    let sound = match found_sound {
        Some(sound) => sound,
        // A file of no frames needs no sound chunk.
        None if count == 0 => SoundData {
            start: 0,
            declared: 0,
            present: 0,
        },
        None => return Err(DecodeError::MissingData),
    };

    let frame = format.frame_bytes() as u64;
    let frames = count.min(sound.present / frame);
    let data_len = frames * frame;
    let short = frames < count;
    let data_clamped = if short {
        // A 32-bit count of frames of at most 64 bytes: no overflow.
        Some((count * frame, data_len))
    } else {
        (sound.declared > sound.present).then_some((sound.declared, sound.present))
    };
    Ok(Header {
        format,
        frames,
        data_offset: sound.start,
        data_len,
        notes: HeaderNotes {
            data_clamped,
            // Bytes after the last counted frame are surplus, not a partial frame.
            partial_frame: short && sound.present > data_len,
            container_size_mismatch,
            block_align_mismatch: false,
        },
    })
}

/// The format and the frame count in a `COMM` chunk.
fn read_comm(
    src: &mut impl Source,
    chunk: &Chunk,
    end: u64,
    container: Container,
) -> Result<(Format, u64), DecodeError> {
    const BE: Endian = Endian::Big;

    let compressed = container == Container::Aifc;
    let need: usize = if compressed { 22 } else { 18 };
    if chunk.size < need as u64 {
        return Err(chunk.bad("COMM is too short"));
    }
    let mut body = [0u8; 22];
    chunk.read_start(src, end, &mut body[..need])?;

    let channels = checked_channels(u16_at(&body, 0, BE))?;
    let count = u64::from(u32_at(&body, 2, BE));
    let bits = u16_at(&body, 6, BE);
    let sample_rate = checked_rate(extended_to_f64(&take(&body, 8)))?;
    let compression: [u8; 4] = if compressed {
        take(&body, 18)
    } else {
        *b"NONE"
    };

    let integer = match bits {
        1..=8 => Some(Encoding::I8),
        9..=16 => Some(Encoding::I16),
        17..=24 => Some(Encoding::I24),
        25..=32 => Some(Encoding::I32),
        _ => None,
    };
    let (encoding, endian) = match &compression {
        b"NONE" | b"twos" => (integer, Endian::Big),
        b"sowt" => (integer, Endian::Little),
        b"fl32" | b"FL32" => (Some(Encoding::F32), Endian::Big),
        b"fl64" | b"FL64" => (Some(Encoding::F64), Endian::Big),
        _ => (None, Endian::Big),
    };
    let encoding = encoding.ok_or(DecodeError::UnsupportedEncoding {
        tag: u32::from_be_bytes(compression),
        bits,
    })?;
    Ok((
        Format {
            container,
            encoding,
            endian,
            channels,
            sample_rate,
            valid_bits: bits,
        },
        count,
    ))
}

fn read_ssnd(src: &mut impl Source, chunk: &Chunk, end: u64) -> Result<SoundData, DecodeError> {
    if chunk.size < 8 {
        return Err(chunk.bad("SSND is shorter than 8 bytes"));
    }
    // `offset`, then `blockSize`, which is ignored.
    let mut fields = [0u8; 8];
    chunk.read_start(src, end, &mut fields)?;
    let offset = u64::from(u32_at(&fields, 0, Endian::Big));
    let declared = (chunk.size - 8)
        .checked_sub(offset)
        .ok_or_else(|| chunk.bad("the SSND offset is past the chunk's end"))?;

    // In a truncated file the offset may lead past the end: no data is present then.
    let start = (chunk.body + 8 + offset).min(end);
    Ok(SoundData {
        start,
        declared,
        present: declared.min(end - start),
    })
}

// ---------------------------------------------------------------------------------------------
// Sample conversion
// ---------------------------------------------------------------------------------------------

/// A left-justified 32-bit sample as `f32`. The cast rounds to nearest, ties to even, and is exact for
/// samples of up to 24 bits. The product is always exact.
#[inline(always)]
fn fixed(v: i32) -> f32 {
    v as f32 * FIXED_TO_FLOAT
}

/// Converts the `N`-byte samples at byte `at` of each `stride`-byte frame. `to_f32` takes the sample's bytes
/// in little-endian order. Returns how many samples weren't finite (they're written as 0).
#[inline(always)]
fn convert_lane<const N: usize>(
    src: &[u8],
    stride: usize,
    at: usize,
    endian: Endian,
    out: &mut [f32],
    to_f32: impl Fn([u8; N]) -> f32,
) -> u64 {
    let mut non_finite = 0;
    for (slot, frame) in out.iter_mut().zip(src.chunks_exact(stride)) {
        let mut raw: [u8; N] = take(frame, at);
        if endian == Endian::Big {
            raw.reverse();
        }
        let value = to_f32(raw);
        *slot = if value.is_finite() {
            value
        } else {
            non_finite += 1;
            0.0
        };
    }
    non_finite
}

/// Converts one sample from each `F`-byte frame. `to_fixed` returns it left-justified in 32 bits.
#[inline(always)]
fn convert_fixed<const F: usize>(src: &[u8], out: &mut [f32], to_fixed: impl Fn(&[u8; F]) -> u32) {
    for (slot, frame) in out.iter_mut().zip(src.as_chunks::<F>().0) {
        *slot = fixed(to_fixed(frame).cast_signed());
    }
}

/// Two little-endian 24-bit samples, left-justified. Each comes from one 4-byte load inside the pair.
#[inline(always)]
fn pair_le24(pair: &[u8; 6]) -> (u32, u32) {
    let first = u32::from_le_bytes(take(pair, 0)) << 8;
    let second = u32::from_le_bytes(take(pair, 2)) & 0xffff_ff00;
    (first, second)
}

/// The big-endian `pair_le24`.
#[inline(always)]
fn pair_be24(pair: &[u8; 6]) -> (u32, u32) {
    let first = u32::from_be_bytes(take(pair, 0)) & 0xffff_ff00;
    // The same as a big-endian load shifted left by 8, but without a 32-bit byte swap.
    let w = u32::from_le_bytes(take(pair, 2));
    let second = ((w & 0xff00) << 16) | (w & 0x00ff_0000) | ((w >> 24) << 8);
    (first, second)
}

/// Converts 24-bit mono two samples at a time, because a 4-byte load doesn't fit in one 3-byte frame.
#[inline(always)]
fn convert_mono_24(src: &[u8], out: &mut [f32], to_pair: impl Fn(&[u8; 6]) -> (u32, u32)) {
    let slot_pairs = out.as_chunks_mut::<2>().0;
    for (slots, pair) in slot_pairs.iter_mut().zip(src.as_chunks::<6>().0) {
        let (first, second) = to_pair(pair);
        slots[0] = fixed(first.cast_signed());
        slots[1] = fixed(second.cast_signed());
    }
    // At most one sample is left. Zeros fill the rest of its pair.
    let done = (out.len() / 2).min(src.len() / 6) * 2;
    if let (Some(slot), Some(&[a, b, c])) = (out.get_mut(done), src[done * 3..].first_chunk::<3>())
    {
        *slot = fixed(to_pair(&[a, b, c, 0, 0, 0]).0.cast_signed());
    }
}

/// Converts one channel of whole-number mono or stereo. Returns false, with `out` untouched, for anything else.
///
/// Each arm has its own loop with a fixed frame size, so its speed doesn't rest on the compiler specialising
/// `convert_lane`. These samples are always finite.
fn convert_whole(format: &Format, src: &[u8], channel: usize, out: &mut [f32]) -> bool {
    use Encoding::{I8, I16, I24, I32, U8};
    use Endian::{Big, Little};

    // Flipping the top bit turns offset binary into two's complement.
    let flip: u32 = if format.encoding == U8 { 1 << 31 } else { 0 };
    // Swapping 16 bits at a time is much cheaper than 32 on plain SSE2.
    let swapped = |half: u32| u32::from((half as u16).swap_bytes()) << 16;

    match (format.encoding, format.endian, format.channels, channel) {
        (U8 | I8, _, 1, 0) => convert_fixed(src, out, |&[b]: &[u8; 1]| (u32::from(b) << 24) ^ flip),
        (U8 | I8, _, 2, 0) => convert_fixed(src, out, |f: &[u8; 2]| {
            (u32::from(u16::from_le_bytes(*f)) << 24) ^ flip
        }),
        (U8 | I8, _, 2, 1) => convert_fixed(src, out, |f: &[u8; 2]| {
            ((u32::from(u16::from_le_bytes(*f)) & 0xff00) << 16) ^ flip
        }),

        (I16, Little, 1, 0) => convert_fixed(src, out, |f: &[u8; 2]| {
            u32::from(u16::from_le_bytes(*f)) << 16
        }),
        (I16, Little, 2, 0) => convert_fixed(src, out, |f: &[u8; 4]| u32::from_le_bytes(*f) << 16),
        (I16, Little, 2, 1) => {
            convert_fixed(src, out, |f: &[u8; 4]| u32::from_le_bytes(*f) & 0xffff_0000)
        }
        (I16, Big, 1, 0) => convert_fixed(src, out, |f: &[u8; 2]| {
            u32::from(u16::from_be_bytes(*f)) << 16
        }),
        (I16, Big, 2, 0) => convert_fixed(src, out, |f: &[u8; 4]| swapped(u32::from_le_bytes(*f))),
        (I16, Big, 2, 1) => convert_fixed(src, out, |f: &[u8; 4]| {
            swapped(u32::from_le_bytes(*f) >> 16)
        }),

        (I24, Little, 1, 0) => convert_mono_24(src, out, pair_le24),
        (I24, Little, 2, 0) => convert_fixed(src, out, |f: &[u8; 6]| pair_le24(f).0),
        (I24, Little, 2, 1) => convert_fixed(src, out, |f: &[u8; 6]| pair_le24(f).1),
        (I24, Big, 1, 0) => convert_mono_24(src, out, pair_be24),
        (I24, Big, 2, 0) => convert_fixed(src, out, |f: &[u8; 6]| pair_be24(f).0),
        (I24, Big, 2, 1) => convert_fixed(src, out, |f: &[u8; 6]| pair_be24(f).1),

        (I32, Little, 1, 0) => convert_fixed(src, out, |f: &[u8; 4]| u32::from_le_bytes(*f)),
        (I32, Little, 2, 0) => convert_fixed(src, out, |f: &[u8; 8]| u64::from_le_bytes(*f) as u32),
        (I32, Little, 2, 1) => convert_fixed(src, out, |f: &[u8; 8]| {
            (u64::from_le_bytes(*f) >> 32) as u32
        }),
        (I32, Big, 1, 0) => convert_fixed(src, out, |f: &[u8; 4]| u32::from_be_bytes(*f)),
        (I32, Big, 2, 0) => convert_fixed(src, out, |f: &[u8; 8]| {
            (u64::from_le_bytes(*f) as u32).swap_bytes()
        }),
        (I32, Big, 2, 1) => convert_fixed(src, out, |f: &[u8; 8]| {
            ((u64::from_le_bytes(*f) >> 32) as u32).swap_bytes()
        }),

        _ => return false,
    }
    true
}

/// Converts one channel of the whole frames in `src`. `channel` must be below the format's channels.
fn convert_channel(format: &Format, src: &[u8], channel: usize, out: &mut [f32]) -> u64 {
    if convert_whole(format, src, channel, out) {
        return 0;
    }
    let stride = format.frame_bytes();
    let at = channel * format.encoding.bytes();
    let endian = format.endian;
    match format.encoding {
        // Flipping the top bit turns offset binary into two's complement.
        Encoding::U8 => convert_lane(src, stride, at, endian, out, |[b]: [u8; 1]| {
            fixed(i32::from_le_bytes([0, 0, 0, b ^ 0x80]))
        }),
        Encoding::I8 => convert_lane(src, stride, at, endian, out, |[b]: [u8; 1]| {
            fixed(i32::from_le_bytes([0, 0, 0, b]))
        }),
        Encoding::I16 => convert_lane(src, stride, at, endian, out, |[a, b]: [u8; 2]| {
            fixed(i32::from_le_bytes([0, 0, a, b]))
        }),
        Encoding::I24 => convert_lane(src, stride, at, endian, out, |[a, b, c]: [u8; 3]| {
            fixed(i32::from_le_bytes([0, a, b, c]))
        }),
        Encoding::I32 => convert_lane(src, stride, at, endian, out, |raw: [u8; 4]| {
            fixed(i32::from_le_bytes(raw))
        }),
        Encoding::F32 => convert_lane(src, stride, at, endian, out, f32::from_le_bytes),
        Encoding::F64 => convert_lane(src, stride, at, endian, out, |raw: [u8; 8]| {
            f64::from_le_bytes(raw) as f32
        }),
    }
}

/// Converts the whole frames in `src`, one output per channel, from the first channel on.
///
/// Each output takes as many frames as both it and `src` hold. Outputs beyond the format's channels are left
/// as they are. Returns the count of non-finite samples among the channels converted.
pub fn decode_frames(format: &Format, src: &[u8], outs: &mut [&mut [f32]]) -> u64 {
    outs.iter_mut()
        .take(usize::from(format.channels))
        .enumerate()
        .map(|(channel, out)| convert_channel(format, src, channel, out))
        .sum()
}

// ---------------------------------------------------------------------------------------------
// Streaming and whole-file decoding
// ---------------------------------------------------------------------------------------------

/// What a decode did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DecodeStats {
    /// Frames decoded.
    pub frames: u64,
    /// NaN and infinite samples, which become 0.
    pub non_finite: u64,
}

/// Decodes a file's sound data, given in pieces of any size, into one planar buffer.
pub struct DataDecoder {
    format: Format,
    frames: usize,
    kept: usize,
    done: usize,
    non_finite: u64,
    /// The start of a frame split between two pieces.
    carry: [u8; MAX_FRAME_BYTES],
    carried: usize,
}

impl DataDecoder {
    /// A decoder for the sound `header` describes, keeping at most `keep` channels (at least one).
    pub fn new(header: &Header, keep: usize) -> Result<DataDecoder, DecodeError> {
        // `Header`'s fields are public, so don't assume `parse_header` made it.
        checked_channels(header.format.channels)?;
        let bytes = header.decoded_bytes(keep).ok_or(DecodeError::Overflow)?;
        // No Rust allocation can exceed isize::MAX bytes.
        if isize::try_from(bytes).is_err() {
            return Err(DecodeError::Overflow);
        }
        Ok(DataDecoder {
            format: header.format,
            frames: usize::try_from(header.frames).map_err(|_| DecodeError::Overflow)?,
            kept: header.kept_channels(keep),
            done: 0,
            non_finite: 0,
            carry: [0; MAX_FRAME_BYTES],
            carried: 0,
        })
    }

    /// The samples `push` writes to: frames × kept channels.
    pub fn out_len(&self) -> usize {
        self.frames * self.kept
    }

    /// The channels kept.
    pub fn kept_channels(&self) -> usize {
        self.kept
    }

    /// Whether every frame has been decoded.
    pub fn is_complete(&self) -> bool {
        self.done == self.frames
    }

    /// Decodes the next piece into `out`, the whole planar output (the same one each time).
    pub fn push(&mut self, bytes: &[u8], out: &mut [f32]) -> Result<(), DecodeError> {
        if out.len() != self.out_len() {
            return Err(DecodeError::OutputSize {
                expected: self.out_len(),
                got: out.len(),
            });
        }
        if self.is_complete() {
            return Ok(());
        }

        let frame = self.format.frame_bytes();
        let mut rest = bytes;
        if self.carried > 0 {
            let (head, tail) = rest.split_at(rest.len().min(frame - self.carried));
            self.stash(head);
            rest = tail;
            if self.carried < frame {
                return Ok(());
            }
            let joined = self.carry;
            self.carried = 0;
            self.emit(&joined[..frame], 1, out);
        }

        let whole = (rest.len() / frame).min(self.frames - self.done);
        let (body, tail) = rest.split_at(whole * frame);
        self.emit(body, whole, out);
        if !self.is_complete() {
            // Frames are still missing, so `tail` is shorter than one.
            self.stash(tail);
        }
        Ok(())
    }

    /// Ends the decode. Fails with [`DecodeError::Truncated`] if frames are missing.
    pub fn finish(self) -> Result<DecodeStats, DecodeError> {
        if !self.is_complete() {
            return Err(DecodeError::Truncated {
                expected_frames: self.frames as u64,
                decoded_frames: self.done as u64,
            });
        }
        Ok(DecodeStats {
            frames: self.done as u64,
            non_finite: self.non_finite,
        })
    }

    fn stash(&mut self, bytes: &[u8]) {
        let until = self.carried + bytes.len();
        self.carry[self.carried..until].copy_from_slice(bytes);
        self.carried = until;
    }

    /// Writes the `count` whole frames in `src` at the current position of each kept channel.
    fn emit(&mut self, src: &[u8], count: usize, out: &mut [f32]) {
        for channel in 0..self.kept {
            let start = channel * self.frames + self.done;
            self.non_finite +=
                convert_channel(&self.format, src, channel, &mut out[start..start + count]);
        }
        self.done += count;
    }
}

/// A whole decoded file.
#[derive(Clone, Debug, PartialEq)]
pub struct Decoded {
    /// The file's header.
    pub header: Header,
    /// The channels kept.
    pub channels: usize,
    /// Frames in each channel.
    pub frames: usize,
    /// Planar: all of channel 0, then channel 1, and so on.
    pub samples: Vec<f32>,
    /// What the decode did.
    pub stats: DecodeStats,
}

impl Decoded {
    /// One channel's samples. `c` must be below `channels`.
    pub fn channel(&self, c: usize) -> &[f32] {
        &self.samples[c * self.frames..(c + 1) * self.frames]
    }
}

/// Decodes a whole file in memory, keeping at most `keep` channels (at least one).
pub fn decode(bytes: &[u8], keep: usize) -> Result<Decoded, DecodeError> {
    let header = parse_header(&mut SliceSource(bytes))?;
    let mut decoder = DataDecoder::new(&header, keep)?;
    let channels = decoder.kept_channels();
    let frames = decoder.frames;

    let start = usize::try_from(header.data_offset).map_err(|_| DecodeError::Overflow)?;
    let len = usize::try_from(header.data_len).map_err(|_| DecodeError::Overflow)?;
    let until = start.checked_add(len).ok_or(DecodeError::Overflow)?;
    let data = bytes.get(start..until).ok_or(DecodeError::UnexpectedEof {
        offset: header.data_offset,
    })?;

    // Bounded by the input: at most four bytes out for each byte of data.
    let mut samples = vec![0.0f32; decoder.out_len()];
    decoder.push(data, &mut samples)?;
    let stats = decoder.finish()?;
    Ok(Decoded {
        header,
        channels,
        frames,
        samples,
        stats,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_ENCODINGS: [Encoding; 7] = [
        Encoding::U8,
        Encoding::I8,
        Encoding::I16,
        Encoding::I24,
        Encoding::I32,
        Encoding::F32,
        Encoding::F64,
    ];

    fn pcm_format(encoding: Encoding, endian: Endian, channels: u16) -> Format {
        Format {
            container: Container::Wav,
            encoding,
            endian,
            channels,
            sample_rate: 48_000.0,
            valid_bits: (encoding.bytes() * 8) as u16,
        }
    }

    /// Repeatable noise, rich in extreme byte values. Every third float sample is a special value.
    fn pcm_noise(format: &Format, len: usize) -> Vec<u8> {
        const EDGES: [u8; 4] = [0x00, 0x7f, 0x80, 0xff];
        const SPECIALS: [f64; 7] = [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            -0.0,
            1e300,
            1e-40,
            f32::MAX as f64,
        ];
        let mut state = 0x9e37_79b9_u32;
        let mut src: Vec<u8> = (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                let [a, b, c, _] = state.to_le_bytes();
                if a & 1 == 0 {
                    b
                } else {
                    EDGES[usize::from(c & 3)]
                }
            })
            .collect();
        let samples = src.chunks_exact_mut(format.encoding.bytes()).step_by(3);
        for (sample, special) in samples.zip(SPECIALS.into_iter().cycle()) {
            match format.encoding {
                Encoding::F32 => sample.copy_from_slice(&(special as f32).to_le_bytes()),
                Encoding::F64 => sample.copy_from_slice(&special.to_le_bytes()),
                _ => continue,
            }
            if format.endian == Endian::Big {
                sample.reverse();
            }
        }
        src
    }

    fn plain_sample(format: &Format, raw: &[u8]) -> f32 {
        // The sample in little-endian order, in the last bytes of `le`.
        let mut le = [0_u8; 8];
        let start = 8 - raw.len();
        le[start..].copy_from_slice(raw);
        if format.endian == Endian::Big {
            le[start..].reverse();
        }
        let top = [le[4], le[5], le[6], le[7]];
        match format.encoding {
            Encoding::U8 => (f32::from(raw[0]) - 128.0) / 128.0,
            Encoding::I8 | Encoding::I16 | Encoding::I24 | Encoding::I32 => {
                i32::from_le_bytes(top) as f32 / 2_147_483_648.0
            }
            Encoding::F32 => f32::from_le_bytes(top),
            Encoding::F64 => f64::from_le_bytes(le) as f32,
        }
    }

    fn plain_decode(format: &Format, src: &[u8], outs: &mut [Vec<f32>]) -> u64 {
        let bytes = format.encoding.bytes();
        let channels = usize::from(format.channels);
        let frames = src.len() / (bytes * channels);
        let mut non_finite = 0;
        for (channel, out) in outs.iter_mut().enumerate().take(channels) {
            for (frame, slot) in out.iter_mut().enumerate().take(frames) {
                let at = (frame * channels + channel) * bytes;
                let value = plain_sample(format, &src[at..at + bytes]);
                if value.is_finite() {
                    *slot = value;
                } else {
                    *slot = 0.0;
                    non_finite += 1;
                }
            }
        }
        non_finite
    }

    /// Decodes into outputs of these lengths both ways, and compares every bit, untouched slots included.
    fn assert_matches_plain(format: &Format, src: &[u8], lengths: &[usize]) {
        let mut want: Vec<Vec<f32>> = lengths.iter().map(|&n| vec![9.0; n]).collect();
        let mut got = want.clone();
        let want_count = plain_decode(format, src, &mut want);
        let mut outs: Vec<&mut [f32]> = got.iter_mut().map(Vec::as_mut_slice).collect();
        let got_count = decode_frames(format, src, &mut outs);

        let context = format!("{format:?}, {} bytes, outputs {lengths:?}", src.len());
        assert_eq!(got_count, want_count, "non-finite count: {context}");
        for (channel, (got, want)) in got.iter().zip(&want).enumerate() {
            let same = got
                .iter()
                .zip(want)
                .all(|(g, w)| g.to_bits() == w.to_bits());
            assert!(same, "channel {channel}: {context}");
        }
    }

    #[test]
    fn decode_matches_plain_version() {
        for encoding in ALL_ENCODINGS {
            for endian in [Endian::Little, Endian::Big] {
                for channels in 1..=8_u16 {
                    let format = pcm_format(encoding, endian, channels);
                    let frame_bytes = format.frame_bytes();
                    let channels = usize::from(channels);
                    for frames in [0, 1, 2, 3, 4, 5, 7, 8, 9, 15, 16, 17, 34, 67] {
                        for partial in [0, frame_bytes - 1] {
                            let src = pcm_noise(&format, frames * frame_bytes + partial);
                            for outputs in [0, 1, channels - 1, channels, channels + 2] {
                                let even = vec![frames; outputs];
                                assert_matches_plain(&format, &src, &even);
                                let uneven: Vec<usize> = (0..outputs)
                                    .map(|i| [frames, frames + 3, frames / 2, 0][(i + frames) % 4])
                                    .collect();
                                assert_matches_plain(&format, &src, &uneven);
                            }
                        }
                    }
                }
            }
        }
    }

    /// Every source length in bytes against every output length, up to 9 frames of mono and stereo.
    #[test]
    fn decode_matches_plain_at_every_short_length() {
        for encoding in ALL_ENCODINGS {
            for endian in [Endian::Little, Endian::Big] {
                for channels in [1, 2] {
                    let format = pcm_format(encoding, endian, channels);
                    let src = pcm_noise(&format, 9 * format.frame_bytes());
                    for len in 0..=src.len() {
                        for slots in 0..=9 {
                            assert_matches_plain(&format, &src[..len], &[slots, 9 - slots]);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn decode_16_bit_is_exact_for_every_value() {
        for endian in [Endian::Little, Endian::Big] {
            // Each value is followed by its complement, so a mix-up of neighbours shows.
            let src: Vec<u8> = (0..=u16::MAX)
                .flat_map(|v| [v, !v])
                .flat_map(|v| match endian {
                    Endian::Little => v.to_le_bytes(),
                    Endian::Big => v.to_be_bytes(),
                })
                .collect();
            assert_matches_plain(&pcm_format(Encoding::I16, endian, 1), &src, &[131_072]);
            assert_matches_plain(
                &pcm_format(Encoding::I16, endian, 2),
                &src,
                &[65_536, 65_536],
            );
        }
    }

    #[test]
    fn decode_accepts_the_most_channels() {
        for encoding in ALL_ENCODINGS {
            for endian in [Endian::Little, Endian::Big] {
                let format = pcm_format(encoding, endian, u16::MAX);
                let src = pcm_noise(&format, format.frame_bytes() * 2 + 1);
                assert_matches_plain(&format, &src, &[2, 3, 1]);
                assert_matches_plain(&format, &src[..5], &[2, 3, 1]);

                let last = usize::from(u16::MAX) - 1;
                let at = last * encoding.bytes();
                let value = plain_sample(&format, &src[at..at + encoding.bytes()]);
                let want = if value.is_finite() { value } else { 0.0 };
                let mut out = [9.0_f32];
                let count = convert_channel(&format, &src, last, &mut out);
                assert_eq!(out[0].to_bits(), want.to_bits());
                assert_eq!(count, u64::from(!value.is_finite()));
            }
        }
    }

    #[test]
    #[ignore = "prints timings: run in release with --ignored --nocapture"]
    fn decode_speed() {
        use std::hint::black_box;
        use std::time::Instant;

        let print_speed = |encoding: Encoding, endian: Endian, channels: u16| {
            let format = pcm_format(encoding, endian, channels);
            for frames in [64_usize, 128, 512] {
                // As floats, these bytes are all small and finite.
                let src = vec![0x3c_u8; frames * format.frame_bytes()];
                let mut planes = vec![vec![0.0_f32; frames]; usize::from(channels)];
                let mut outs: Vec<&mut [f32]> = planes.iter_mut().map(Vec::as_mut_slice).collect();
                let rounds = 4_000_000 / frames;
                let mut best = f64::INFINITY;
                for _ in 0..7 {
                    let start = Instant::now();
                    for _ in 0..rounds {
                        black_box(decode_frames(
                            black_box(&format),
                            black_box(&src),
                            black_box(&mut outs[..]),
                        ));
                    }
                    let ns = start.elapsed().as_secs_f64() * 1e9;
                    best = best.min(ns / (rounds * frames) as f64);
                }
                println!(
                    "{encoding:?} {endian:?} {channels} ch, {frames:3} frames: {best:.2} ns/frame"
                );
            }
        };

        for channels in [1, 2] {
            print_speed(Encoding::U8, Endian::Little, channels);
        }
        for encoding in [Encoding::I16, Encoding::I24, Encoding::I32, Encoding::F32] {
            for endian in [Endian::Little, Endian::Big] {
                for channels in [1, 2] {
                    print_speed(encoding, endian, channels);
                }
            }
        }
        for endian in [Endian::Little, Endian::Big] {
            print_speed(Encoding::I16, endian, 6);
        }
    }

    const RATE_44100: [u8; 10] = [0x40, 0x0E, 0xAC, 0x44, 0, 0, 0, 0, 0, 0];

    fn chunk(id: &[u8; 4], body: &[u8], endian: Endian) -> Vec<u8> {
        let size = body.len() as u32;
        let mut v: Vec<u8> = id.to_vec();
        v.extend(match endian {
            Endian::Little => size.to_le_bytes(),
            Endian::Big => size.to_be_bytes(),
        });
        v.extend(body);
        if body.len() & 1 == 1 {
            v.push(0);
        }
        v
    }

    fn wrap(magic: &[u8; 4], kind: &[u8; 4], chunks: &[Vec<u8>], endian: Endian) -> Vec<u8> {
        let mut body = kind.to_vec();
        body.extend(chunks.concat());
        chunk(magic, &body, endian)
    }

    fn fmt(tag: u16, channels: u16, bits: u16) -> Vec<u8> {
        let align = channels * (bits / 8);
        let mut b: Vec<u8> = Vec::new();
        b.extend(tag.to_le_bytes());
        b.extend(channels.to_le_bytes());
        b.extend(48_000u32.to_le_bytes());
        b.extend((48_000 * u32::from(align)).to_le_bytes());
        b.extend(align.to_le_bytes());
        b.extend(bits.to_le_bytes());
        chunk(b"fmt ", &b, Endian::Little)
    }

    fn wav(tag: u16, channels: u16, bits: u16, data: &[u8]) -> Vec<u8> {
        let chunks = [
            fmt(tag, channels, bits),
            chunk(b"data", data, Endian::Little),
        ];
        wrap(b"RIFF", b"WAVE", &chunks, Endian::Little)
    }

    /// An RF64 file of two 16-bit frames, 80 bytes long.
    fn rf64() -> Vec<u8> {
        let mut ds64: Vec<u8> = Vec::new();
        // "WAVE", then ds64 (32), fmt (24) and data (12).
        ds64.extend(72u64.to_le_bytes());
        ds64.extend(4u64.to_le_bytes());
        ds64.extend(2u64.to_le_bytes());
        let mut data = chunk(b"data", &[0, 0x40, 0, 0xC0], Endian::Little);
        data[4..8].fill(0xFF);
        let chunks = [chunk(b"ds64", &ds64, Endian::Little), fmt(1, 1, 16), data];
        wrap(b"RF64", b"WAVE", &chunks, Endian::Little)
    }

    fn comm(channels: u16, frames: u32, bits: u16, compression: Option<&[u8; 4]>) -> Vec<u8> {
        let mut b: Vec<u8> = Vec::new();
        b.extend(channels.to_be_bytes());
        b.extend(frames.to_be_bytes());
        b.extend(bits.to_be_bytes());
        b.extend(RATE_44100);
        if let Some(c) = compression {
            b.extend(c);
            b.extend([0u8, 0]);
        }
        chunk(b"COMM", &b, Endian::Big)
    }

    fn ssnd(data: &[u8]) -> Vec<u8> {
        let mut b = vec![0u8; 8];
        b.extend(data);
        chunk(b"SSND", &b, Endian::Big)
    }

    #[test]
    fn integers_convert_exactly() {
        assert_eq!(
            decode(&wav(1, 1, 8, &[0, 128, 192]), 8).unwrap().samples,
            [-1.0, 0.0, 0.5]
        );
        assert_eq!(
            decode(&wav(1, 1, 16, &[0, 0x80, 1, 0]), 8).unwrap().samples,
            [-1.0, 1.0 / 32768.0]
        );
        assert_eq!(
            decode(&wav(1, 1, 24, &[0, 0, 0x80, 0xFF, 0xFF, 0xFF]), 8)
                .unwrap()
                .samples,
            [-1.0, -1.0 / 8_388_608.0]
        );
        let data: Vec<u8> = [i32::MAX, i32::MIN, (1 << 24) + 1]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        assert_eq!(
            decode(&wav(1, 1, 32, &data), 8).unwrap().samples,
            [1.0, -1.0, 1.0 / 128.0]
        );
    }

    #[test]
    fn floats_keep_their_bits_and_drop_non_finite_values() {
        let data: Vec<u8> = [-0.0f32, f32::from_bits(1), f32::NAN, f32::INFINITY]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let d = decode(&wav(3, 1, 32, &data), 8).unwrap();
        let bits: Vec<u32> = d.samples.iter().map(|v| v.to_bits()).collect();
        assert_eq!(bits, [0x8000_0000, 1, 0, 0]);
        assert_eq!(
            d.stats,
            DecodeStats {
                frames: 4,
                non_finite: 2
            }
        );

        let d = decode(&wav(3, 1, 64, &1e300f64.to_le_bytes()), 8).unwrap();
        assert_eq!((d.samples[0], d.stats.non_finite), (0.0, 1));
    }

    #[test]
    fn pieces_of_any_size_give_the_same_samples() {
        let data: Vec<u8> = (0..60).collect();
        let file = wav(1, 2, 24, &data);
        let whole = decode(&file, 8).unwrap();
        for size in 1..=data.len() {
            let mut decoder = DataDecoder::new(&whole.header, 8).unwrap();
            let mut out = vec![0.0; decoder.out_len()];
            for piece in data.chunks(size) {
                decoder.push(piece, &mut out).unwrap();
            }
            assert_eq!(decoder.finish().unwrap(), whole.stats);
            assert_eq!(out, whole.samples);
        }
        assert_eq!(decode(&file, 0).unwrap().samples, whole.channel(0));
    }

    #[test]
    fn truncated_files_never_panic() {
        let aiff = wrap(
            b"FORM",
            b"AIFF",
            &[comm(2, 2, 16, None), ssnd(&[1; 8])],
            Endian::Big,
        );
        for file in [wav(1, 2, 16, &[1; 8]), rf64(), aiff] {
            for n in 0..file.len() {
                let _ = decode(&file[..n], 8);
            }
        }
        let file = wav(1, 2, 16, &[1; 8]);
        let h = parse_header(&mut SliceSource(&file[..file.len() - 3])).unwrap();
        assert_eq!(
            (h.frames, h.data_len, h.notes.data_clamped),
            (1, 4, Some((8, 5)))
        );
        assert!(h.notes.partial_frame && h.notes.container_size_mismatch);
    }

    #[test]
    fn only_the_first_40_fmt_bytes_must_be_present() {
        let mut body = fmt(1, 1, 16)[8..].to_vec();
        body.resize(40, 0);
        let mut long = chunk(b"fmt ", &body, Endian::Little);
        long[4..8].copy_from_slice(&1000u32.to_le_bytes());
        let chunks = [chunk(b"data", &[0, 0x40], Endian::Little), long];
        let file = wrap(b"RIFF", b"WAVE", &chunks, Endian::Little);
        assert_eq!(decode(&file, 8).unwrap().samples, [0.5]);
        assert_eq!(
            decode(&file[..file.len() - 1], 8),
            Err(DecodeError::UnexpectedEof { offset: 30 })
        );
    }

    #[test]
    fn rf64_takes_its_sizes_from_ds64() {
        let d = decode(&rf64(), 8).unwrap();
        assert_eq!(d.samples, [0.5, -0.5]);
        assert_eq!(d.header.notes, HeaderNotes::default());
    }

    #[test]
    fn rf64_needs_a_whole_ds64_first() {
        let file = rf64();
        assert_eq!(decode(&file[..19], 8), Err(DecodeError::MissingFormat));
        assert_eq!(
            decode(&file[..43], 8),
            Err(DecodeError::UnexpectedEof { offset: 20 })
        );

        let other = wrap(b"BW64", b"WAVE", &[fmt(1, 1, 16)], Endian::Little);
        assert!(matches!(
            decode(&other, 8),
            Err(DecodeError::BadChunk { id, .. }) if id == *b"ds64"
        ));
    }

    #[test]
    fn the_chunk_limit_is_exact() {
        let file = |junk: usize| {
            let mut chunks = vec![chunk(b"junk", &[], Endian::Little); junk];
            chunks.push(fmt(1, 1, 16));
            chunks.push(chunk(b"data", &[0, 0], Endian::Little));
            wrap(b"RIFF", b"WAVE", &chunks, Endian::Little)
        };
        assert!(decode(&file(MAX_CHUNKS - 2), 8).is_ok());
        assert_eq!(
            decode(&file(MAX_CHUNKS - 1), 8),
            Err(DecodeError::TooManyChunks)
        );
    }

    #[test]
    fn aiff_byte_orders_and_depths() {
        let aiff = wrap(
            b"FORM",
            b"AIFF",
            &[comm(1, 2, 8, None), ssnd(&[0x80, 0x40])],
            Endian::Big,
        );
        assert_eq!(decode(&aiff, 8).unwrap().samples, [-1.0, 0.5]);

        for (compression, data) in [(b"twos", [0x40u8, 0]), (b"sowt", [0, 0x40])] {
            let chunks = [comm(1, 1, 12, Some(compression)), ssnd(&data)];
            let d = decode(&wrap(b"FORM", b"AIFC", &chunks, Endian::Big), 8).unwrap();
            assert_eq!((d.samples[0], d.header.format.valid_bits), (0.5, 12));
        }

        let chunks = [comm(1, 1, 0, Some(b"fl32")), ssnd(&0.25f32.to_be_bytes())];
        let d = decode(&wrap(b"FORM", b"AIFC", &chunks, Endian::Big), 8).unwrap();
        assert_eq!(d.samples, [0.25]);
    }

    #[test]
    fn aiff_without_sound_needs_a_zero_count() {
        let file = |frames| wrap(b"FORM", b"AIFF", &[comm(1, frames, 16, None)], Endian::Big);
        let d = decode(&file(0), 8).unwrap();
        assert_eq!((d.frames, d.header.data_offset), (0, 0));
        assert_eq!(decode(&file(1), 8), Err(DecodeError::MissingData));
    }

    #[test]
    fn aiff_notes_a_partial_frame_only_when_frames_are_missing() {
        let notes = |frames| {
            let chunks = [comm(1, frames, 16, None), ssnd(&[1; 5])];
            let file = wrap(b"FORM", b"AIFF", &chunks, Endian::Big);
            parse_header(&mut SliceSource(&file)).unwrap().notes
        };
        assert_eq!(notes(2), HeaderNotes::default());
        let short = notes(3);
        assert_eq!(
            (short.data_clamped, short.partial_frame),
            (Some((6, 4)), true)
        );
    }

    #[test]
    fn extended_values() {
        assert_eq!(extended_to_f64(&RATE_44100), 44_100.0);
        assert_eq!(
            extended_to_f64(&[0xBF, 0xFF, 0x80, 0, 0, 0, 0, 0, 0, 0]),
            -1.0
        );
        // Unnormal: the integer bit is clear.
        assert_eq!(
            extended_to_f64(&[0x40, 0x00, 0x40, 0, 0, 0, 0, 0, 0, 0]),
            1.0
        );
        assert_eq!(extended_to_f64(&[0x40, 0x0E, 0, 0, 0, 0, 0, 0, 0, 0]), 0.0);
        assert_eq!(extended_to_f64(&[0, 0, 0xFF, 0, 0, 0, 0, 0, 0, 0]), 0.0);
        assert_eq!(
            extended_to_f64(&[0x7F, 0xFE, 0x80, 0, 0, 0, 0, 0, 0, 0]),
            f64::INFINITY
        );
        assert!(extended_to_f64(&[0x7F, 0xFF, 0x80, 0, 0, 0, 0, 0, 0, 0]).is_nan());
    }
}

#[cfg(doctest)]
#[doc = include_str!("../../../README.md")]
struct Readme;
