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

    let (volume_serial, file_id) = match query::<FILE_ID_INFO>(&file, FileIdInfo) {
        Ok(info) => (
            info.VolumeSerialNumber,
            u128::from_le_bytes(info.FileId.Identifier),
        ),
        // The filesystem has no stable 128-bit ID. Keep the volume and creation time.
        Err(_) => (legacy_volume_serial(&file)?, 0),
    };

    Ok(IdentityRead::Directory(RootIdentity {
        volume_serial,
        file_id,
        created_ticks,
    }))
}

/// Queries one fixed-size information class from an open handle.
fn query<T: Copy>(file: &File, class: FILE_INFO_BY_HANDLE_CLASS) -> io::Result<T> {
    let mut value = MaybeUninit::<T>::uninit();
    let size = u32::try_from(size_of::<T>()).expect("information struct fits in u32");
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
