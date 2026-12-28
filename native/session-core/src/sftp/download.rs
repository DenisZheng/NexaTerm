//! Binary SFTP downloads to a checked, task-owned local stage.
use super::{
    Entry, Error, File, FileAttributes, Listing, LocalDestinationStamp, Negotiated, OpenFlags,
    Reply, Sftp, StatusCode, UploadState, canonicalize, check_directory, child_path,
    local_destination::DestinationLease, open_cancellable_typed, remote_file_path,
    set_transfer_state, tree_publish::TreeStage,
};
use russh::client;
use tokio::{io::AsyncWriteExt, sync::watch};
use tokio_util::sync::CancellationToken;

/// Captured ordinary-file listing attributes for a user-reviewed repeat
/// selection. SFTP v3 has no stable object identifier; this rejects observed
/// type/length/mtime changes, not same-metadata replacement.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RemoteDownloadStamp {
    entry: Entry,
}

impl RemoteDownloadStamp {
    pub fn capture(entry: &Entry) -> Reply<Self> {
        let parent = remote_file_path(&entry.path).ok_or("远端文件路径无效。")?;
        if !entry.is_regular
            || entry.is_dir
            || !entry.allows_delete()
            || entry.size.is_none()
            || entry.modified.is_none()
            || child_path(parent, &entry.name) != entry.path
        {
            return Err("远端文件类型、长度或修改时间无法核对，请重新选择。".into());
        }
        Ok(Self {
            entry: entry.clone(),
        })
    }

    pub fn entry(&self) -> &Entry {
        &self.entry
    }

    pub fn matches_listing(&self, listing: &Listing) -> bool {
        remote_file_path(&self.entry.path) == Some(listing.path.as_str())
            && listing
                .entries
                .iter()
                .filter(|entry| entry.path == self.entry.path)
                .count()
                == 1
            && listing.entries.contains(&self.entry)
    }

    fn matches_attrs(&self, attrs: &FileAttributes) -> bool {
        attrs.file_type().is_file()
            && attrs.size == self.entry.size
            && attrs.mtime == self.entry.modified
    }
}

pub(super) struct Download {
    pub(super) remote: String,
    pub(super) local: LocalDestinationStamp,
    pub(super) expected: Option<RemoteDownloadStamp>,
    pub(super) state: watch::Sender<UploadState>,
    pub(super) stop: CancellationToken,
}

impl Download {
    pub(super) async fn run<H: client::Handler>(&self, ssh: &client::Handle<H>) -> UploadState {
        use UploadState::*;
        if self.stop.is_cancelled() {
            return Cancelled;
        }
        // Validate the actual parent chosen at admission BEFORE any SFTP INIT
        // or local content write. Do not resolve a replacement as a new parent.
        let local = self.local.clone();
        let lease = match tokio::task::spawn_blocking(move || local.open()).await {
            Ok(Ok(lease)) => lease,
            Ok(Err(reason)) => return Failed(reason),
            Err(_) => return Failed("无法核对本地目标父目录。".into()),
        };
        if self.stop.is_cancelled() {
            return Cancelled;
        }
        let sftp = match open_cancellable_typed(ssh, Some(&self.stop)).await {
            _ if self.stop.is_cancelled() => return Cancelled,
            Ok(sftp) => sftp,
            Err(reason) => return UploadState::sftp_setup_failed(reason, true),
        };
        match self.download(&sftp, lease).await {
            Ok(true) => Complete,
            Ok(false) => Cancelled,
            // A cancelled transfer with uncertain cleanup is a FAILURE,
            // not a falsely clean cancellation.
            Err(reason) => Failed(reason),
        }
    }

    async fn download(&self, sftp: &Negotiated, lease: DestinationLease) -> Reply<bool> {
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
        if let Some(expected) = &self.expected
            && (expected.entry.path != self.remote || !expected.matches_attrs(&original))
        {
            return Err("此前核对的远端文件属性已变化，请重新选择；未创建本地暂存。".into());
        }
        let total = download_length(&original)?;
        if !set_transfer_state(
            &self.state,
            &self.stop,
            UploadState::Running { bytes: 0, total },
        ) {
            return Ok(false);
        }
        let (stage, file) = tokio::task::spawn_blocking(move || {
            let mut stage = TreeStage::new(lease, false)?;
            match stage.reserve_payload(total) {
                Ok(file) => Ok((stage, file)),
                Err(reason) => Err(stage.with_cleanup_error(reason)),
            }
        })
        .await
        .map_err(|_| "无法准备本地下载；可能留有暂存对象。")??;
        let mut file = File::from_std(file);
        let copied = self.copy_to_stage(sftp, &mut file, total, &original).await;
        // Complete any pending tokio local write before explicit cleanup.
        let flushed = file.flush().await;
        drop(file.into_std().await);
        let copied = match (copied, flushed) {
            (Ok(true), Ok(())) => Ok(true),
            (Ok(false), Ok(())) => Ok(false),
            (Err(error), _) => Err(error),
            (_, Err(_)) => Err("本地暂存写入未能确认。".into()),
        };
        if matches!(copied, Ok(true))
            && set_transfer_state(&self.state, &self.stop, UploadState::Publishing)
        {
            tokio::task::spawn_blocking(move || stage.publish_payload())
                .await
                .map_err(|_| "未收到下载提交结果，请核对本地目标；不会自动重试。")??;
            return Ok(true);
        }
        let cleaned = tokio::task::spawn_blocking(move || stage.cleanup())
            .await
            .map_err(|_| "未收到暂存清理结果，请核对原父目录。")?;
        match (copied, cleaned) {
            (Err(reason), Ok(())) => Err(reason),
            (Ok(_), Ok(())) => Ok(false),
            (Err(reason), Err(cleanup)) => Err(format!("{reason} {cleanup}")),
            (_, Err(cleanup)) => Err(cleanup),
        }
    }

