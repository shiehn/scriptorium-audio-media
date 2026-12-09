//! The real disk.
#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind};
use std::path::Path;

use crate::storage::{ClaimError, FlushKind, Flushed, Storage, StorageFile};
use crate::sys;

/// The real disk. Feature `fs`, on by default.
#[derive(Clone, Copy, Debug, Default)]
pub struct Disk;

/// An open file on the real disk.
#[derive(Debug)]
pub struct DiskFile(File);

#[cfg(unix)]
mod place {
    //! Unix: `flock`, and a check that the name still leads to the file.
    use super::*;
    use crate::mutant::{Mutant, on};
    use std::os::unix::fs::MetadataExt;

    pub(super) fn options() -> OpenOptions {
        let mut options = OpenOptions::new();
        options.read(true).write(true);
        options
    }

    pub(super) fn is_in_use(_: &io::Error) -> bool {
        false
    }

    /// Locks an open file, then checks that `path` still leads to it. Between
    /// opening and locking, another program may have finished the take.
    pub(super) fn secure(file: &File, path: &Path, without_lock: bool) -> Result<(), ClaimError> {
        match sys::try_lock(file) {
            Err(ClaimError::NoLocks) if without_lock => {}
            other => other?,
        }
        if on(Mutant::NoNameCheck) {
            return Ok(());
        }
        let ours = file.metadata().map_err(ClaimError::Io)?;
        match fs::symlink_metadata(path) {
            Ok(named) if (named.dev(), named.ino()) == (ours.dev(), ours.ino()) => Ok(()),
            Ok(_) => Err(ClaimError::Gone),
            Err(e) if e.kind() == ErrorKind::NotFound => Err(ClaimError::Gone),
            Err(e) => Err(ClaimError::Io(e)),
        }
    }

    pub(super) fn rename(_: &File, from: &Path, to: &Path) -> io::Result<()> {
        let result = match sys::rename_new(from, to) {
            Err(e) if e.kind() == ErrorKind::Unsupported => link(from, to),
            other => other,
        };
        match result {
            // An earlier link worked, but the old name was not removed.
            Err(e) if e.kind() == ErrorKind::AlreadyExists && same(from, to) => {
                fs::remove_file(from)
            }
            other => other,
        }
    }

    fn link(from: &Path, to: &Path) -> io::Result<()> {
        match fs::hard_link(from, to) {
            Ok(()) => fs::remove_file(from),
            Err(e) if e.kind() == ErrorKind::PermissionDenied || sys::is_unsupported(&e) => {
                Err(ErrorKind::Unsupported.into())
            }
            Err(e) => Err(e),
        }
    }

    fn same(a: &Path, b: &Path) -> bool {
        match (fs::symlink_metadata(a), fs::symlink_metadata(b)) {
            (Ok(a), Ok(b)) => (a.dev(), a.ino()) == (b.dev(), b.ino()),
            _ => false,
        }
    }

    pub(super) fn flush_folder(folder: &Path) -> io::Result<()> {
        match sys::flush(&File::open(folder)?, FlushKind::Full) {
            Err(e) if sys::is_unsupported(&e) => Ok(()),
            other => other.map(|_| ()),
        }
    }

    /// Removed while locked, so that a recorder that has just created the file
    /// cannot lock it in between and record into a file without a name.
    pub(super) fn remove(file: File, path: &Path) -> io::Result<()> {
        let result = fs::remove_file(path);
        drop(file);
        result
    }

    pub(super) fn write_at(file: &File, offset: u64, bytes: &[u8]) -> io::Result<usize> {
        std::os::unix::fs::FileExt::write_at(file, bytes, offset)
    }

    pub(super) fn read_at(file: &File, offset: u64, out: &mut [u8]) -> io::Result<usize> {
        std::os::unix::fs::FileExt::read_at(file, out, offset)
    }
}

#[cfg(windows)]
mod place {
    //! Windows: a file opened without sharing is its own lock, from the moment
    //! it is created, and its name cannot change meanwhile.
    use super::*;
    use std::os::windows::fs::{FileExt, OpenOptionsExt};

