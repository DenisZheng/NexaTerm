use std::env;
use std::path::{Path, PathBuf};

use tauri::{AppHandle, Manager};

use crate::app_error::AppError;

const PORTABLE_MARKER_FILE: &str = "portable.marker";
const PORTABLE_DATA_DIRECTORY: &str = "data";

/// Resolve the data root shared by the main application and its Tauri commands.
///
/// A portable marker beside the executable moves all application-owned data into
/// a sibling `data` directory. Explicit environment overrides take precedence so
/// administrators and test harnesses can still select a data root.
pub fn app_data_dir(app: &AppHandle) -> Result<PathBuf, AppError> {
    if let Some(path) = configured_data_dir() {
        return Ok(path);
    }
    if let Some(path) = current_executable_portable_data_dir() {
        return Ok(path);
    }

    app.path().app_data_dir().map_err(|error| {
        AppError::new(
            "app_data_dir_resolve_failed",
            "无法定位 NexaTerm 数据目录。",
            error,
            true,
        )
    })
}

/// Resolve the default data root for standalone sidecars that do not have a
/// Tauri AppHandle. This follows the same override and portable-marker rules as
/// `app_data_dir`, then falls back to the platform's normal application-data
/// location.
pub fn app_data_dir_from_environment_or_executable() -> Result<PathBuf, AppError> {
    if let Some(path) = configured_data_dir() {
        return Ok(path);
    }
    if let Some(path) = current_executable_portable_data_dir() {
        return Ok(path);
    }

    #[cfg(windows)]
    {
        let appdata = env::var_os("APPDATA").ok_or_else(|| {
            AppError::new(
                "mcp_data_dir_missing",
                "无法定位 NexaTerm 数据目录。",
                "APPDATA missing",
                true,
            )
        })?;
        return Ok(PathBuf::from(appdata).join("com.nexaterm.app"));
    }

    #[cfg(target_os = "macos")]
    {
        let home = env::var_os("HOME").ok_or_else(|| {
            AppError::new(
                "mcp_data_dir_missing",
                "无法定位 NexaTerm 数据目录。",
                "HOME missing",
                true,
            )
        })?;
        return Ok(PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("com.nexaterm.app"));
    }

    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        let base = env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
            .ok_or_else(|| {
                AppError::new(
                    "mcp_data_dir_missing",
                    "无法定位 NexaTerm 数据目录。",
                    "HOME missing",
                    true,
                )
            })?;
        Ok(base.join("com.nexaterm.app"))
    }
}

fn configured_data_dir() -> Option<PathBuf> {
    ["NEXATERM_DATA_DIR", "MXTERM_DATA_DIR"]
        .iter()
        .find_map(|variable| {
            let value = env::var_os(variable)?;
            let trimmed = value.to_string_lossy().trim().to_string();
            (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
        })
}

fn current_executable_portable_data_dir() -> Option<PathBuf> {
    let executable = env::current_exe().ok()?;
    portable_data_dir_for_executable(&executable)
}

pub(crate) fn portable_data_dir_for_executable(executable: &Path) -> Option<PathBuf> {
    let executable_dir = executable.parent()?;
    if executable_dir.join(PORTABLE_MARKER_FILE).is_file() {
        Some(executable_dir.join(PORTABLE_DATA_DIRECTORY))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::portable_data_dir_for_executable;

    fn temp_root(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "nexaterm-app-paths-{name}-{}",
            uuid::Uuid::new_v4()
        ))
    }

    #[test]
    fn portable_marker_selects_data_directory_beside_executable() {
        let root = temp_root("portable");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("portable.marker"), "portable\n").unwrap();
        let executable = root.join("nexaterm.exe");

        assert_eq!(
            portable_data_dir_for_executable(&executable),
            Some(root.join("data"))
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn missing_portable_marker_keeps_installed_data_mode() {
        let root = temp_root("installed");
        fs::create_dir_all(&root).unwrap();
        let executable = root.join("nexaterm.exe");

        assert_eq!(portable_data_dir_for_executable(&executable), None);

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn portable_marker_is_checked_next_to_executable_not_working_directory() {
        let root = temp_root("executable-location");
        let executable_dir = root.join("bin");
        fs::create_dir_all(&executable_dir).unwrap();
        fs::write(root.join("portable.marker"), "portable\n").unwrap();
        let executable = executable_dir.join("nexaterm.exe");

        assert_eq!(
            portable_data_dir_for_executable(&executable),
            None
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn portable_data_path_is_named_data() {
        let root = temp_root("directory-name");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("portable.marker"), "portable\n").unwrap();

        let path = portable_data_dir_for_executable(&root.join("nexaterm.exe")).unwrap();
        assert_eq!(path, Path::new(&root).join("data"));

        let _ = fs::remove_dir_all(root);
    }
}
