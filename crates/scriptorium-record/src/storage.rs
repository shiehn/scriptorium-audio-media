//! The small traits between the recorder and a disk.
#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::fmt;
use std::io::{self, ErrorKind};
use std::path::Path;

/// A place for files. [`Disk`](crate::Disk) is the real one.
///
/// The crash promises hold only if an implementation keeps to what is written
/// here.
pub trait Storage {
    /// An open file. Dropping it closes it and gives up its lock.
    type File: StorageFile;

    /// Creates and locks a file, open for reading and writing. Fails with
    /// `AlreadyExists` if the name exists, and with `WouldBlock` if someone
    /// else locked or removed the new file first. Where there are no locks,
    /// the file is created without one.
    fn create(&self, path: &Path) -> io::Result<Self::File>;

    /// Opens and locks an existing regular file without waiting, then checks
    /// that `path` still leads to it. With `without_lock`, a system that has
    /// no locks opens it anyway instead of failing with
    /// [`ClaimError::NoLocks`].
    fn claim(&self, path: &Path, without_lock: bool) -> Result<Self::File, ClaimError>;

    /// The names in a folder, without those in its subfolders.
    fn list(&self, folder: &Path) -> io::Result<Vec<OsString>>;

    /// Opens for reading only, without a lock.
    fn open_read(&self, path: &Path) -> io::Result<Self::File>;

    /// Renames in one step while `file` stays locked. Fails with
    /// `AlreadyExists` rather than replace anything, and with `Unsupported` if
    /// there is no safe way. If `to` is already another name for this same
    /// file, it removes `from` and succeeds.
    fn publish(&self, file: &mut Self::File, from: &Path, to: &Path) -> io::Result<()>;

    /// Makes names durable, as far as the system can.
    fn flush_folder(&self, folder: &Path) -> io::Result<()>;

    /// Removes a claimed file. Its lock is held until the name is gone, unless
    /// the system only allows removing closed files.
    fn remove(&self, file: Self::File, path: &Path) -> io::Result<()>;

    /// Free bytes for this user. `None` if unknown.
    fn free_space(&self, folder: &Path) -> io::Result<Option<u64>>;

    /// Whether locks here are seen by everyone who can reach the folder. False
    /// on network drives, and when in doubt.
    fn is_local(&self, folder: &Path) -> io::Result<bool>;
}

/// An open file of a [`Storage`].
#[allow(clippy::len_without_is_empty)]
pub trait StorageFile {
    /// May write less than asked, like `Write::write`.
    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<usize>;

    /// May read less than asked; zero means the end.
    fn read_at(&mut self, offset: u64, out: &mut [u8]) -> io::Result<usize>;

    /// The file's length in bytes.
    fn len(&mut self) -> io::Result<u64>;

    /// After `Ok`, earlier writes are stored ([`FlushKind::Full`]), or will be
    /// stored before any later write ([`FlushKind::Barrier`]).
    fn flush(&mut self, kind: FlushKind) -> io::Result<Flushed>;

    /// Reserves space up to `end` without changing the length. `Ok(false)` if
    /// not supported.
    fn reserve(&mut self, end: u64) -> io::Result<bool>;

    /// Sets the length and gives back any reserve beyond it.
    fn set_len(&mut self, len: u64) -> io::Result<()>;
}

/// How strong a flush must be. More kinds may come, such as one for a group of
/// files; treat an unknown one as `Full`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FlushKind {
    /// Stored for good.
    Full,
    /// Stored before anything written later.
    Barrier,
}

/// How strong a flush was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flushed {
    /// At least as strong as asked.
    AsAsked,
    /// The volume only offers something weaker.
    Weaker,
}

/// Why a file could not be claimed.
#[derive(Debug)]
pub enum ClaimError {
    /// Someone else holds its lock.
    InUse,
    /// The name no longer leads to it.
    Gone,
    /// There are no locks here.
    NoLocks,
    /// Anything else.
    Io(io::Error),
}

impl fmt::Display for ClaimError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InUse => f.write_str("the file is in use"),
            Self::Gone => f.write_str("the file is gone"),
            Self::NoLocks => f.write_str("this disk has no file locks"),
            Self::Io(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for ClaimError {}

impl From<ClaimError> for io::Error {
    fn from(error: ClaimError) -> Self {
        let kind = match error {
            ClaimError::Io(error) => return error,
            ClaimError::InUse => ErrorKind::WouldBlock,
            ClaimError::Gone => ErrorKind::NotFound,
            ClaimError::NoLocks => ErrorKind::Unsupported,
        };
        Self::new(kind, error)
    }
}

/// Writes everything, or says how many bytes landed before the error.
pub(crate) fn write_all<F: StorageFile>(
    file: &mut F,
    offset: u64,
    bytes: &[u8],
) -> Result<(), (usize, io::Error)> {
    let mut done = 0;
    while done < bytes.len() {
        match file.write_at(offset + done as u64, &bytes[done..]) {
            Ok(0) => return Err((done, ErrorKind::StorageFull.into())),
            Ok(n) => done += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err((done, e)),
        }
    }
    Ok(())
}

/// Reads `len` bytes, or fewer at the end of the file.
pub(crate) fn read_up_to<F: StorageFile>(
    file: &mut F,
    offset: u64,
    len: usize,
) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; len];
    let mut done = 0;
    while done < len {
        match file.read_at(offset + done as u64, &mut bytes[done..]) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    bytes.truncate(done);
    Ok(bytes)
}

pub(crate) fn is_full(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::StorageFull | ErrorKind::QuotaExceeded | ErrorKind::FileTooLarge
    )
}