    const READ_WRITE_DELETE: u32 = 0x8000_0000 | 0x4000_0000 | 0x0001_0000;
    const SHARE_READ: u32 = 1;
    const SHARING_VIOLATION: i32 = 32;
    const LOCK_VIOLATION: i32 = 33;

    pub(super) fn options() -> OpenOptions {
        let mut options = OpenOptions::new();
        options
            .read(true)
            .write(true)
            .access_mode(READ_WRITE_DELETE)
            .share_mode(SHARE_READ);
        options
    }

    pub(super) fn is_in_use(error: &io::Error) -> bool {
        matches!(
            error.raw_os_error(),
            Some(SHARING_VIOLATION | LOCK_VIOLATION)
        )
    }

    pub(super) fn secure(_: &File, _: &Path, _: bool) -> Result<(), ClaimError> {
        Ok(())
    }

    pub(super) fn rename(file: &File, _: &Path, to: &Path) -> io::Result<()> {
        sys::rename_new(file, to)?;
        // There is no documented way to flush a folder. This is the closest.
        // The name has changed, so a failure here must not look like one.
        let _ = file.sync_all();
        Ok(())
    }

    pub(super) fn flush_folder(_: &Path) -> io::Result<()> {
        Ok(())
    }

    /// Only a closed file can be removed. Creating and locking are one step
    /// here, so there is nothing to race with.
    pub(super) fn remove(file: File, path: &Path) -> io::Result<()> {
        drop(file);
        fs::remove_file(path)
    }

    pub(super) fn write_at(file: &File, offset: u64, bytes: &[u8]) -> io::Result<usize> {
        file.seek_write(bytes, offset)
    }

    pub(super) fn read_at(file: &File, offset: u64, out: &mut [u8]) -> io::Result<usize> {
        match file.seek_read(out, offset) {
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => Ok(0),
            other => other,
        }
    }
}

impl Storage for Disk {
    type File = DiskFile;

    fn create(&self, path: &Path) -> io::Result<DiskFile> {
        let file = place::options().create_new(true).open(path)?;
        match place::secure(&file, path, true) {
            Ok(()) => Ok(DiskFile(file)),
            Err(ClaimError::Io(error)) => Err(error),
            Err(_) => Err(ErrorKind::WouldBlock.into()),
        }
    }

    fn claim(&self, path: &Path, without_lock: bool) -> Result<DiskFile, ClaimError> {
        let failed = |error: io::Error| match error.kind() {
            ErrorKind::NotFound => ClaimError::Gone,
            _ if place::is_in_use(&error) => ClaimError::InUse,
            _ => ClaimError::Io(error),
        };
        // Opening something else, such as a pipe, could wait for ever.
        if !fs::symlink_metadata(path).map_err(failed)?.is_file() {
            let error = io::Error::new(ErrorKind::InvalidInput, "not a regular file");
            return Err(ClaimError::Io(error));
        }
        let file = place::options().open(path).map_err(failed)?;
        place::secure(&file, path, without_lock)?;
        Ok(DiskFile(file))
    }

    fn list(&self, folder: &Path) -> io::Result<Vec<OsString>> {
        fs::read_dir(folder)?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect()
    }

    fn open_read(&self, path: &Path) -> io::Result<DiskFile> {
        if !fs::metadata(path)?.is_file() {
            return Err(ErrorKind::InvalidInput.into());
        }
        File::open(path).map(DiskFile)
    }

    fn publish(&self, file: &mut DiskFile, from: &Path, to: &Path) -> io::Result<()> {
        place::rename(&file.0, from, to)
    }

    fn flush_folder(&self, folder: &Path) -> io::Result<()> {
        place::flush_folder(folder)
    }

    fn remove(&self, file: DiskFile, path: &Path) -> io::Result<()> {
        place::remove(file.0, path)
    }

    fn free_space(&self, folder: &Path) -> io::Result<Option<u64>> {
        let here = Path::new(".");
        sys::free_space(if folder.as_os_str().is_empty() {
            here
        } else {
            folder
        })
    }

    fn is_local(&self, folder: &Path) -> io::Result<bool> {
        sys::is_local(folder)
    }
}

