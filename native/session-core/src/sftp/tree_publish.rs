//! Exclusive same-parent staging. The chosen parent must be trusted and
//! stable: path-based population and cleanup do not defend against a local
//! actor allowed to replace or move its contents.
use std::{
    fs, io,
    path::{Path, PathBuf},
};

const OCCUPIED: &str = "本地目标已存在，未覆盖。";

pub(super) struct TreeStage {
    temp: tempfile::TempDir,
    final_path: PathBuf,
}

impl TreeStage {
    /// Blocking. The caller must use only validated, relative, exclusively
    /// created descendants under root(), and enter Publishing before publish().
    pub(super) fn new(final_path: &Path) -> Result<Self, String> {
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        return Err("当前平台不支持无覆盖目录提交。".into());

        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        {
            // Reuse the single-file target's Windows device/ADS protection
            // and its canonical parent. See integration note.
            let final_path = super::download::download_target(final_path)?;
            let parent = final_path.parent().ok_or("本地目标目录无效。")?;
            require_absent(&final_path)?;
            let mut builder = tempfile::Builder::new();
            builder.prefix(".nexaterm-tree-");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                builder.permissions(fs::Permissions::from_mode(0o700));
            }
            let temp = builder
                .tempdir_in(parent)
                .map_err(|_| "无法在目标父目录创建临时文件夹。")?;
            let stage = Self { temp, final_path };
            // Also prevents an unusual final spelling that resolves to the
            // just-created stage under the real destination filesystem.
            if let Err(reason) = require_absent(&stage.final_path) {
                return Err(stage.with_cleanup_error(reason));
            }
            Ok(stage)
        }
    }

    pub(super) fn root(&self) -> &Path {
        self.temp.path()
    }

    /// Blocking. Report cleanup failures rather than announcing a clean cancel.
    pub(super) fn cleanup(self) -> Result<(), String> {
        let stage = self.temp.path().to_path_buf();
        self.temp.close().map_err(|_| {
            // Debug formatting exposes control characters rather than
            // inserting them literally in UI status.
            format!("无法清理临时下载目录：{stage:?}。")
        })
    }

    fn with_cleanup_error(self, mut reason: String) -> String {
        if let Err(cleanup) = self.cleanup() {
            reason.push(' ');
            reason.push_str(&cleanup);
        }
        reason
    }

    /// Blocking. Never falls back to a replace or copy operation. After this
    /// starts, wait for the real outcome instead of announcing cancellation.
    pub(super) fn publish(self) -> Result<(), String> {
        match rename_new_dir(self.temp.path(), &self.final_path) {
            Ok(()) => {
                // The old staging pathname no longer belongs to this task.
                // Disarm cleanup instead of attempting to delete it by name.
                let _old_path = self.temp.keep();
                Ok(())
            }
            Err(error) => {
                let reason = if error.kind() == io::ErrorKind::AlreadyExists
                    || fs::symlink_metadata(&self.final_path).is_ok()
                {
                    OCCUPIED
                } else {
                    "无法无覆盖提交下载目录；目标文件系统可能不支持。"
                };
                Err(self.with_cleanup_error(reason.into()))
            }
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn require_absent(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(_) => Err(OCCUPIED.into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err("无法检查本地目标。".into()),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn rename_new_dir(from: &Path, to: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE).map_err(io::Error::from)
}

#[cfg(windows)]
fn rename_new_dir(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileW;
    fn c_path(path: &Path) -> io::Result<Vec<u16>> {
        let mut wide: Vec<_> = path.as_os_str().encode_wide().collect();
        if wide.contains(&0) {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        wide.push(0);
        Ok(wide)
    }
    let from = c_path(from)?;
    let to = c_path(to)?;
    // Safety: both buffers are valid nul-terminated UTF-16 strings for this
    // call, and live until it returns. MoveFileW requires a new target
    // and cannot copy a directory across volumes.
    if unsafe { MoveFileW(from.as_ptr(), to.as_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn rename_new_dir(_from: &Path, _to: &Path) -> io::Result<()> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos", windows)))]
mod tests {
    use super::*;

    #[test]
    fn does_not_replace_existing_empty_directory_at_publish() {
        let sandbox = tempfile::tempdir().unwrap();
        let final_path = sandbox.path().join("selected");
        let stage = TreeStage::new(&final_path).unwrap();
        fs::write(stage.root().join("data.bin"), b"stage").unwrap();
        let stage_path = stage.root().to_path_buf();
        fs::create_dir(&final_path).unwrap();
        assert_eq!(stage.publish().unwrap_err(), OCCUPIED);
        assert!(final_path.is_dir());
        assert_eq!(fs::read_dir(&final_path).unwrap().count(), 0);
        assert!(!stage_path.exists());
    }

    #[test]
    fn successful_publish_and_cancel_keep_distinct_topologies() {
        let sandbox = tempfile::tempdir().unwrap();
        let final_path = sandbox.path().join("selected");
        let stage = TreeStage::new(&final_path).unwrap();
        let stage_path = stage.root().to_path_buf();
        fs::create_dir(stage.root().join("empty")).unwrap();
        fs::create_dir(stage.root().join("Files")).unwrap();
        fs::write(stage.root().join("Files/x"), b"one").unwrap();
        assert!(!final_path.exists());
        stage.publish().unwrap();
        assert!(!stage_path.exists());
        assert!(final_path.join("empty").is_dir());
        assert_eq!(fs::read_dir(final_path.join("empty")).unwrap().count(), 0);
        assert_eq!(fs::read(final_path.join("Files/x")).unwrap(), b"one");

        let cancelled = sandbox.path().join("cancelled");
        let stage = TreeStage::new(&cancelled).unwrap();
        let stage_path = stage.root().to_path_buf();
        fs::write(stage.root().join("data.bin"), b"partial").unwrap();
        stage.cleanup().unwrap();
        assert!(!stage_path.exists());
        assert!(!cancelled.exists());
    }

    #[test]
    fn preserves_preexisting_destination_file() {
        let sandbox = tempfile::tempdir().unwrap();
        let final_path = sandbox.path().join("selected");
        fs::write(&final_path, b"sentinel").unwrap();
        assert!(matches!(TreeStage::new(&final_path), Err(reason) if reason == OCCUPIED));
        assert_eq!(fs::read(final_path).unwrap(), b"sentinel");
        assert_eq!(fs::read_dir(sandbox.path()).unwrap().count(), 1);
    }
}
