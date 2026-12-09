//! The one place that talks to `scriptorium-codec`, and a reader for its
//! headers.
#![forbid(unsafe_code)]

use std::io;

use scriptorium_codec::{SampleFormat, WavStream};

use crate::options::TakeFormat;

/// The codec's headers have 80 to 116 bytes.
pub(crate) const SHORTEST_HEADER: u64 = 80;
pub(crate) const LONGEST_HEADER: usize = 116;

pub(crate) struct Wav {
    stream: WavStream,
    pub header_len: u64,
    /// Bytes per frame.
    pub frame: usize,
}

impl Wav {
    pub(crate) fn new(channels: u16, rate: u32, format: TakeFormat) -> Option<Self> {
        let format = match format {
            TakeFormat::I16 => SampleFormat::I16,
            TakeFormat::I24 => SampleFormat::I24,
            TakeFormat::F32 => SampleFormat::F32,
        };
        let stream = WavStream::new(channels, rate, format).ok()?;
        let frame = stream.bytes_per_frame();
        let mut wav = Self {
            stream,
            header_len: 0,
            frame,
        };
        wav.header_len = wav.header(0).len() as u64;
        (frame > 0).then_some(wav)
    }

    pub(crate) fn header(&self, frames: u64) -> Vec<u8> {
        self.stream.header_for(frames).as_bytes().to_vec()
    }

    pub(crate) fn encode(&mut self, channels: &[&[f32]], out: &mut [u8]) -> io::Result<()> {
        match self.stream.encode(channels, out) {
            Ok(n) if n == out.len() => Ok(()),
            _ => Err(io::Error::other("the codec refused a block")),
        }
    }

    /// Where frame number `frames` starts in the file.
    pub(crate) fn offset(&self, frames: u64) -> u64 {
        frames
            .saturating_mul(self.frame as u64)
            .saturating_add(self.header_len)
    }

    /// Whether this much sound needs a closing byte.
    pub(crate) fn is_odd(&self, frames: u64) -> bool {
        frames % 2 == 1 && self.frame % 2 == 1
    }

    /// The length of a file with this much sound, closing byte included.
    pub(crate) fn end(&self, frames: u64) -> u64 {
        self.offset(frames)
            .saturating_add(u64::from(self.is_odd(frames)))
    }
}

/// What a header says. Believe it only after comparing the bytes with what the
/// codec makes for the same numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Claim {
    pub channels: u16,
    pub rate: u32,
    pub format: TakeFormat,
    pub frames: u64,
}

fn array<const N: usize>(bytes: &[u8], at: usize) -> Option<[u8; N]> {
    bytes.get(at..at.checked_add(N)?)?.try_into().ok()
}

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    array(bytes, at).map(u16::from_le_bytes)
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    array(bytes, at).map(u32::from_le_bytes)
}

pub(crate) fn parse(head: &[u8]) -> Option<Claim> {
    let riff: [u8; 4] = array(head, 0)?;
    let wave: [u8; 4] = array(head, 8)?;
    if !matches!(&riff, b"RIFF" | b"RF64") || &wave != b"WAVE" {
        return None;
    }
    let mut long_size = None;
    let mut shape = None;
    let mut at: usize = 12;
    loop {
        let id: [u8; 4] = array(head, at)?;
        let size = u32_at(head, at + 4)?;
        let body = at + 8;
        match &id {
            b"ds64" => long_size = array(head, body + 8).map(u64::from_le_bytes),
            b"fmt " => {
                let mut tag = u16_at(head, body)?;
                if tag == 0xFFFE {
                    tag = u16_at(head, body + 24)?;
                }
                let format = match (tag, u16_at(head, body + 14)?) {
                    (1, 16) => TakeFormat::I16,
                    (1, 24) => TakeFormat::I24,
                    (3, 32) => TakeFormat::F32,
                    _ => return None,
                };
                let align = u64::from(u16_at(head, body + 12)?);
                shape = Some((
                    u16_at(head, body + 2)?,
                    u32_at(head, body + 4)?,
                    format,
                    align,
                ));
            }
            b"data" => {
                let (channels, rate, format, align) = shape?;
                let bytes = if size == u32::MAX {
                    long_size?
                } else {
                    u64::from(size)
                };
                return Some(Claim {
                    channels,
                    rate,
                    format,
                    frames: bytes.checked_div(align)?,
                });
            }
            _ => {}
        }
        let size = usize::try_from(size).ok()?;
        at = body.checked_add(size)?.checked_add(size % 2)?;
        if at > head.len() {
            return None;
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    #[test]
    fn headers_are_read_back_also_past_four_gigabytes() {
        for format in [TakeFormat::I16, TakeFormat::I24, TakeFormat::F32] {
            for channels in 1..=8 {
                let wav = Wav::new(channels, 48_000, format).expect("a valid shape");
                for frames in [0, 1, 2, 48_000, 600_000_000, 5_000_000_000] {
                    let header = wav.header(frames);
                    assert_eq!(header.len() as u64, wav.header_len);
                    let claim = Claim {
                        channels,
                        rate: 48_000,
                        format,
                        frames,
                    };
                    assert_eq!(parse(&header), Some(claim));
                }
            }
        }
    }

    #[test]
    fn broken_headers_do_not_panic() {
        let wav = Wav::new(2, 48_000, TakeFormat::I24).expect("a valid shape");
        let header = wav.header(1000);
        for at in 0..header.len() {
            let _ = parse(&header[..at]);
            let mut broken = header.clone();
            broken[at] ^= 0xFF;
            let _ = parse(&broken);
        }
    }
}
