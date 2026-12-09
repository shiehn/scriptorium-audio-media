//! Samples from a WAV or AIFF file.

use crate::place::clip;
use crate::source::{Frames, Info, StreamError};
use scriptorium_codec::{Header, Source, decode_frames, parse_header};

/// A read size that suits most disks.
pub const DEFAULT_READ_BYTES: usize = 64 * 1024;

/// A WAV or AIFF file, over any `scriptorium_codec::Source`.
///
/// Keeps the last read in memory, so a short loop does not go back to the disk.
pub struct FileFrames<B: Source> {
    bytes: B,
    header: Header,
    info: Info,
    /// Frames per read.
    chunk: usize,
    raw: Vec<u8>,
    /// `raw` holds `kept` frames from frame `first` on.
    first: u64,
    kept: usize,
}

impl<B: Source> FileFrames<B> {
    /// Reads the header. `max_channels` is 1 to 8: the first ones are kept.
    /// `read_bytes` is the size of each read, at least one frame.
    /// On error the source is given back, so "not yet" can be tried again.
    pub fn open(
        mut bytes: B,
        max_channels: usize,
        read_bytes: usize,
    ) -> Result<Self, (B, StreamError)> {
        let header = match parse_header(&mut bytes) {
            Ok(header) => header,
            Err(e) => return Err((bytes, e.into())),
        };
        let size = header.format.frame_bytes();
        let end = header.frames.checked_mul(size as u64);
        let problem = if !(1..=8).contains(&max_channels) {
            Some("max_channels must be 1 to 8")
        } else if size == 0 || header.format.channels == 0 {
            Some("the file has no channels")
        } else if read_bytes < size {
            Some("read_bytes is smaller than one frame")
        } else if end
            .and_then(|e| e.checked_add(header.data_offset))
            .is_none()
        {
            Some("the file is too long")
        } else {
            None
        };
        if let Some(problem) = problem {
            return Err((bytes, StreamError::Invalid(problem)));
        }
        let info = Info {
            channels: usize::from(header.format.channels).min(max_channels),
            sample_rate: header.format.sample_rate,
            frames: header.frames,
        };
        let chunk = read_bytes / size;
        Ok(Self {
            bytes,
            header,
            info,
            chunk,
            raw: vec![0; chunk * size],
            first: 0,
            kept: 0,
        })
    }

    /// The file's header.
    pub fn header(&self) -> &Header {
        &self.header
    }

    /// The byte source, for example to add pieces that have arrived.
    pub fn bytes_mut(&mut self) -> &mut B {
        &mut self.bytes
    }
}

impl<B: Source> Frames for FileFrames<B> {
    fn info(&self) -> Info {
        self.info
    }

    fn preferred(&self) -> usize {
        self.chunk
    }

    fn read(&mut self, frame: u64, outs: &mut [&mut [f32]]) -> Result<(), StreamError> {
        let size = self.header.format.frame_bytes();
        let want = outs.iter().map(|o| o.len()).min().unwrap_or(0);
        if frame
            .checked_add(want as u64)
            .is_none_or(|end| end > self.info.frames)
        {
            return Err(StreamError::Invalid("read beyond the end"));
        }
        let mut done = 0;
        while done < want {
            let now = frame + done as u64;
            if now < self.first || now >= self.first + self.kept as u64 {
                self.kept = 0; // stays so if the read fails
                let n = clip(self.info.frames - now, self.chunk);
                let offset = self.header.data_offset + now * size as u64;
                self.bytes
                    .read_exact_at(offset, &mut self.raw[..n * size])?;
                (self.first, self.kept) = (now, n);
            }
            let skip = (now - self.first) as usize;
            let n = (self.kept - skip).min(want - done);
            let mut parts: [&mut [f32]; 8] = Default::default();
            let used = outs.len().min(8);
            for (part, out) in parts.iter_mut().zip(outs.iter_mut()) {
                *part = &mut out[done..done + n];
            }
            let raw = &self.raw[skip * size..(skip + n) * size];
            let _ = decode_frames(&self.header.format, raw, &mut parts[..used]);
            done += n;
        }
        Ok(())
    }
}
