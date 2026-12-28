//! Download one bounded tree to a private sibling stage, then publish once.
use russh::client;
use std::{sync::Arc, time::Duration};
use tokio::{
    io::AsyncWriteExt,
    sync::watch,
    task::spawn_blocking,
    time::{Instant, timeout, timeout_at},
};
use tokio_util::sync::CancellationToken;

use super::{
    FileAttributes, LocalDestinationStamp, OpenFlags, Reply, Sftp, UploadState, canonicalize,
    check_directory,
    download::{check_download_revision, copy_checked},
    open_cancellable, remote_file_path, set_transfer_state,
    tree_manifest::{TreeFile, TreeManifest, discover, recheck_directory},
    tree_publish::TreeStage,
};

const COPY_LIMIT: Duration = Duration::from_secs(45 * 60);
const CHECK_LIMIT: Duration = Duration::from_secs(120);
const CANCELED: &str = "目录下载已取消。";

pub(super) struct TreeDownload {
    pub(super) remote: String,
    pub(super) local: LocalDestinationStamp,
    pub(super) state: watch::Sender<UploadState>,
    pub(super) stop: CancellationToken,
}

impl TreeDownload {
    pub(super) async fn run<H: client::Handler>(&self, ssh: &client::Handle<H>) -> UploadState {
        use UploadState::*;
        if !set_transfer_state(&self.state, &self.stop, TreeScanning) {
            return Cancelled;
        }
        let local = self.local.clone();
        let lease = match spawn_blocking(move || local.open()).await {
            Ok(Ok(lease)) => lease,
            Ok(Err(reason)) => return Failed(reason),
            Err(_) => return Failed("无法核对本地目标父目录。".into()),
        };
        if self.stop.is_cancelled() {
            return Cancelled;
        }
        let sftp = match open_cancellable(ssh, Some(&self.stop)).await {
            _ if self.stop.is_cancelled() => return Cancelled,
            Ok(sftp) => sftp,
            Err(reason) => return Failed(reason),
        };
        let manifest = match discover(&sftp, &self.remote, &self.stop).await {
            _ if self.stop.is_cancelled() => return Cancelled,
            Ok(manifest) => manifest,
            Err(reason) => return Failed(reason),
        };
        // Reserve the complete known namespace exclusively, inside the
        // revalidated destination lease, before remote content reads.
        let dirs: Vec<_> = manifest
            .dirs
            .iter()
            .filter(|dir| !dir.relative.is_empty())
            .map(|dir| dir.relative.clone())
            .collect();
        let files: Vec<_> = manifest
            .files
            .iter()
            .map(|file| (file.relative.clone(), file.size))
            .collect();
        let stop = self.stop.clone();
        let stage = match spawn_blocking(move || {
            let mut stage = TreeStage::new(lease, true)?;
            let reserved = (|| -> Reply<()> {
                for relative in dirs {
                    if stop.is_cancelled() {
                        return Err(CANCELED.into());
                    }
                    stage.reserve_dir(&relative)?;
                }
                for (relative, size) in files {
                    if stop.is_cancelled() {
                        return Err(CANCELED.into());
                    }
                    stage.reserve_file(&relative, size)?;
                }
                Ok(())
            })();
            match reserved {
                Ok(()) => Ok(stage),
                Err(reason) => Err(stage.with_cleanup_error(reason)),
            }
        })
        .await
        {
            Ok(Ok(stage)) => Arc::new(stage),
            Ok(Err(reason)) if reason == CANCELED => return Cancelled,
            Ok(Err(reason)) => return Failed(reason),
            Err(_) => return Failed("无法准备本地暂存目录，可能有残留。".into()),
        };
        let result = self.populate(&sftp, &manifest, &stage).await;
        // All blocking open helpers have completed before publishing/cleanup.
        let stage = match Arc::try_unwrap(stage) {
            Ok(stage) => stage,
            Err(_) => return Failed("暂存访问尚未确认结束，请核对原本地父目录。".into()),
        };
        if result.is_ok() && set_transfer_state(&self.state, &self.stop, Publishing) {
            return match spawn_blocking(move || stage.publish()).await {
                Ok(Ok(())) => Complete,
                Ok(Err(reason)) => Failed(reason),
                Err(_) => Failed("目录提交结果未知，请核对本地目标；不会自动重试。".into()),
            };
        }
        let cleaned = spawn_blocking(move || stage.cleanup()).await;
        match (result, cleaned) {
            (Ok(()) | Err(_), Ok(Ok(()))) if self.stop.is_cancelled() => Cancelled,
            (Err(reason), Ok(Ok(()))) => Failed(reason),
            (Err(reason), Ok(Err(cleanup))) => Failed(format!("{reason} {cleanup}")),
            (_, Ok(Err(reason))) => Failed(reason),
            (_, Err(_)) => Failed("未收到暂存清理结果，请核对原目标父目录。".into()),
            (Ok(()), Ok(Ok(()))) => Cancelled,
        }
    }

