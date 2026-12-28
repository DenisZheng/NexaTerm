//! Windows local text-copy workflow. Save is an explicit, no-clobber operation;
//! opening the user-owned copy is independent and never writes back to SSH.
use session_core::sftp::TEXT_MAX_BYTES;
use std::{
    io,
    path::{Component, Path},
};

#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CopyApp {
    Notepad,
    Associated,
    Choose,
}

fn valid_component(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    let device_suffix = |suffix: &str| {
        matches!(
            suffix,
            "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
        )
    };
    !name.is_empty()
        && !name.ends_with(['.', ' '])
        && !name.chars().any(|c| {
            c.is_control() || matches!(c, '\\' | '/' | ':' | '<' | '>' | '"' | '|' | '?' | '*')
        })
        && !matches!(
            stem.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        )
        && !stem.strip_prefix("COM").is_some_and(device_suffix)
        && !stem.strip_prefix("LPT").is_some_and(device_suffix)
}

fn valid_name(name: &str) -> bool {
    valid_component(name)
        && name
            .rsplit_once('.')
            .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("txt"))
        && name
            .split('.')
            .next()
            .is_some_and(|stem| !stem.trim_end().is_empty())
}

fn valid_destination(path: &Path) -> bool {
    if !path.is_absolute()
        || !path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(valid_name)
    {
        return false;
    }
    #[cfg(windows)]
    if !matches!(path.components().next(), Some(Component::Prefix(prefix))
        if matches!(prefix.kind(), std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_)))
    {
        return false;
    }
    path.components().all(|part| match part {
        Component::RootDir | Component::Prefix(_) => true,
        Component::Normal(name) => name.to_str().is_some_and(valid_component),
        _ => false,
    })
}

pub(crate) fn save_copy(path: &Path, text: &str) -> Result<(), String> {
    if text.len() > TEXT_MAX_BYTES || text.contains('\0') {
        return Err("仅支持不超过 1 MiB 且不含 NUL 的 UTF-8 文本。".into());
    }
    if !valid_destination(path) {
        return Err("请选择本地驱动器上的新 .txt 文件（不支持特殊路径）。".into());
    }
    crate::ssh_history::save_new_text(path, text).map_err(|error| match error.kind() {
        io::ErrorKind::AlreadyExists => "目标已存在，请选择一个新文件名。".into(),
        _ => "未能完整保存本地文本副本。".into(),
    })
}

#[cfg(windows)]
pub(crate) fn launch_copy(path: &Path, app: CopyApp, parent: usize) -> bool {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    // The copy is user-owned after save. Recheck its expected type before an
    // explicit open; this is not a lock on the pathname across the launch.
    if !valid_destination(path)
        || !std::fs::symlink_metadata(path).is_ok_and(|meta| {
            meta.is_file() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
        })
    {
        return false;
    }
    match app {
        CopyApp::Notepad => open_system_notepad(path).is_ok(),
        CopyApp::Associated => open_through_windows(path, parent, false),
        CopyApp::Choose => open_through_windows(path, parent, true),
    }
}

#[cfg(windows)]
fn open_system_notepad(path: &Path) -> io::Result<()> {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt, path::PathBuf, process::Command};
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
    let mut directory = [0_u16; 260];
    // SAFETY: writable buffer contains directory.len() UTF-16 units.
    let length =
        unsafe { GetSystemDirectoryW(directory.as_mut_ptr(), directory.len() as u32) } as usize;
    if length == 0 {
        return Err(io::Error::last_os_error());
    }
    if length >= directory.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "system directory exceeds buffer",
        ));
    }
    let system_directory = PathBuf::from(OsString::from_wide(&directory[..length]));
    if !system_directory.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "system directory is not absolute",
        ));
    }
    // Use the system executable and exactly one file argument, without shell,
    // PATH search, remote name, extension, verb or command interpolation.
    Command::new(system_directory.join("notepad.exe"))
        .current_dir(&system_directory)
        .arg(path)
        .spawn()?;
    Ok(())
}

