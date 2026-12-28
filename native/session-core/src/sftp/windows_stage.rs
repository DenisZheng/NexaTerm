//! Windows mutations of the exact revalidated source handle, never a
//! pathname-only MoveFile/remove_tree fallback. Native FileRenameInformation
//! uses a simple target leaf relative to the held destination directory handle.
//! The previous Win32 FileRenameInfo non-NULL RootDirectory route failed
//! on actual Windows CI. Keep the exact directory
//! handle with the documented user-mode NtSetInformationFile instead.
//! https://learn.microsoft.com/windows-hardware/drivers/ddi/ntifs/nf-ntifs-ntsetinformationfile
//! https://learn.microsoft.com/windows-hardware/drivers/ddi/ntifs/ns-ntifs-_file_rename_information
use std::{
    ffi::OsStr,
    fs::{File, OpenOptions},
    io,
    mem::{align_of, offset_of, size_of},
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::Path,
};
use windows_sys::{
    Wdk::Storage::FileSystem::{
        FILE_RENAME_INFORMATION, FILE_RENAME_INFORMATION_0, FileRenameInformation,
        NtSetInformationFile,
    },
    Win32::{
        Foundation::{RtlNtStatusToDosError, STATUS_SUCCESS},
        Storage::FileSystem::{
            DELETE, FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS,
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_READ,
            FileDispositionInfo, SYNCHRONIZE, SetFileInformationByHandle,
        },
        System::IO::IO_STATUS_BLOCK,
    },
};

/// The caller must compare this *actual* handle's type/reparse status and
/// identity to the recorded object before using either operation below.
pub(super) fn open_delete(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        // No FILE_FLAG_OVERLAPPED: this exclusively owned mutator is
        // synchronous, including native rename completion.
        .access_mode(DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE)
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
    // MSVC x64 WDK ABI (BOOLEAN/DWORD union, HANDLE, ULONG, WCHAR[1]).
    #[cfg(target_pointer_width = "64")]
    const _: () = {
        assert!(size_of::<FILE_RENAME_INFORMATION>() == 24);
        assert!(align_of::<FILE_RENAME_INFORMATION>() == 8);
        assert!(offset_of!(FILE_RENAME_INFORMATION, Anonymous) == 0);
        assert!(offset_of!(FILE_RENAME_INFORMATION, RootDirectory) == 8);
        assert!(offset_of!(FILE_RENAME_INFORMATION, FileNameLength) == 16);
        assert!(offset_of!(FILE_RENAME_INFORMATION, FileName) == 20);
    };
    if name.is_empty()
        || leaf == "."
        || leaf == ".."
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
    let offset = offset_of!(FILE_RENAME_INFORMATION, FileName);
    // The native WDK contract requires at least sizeof(struct) + filename
    // bytes; the field begins before sizeof(struct) because of alignment.
    let bytes = size_of::<FILE_RENAME_INFORMATION>()
        .checked_add(name_bytes)
        .ok_or(io::ErrorKind::InvalidInput)?;
    let buffer_len = u32::try_from(bytes).map_err(|_| io::ErrorKind::InvalidInput)?;
    let name_len = u32::try_from(name_bytes).map_err(|_| io::ErrorKind::InvalidInput)?;
    // Allocation aligned for the native variable-length structure; zeroing
    // supplies a terminating NUL without including it in FileNameLength.
    const _: () = assert!(align_of::<usize>() >= align_of::<FILE_RENAME_INFORMATION>());
    let mut buffer = vec![0usize; bytes.div_ceil(size_of::<usize>())];
    let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
    let mut status_block = IO_STATUS_BLOCK::default();
    // SAFETY: The only source is an owned synchronous DELETE-access handle
    // from open_delete (no overlapped IO) and both handles stay live through
    // this blocking call. Buffer alignment/size computed above; UTF16 name
    // length excludes terminator. ReplaceIfExists FALSE, no Ex/POSIX flags.
    let status = unsafe {
        // All four union bytes zero: legacy BOOLEAN ReplaceIfExists is
        // FALSE and no extended flags or uninitialized padding are supplied.
        (*info).Anonymous = FILE_RENAME_INFORMATION_0 { Flags: 0 };
        (*info).RootDirectory = target_parent.as_raw_handle();
        (*info).FileNameLength = name_len;
        let filename = info.cast::<u8>().add(offset).cast::<u16>();
        std::ptr::copy_nonoverlapping(name.as_ptr(), filename, name.len());
        NtSetInformationFile(
            source.as_raw_handle(),
            &mut status_block,
            info.cast(),
            buffer_len,
            FileRenameInformation,
        )
    };
    if status == STATUS_SUCCESS {
        Ok(())
    } else {
        // SAFETY: Pure NTSTATUS -> corresponding Win32 error conversion.
        let code = unsafe { RtlNtStatusToDosError(status) };
        Err(io::Error::from_raw_os_error(code as i32))
    }
}
