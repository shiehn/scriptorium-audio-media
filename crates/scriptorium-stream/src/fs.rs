//! Bytes from a file on disk.

use scriptorium_codec::{DecodeError, Source};
use std::fs::File;
use std::io::{self, ErrorKind, Read, Seek, SeekFrom};
use std::path::Path;
use std::time::SystemTime;

/// A file on disk. Checks its length and modification time after each read.
///
/// A change is reported as `DecodeError::Read(ErrorKind::InvalidData)`, which
/// the stream turns into "changed". An edit that keeps both goes unnoticed.
pub struct FsSource {
    file: File,
    len: u64,
    modified: Option<SystemTime>,
}

impl FsSource {
    /// Opens a file for reading.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let file = File::open(path)?;
        let meta = file.metadata()?;
        Ok(Self {
            file,
            len: meta.len(),
            modified: meta.modified().ok(),
        })
    }
}

impl Source for FsSource {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), DecodeError> {
        let mut read = || {
            self.file.seek(SeekFrom::Start(offset))?;
            self.file.read_exact(buf)?;
            self.file.metadata()
        };
        let meta = read().map_err(|e| match e.kind() {
            ErrorKind::UnexpectedEof => DecodeError::UnexpectedEof { offset },
            // These two have a meaning of their own in this crate.
            ErrorKind::WouldBlock | ErrorKind::InvalidData => DecodeError::Read(ErrorKind::Other),
            kind => DecodeError::Read(kind),
        })?;
        if meta.len() != self.len || meta.modified().ok() != self.modified {
            return Err(DecodeError::Read(ErrorKind::InvalidData));
        }
        Ok(())
    }
}
