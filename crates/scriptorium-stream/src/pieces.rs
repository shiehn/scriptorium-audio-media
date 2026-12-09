//! Bytes that arrive in pieces, for the web.

use scriptorium_codec::{DecodeError, Source};
use std::fmt;
use std::io::ErrorKind;
use std::ops::Range;

/// A run of bytes that grows at its end.
struct Window {
    start: u64,
    bytes: Vec<u8>,
    /// Bytes before this offset may be dropped to make room.
    keep: u64,
    /// When it was last read. Higher is later.
    used: u64,
}

impl Window {
    fn end(&self) -> u64 {
        self.start + self.bytes.len() as u64
    }
}

/// Bytes that arrive in pieces. A missing byte is "not yet", reported to the
/// codec as `DecodeError::Read(ErrorKind::WouldBlock)`.
///
/// Holds two windows, so the playing place and a prepared one can both load.
/// A header spread over more than two distant parts of a file cannot be read.
pub struct Pieces {
    total: u64,
    size: usize,
    windows: [Window; 2],
    /// The first read that failed since bytes last arrived.
    missing: Option<u64>,
    tick: u64,
}

impl Pieces {
    /// Allocates two windows of `window_bytes` each. Use at least twice the
    /// `read_bytes` given to `FileFrames::open`.
    pub fn new(total_len: u64, window_bytes: usize) -> Self {
        let size = window_bytes.max(1);
        let window = || Window {
            start: 0,
            bytes: Vec::with_capacity(size),
            keep: 0,
            used: 0,
        };
        Self {
            total: total_len,
            size,
            windows: [window(), window()],
            missing: None,
            tick: 0,
        }
    }

    /// The window whose download reaches `offset` within one window length.
    fn reaching(&self, offset: u64) -> Option<usize> {
        let near = |w: &Window| {
            !w.bytes.is_empty() && w.start <= offset && offset < w.end() + self.size as u64
        };
        (0..2)
            .filter(|&i| near(&self.windows[i]))
            .max_by_key(|&i| self.windows[i].end())
    }

    /// What window `i` still has room for.
    fn rest(&self, i: usize) -> Option<Range<u64>> {
        let w = &self.windows[i];
        let range = w.end()..self.total.min(w.keep.saturating_add(self.size as u64));
        (!range.is_empty()).then_some(range)
    }

    fn latest(&self) -> usize {
        usize::from(self.windows[1].used > self.windows[0].used)
    }

    /// The bytes needed next, or `None`. Continues a running download when
    /// the missing byte is less than one window ahead of it.
    pub fn wanted(&self) -> Option<Range<u64>> {
        match self.missing {
            None => self.rest(self.latest()),
            Some(offset) => match self.reaching(offset) {
                Some(i) => self.rest(i),
                None => Some(offset..self.total.min(offset.saturating_add(self.size as u64))),
            },
        }
    }

    /// Adds bytes that continue a window or start at `wanted().start`.
    /// Returns how many were taken. Offer the rest again later.
    pub fn push(&mut self, offset: u64, bytes: &[u8]) -> Result<usize, OutOfOrder> {
        let end = offset.checked_add(bytes.len() as u64);
        if end.is_none_or(|end| end > self.total) {
            return Err(OutOfOrder);
        }
        if bytes.is_empty() {
            return Ok(0);
        }
        let wanted = self.wanted().is_some_and(|r| r.start == offset);
        let continues = |w: &Window| !w.bytes.is_empty() && w.end() == offset;
        let order = [self.latest(), 1 - self.latest()];
        let i = match order.into_iter().find(|&i| continues(&self.windows[i])) {
            Some(i) => i,
            None if wanted => {
                let i = order[1]; // the one not read for longest
                self.tick += 1;
                let w = &mut self.windows[i];
                w.bytes.clear();
                (w.start, w.keep, w.used) = (offset, offset, self.tick);
                i
            }
            None => return Err(OutOfOrder),
        };
        let w = &mut self.windows[i];
        if w.bytes.len() + bytes.len() > self.size {
            let old = w.keep.min(w.end()).saturating_sub(w.start) as usize;
            // Keep one byte, so that the window still counts as running.
            let old = old.min(w.bytes.len().saturating_sub(1));
            w.bytes.drain(..old);
            w.start += old as u64;
        }
        // One spare byte, for the one kept above.
        let n = bytes
            .len()
            .min((self.size + 1).saturating_sub(w.bytes.len()));
        w.bytes.extend_from_slice(&bytes[..n]);
        if n > 0 {
            self.missing = None;
        }
        Ok(n)
    }
}

impl Source for Pieces {
    fn len(&self) -> u64 {
        self.total
    }

    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), DecodeError> {
        let end = match offset.checked_add(buf.len() as u64) {
            Some(end) if end <= self.total => end,
            _ => return Err(DecodeError::UnexpectedEof { offset }),
        };
        if buf.is_empty() {
            return Ok(());
        }
        if buf.len() > self.size {
            return Err(DecodeError::Read(ErrorKind::InvalidInput)); // can never fit
        }
        self.tick += 1;
        if let Some(w) = self
            .windows
            .iter_mut()
            .find(|w| w.start <= offset && end <= w.end())
        {
            let at = (offset - w.start) as usize;
            buf.copy_from_slice(&w.bytes[at..at + buf.len()]);
            // While bytes are missing, do not give up the room made for them.
            w.keep = if self.missing.is_some() {
                w.keep.max(offset)
            } else {
                offset
            };
            w.used = self.tick;
            return Ok(());
        }
        if self.missing.is_none() {
            self.missing = Some(offset);
            if let Some(i) = self.reaching(offset) {
                (self.windows[i].keep, self.windows[i].used) = (offset, self.tick);
            }
        }
        Err(DecodeError::Read(ErrorKind::WouldBlock))
    }
}

/// The bytes neither continue a window nor start where they are wanted, or
/// they run past the end of the file. Nothing changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutOfOrder;

impl fmt::Display for OutOfOrder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("these bytes are not the ones wanted next")
    }
}

impl std::error::Error for OutOfOrder {}
