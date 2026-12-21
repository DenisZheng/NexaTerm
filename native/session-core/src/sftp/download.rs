//! Binary SFTP downloads to a task-owned local sibling temp file.
use super::{
    Error, File, FileAttributes, Negotiated, OpenFlags, Reply, StatusCode, UploadState,
    canonicalize, check_directory, open_cancellable, remote_file_path, set_transfer_state,
};
use russh::client;
use std::path::{Path, PathBuf};
use tokio::{
    io::{self, AsyncWriteExt},
    sync::watch,
};
use tokio_util::sync::CancellationToken;

pub(super) struct Download {
    pub(super) remote: String,
    pub(super) local: PathBuf,
    pub(super) state: watch::Sender<UploadState>,
    pub(super) stop: CancellationToken,
}

const LOCAL_OCCUPIED: &str = "本地目标已存在，未覆盖。";

impl Download {
    pub(super) async fn run<H: client::Handler>(&self, ssh: &client::Handle<H>) -> UploadState {
        use UploadState::*;
        if self.stop.is_cancelled() {
            return Cancelled;
        }
        let sftp = match open_cancellable(ssh, Some(&self.stop)).await {
            _ if self.stop.is_cancelled() => return Cancelled,
            Ok(sftp) => sftp,
            Err(reason) => return Failed(reason),
        };
        match self.download(&sftp).await {
            _ if self.stop.is_cancelled() && *self.state.borrow() != Publishing => Cancelled,
            Ok(true) => Complete,
            Ok(false) => Cancelled,
            Err(reason) => Failed(reason),
        }
    }

    async fn download(&self, sftp: &Negotiated) -> Reply<bool> {
        let directory = remote_file_path(&self.remote).ok_or("远端路径无效。")?;
        let original = tokio::select! {
            biased;
            _ = self.stop.cancelled() => return Ok(false),
            result = async {
                check_directory(directory, &canonicalize(sftp, directory).await?)?;
                sftp.lstat(&self.remote).await.map(|attrs| attrs.attrs)
                    .map_err(|_| "无法读取远端文件属性。".to_owned())
            } => result?,
        };
        let total = download_length(&original)?;
        if !set_transfer_state(
            &self.state,
            &self.stop,
            UploadState::Running { bytes: 0, total },
        ) {
            return Ok(false);
        }
        let staging_path = self.local.clone();
        let local = self.local.clone();
        let (file, temp, target) =
            tokio::task::spawn_blocking(move || download_temp(&staging_path))
                .await
                .map_err(|_| "无法准备本地下载。")??;
        let mut file = File::from_std(file);
        if self.stop.is_cancelled() {
            return Ok(false);
        }
        let handle = tokio::select! {
            biased;
            _ = self.stop.cancelled() => return Ok(false),
            result = sftp.open(&self.remote, OpenFlags::READ, FileAttributes::default()) =>
                result.map_err(|_| "无法打开远端文件。")?.handle,
        };
        let copied = tokio::select! {
            biased;
            _ = self.stop.cancelled() => Ok(false),
            result = self.copy(sftp, &handle, &mut file, total, &original) => result.map(|()| true),
        };
        let closed = tokio::select! {
            biased;
            _ = self.stop.cancelled() => {
                // 不等失去响应的对端；整个下载专用子通道随即释放。
                // 等待可能已提交的本地写操作释放句柄，再删除临时文件。
                let _ = file.flush().await;
                return Ok(false);
            }
            result = sftp.close(handle) => result.map_err(|_| "远端未确认文件关闭。"),
        };
        if !copied? {
            return Ok(false);
        }
        closed?;
        file.sync_all()
            .await
            .map_err(|_| "无法完成本地文件写入。")?;
        drop(file);
        if !set_transfer_state(&self.state, &self.stop, UploadState::Publishing) {
            return Ok(false);
        }
        tokio::task::spawn_blocking(move || publish_download(temp, &local, &target))
            .await
            .map_err(|_| "未收到下载提交结果，请核对本地目标。")??;
        Ok(true)
    }

