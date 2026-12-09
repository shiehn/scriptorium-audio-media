//! System calls that the standard library does not offer. This is the only
//! module with `unsafe`.

use std::fs::File;
use std::io;
#[cfg(unix)]
use std::io::ErrorKind;
use std::path::Path;

use crate::storage::{FlushKind, Flushed};

#[cfg(unix)]
pub(crate) use unix::*;
#[cfg(windows)]
pub(crate) use windows::*;

#[cfg(unix)]
mod unix {
    use super::*;
    use crate::storage::ClaimError;
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    use std::ffi::CString;
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    use std::os::unix::ffi::OsStrExt;

    /// The file system or the system does not know this operation.
    pub(crate) fn is_unsupported(error: &io::Error) -> bool {
        error.kind() == ErrorKind::Unsupported
            || error.raw_os_error().is_some_and(|code| {
                code == libc::ENOSYS
                    || code == libc::ENOTSUP
                    || code == libc::EOPNOTSUPP
                    || code == libc::EINVAL
                    || code == libc::ENOTTY
            })
    }

    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    fn c_path(path: &Path) -> io::Result<CString> {
        Ok(CString::new(path.as_os_str().as_bytes())?)
    }

    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    fn check(result: i64) -> io::Result<()> {
        if result == -1 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn lock_error(error: io::Error) -> ClaimError {
        if is_unsupported(&error) || error.raw_os_error() == Some(libc::ENOLCK) {
            ClaimError::NoLocks
        } else {
            ClaimError::Io(error)
        }
    }

    #[cfg(not(target_os = "android"))]
    pub(crate) fn try_lock(file: &File) -> Result<(), ClaimError> {
        match file.try_lock() {
            Ok(()) => Ok(()),
            Err(std::fs::TryLockError::WouldBlock) => Err(ClaimError::InUse),
            Err(std::fs::TryLockError::Error(error)) => Err(lock_error(error)),
        }
    }

    /// The standard library may not support locks on Android.
    #[cfg(target_os = "android")]
    pub(crate) fn try_lock(file: &File) -> Result<(), ClaimError> {
        use std::os::fd::AsRawFd;
        // SAFETY: the descriptor is open for as long as `file` is borrowed,
        // and `flock` touches no memory of ours.
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        match check(i64::from(result)) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::WouldBlock => Err(ClaimError::InUse),
            Err(e) => Err(lock_error(e)),
        }
    }

    #[cfg(not(target_vendor = "apple"))]
    pub(crate) fn flush(file: &File, _: FlushKind) -> io::Result<Flushed> {
        file.sync_data().map(|()| Flushed::AsAsked)
    }