    async fn populate(
        &self,
        sftp: &Sftp,
        manifest: &TreeManifest,
        stage: &Arc<TreeStage>,
    ) -> Reply<()> {
        self.progress(manifest, 0, 0);
        let deadline = Instant::now() + COPY_LIMIT;
        let mut copied = 0;
        for (count, file) in manifest.files.iter().enumerate() {
            self.not_cancelled()?;
            self.copy_one(sftp, file, stage, deadline, |bytes| {
                self.progress(manifest, count, copied + bytes);
            })
            .await?;
            copied += file.size;
            self.progress(manifest, count + 1, copied);
        }
        timeout(CHECK_LIMIT, async {
            for dir in &manifest.dirs {
                recheck_directory(sftp, &dir.remote, &dir.attrs, &self.stop).await?;
            }
            Ok::<(), String>(())
        })
        .await
        .map_err(|_| "复核远端目录超时。")??;
        self.not_cancelled()
    }

    async fn copy_one(
        &self,
        sftp: &Sftp,
        node: &TreeFile,
        stage: &Arc<TreeStage>,
        deadline: Instant,
        progress: impl FnMut(u64),
    ) -> Reply<()> {
        // Reopen only the exact reserved regular object through its
        // verified directory chain; no truncate or link following.
        let stage = stage.clone();
        let relative = node.relative.clone();
        let opened = spawn_blocking(move || stage.open_file(&relative))
            .await
            .map_err(|_| "无法安全打开暂存文件。")??;
        let mut file = tokio::fs::File::from_std(opened);
        self.not_cancelled()?;
        let handle = tokio::select! {
            biased;
            _ = self.stop.cancelled() => return Err(CANCELED.into()),
            result = timeout_at(deadline, async {
                let parent = remote_file_path(&node.remote).ok_or("远端文件路径无效。")?;
                check_directory(parent, &canonicalize(sftp, parent).await?)?;
                let attrs = sftp.lstat(&node.remote).await.map_err(|_| "无法复核远端文件。")?;
                check_download_revision(&node.attrs, &attrs.attrs, node.size)?;
                sftp.open(&node.remote, OpenFlags::READ, FileAttributes::default())
                    .await.map(|reply| reply.handle).map_err(|_| "无法打开远端文件。".to_owned())
            }) => result.map_err(|_| "目录下载超时。")??,
        };
        let copied = tokio::select! {
            biased;
            _ = self.stop.cancelled() => Err(CANCELED.into()),
            result = timeout_at(
                deadline,
                copy_checked(sftp, &node.remote, &handle, &mut file, node.size, &node.attrs, progress)
            ) => result.unwrap_or_else(|_| Err("目录下载超时。".into())),
        };
        if let Err(reason) = copied {
            // A local write may already be in flight. Flush before the stage
            // is removed; the failed job drops its dedicated SFTP session.
            let _ = file.flush().await;
            drop(file.into_std().await);
            return Err(reason);
        }
        tokio::select! {
            biased;
            _ = self.stop.cancelled() => return Err(CANCELED.into()),
            result = timeout_at(deadline, sftp.close(handle)) =>
                result.map_err(|_| "目录下载超时。")?.map_err(|_| "远端未确认文件关闭。")?,
        };
        let synced = file
            .sync_all()
            .await
            .map_err(|_| "无法完成暂存文件写入。".into());
        drop(file.into_std().await);
        synced
    }

    fn progress(&self, manifest: &TreeManifest, files: usize, bytes: u64) {
        self.state.send_replace(UploadState::TreeRunning {
            bytes,
            total: manifest.total_bytes,
            files,
            file_count: manifest.files.len(),
        });
    }

    fn not_cancelled(&self) -> Reply<()> {
        if self.stop.is_cancelled() {
            Err(CANCELED.into())
        } else {
            Ok(())
        }
    }
}
