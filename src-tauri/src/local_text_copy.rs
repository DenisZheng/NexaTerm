use serde::{Deserialize, Serialize};
use tauri::WebviewWindow;

use crate::app_error::AppError;

#[cfg(any(windows, test))]
mod destination;

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) enum LocalTextCopyApp {
    Notepad,
    Associated,
    Choose,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) enum LocalTextCopyResult {
    Cancelled,
    Opened { local_path: String },
    SavedNotOpened { local_path: String },
}

#[tauri::command]
pub(crate) async fn remote_file_open_local_text_copy(
    window: WebviewWindow,
    text: String,
    dialog_title: String,
    filter_label: String,
    app: LocalTextCopyApp,
) -> Result<LocalTextCopyResult, AppError> {
    #[cfg(windows)]
    {
        use std::io;
        use tauri_plugin_dialog::DialogExt;

        if window.label() != "main"
            || text.len() > crate::remote_files::REMOTE_FILE_EDIT_LIMIT_BYTES as usize
            || text.contains('\0')
        {
            return Err(AppError::new(
                "remote_file_local_copy_invalid", "仅支持不超过 2 MB 的 UTF-8 文本。",
                "invalid window or text", false,
            ));
        }
        return tauri::async_runtime::spawn_blocking(move || {
            let picker = window.dialog().file()
                .set_parent(&window)
                .set_title(dialog_title)
                .set_file_name("nexaterm-local-copy.txt")
                .add_filter(filter_label, &["txt"]);
            let Some(path) = picker.blocking_save_file() else {
                return Ok(LocalTextCopyResult::Cancelled);
            };
            let destination = path.into_path().map_err(|error| AppError::new(
                "remote_file_local_copy_path", "无法使用所选路径。", error, true,
            ))?;
            destination::write_new_text_copy(&destination, &text).map_err(|error| {
                let message = match error.kind() {
                    io::ErrorKind::AlreadyExists => "文件已经存在，请选择一个新文件名。",
                    io::ErrorKind::InvalidInput => "请选择 Windows 驱动器上的新 .txt 文件。",
                    _ => "未能完整保存本地文本副本。",
                };
                AppError::new("remote_file_local_copy_save", message, error, true)
            })?;
            let local_path = destination.to_string_lossy().into_owned();
            let opened = match app {
                LocalTextCopyApp::Notepad => open_in_system_notepad(&destination).is_ok(),
                LocalTextCopyApp::Associated | LocalTextCopyApp::Choose => {
                    open_through_windows(&window, &destination, matches!(app, LocalTextCopyApp::Choose))
                }
            };
            if opened {
                Ok(LocalTextCopyResult::Opened { local_path })
            } else {
                // The copy was already explicitly placed by the user; retain it.
                Ok(LocalTextCopyResult::SavedNotOpened { local_path })
            }
        })
        .await
        .map_err(|error| AppError::new(
            "remote_file_local_copy_worker", "本地文本副本任务失败。", error, true,
        ))?;
    }
    #[cfg(not(windows))]
    {
        let _ = (window, text, dialog_title, filter_label, app);
        Err(AppError::new(
            "remote_file_local_copy_unsupported", "本地文本副本暂仅支持 Windows。",
            "not Windows", false,
        ))
    }
}

#[cfg(windows)]
fn open_in_system_notepad(path: &std::path::Path) -> std::io::Result<()> {
    use std::ffi::OsString;
    use std::io;
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;
    use std::process::Command;
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

    let mut directory = [0_u16; 260];
    // SAFETY: directory points to a writable buffer of directory.len() UTF-16 units.
    let length = unsafe { GetSystemDirectoryW(directory.as_mut_ptr(), directory.len() as u32) } as usize;
    if length == 0 {
        return Err(io::Error::last_os_error());
    }
    if length >= directory.len() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "system directory exceeds buffer"));
    }
    let system_directory = PathBuf::from(OsString::from_wide(&directory[..length]));
    if !system_directory.is_absolute() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "system directory is not absolute"));
    }
    // Never launch the supplied path, resolve a program on PATH, or use a shell/file association.
    Command::new(system_directory.join("notepad.exe"))
        .current_dir(&system_directory)
        .arg(path)
        .spawn()?;
    Ok(())
}

#[cfg(windows)]
fn open_through_windows(
    window: &WebviewWindow,
    path: &std::path::Path,
    choose: bool,
) -> bool {
    use std::{iter, os::windows::ffi::OsStrExt, ptr};
    use windows_sys::Win32::{
        Foundation::S_OK,
        System::Com::{
            CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
        },
        UI::{
            Shell::{SHOpenWithDialog, ShellExecuteW, OAIF_EXEC, OPENASINFO},
            WindowsAndMessaging::SW_SHOWNORMAL,
        },
    };

    let Ok(parent) = window.hwnd() else {
        return false;
    };
    let wide_path: Vec<u16> = path.as_os_str().encode_wide().chain(iter::once(0)).collect();

    // SAFETY: COM initialization and teardown happen on this same worker thread.
    let hr = unsafe {
        CoInitializeEx(ptr::null(), (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32)
    };
    if hr < 0 {
        return false;
    }

    // SAFETY: the parent belongs to the app window; path is the OS-selected, newly
    // created .txt file, null-terminated and alive for these synchronous calls.
    // Remote names, extensions, and content are never used as a verb or argument.
    let opened = unsafe {
        if choose {
            let info = OPENASINFO {
                pcszFile: wide_path.as_ptr(),
                pcszClass: ptr::null(),
                oaifInFlags: OAIF_EXEC,
            };
            SHOpenWithDialog(parent.0.cast(), &info) == S_OK
        } else {
            ShellExecuteW(
                parent.0.cast(),
                windows_sys::w!("open"),
                wide_path.as_ptr(),
                ptr::null(),
                ptr::null(),
                SW_SHOWNORMAL,
            ) as usize > 32
        }
    };
    unsafe { CoUninitialize() };
    opened
}
