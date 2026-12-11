use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::Path;

use tauri::WebviewWindow;
use tauri_plugin_dialog::DialogExt;

use crate::app_error::AppError;

const MAX_SCROLLBACK_BYTES: usize = 8 * 1024 * 1024;

#[tauri::command]
pub async fn terminal_scrollback_save(
    window: WebviewWindow,
    text: String,
    dialog_title: String,
    filter_label: String,
) -> Result<bool, AppError> {
    if window.label() != "main" || text.is_empty() || text.len() > MAX_SCROLLBACK_BYTES {
        return Err(AppError::new(
            "terminal_scrollback_invalid",
            "终端缓冲区为空、超出保存大小限制或请求窗口无效。",
            "invalid window or buffer length",
            false,
        ));
    }
    tauri::async_runtime::spawn_blocking(move || {
        // The frontend never supplies a path; only a user-driven native dialog resolves it.
        let picker = window
            .dialog()
            .file()
            .set_title(dialog_title)
            .set_file_name("terminal-output.txt")
            .add_filter(filter_label, &["txt", "log"]);
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let picker = picker.set_parent(&window);
        let Some(path) = picker.blocking_save_file() else {
            return Ok(false);
        };
        let destination = path.into_path().map_err(|error| {
            AppError::new(
                "terminal_scrollback_path",
                "无法使用所选文件路径。",
                error,
                true,
            )
        })?;
        write_new_scrollback(&destination, &text).map_err(|error| {
            let message = if error.kind() == io::ErrorKind::AlreadyExists {
                "该文件已存在，请选择一个新文件名。"
            } else {
                "未能完整写入终端文本。"
            };
            AppError::new("terminal_scrollback_write", message, error, true)
        })?;
        Ok(true)
    })
    .await
    .map_err(|error| {
        AppError::new(
            "terminal_scrollback_worker",
            "终端文本保存任务失败。",
            error,
            true,
        )
    })?
}

fn write_new_scrollback(destination: &Path, text: &str) -> io::Result<()> {
    let mut options = OpenOptions::new();
    // create_new refuses existing files and an existing final-component symlink.
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(destination)?;
    file.write_all(text.as_bytes())
}

#[cfg(test)]
mod tests {
    use std::{fs, io};

    use super::write_new_scrollback;

    #[test]
    fn writes_utf8_and_refuses_to_replace_existing_text() {
        let path = std::env::temp_dir()
            .join(format!("nexaterm-scrollback-{}.txt", uuid::Uuid::new_v4()));
        write_new_scrollback(&path, "行一\nline two").unwrap();
        let retry = write_new_scrollback(&path, "other");
        let original = fs::read_to_string(&path);
        fs::remove_file(&path).unwrap();

        assert_eq!(retry.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(original.unwrap(), "行一\nline two");
    }
}