    /// `sync_data` is `F_FULLFSYNC` here.
    #[cfg(target_vendor = "apple")]
    pub(crate) fn flush(file: &File, kind: FlushKind) -> io::Result<Flushed> {
        use std::os::fd::AsRawFd;
        if kind == FlushKind::Barrier {
            // SAFETY: the descriptor is open for as long as `file` is
            // borrowed, and this command takes no pointer.
            let result = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_BARRIERFSYNC) };
            match check(i64::from(result)) {
                Ok(()) => return Ok(Flushed::AsAsked),
                Err(e) if is_unsupported(&e) => {}
                Err(e) => return Err(e),
            }
        }
        match file.sync_data() {
            Ok(()) => Ok(Flushed::AsAsked),
            Err(e) if is_unsupported(&e) => {
                // SAFETY: the descriptor is open for as long as `file` is
                // borrowed, and `fsync` touches no memory of ours.
                check(i64::from(unsafe { libc::fsync(file.as_raw_fd()) }))?;
                Ok(Flushed::Weaker)
            }
            Err(e) => Err(e),
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn reserve(file: &File, end: u64) -> io::Result<bool> {
        use std::os::fd::AsRawFd;
        let Ok(end) = libc::off_t::try_from(end) else {
            return Ok(false);
        };
        // SAFETY: the descriptor is open for as long as `file` is borrowed,
        // and `fallocate` touches no memory of ours.
        let result =
            unsafe { libc::fallocate(file.as_raw_fd(), libc::FALLOC_FL_KEEP_SIZE, 0, end) };
        match check(i64::from(result)) {
            Ok(()) => Ok(true),
            Err(e) if is_unsupported(&e) => Ok(false),
            Err(e) => Err(e),
        }
    }

    #[cfg(target_vendor = "apple")]
    pub(crate) fn reserve(file: &File, end: u64) -> io::Result<bool> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::MetadataExt;
        let held = file.metadata()?.blocks() * 512;
        let Some(more) = end.checked_sub(held).filter(|more| *more > 0) else {
            return Ok(true);
        };
        let Ok(more) = libc::off_t::try_from(more) else {
            return Ok(false);
        };
        let mut request = libc::fstore_t {
            fst_flags: libc::F_ALLOCATEALL,
            fst_posmode: libc::F_PEOFPOSMODE,
            fst_offset: 0,
            fst_length: more,
            fst_bytesalloc: 0,
        };
        // SAFETY: the descriptor is open for as long as `file` is borrowed.
        // `F_PREALLOCATE` takes a pointer to an `fstore_t`, and `request` is
        // one, alive and not otherwise used during the call.
        let result =
            unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PREALLOCATE, &raw mut request) };
        match check(i64::from(result)) {
            Ok(()) => Ok(true),
            Err(e) if is_unsupported(&e) => Ok(false),
            Err(e) => Err(e),
        }
    }

    #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
    pub(crate) fn reserve(_: &File, _: u64) -> io::Result<bool> {
        Ok(false)
    }

    /// Turns "this kernel or file system cannot do it" into `Unsupported`.
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    fn rename_result(result: i64) -> io::Result<()> {
        check(result).map_err(|e| {
            // Some sandboxes answer EPERM to a call they do not know.
            if is_unsupported(&e) || e.raw_os_error() == Some(libc::EPERM) {
                ErrorKind::Unsupported.into()
            } else {
                e
            }
        })
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    const RENAME_NOREPLACE: libc::c_uint = 1;

    #[cfg(target_os = "linux")]
    pub(crate) fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
        let (from, to) = (c_path(from)?, c_path(to)?);
        // SAFETY: the arguments have the types of `renameat2(2)`, and both
        // strings end in NUL and outlive the call.
        let result = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                RENAME_NOREPLACE,
            )
        };
        #[allow(clippy::useless_conversion)] // 32-bit systems return 32 bits
        rename_result(i64::from(result))
    }

    /// Older versions of Android kill a process for an unknown system call, so
    /// this only uses `renameat2` if the C library has it.
    #[cfg(target_os = "android")]
    pub(crate) fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
        use libc::{c_char, c_int, c_uint, c_void};
        type Rename =
            unsafe extern "C" fn(c_int, *const c_char, c_int, *const c_char, c_uint) -> c_int;
        // SAFETY: the name ends in NUL; `dlsym` only looks it up.
        let found = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"renameat2".as_ptr()) };
        if found.is_null() {
            return Err(ErrorKind::Unsupported.into());
        }
        // SAFETY: the symbol is bionic's `renameat2`, which has this
        // signature, and the C library is never unloaded.
        let rename = unsafe { std::mem::transmute::<*mut c_void, Rename>(found) };
        let (from, to) = (c_path(from)?, c_path(to)?);
        // SAFETY: both strings end in NUL and outlive the call.
        let result = unsafe {
            rename(
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                RENAME_NOREPLACE,
            )
        };
        #[allow(clippy::useless_conversion)] // 32-bit systems return 32 bits
        rename_result(i64::from(result))
    }

    #[cfg(target_vendor = "apple")]
    pub(crate) fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
        let (from, to) = (c_path(from)?, c_path(to)?);
        // SAFETY: both strings end in NUL and outlive the call.
        let result = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
        #[allow(clippy::useless_conversion)] // 32-bit systems return 32 bits
        rename_result(i64::from(result))
    }

    #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
    pub(crate) fn rename_new(_: &Path, _: &Path) -> io::Result<()> {
        Err(ErrorKind::Unsupported.into())
    }

    // The field types differ between systems.
    #[allow(clippy::unnecessary_cast)]
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    pub(crate) fn free_space(folder: &Path) -> io::Result<Option<u64>> {
        let folder = c_path(folder)?;
        let mut info = std::mem::MaybeUninit::<libc::statvfs>::zeroed();
        // SAFETY: the string ends in NUL, and `info` has room for the result.
        check(i64::from(unsafe {
            libc::statvfs(folder.as_ptr(), info.as_mut_ptr())
        }))?;
        // SAFETY: the call succeeded, so it filled `info`; it also started as
        // zeros, which are valid for this plain struct.
        let info = unsafe { info.assume_init() };
        Ok(Some(
            (info.f_bavail as u64).saturating_mul(info.f_frsize as u64),
        ))
    }

    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    fn statfs(folder: &Path) -> io::Result<libc::statfs> {
        let folder = c_path(folder)?;
        let mut info = std::mem::MaybeUninit::<libc::statfs>::zeroed();
        // SAFETY: the string ends in NUL, and `info` has room for the result.
        check(i64::from(unsafe {
            libc::statfs(folder.as_ptr(), info.as_mut_ptr())
        }))?;
        // SAFETY: the call succeeded, so it filled `info`; it also started as
        // zeros, which are valid for this plain struct.
        Ok(unsafe { info.assume_init() })
    }

    /// Only file systems known to be local count as local.
    #[allow(clippy::unnecessary_cast)]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(crate) fn is_local(folder: &Path) -> io::Result<bool> {
        const FUSE: u32 = 0x6573_5546;
        const LOCAL: [u32; 20] = [
            0x0000_EF53, // ext2, ext3, ext4
            0x5846_5342, // XFS
            0x9123_683E, // Btrfs
            0xF2F5_2010, // F2FS
            0x2FC1_2FC1, // ZFS
            0xCA45_1A4E, // bcachefs
            0x3153_464A, // JFS
            0x5265_4973, // ReiserFS
            0x0000_3434, // NILFS
            0x0102_1994, // tmpfs
            0x8584_58F6, // ramfs
            0x794C_7630, // overlayfs
            0x0000_F15F, // eCryptfs
            0x0000_4D44, // FAT
            0x2011_BAB0, // exFAT
            0x7366_746E, // NTFS3
            0x5346_544E, // NTFS
            0x0000_482B, // HFS+
            0x0000_4244, // HFS
            0x5DCA_2DF5, // sdcardfs
        ];
        let kind = statfs(folder)?.f_type as u32;
        // Android's shared storage is FUSE, and local.
        Ok(LOCAL.contains(&kind) || (cfg!(target_os = "android") && kind == FUSE))
    }

    #[allow(clippy::unnecessary_cast)]
    #[cfg(target_vendor = "apple")]
    pub(crate) fn is_local(folder: &Path) -> io::Result<bool> {
        Ok(statfs(folder)?.f_flags as u32 & libc::MNT_LOCAL as u32 != 0)
    }

    #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
    pub(crate) fn free_space(_: &Path) -> io::Result<Option<u64>> {
        Ok(None)
    }

    #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
    pub(crate) fn is_local(_: &Path) -> io::Result<bool> {
        Ok(false)
    }
}