impl StorageFile for DiskFile {
    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<usize> {
        place::write_at(&self.0, offset, bytes)
    }

    fn read_at(&mut self, offset: u64, out: &mut [u8]) -> io::Result<usize> {
        place::read_at(&self.0, offset, out)
    }

    fn len(&mut self) -> io::Result<u64> {
        self.0.metadata().map(|m| m.len())
    }

    fn flush(&mut self, kind: FlushKind) -> io::Result<Flushed> {
        sys::flush(&self.0, kind)
    }

    fn reserve(&mut self, end: u64) -> io::Result<bool> {
        sys::reserve(&self.0, end)
    }

    fn set_len(&mut self, len: u64) -> io::Result<()> {
        self.0.set_len(len)
    }
}

#[cfg(all(test, unix, not(loom)))]
mod tests {
    use super::*;
    use crate::mutant::{Mutant, with};

    /// Another program renames the file between our opening and locking it.
    fn claim_after_rename(name: &str) -> Result<(), ClaimError> {
        let folder = std::env::temp_dir();
        let from = folder.join(format!("scriptorium-{}-{name}-a", std::process::id()));
        let to = from.with_extension("b");
        let file = place::options()
            .create_new(true)
            .open(&from)
            .expect("a new file");
        fs::rename(&from, &to).expect("rename");
        let result = place::secure(&file, &from, false);
        fs::remove_file(&to).expect("remove");
        result
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_renamed_file_is_not_claimed() {
        assert!(matches!(claim_after_rename("real"), Err(ClaimError::Gone)));
        let mutant = with(Mutant::NoNameCheck, || claim_after_rename("mutant"));
        assert!(mutant.is_ok(), "the mutant should have been fooled");
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn renaming_never_replaces() {
        let folder = std::env::temp_dir();
        let from = folder.join(format!("scriptorium-{}-from", std::process::id()));
        let to = from.with_extension("to");
        fs::write(&to, b"keep").expect("write");
        let mut file = Disk.create(&from).expect("create");
        match Disk.publish(&mut file, &from, &to) {
            Err(e) => assert!(matches!(
                e.kind(),
                ErrorKind::AlreadyExists | ErrorKind::Unsupported
            )),
            Ok(()) => panic!("replaced a file"),
        }
        assert_eq!(fs::read(&to).expect("read"), b"keep");
        fs::remove_file(&to).expect("remove");
        Disk.remove(file, &from).expect("remove");
    }
}

#[cfg(all(test, windows, not(loom)))]
mod windows_tests {
    //! Windows renames the open file through its handle, so these check that
    //! path on a real disk.
    use super::*;

    fn temp(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("scriptorium-{}-{name}", std::process::id()))
    }

    #[test]
    fn renaming_never_replaces() {
        let from = temp("from");
        let to = temp("to");
        fs::write(&to, b"keep").expect("write");
        let mut file = Disk.create(&from).expect("create");
        match Disk.publish(&mut file, &from, &to) {
            Err(e) => assert_eq!(e.kind(), ErrorKind::AlreadyExists),
            Ok(()) => panic!("replaced a file"),
        }
        assert_eq!(fs::read(&to).expect("read"), b"keep");
        assert!(from.exists(), "the open file kept its name");
        fs::remove_file(&to).expect("remove");
        Disk.remove(file, &from).expect("remove");
    }

    #[test]
    fn an_open_file_is_renamed_and_keeps_its_writes() {
        let from = temp("open-from");
        let to = temp("open-to");
        let mut file = Disk.create(&from).expect("create");
        assert_eq!(file.write_at(0, b"take").expect("write"), 4);
        // While it is open, nobody else may write to it.
        let other = fs::OpenOptions::new().write(true).open(&from);
        assert!(place::is_in_use(&other.expect_err("a second writer")));
        Disk.publish(&mut file, &from, &to).expect("publish");
        assert!(!from.exists() && to.exists());
        assert_eq!(file.write_at(4, b" more").expect("write"), 5);
        Disk.remove(file, &to).expect("remove");
        assert!(!to.exists());
    }
}