#[cfg(windows)]
fn open_through_windows(path: &Path, parent: usize, choose: bool) -> bool {
    use std::{iter, os::windows::ffi::OsStrExt, ptr};
    use windows_sys::Win32::{
        Foundation::{HWND, S_OK},
        System::{
            Com::{
                COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
            },
            Threading::GetCurrentProcessId,
        },
        UI::{
            Shell::{OAIF_EXEC, OPENASINFO, SHOpenWithDialog, ShellExecuteW},
            WindowsAndMessaging::{GetWindowThreadProcessId, IsWindow, SW_SHOWNORMAL},
        },
    };
    let parent = parent as HWND;
    let mut owner = 0;
    // SAFETY: handle is supplied by GPUI and checked again on the worker. PID
    // output is writable. A stale or foreign window must not receive the dialog.
    if parent.is_null()
        || unsafe { IsWindow(parent) } == 0
        || unsafe { GetWindowThreadProcessId(parent, &mut owner) } == 0
        || owner != unsafe { GetCurrentProcessId() }
    {
        return false;
    }
    let wide_path: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(iter::once(0))
        .collect();
    // SAFETY: same worker thread initializes and terminates COM; all path
    // pointers remain valid during the synchronous shell calls.
    let hr = unsafe {
        CoInitializeEx(
            ptr::null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        )
    };
    if hr < 0 {
        return false;
    }
    let opened = unsafe {
        if choose {
            let info = OPENASINFO {
                pcszFile: wide_path.as_ptr(),
                pcszClass: ptr::null(),
                oaifInFlags: OAIF_EXEC,
            };
            SHOpenWithDialog(parent, &info) == S_OK
        } else {
            ShellExecuteW(
                parent,
                windows_sys::w!("open"),
                wide_path.as_ptr(),
                ptr::null(),
                ptr::null(),
                SW_SHOWNORMAL,
            ) as usize
                > 32
        }
    };
    unsafe { CoUninitialize() };
    opened
}

#[cfg(test)]
mod tests {
    use super::{save_copy, valid_name};
    use std::{fs, path::Path};

    #[test]
    fn requires_txt_and_rejects_devices_streams_or_wrong_extension() {
        for bad in [
            "x.exe",
            "x.txt.ps1",
            "x.txt:private.txt",
            "NUL.txt",
            "CON .txt",
            "COM¹.txt",
            "LPT9.txt",
            "name.txt ",
            "folder/sub.txt",
            ".txt",
        ] {
            assert!(!valid_name(bad), "{bad}");
        }
        assert!(valid_name("应用配置.TXT"));
        assert!(valid_name("config.bashrc.txt"));
        assert!(save_copy(Path::new("relative.txt"), "text").is_err());
    }

    #[test]
    fn copy_exact_bytes_no_overwrite_and_failed_open_does_not_remove_copy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("远程 文件.txt");
        let text = "\u{feff}原内容\r\nline two";
        save_copy(&path, text).unwrap();
        assert!(save_copy(&path, "replacement").is_err());
        assert_eq!(fs::read(&path).unwrap(), text.as_bytes());
        // A failed or skipped launcher is independent and never unlinks the save.
        #[cfg(windows)]
        assert!(!super::launch_copy(&path, super::CopyApp::Associated, 0));
        assert_eq!(fs::read(&path).unwrap(), text.as_bytes());
        #[cfg(unix)]
        {
            let link = dir.path().join("existing-link.txt");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            assert!(save_copy(&link, "replacement").is_err());
            assert_eq!(fs::read(&path).unwrap(), text.as_bytes());
        }
    }

    #[test]
    fn rejects_nul_and_oversize_before_creating_destination() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("copy.txt");
        assert!(save_copy(&path, "x\0").is_err());
        assert!(!path.exists());
        assert!(save_copy(&path, &"x".repeat(super::TEXT_MAX_BYTES + 1)).is_err());
        assert!(!path.exists());
    }
}