#[cfg(windows)]
mod windows {
    use super::*;
    use std::io::ErrorKind;
    use std::mem::{offset_of, size_of};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::ptr::null_mut;

    use windows_sys::Win32::Foundation::{
        ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS, ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER,
        ERROR_NOT_SUPPORTED,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ALLOCATION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_REMOTE_PROTOCOL_INFO,
        FILE_RENAME_INFO, FileAllocationInfo, FileRemoteProtocolInfo, FileRenameInfo,
        GetDiskFreeSpaceExW, GetFileInformationByHandleEx, SetFileInformationByHandle,
    };

    fn code(error: &io::Error) -> u32 {
        error.raw_os_error().map_or(0, i32::cast_unsigned)
    }

    fn is_unsupported(error: &io::Error) -> bool {
        matches!(
            code(error),
            ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED | ERROR_INVALID_PARAMETER
        )
    }

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain([0]).collect()
    }

    /// `FlushFileBuffers`.
    pub(crate) fn flush(file: &File, _: FlushKind) -> io::Result<Flushed> {
        file.sync_data().map(|()| Flushed::AsAsked)
    }

    pub(crate) fn reserve(file: &File, end: u64) -> io::Result<bool> {
        // Less than the length would shorten the file.
        if end <= file.metadata()?.len() {
            return Ok(true);
        }
        let Ok(size) = i64::try_from(end) else {
            return Ok(false);
        };
        let info = FILE_ALLOCATION_INFO {
            AllocationSize: size,
        };
        // SAFETY: the handle is open for as long as `file` is borrowed. This
        // class takes a `FILE_ALLOCATION_INFO`; the pointer and the size
        // describe `info`, which outlives the call.
        let ok = unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle(),
                FileAllocationInfo,
                (&raw const info).cast(),
                size_of::<FILE_ALLOCATION_INFO>() as u32,
            )
        };
        if ok != 0 {
            return Ok(true);
        }
        match io::Error::last_os_error() {
            e if is_unsupported(&e) => Ok(false),
            e => Err(e),
        }
    }

    /// Renames an open file. The zeros in the request mean "do not replace".
    pub(crate) fn rename_new(file: &File, to: &Path) -> io::Result<()> {
        let name = wide(&std::path::absolute(to)?);
        let name_at = offset_of!(FILE_RENAME_INFO, FileName);
        let size = (name_at + name.len() * 2).max(size_of::<FILE_RENAME_INFO>());
        let (Ok(size), Ok(name_bytes)) = (u32::try_from(size), u32::try_from(name.len() * 2 - 2))
        else {
            return Err(ErrorKind::InvalidInput.into());
        };
        // `u64` gives the alignment that the struct needs.
        let mut buffer = vec![0_u64; (size as usize).div_ceil(8)];
        let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
        // SAFETY: `buffer` is aligned for the struct, and at least `size`
        // bytes long, which covers its fixed part and the name with its NUL.
        // The name is copied from a separate allocation. All pointers come
        // from `buffer`, so writing past `FileName`'s one declared element
        // stays inside the allocation.
        unsafe {
            (&raw mut (*info).FileNameLength).write(name_bytes);
            let place = info.cast::<u8>().add(name_at).cast::<u16>();
            std::ptr::copy_nonoverlapping(name.as_ptr(), place, name.len());
        }
        // SAFETY: the handle is open for as long as `file` is borrowed. This
        // class takes a `FILE_RENAME_INFO` followed by the name, which is what
        // the first `size` bytes of `buffer` hold.
        let ok = unsafe {
            SetFileInformationByHandle(file.as_raw_handle(), FileRenameInfo, info.cast(), size)
        };
        if ok != 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        Err(match code(&error) {
            ERROR_ALREADY_EXISTS | ERROR_FILE_EXISTS => ErrorKind::AlreadyExists.into(),
            _ if is_unsupported(&error) => ErrorKind::Unsupported.into(),
            _ => error,
        })
    }

    pub(crate) fn free_space(folder: &Path) -> io::Result<Option<u64>> {
        let folder = wide(folder);
        let mut free = 0_u64;
        // SAFETY: the string ends in NUL, `free` is a valid place for the
        // result, and the two null pointers are allowed.
        let ok =
            unsafe { GetDiskFreeSpaceExW(folder.as_ptr(), &raw mut free, null_mut(), null_mut()) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Some(free))
    }

    /// The query works on network files and is an invalid parameter on local
    /// ones. Any other answer counts as "not local", so the user is asked.
    pub(crate) fn is_local(folder: &Path) -> io::Result<bool> {
        let folder = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(folder)?;
        let mut info = std::mem::MaybeUninit::<FILE_REMOTE_PROTOCOL_INFO>::zeroed();
        // SAFETY: the handle is open until the end of this function, and the
        // pointer and the size describe `info`, which is never read.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                folder.as_raw_handle(),
                FileRemoteProtocolInfo,
                info.as_mut_ptr().cast(),
                size_of::<FILE_REMOTE_PROTOCOL_INFO>() as u32,
            )
        };
        Ok(ok == 0 && code(&io::Error::last_os_error()) == ERROR_INVALID_PARAMETER)
    }
}