    async fn copy_to_stage(
        &self,
        sftp: &Negotiated,
        file: &mut File,
        total: u64,
        original: &FileAttributes,
    ) -> Reply<bool> {
        let handle = tokio::select! {
            biased;
            _ = self.stop.cancelled() => return Ok(false),
            result = sftp.open(&self.remote, OpenFlags::READ, FileAttributes::default()) =>
                result.map_err(|_| "无法打开远端文件。")?.handle,
        };
        let copied = tokio::select! {
            biased;
            _ = self.stop.cancelled() => Ok(false),
            result = copy_checked(sftp, &self.remote, &handle, file, total, original, |bytes| {
                self.state.send_replace(UploadState::Running { bytes, total });
            }) => result.map(|()| true),
        };
        let closed = tokio::select! {
            biased;
            _ = self.stop.cancelled() => return Ok(false),
            result = sftp.close(handle) => result.map_err(|_| "远端未确认文件关闭。"),
        };
        if !copied? {
            return Ok(false);
        }
        closed?;
        file.sync_all()
            .await
            .map_err(|_| "无法完成本地文件写入。")?;
        Ok(true)
    }
}

pub(super) async fn copy_checked(
    sftp: &Sftp,
    remote: &str,
    handle: &str,
    file: &mut File,
    total: u64,
    original: &FileAttributes,
    mut report: impl FnMut(u64),
) -> Reply<()> {
    let opened = sftp
        .fstat(handle)
        .await
        .map_err(|_| "无法核对远端文件。")?
        .attrs;
    check_download_revision(original, &opened, total)?;
    let named = sftp
        .lstat(remote)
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
                report(bytes);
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
        .lstat(remote)
        .await
        .map_err(|_| "无法复核远端路径。")?
        .attrs;
    check_download_revision(original, &after, total)?;
    check_download_revision(original, &named, total)?;
    let directory = remote_file_path(remote).expect("already validated");
    check_directory(directory, &canonicalize(sftp, directory).await?)?;
    file.flush().await.map_err(|_| "写入本地下载失败。".into())
}

fn download_length(attrs: &FileAttributes) -> Reply<u64> {
    if !attrs.file_type().is_file() {
        return Err("只支持下载普通文件，不能下载目录、符号链接或设备。".into());
    }
    attrs
        .size
        .ok_or_else(|| "服务器未提供文件长度，无法安全完成下载。".into())
}

pub(super) fn check_download_revision(
    a: &FileAttributes,
    b: &FileAttributes,
    total: u64,
) -> Reply<()> {
    if download_length(b)? != total || a.mtime != b.mtime {
        return Err("下载期间远端文件已变化，请刷新。".into());
    }
    Ok(())
}

pub(super) fn ordinary_windows_leaf(leaf: &str) -> bool {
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

#[cfg(test)]
mod retry_source_tests {
    use super::*;
    #[test]
    fn remote_retry_stamp_requires_exact_ordinary_metadata_and_matches_unique_listing() {
        let entry = Entry {
            name: "a".into(),
            path: "/work/a".into(),
            is_dir: false,
            is_regular: true,
            size: Some(1),
            modified: Some(2),
        };
        let stamp = RemoteDownloadStamp::capture(&entry).unwrap();
        let listing = Listing {
            path: "/work".into(),
            entries: vec![entry.clone()],
            skipped: 0,
        };
        assert!(stamp.matches_listing(&listing));
        let mut changed = listing.clone();
        changed.entries[0].modified = Some(3);
        assert!(!stamp.matches_listing(&changed));
        changed.entries[0] = entry.clone();
        changed.entries.push(entry.clone());
        assert!(!stamp.matches_listing(&changed));
        changed.entries.pop();
        changed.path = "/other".into();
        assert!(!stamp.matches_listing(&changed));
        for unsupported in [
            Entry {
                name: "other".into(),
                ..entry.clone()
            },
            Entry {
                is_dir: true,
                ..entry.clone()
            },
            Entry {
                is_regular: false,
                ..entry.clone()
            },
            Entry {
                size: None,
                ..entry.clone()
            },
            Entry {
                modified: None,
                ..entry.clone()
            },
        ] {
            assert!(RemoteDownloadStamp::capture(&unsupported).is_err());
        }
    }
}
