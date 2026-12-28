//! Windows mutations of the exact revalidated source handle, never a
//! pathname-only MoveFile/remove_tree fallback. FileRenameInfo uses a
//! simple target leaf relative to the held destination directory handle.
//! https://learn.microsoft.com/windows/win32/api/winbase/ns-winbase-file_rename_info
use std::{
    ffi::OsStr,
    fs::{File, OpenOptions},
    io,
    mem::{align_of, offset_of, size_of},
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::Path,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_READ_ATTRIBUTES, FILE_RENAME_INFO, FILE_RENAME_INFO_0, FILE_SHARE_READ,
    FileDispositionInfo, FileRenameInfo, SetFileInformationByHandle,
};

/// The caller must compare this *actual* handle's type/reparse status and
/// identity to the recorded object before using either operation below.
pub(super) fn open_delete(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(DELETE | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

pub(super) fn delete(handle: &File) -> io::Result<()> {
    let info = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: Owned live file handle; valid fixed-size info for call.
    let ok = unsafe {
        SetFileInformationByHandle(
            handle.as_raw_handle(),
            FileDispositionInfo,
            (&raw const info).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub(super) fn rename_no_replace(
    source: &File,
    target_parent: &File,
    leaf: &OsStr,
) -> io::Result<()> {
    let name: Vec<u16> = leaf.encode_wide().collect();
    if name.is_empty()
        || name.iter().any(|&ch| {
            ch == 0 || ch == u16::from(b'/') || ch == u16::from(b'\\') || ch == u16::from(b':')
        })
    {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    let name_bytes = name
        .len()
        .checked_mul(size_of::<u16>())
        .ok_or(io::ErrorKind::InvalidInput)?;
    let offset = offset_of!(FILE_RENAME_INFO, FileName);
    let bytes = offset
        .checked_add(name_bytes)
        .and_then(|n| n.checked_add(size_of::<u16>()))
        .ok_or(io::ErrorKind::InvalidInput)?
        .max(size_of::<FILE_RENAME_INFO>());
    let buffer_len = u32::try_from(bytes).map_err(|_| io::ErrorKind::InvalidInput)?;
    let name_len = u32::try_from(name_bytes).map_err(|_| io::ErrorKind::InvalidInput)?;
    // Allocation aligned for the native variable-length structure; zeroing
    // supplies a terminating NUL without including it in FileNameLength.
    const _: () = assert!(align_of::<usize>() >= align_of::<FILE_RENAME_INFO>());
    let mut buffer = vec![0usize; bytes.div_ceil(size_of::<usize>())];
    let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    // SAFETY: Buffer alignment/size computed above; writes cover the complete
    // header and UTF16 filename, both handles live through call. Source was
    // opened for DELETE and compared by caller. ReplaceIfExists is FALSE;
    // a filesystem that rejects this operation fails closed.
    let ok = unsafe {
        (*info).Anonymous = FILE_RENAME_INFO_0 {
            ReplaceIfExists: false,
        };
        (*info).RootDirectory = target_parent.as_raw_handle();
        (*info).FileNameLength = name_len;
        let filename = info.cast::<u8>().add(offset).cast::<u16>();
        std::ptr::copy_nonoverlapping(name.as_ptr(), filename, name.len());
        SetFileInformationByHandle(
            source.as_raw_handle(),
            FileRenameInfo,
            info.cast(),
            buffer_len,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