    async fn copy(
        &self,
        sftp: &Negotiated,
        handle: &str,
        file: &mut File,
        total: u64,
        original: &FileAttributes,
    ) -> Reply<()> {
        let opened = sftp
            .fstat(handle)
            .await
            .map_err(|_| "无法核对远端文件。")?
            .attrs;
        check_download_revision(original, &opened, total)?;
        let named = sftp
            .lstat(&self.remote)
            .await
            .map_err(|_| "无法核对远端路径。")?
            .attrs;
        check_download_revision(original, &named, total)?;
        let mut bytes = 0;
        loop {
            let count = (total - bytes).clamp(1, 32768) as u32;
            match sftp.read(handle, bytes, count).await {
                Ok(chunk)
                    if !chunk.data.is_empty()
                        && chunk.data.len() <= count as usize
                        && chunk.data.len() as u64 <= total - bytes =>
                {
                    file.write_all(&chunk.data)
                        .await
                        .map_err(|_| "写入本地下载失败。")?;
                    bytes += chunk.data.len() as u64;
                    self.state
                        .send_replace(UploadState::Running { bytes, total });
                }
                Err(Error::Status(status))
                    if status.status_code == StatusCode::Eof && bytes == total =>
                {
                    break;
                }
                _ => return Err("读取远端文件失败，或下载期间文件长度已变化。".into()),
            }
        }
        let after = sftp
            .fstat(handle)
            .await
            .map_err(|_| "无法复核远端文件。")?
            .attrs;
        let named = sftp
            .lstat(&self.remote)
            .await
            .map_err(|_| "无法复核远端路径。")?
            .attrs;
        check_download_revision(original, &after, total)?;
        check_download_revision(original, &named, total)?;
        let directory = remote_file_path(&self.remote).expect("already validated");
        check_directory(directory, &canonicalize(sftp, directory).await?)?;
        file.flush().await.map_err(|_| "写入本地下载失败。".into())
    }
}

fn download_length(attrs: &FileAttributes) -> Reply<u64> {
    if !attrs.file_type().is_file() {
        return Err("只支持下载普通文件，不能下载目录、符号链接或设备。".into());
    }
    attrs
        .size
        .ok_or_else(|| "服务器未提供文件长度，无法安全完成下载。".into())
}

fn check_download_revision(a: &FileAttributes, b: &FileAttributes, total: u64) -> Reply<()> {
    if download_length(b)? != total || a.mtime != b.mtime {
        return Err("下载期间远端文件已变化，请刷新。".into());
    }
    Ok(())
}

fn download_target(local: &Path) -> Reply<PathBuf> {
    let parent = local.parent().ok_or("本地目标目录无效。")?;
    let leaf = local.file_name().ok_or("本地文件名无效。")?;
    // Windows ADS can modify an existing file without replacing its directory entry.
    #[cfg(windows)]
    if !ordinary_windows_leaf(&leaf.to_string_lossy()) {
        return Err("不支持本地设备名、备用数据流或非普通文件名。".into());
    }
    let parent = parent.canonicalize().map_err(|_| "本地目标目录不可用。")?;
    Ok(parent.join(leaf))
}

#[cfg(any(windows, test))]
fn ordinary_windows_leaf(leaf: &str) -> bool {
    if leaf.is_empty()
        || leaf.ends_with(['.', ' '])
        || leaf.contains(['<', '>', ':', '"', '/', '\\', '|', '?', '*'])
        || leaf.chars().any(char::is_control)
    {
        return false;
    }
    let stem = leaf
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return false;
    }
    !stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|tail| {
            matches!(
                tail,
                "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

#[cfg(test)]
#[test]
fn windows_destination_leaf_rejects_devices_and_alternate_streams() {
    for leaf in [
        "data:side",
        "data.",
        "data ",
        "NUL.txt",
        "lpt¹.bin",
        "COM0.log",
        "AUX .log",
    ] {
        assert!(!ordinary_windows_leaf(leaf), "{leaf}");
    }
    for leaf in ["data.bin", "结果.bin", ".hidden", "com10.log"] {
        assert!(ordinary_windows_leaf(leaf), "{leaf}");
    }
}

fn download_temp(local: &Path) -> Reply<(std::fs::File, tempfile::TempPath, PathBuf)> {
    let target = download_target(local)?;
    match target.symlink_metadata() {
        Ok(_) => return Err(LOCAL_OCCUPIED.into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Err("无法检查本地目标。".into()),
    }
    let (file, temp) = tempfile::Builder::new()
        .prefix(".nexaterm-download-")
        .suffix(".part")
        .tempfile_in(target.parent().ok_or("本地目标目录无效。")?)
        .map_err(|_| "无法在目标目录准备临时文件。")?
        .into_parts();
    Ok((file, temp, target))
}

fn publish_download(temp: tempfile::TempPath, local: &Path, target: &Path) -> Reply<()> {
    if download_target(local)? != target {
        return Err("本地目标目录已变化，未发布。".into());
    }
    temp.persist_noclobber(target).map_err(|error| {
        if error.error.kind() == io::ErrorKind::AlreadyExists {
            LOCAL_OCCUPIED.into()
        } else {
            "无法提交本地下载，未请求覆盖。".into()
        }
    })
}
