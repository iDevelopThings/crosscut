//! Directory identity from the 128-bit `FILE_ID_INFO` and the creation time.

use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io;
use std::mem::{MaybeUninit, size_of};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;

use crosscut_contracts::scope::RootIdentity;
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_BASIC_INFO,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_ID_INFO, FILE_INFO_BY_HANDLE_CLASS, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FileBasicInfo, FileIdInfo,
    GetFileInformationByHandle, GetFileInformationByHandleEx,
};

/// What reading an identity found.
pub(crate) enum IdentityRead {
    Directory(RootIdentity),
    Missing,
    NotADirectory,
}

/// Reads the identity of `path` without blocking Git or the user: the handle requests only
/// attribute access and shares read, write and delete.
pub(crate) fn read_identity(path: &Path) -> io::Result<IdentityRead> {
    read_identity_with(path, query_file_id)
}

/// The 128-bit identity query for an open handle: volume serial and file ID.
fn query_file_id(file: &File) -> io::Result<(u64, u128)> {
    let info: FILE_ID_INFO = query(file, FileIdInfo)?;
    Ok((
        info.VolumeSerialNumber,
        u128::from_le_bytes(info.FileId.Identifier),
    ))
}

/// Whether an OS error from the `FileIdInfo` query means the filesystem cannot answer it.
/// Microsoft documents `FileIdInfo` as Windows Server 2012+ and lists no per-filesystem
/// errors (learn.microsoft.com, FILE_ID_INFO and GetFileInformationByHandleEx), so these
/// codes are the conventional "class unsupported" results from FAT/exFAT/redirectors.
fn is_unsupported_query(code: i32) -> bool {
    const ERROR_INVALID_FUNCTION: i32 = 1;
    const ERROR_NOT_SUPPORTED: i32 = 50;
    const ERROR_INVALID_PARAMETER: i32 = 87;
    matches!(
        code,
        ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED | ERROR_INVALID_PARAMETER
    )
}

/// `read_identity` with the 128-bit query injected so tests can exercise the fallback.
fn read_identity_with(
    path: &Path,
    id_query: impl Fn(&File) -> io::Result<(u64, u128)>,
) -> io::Result<IdentityRead> {
    let file = match OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        // Required to open a directory handle at all.
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(IdentityRead::Missing),
        Err(error) => return Err(error),
    };

    let basic: FILE_BASIC_INFO = query(&file, FileBasicInfo)?;
    if basic.FileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
        return Ok(IdentityRead::NotADirectory);
    }
    let created_ticks = u64::try_from(basic.CreationTime).unwrap_or(0);

    let (volume_serial, file_id) = match id_query(&file) {
        Ok(ids) => ids,
        // Only a filesystem without stable 128-bit IDs may use the legacy form. Any other
        // failure is transient: report it so the caller leaves the stored record alone.
        Err(error) if error.raw_os_error().is_some_and(is_unsupported_query) => {
            (legacy_volume_serial(&file)?, 0)
        }
        Err(error) => return Err(error),
    };

    Ok(IdentityRead::Directory(RootIdentity {
        volume_serial,
        file_id,
        created_ticks,
    }))
}

/// Queries one fixed-size information class from an open handle.
pub(crate) fn query<T: Copy>(file: &File, class: FILE_INFO_BY_HANDLE_CLASS) -> io::Result<T> {
    let mut value = MaybeUninit::<T>::uninit();
    let size = u32::try_from(size_of::<T>()).map_err(io::Error::other)?;
    // SAFETY: the handle is open for the lifetime of `file`; the buffer is exactly `size`
    // bytes of writable memory. Callers pair each class with its documented struct, and the
    // value is read only after the call reports success, which means it was fully written.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            class,
            value.as_mut_ptr().cast::<c_void>(),
            size,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: success above means the struct was written.
    Ok(unsafe { value.assume_init() })
}

fn legacy_volume_serial(file: &File) -> io::Result<u64> {
    let mut info = MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // SAFETY: valid open handle and a correctly sized, writable output struct; read only on success.
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: success means the struct was written.
    Ok(u64::from(
        unsafe { info.assume_init() }.dwVolumeSerialNumber,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("crosscut-identity-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn failing(code: i32) -> impl Fn(&File) -> io::Result<(u64, u128)> {
        move |_| Err(io::Error::from_raw_os_error(code))
    }

    fn directory(read: IdentityRead) -> RootIdentity {
        match read {
            IdentityRead::Directory(identity) => identity,
            _ => panic!("expected a directory identity"),
        }
    }

    #[test]
    fn classifier_accepts_exactly_the_unsupported_codes() {
        for code in [1, 50, 87] {
            assert!(is_unsupported_query(code), "{code} should be unsupported");
        }
        // ACCESS_DENIED, SHARING_VIOLATION, NETNAME_DELETED, plus neighbours and zero.
        for code in [0, 2, 3, 5, 32, 64, 86, 88, 1117] {
            assert!(
                !is_unsupported_query(code),
                "{code} must not be unsupported"
            );
        }
    }

    #[test]
    fn transient_query_failure_is_an_error_not_a_legacy_identity() {
        let dir = scratch("transient");
        for code in [5, 32, 64] {
            let result = read_identity_with(&dir, failing(code));
            let error = result.err().expect("transient failure must be an error");
            assert_eq!(error.raw_os_error(), Some(code));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unsupported_query_uses_a_stable_distinct_legacy_identity() {
        let a = scratch("legacy-a");
        std::thread::sleep(std::time::Duration::from_millis(50));
        let b = scratch("legacy-b");
        for code in [1, 50, 87] {
            let first = directory(read_identity_with(&a, failing(code)).unwrap());
            let second = directory(read_identity_with(&a, failing(code)).unwrap());
            assert_eq!(first, second);
            assert_eq!(first.file_id, 0);
            let other = directory(read_identity_with(&b, failing(code)).unwrap());
            assert_ne!(first, other, "creation time or volume must differ");
        }
        let _ = std::fs::remove_dir_all(&a);
        let _ = std::fs::remove_dir_all(&b);
    }

    #[test]
    fn real_directory_has_a_128_bit_identity() {
        let dir = scratch("real");
        let first = directory(read_identity(&dir).unwrap());
        let second = directory(read_identity(&dir).unwrap());
        assert_eq!(first, second);
        assert_ne!(first.file_id, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
