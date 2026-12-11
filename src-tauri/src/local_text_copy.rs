use serde::Serialize;
use tauri::WebviewWindow;

use crate::app_error::AppError;

#[cfg(any(windows, test))]
mod destination;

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
            if open_in_system_notepad(&destination).is_ok() {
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
        let _ = (window, text, dialog_title, filter_label);
        Err(AppError::new(
            "remote_file_local_copy_unsupported", "本地文本副本暂仅支持 Windows 记事本。",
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
