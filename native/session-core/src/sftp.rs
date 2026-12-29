//! 每一代 SSH 连接独立持有 Files 队列。目录查询、文本读取以及分别串行的上传、下载
//! 与 PTY 共用已认证的连接，各用独立子通道，不执行 shell 命令。
use std::{
    collections::HashSet,
    ops::Deref,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use russh::{ChannelMsg, client};
use russh_sftp::{
    client::{RawSftpSession as Sftp, error::Error},
    protocol::{FileAttributes, OpenFlags, Packet, StatusCode},
};
use tokio::{
    fs::File,
    io::{self, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{mpsc, oneshot, watch},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

mod change;
pub mod delete_batch;
mod download;
mod local_destination;
mod local_tree_manifest;
mod properties;
mod tree_delete;
mod tree_download;
mod tree_manifest;
mod tree_publish;
mod tree_upload;
#[cfg(windows)]
mod windows_stage;
use change::Change;
pub use change::{ChangeState, ChangeTask};
use download::Download;
pub use download::RemoteDownloadStamp;
pub use local_destination::{LocalDestinationParent, LocalDestinationStamp};
pub use local_tree_manifest::LocalSourceStamp;
use local_tree_manifest::{RegularSourceStamp, open_regular_source};
pub use properties::{FileKind, FileProperties, PropertiesTask};
use tree_delete::{PlanRequest, TreeDelete};
pub use tree_delete::{
    TreeDeleteItem, TreeDeletePhase, TreeDeletePlan, TreeDeletePlanTask, TreeDeleteReceipt,
    TreeDeleteStatus, TreeDeleteTask,
};
use tree_download::TreeDownload;
use tree_upload::TreeUpload;

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Entry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub is_regular: bool,
    pub size: Option<u64>,
    pub modified: Option<u32>,
}

impl Entry {
    pub fn allows_delete(&self) -> bool {
        (self.is_dir ^ self.is_regular)
            && self.path.len() <= 4096
            && canonical_path(&self.path)
            && valid_leaf(&self.name)
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Listing {
    pub path: String,
    pub entries: Vec<Entry>,
    pub skipped: usize,
}

type Reply<T> = Result<T, String>;
pub const TEXT_MAX_BYTES: usize = 1024 * 1024;
pub const DOWNLOAD_BATCH_MAX: usize = 16;
const TEXT_LIMIT: &str = "文本超过 1 MiB，未打开或上传。";
const TEXT_ENCODING: &str = "仅支持不含 NUL 的 UTF-8 文本。";
const POSIX_RENAME: &str = "posix-rename@openssh.com";
const NO_REPLACE: &str = "服务器未协商 POSIX 原子替换，请使用另存为。";
const CONFLICT: &str = "远端原文件的内容或属性已变化，未覆盖；请先比较或另存为。";

/// 每次刷新都使用新的返回通道。切换目录时丢弃旧任务即可取消旧列表。
pub struct ListTask(Option<oneshot::Receiver<Reply<Listing>>>);

impl ListTask {
    pub fn poll(&mut self) -> Option<Reply<Listing>> {
        poll_response(&mut self.0, "SFTP 列表请求已中止。")
    }
}

/// 文件内容保留原始 BOM 和换行字节。丢弃任务会取消待处理的读取。
pub struct TextTask {
    response: Option<oneshot::Receiver<Reply<TextImage>>>,
    stop: CancellationToken,
    owner: Arc<()>,
    path: String,
}

pub struct TextSnapshot {
    pub text: String,
    pub baseline: Option<TextBaseline>,
}

// 连接、路径、原始文本和可验证属性必须一同来自已完成的读取。
#[derive(Clone)]
pub struct TextBaseline {
    owner: Arc<()>,
    path: String,
    text: Arc<str>,
    metadata: TextMetadata,
}

struct TextImage {
    text: String,
    metadata: Option<TextMetadata>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct TextMetadata {
    uid: u32,
    gid: u32,
    mode: u32,
    size: u64,
    mtime: u32,
}

impl TextMetadata {
    fn from_attrs(attrs: &FileAttributes) -> Option<Self> {
        let mode = attrs.permissions?;
        if !attrs.file_type().is_file() || mode & 0o7022 != 0 {
            return None;
        }
        Some(Self {
            uid: attrs.uid?,
            gid: attrs.gid?,
            mode: mode & 0o777,
            size: attrs.size?,
            mtime: attrs.mtime?,
        })
    }
}

impl TextTask {
    pub fn poll(&mut self) -> Option<Reply<String>> {
        self.poll_image()
            .map(|result| result.map(|image| image.text))
    }

    pub fn poll_snapshot(&mut self) -> Option<Reply<TextSnapshot>> {
        self.poll_image().map(|result| {
            result.map(|image| TextSnapshot {
                baseline: image.metadata.map(|metadata| TextBaseline {
                    owner: self.owner.clone(),
                    path: self.path.clone(),
                    text: Arc::from(image.text.as_str()),
                    metadata,
                }),
                text: image.text,
            })
        })
    }

    fn poll_image(&mut self) -> Option<Reply<TextImage>> {
        let closed = "SFTP 文本读取已中止。";
        if self.stop.is_cancelled() {
            return self.response.take().map(|_| Err(closed.into()));
        }
        poll_response(&mut self.response, closed)
    }
}

fn poll_response<T>(
    response: &mut Option<oneshot::Receiver<Reply<T>>>,
    closed: &str,
) -> Option<Reply<T>> {
    let result = match response.as_mut()?.try_recv() {
        Ok(result) => result,
        Err(oneshot::error::TryRecvError::Empty) => return None,
        Err(oneshot::error::TryRecvError::Closed) => Err(closed.into()),
    };
    *response = None;
    Some(result)
}

/// Actual stage of SFTP session setup, before any file operation. This is
/// protocol/control-flow evidence, not a classification of localized errors.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SftpOpenFailure {
    ChannelTimeout,
    ChannelUnavailable,
    SubsystemRequest,
    SubsystemRefused,
    SubsystemTimeout,
    Initialization,
    UnsupportedVersion,
    Cancelled,
}

impl SftpOpenFailure {
    pub fn message(self) -> &'static str {
        match self {
            Self::ChannelTimeout => "打开 SFTP 通道超时。",
            Self::ChannelUnavailable => "无法打开 SFTP 通道。",
            Self::SubsystemRequest => "无法请求 SFTP。",
            Self::SubsystemRefused => "服务器未启用 SFTP 或拒绝了请求。",
            Self::SubsystemTimeout => "请求 SFTP 超时。",
            Self::Initialization => "SFTP 初始化失败。",
            Self::UnsupportedVersion => "服务器未协商 SFTP v3。",
            Self::Cancelled => "SFTP 已取消。",
        }
    }

    pub fn permits_explicit_retry(self) -> bool {
        matches!(
            self,
            Self::ChannelTimeout
                | Self::ChannelUnavailable
                | Self::SubsystemRequest
                | Self::SubsystemRefused
                | Self::SubsystemTimeout
                | Self::Initialization
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UploadState {
    Queued,
    TreeScanning,
    Running {
        bytes: u64,
        total: u64,
    },
    TreeRunning {
        bytes: u64,
        total: u64,
        files: usize,
        file_count: usize,
    },
    Publishing,
    Complete,
    Cancelled,
    Failed(String),
    // Restricted ordinary-file transfers only: an actual SFTP setup error
    // returned before any file mutation was sent or local stage created.
    // All other failures (including identity changes) remain non-retryable.
    FailedBeforeWrite(SftpOpenFailure),
}

impl UploadState {
    pub fn is_finished(&self) -> bool {
        matches!(
            self,
            Self::Complete | Self::Cancelled | Self::Failed(_) | Self::FailedBeforeWrite(_)
        )
    }

    pub fn is_failure(&self) -> bool {
        matches!(self, Self::Failed(_) | Self::FailedBeforeWrite(_))
    }

    pub fn retry_before_write(&self) -> Option<SftpOpenFailure> {
        match self {
            Self::FailedBeforeWrite(reason) if reason.permits_explicit_retry() => Some(*reason),
            _ => None,
        }
    }

    fn sftp_setup_failed(reason: SftpOpenFailure, eligible_file: bool) -> Self {
        if eligible_file && reason.permits_explicit_retry() {
            Self::FailedBeforeWrite(reason)
        } else {
            Self::Failed(reason.message().into())
        }
    }
}

const UNKNOWN: &str = "未收到发布确认，请刷新远端目录核对结果。";

pub struct UploadTask {
    state: watch::Receiver<UploadState>,
    download: bool,
    tree: bool,
    remote_tree: Option<String>,
    stop: CancellationToken,
}

impl UploadTask {
    pub fn state(&self) -> UploadState {
        let closed = self.state.has_changed().is_err();
        let state = self.state.borrow().clone();
        match state {
            UploadState::Queued if self.stop.is_cancelled() || closed => UploadState::Cancelled,
            UploadState::TreeScanning if closed && self.remote_tree.is_some() => {
                UploadState::Failed("目录上传准备中断，未发送远端创建请求。".into())
            }
            UploadState::TreeRunning { .. } if closed && self.remote_tree.is_some() => {
                UploadState::Failed(format!(
                    "目录上传中断，远端结果未知，请核对目标；可能留有部分文件，不会自动重试：{}",
                    self.remote_tree.as_deref().unwrap_or_default()
                ))
            }
            UploadState::TreeScanning | UploadState::TreeRunning { .. } if closed => {
                UploadState::Failed("目录下载中断，未发布目标；本地可能留有暂存目录。".into())
            }
            UploadState::Running { .. } if closed => UploadState::Failed(
                if self.download {
                    "下载中断，未发布目标文件；本地可能留有暂存对象。"
                } else {
                    "上传中断，远端可能留有临时文件。"
                }
                .into(),
            ),
            UploadState::Publishing if closed => UploadState::Failed(
                if self.tree && self.download {
                    "未收到目录提交结果，请核对本地目标；不会自动重试。"
                } else if self.download {
                    "未收到下载提交结果，请核对本地目标。"
                } else {
                    UNKNOWN
                }
                .into(),
            ),
            other => other,
        }
    }

    /// 与开始发布共用同一状态锁。已经发起的发布只能等待结果，不能承诺撤销。
    pub fn cancel(&self) {
        let state = self.state.borrow();
        if matches!(
            *state,
            UploadState::Queued
                | UploadState::TreeScanning
                | UploadState::Running { .. }
                | UploadState::TreeRunning { .. }
        ) {
            self.stop.cancel();
        }
    }
}

impl Drop for UploadTask {
    fn drop(&mut self) {
        self.cancel();
    }
}

struct ReadRequest<T> {
    path: String,
    reply: oneshot::Sender<Reply<T>>,
}

enum UploadSource {
    Local {
        path: PathBuf,
        admission: Option<LocalSourceStamp>,
    },
    Text(String),
}

struct Upload {
    source: UploadSource,
    directory: String,
    destination: String,
    replacement: Option<TextBaseline>,
    state: watch::Sender<UploadState>,
    stop: CancellationToken,
}

enum WriteJob {
    Upload(Upload),
    Change(Change),
    Tree(TreeUpload),
    DeleteTree(TreeDelete),
}

enum DownloadJob {
    File(Download),
    Tree(TreeDownload),
}

pub(crate) struct Client {
    owner: Arc<()>,
    lists: mpsc::Sender<ReadRequest<Listing>>,
    texts: mpsc::Sender<ReadRequest<TextImage>>,
    properties: mpsc::Sender<ReadRequest<FileProperties>>,
    writes: mpsc::Sender<WriteJob>,
    plans: mpsc::Sender<PlanRequest>,
    downloads: mpsc::Sender<DownloadJob>,
    stop: CancellationToken,
}

pub(crate) struct Worker {
    lists: mpsc::Receiver<ReadRequest<Listing>>,
    texts: mpsc::Receiver<ReadRequest<TextImage>>,
    properties: mpsc::Receiver<ReadRequest<FileProperties>>,
    writes: mpsc::Receiver<WriteJob>,
    plans: mpsc::Receiver<PlanRequest>,
    downloads: mpsc::Receiver<DownloadJob>,
    pub stop: CancellationToken,
}

pub(crate) fn pair() -> (Client, Worker) {
    let (list_tx, lists) = mpsc::channel(8);
    let (text_tx, texts) = mpsc::channel(2);
    let (properties_tx, properties) = mpsc::channel(2);
    let (write_tx, writes) = mpsc::channel(32);
    let (plan_tx, plans) = mpsc::channel(2);
    let (download_tx, downloads) = mpsc::channel(32);
    let stop = CancellationToken::new();
    (
        Client {
            owner: Arc::new(()),
            lists: list_tx,
            texts: text_tx,
            properties: properties_tx,
            writes: write_tx,
            plans: plan_tx,
            downloads: download_tx,
            stop: stop.clone(),
        },
        Worker {
            lists,
            texts,
            properties,
            writes,
            plans,
            downloads,
            stop,
        },
    )
}

impl Client {
    pub fn stop(&self) {
        self.stop.cancel();
    }

    pub fn list(&self, path: &str) -> Result<ListTask, String> {
        if path != "." && (!path.starts_with('/') || !safe_text(path)) {
            return Err("请使用有效的远端绝对路径。".into());
        }
        let (reply, response) = oneshot::channel();
        self.lists
            .try_send(ReadRequest {
                path: path.into(),
                reply,
            })
            .map_err(|_| "列表请求繁忙或连接已结束，请刷新。")?;
        Ok(ListTask(Some(response)))
    }

    pub fn read_text(&self, path: &str) -> Result<TextTask, String> {
        if remote_file_path(path).is_none() {
            return Err("请使用有效的远端绝对文件路径。".into());
        }
        let (reply, response) = oneshot::channel();
        self.texts
            .try_send(ReadRequest {
                path: path.into(),
                reply,
            })
            .map_err(|_| "文本读取繁忙或连接已结束，请重试。")?;
        Ok(TextTask {
            response: Some(response),
            stop: self.stop.clone(),
            owner: self.owner.clone(),
            path: path.into(),
        })
    }

    pub fn upload(&self, local: PathBuf, directory: &str) -> Result<UploadTask, String> {
        self.upload_local(local, directory, None)
    }

    pub fn upload_stamped(&self, stamp: LocalSourceStamp, directory: &str) -> Reply<UploadTask> {
        if stamp.is_tree() {
            return Err("请选择普通文件来源。".into());
        }
        self.upload_local(stamp.path().to_path_buf(), directory, Some(stamp))
    }

    fn upload_local(
        &self,
        local: PathBuf,
        directory: &str,
        admission: Option<LocalSourceStamp>,
    ) -> Reply<UploadTask> {
        if !canonical_path(directory) || !local.is_absolute() {
            return Err("请选择有效的远端目录及本地绝对文件路径。".into());
        }
        let name = local
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| valid_leaf(name))
            .ok_or("不支持该文件名。")?;
        let destination = child_path(directory, name);
        self.enqueue(
            UploadSource::Local {
                path: local,
                admission,
            },
            directory,
            destination,
            None,
        )
    }

    pub fn upload_tree(&self, local: PathBuf, directory: &str) -> Reply<UploadTask> {
        self.upload_tree_local(local, directory, None)
    }

    pub fn upload_tree_stamped(
        &self,
        stamp: LocalSourceStamp,
        directory: &str,
    ) -> Reply<UploadTask> {
        if !stamp.is_tree() {
            return Err("请选择普通目录来源。".into());
        }
        self.upload_tree_local(stamp.path().to_path_buf(), directory, Some(stamp))
    }

    fn upload_tree_local(
        &self,
        local: PathBuf,
        directory: &str,
        admission: Option<LocalSourceStamp>,
    ) -> Reply<UploadTask> {
        if !canonical_path(directory) || !local.is_absolute() {
            return Err("请选择有效的远端绝对目录及本地绝对目录。".into());
        }
        let name = local
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| valid_leaf(name) && download::ordinary_windows_leaf(name))
            .ok_or("不支持该目录名称。")?;
        let root = child_path(directory, name);
        if root.len() > 4096 {
            return Err("远端目标目录路径过长。".into());
        }
        let stop = self.stop.child_token();
        let (state, events) = watch::channel(UploadState::Queued);
        self.writes
            .try_send(WriteJob::Tree(TreeUpload {
                local,
                admission,
                directory: directory.into(),
                root: root.clone(),
                state,
                stop: stop.clone(),
            }))
            .map_err(|_| "上传队列已满或连接已结束。")?;
        Ok(UploadTask {
            state: events,
            download: false,
            tree: true,
            remote_tree: Some(root),
            stop,
        })
    }

    /// Direct clients capture the actual local parent at admission as well.
    /// GUI callers capture in a background executor, before queueing.
    pub fn download(&self, remote: &str, local: PathBuf) -> Reply<UploadTask> {
        remote_file_path(remote).ok_or("请使用有效的远端绝对文件路径。")?;
        self.download_stamped(remote, LocalDestinationStamp::capture(&local)?)
    }

    pub fn download_stamped(
        &self,
        remote: &str,
        local: LocalDestinationStamp,
    ) -> Reply<UploadTask> {
        remote_file_path(remote).ok_or("请使用有效的远端绝对文件路径。")?;
        self.download_file_admission(remote, local, None)
    }

    /// Ordinary download with the caller's previously observed remote type,
    /// length and mtime. This is a metadata guard, not a remote inode token.
    pub fn download_stamped_checked(
        &self,
        remote: &str,
        local: LocalDestinationStamp,
        expected: RemoteDownloadStamp,
    ) -> Reply<UploadTask> {
        if expected.entry().path != remote {
            return Err("此前核对的远端文件路径不匹配，请重新选择。".into());
        }
        self.download_file_admission(remote, local, Some(expected))
    }

    fn download_file_admission(
        &self,
        remote: &str,
        local: LocalDestinationStamp,
        expected: Option<RemoteDownloadStamp>,
    ) -> Reply<UploadTask> {
        remote_file_path(remote).ok_or("请使用有效的远端绝对文件路径。")?;
        let (job, task) = self.prepare_file_download(remote.into(), local, expected);
        self.downloads
            .try_send(job)
            .map_err(|_| "下载队列已满或连接已结束。")?;
        Ok(task)
    }

    /// One shared observed parent identity, one slot per selected ordinary
    /// file or directory. Completion is independent, no overwrite/merge/retry.
    pub fn download_batch(
        &self,
        directory: &str,
        entries: &[Entry],
        local_parent: &Path,
    ) -> Reply<Vec<UploadTask>> {
        let specs = batch_download_specs(directory, entries, local_parent)?;
        let parent = LocalDestinationParent::capture(local_parent)?;
        let prepared: Reply<Vec<_>> = specs
            .into_iter()
            .map(|spec| {
                let local = parent.target(&spec.local)?;
                Ok(if spec.tree {
                    self.prepare_tree_download(spec.remote, local)
                } else {
                    self.prepare_file_download(spec.remote, local, None)
                })
            })
            .collect();
        let (jobs, tasks): (Vec<_>, Vec<_>) = prepared?.into_iter().unzip();
        let permits = self
            .downloads
            .try_reserve_many(jobs.len())
            .map_err(|_| "下载队列空位不足或连接已结束，整批未入队。")?;
        for (permit, job) in permits.zip(jobs) {
            permit.send(job);
        }
        Ok(tasks)
    }

    fn prepare_file_download(
        &self,
        remote: String,
        local: LocalDestinationStamp,
        expected: Option<RemoteDownloadStamp>,
    ) -> (DownloadJob, UploadTask) {
        let stop = self.stop.child_token();
        let (state, events) = watch::channel(UploadState::Queued);
        (
            DownloadJob::File(Download {
                remote,
                local,
                expected,
                state,
                stop: stop.clone(),
            }),
            UploadTask {
                state: events,
                download: true,
                tree: false,
                remote_tree: None,
                stop,
            },
        )
    }

    pub fn download_tree(&self, remote: &str, local: PathBuf) -> Reply<UploadTask> {
        remote_file_path(remote).ok_or("请选择一个普通远端目录，不能下载根目录。")?;
        self.download_tree_stamped(remote, LocalDestinationStamp::capture(&local)?)
    }

    pub fn download_tree_stamped(
        &self,
        remote: &str,
        local: LocalDestinationStamp,
    ) -> Reply<UploadTask> {
        remote_file_path(remote).ok_or("请选择一个普通远端目录，不能下载根目录。")?;
        if local
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .is_none_or(|leaf| !valid_leaf(leaf) || !download::ordinary_windows_leaf(leaf))
        {
            return Err("请选择有效的本地目录名。".into());
        }
        let (job, task) = self.prepare_tree_download(remote.into(), local);
        self.downloads
            .try_send(job)
            .map_err(|_| "下载队列已满或连接已结束。")?;
        Ok(task)
    }

    fn prepare_tree_download(
        &self,
        remote: String,
        local: LocalDestinationStamp,
    ) -> (DownloadJob, UploadTask) {
        let stop = self.stop.child_token();
        let (state, events) = watch::channel(UploadState::Queued);
        (
            DownloadJob::Tree(TreeDownload {
                remote,
                local,
                state,
                stop: stop.clone(),
            }),
            UploadTask {
                state: events,
                download: true,
                tree: true,
                remote_tree: None,
                stop,
            },
        )
    }

    pub fn save_text_as(&self, path: &str, text: String) -> Result<UploadTask, String> {
        let directory = remote_file_path(path).ok_or("请使用有效的远端绝对文件路径。")?;
        validate_text_bytes(text.as_bytes())?;
        self.enqueue(UploadSource::Text(text), directory, path.into(), None)
    }

    pub fn save_text(
        &self,
        path: &str,
        baseline: &TextBaseline,
        text: String,
    ) -> Result<UploadTask, String> {
        if !Arc::ptr_eq(&self.owner, &baseline.owner) || baseline.path != path {
            return Err("原连接或文件路径已变化，未覆盖。".into());
        }
        let directory = remote_file_path(path).ok_or("请使用有效的远端绝对文件路径。")?;
        validate_text_bytes(text.as_bytes())?;
        self.enqueue(
            UploadSource::Text(text),
            directory,
            path.into(),
            Some(baseline.clone()),
        )
    }

    pub fn plan_delete_tree(&self, directory: &str, root: &Entry) -> Reply<TreeDeletePlanTask> {
        let (job, task) =
            PlanRequest::new(directory, root, self.owner.clone(), self.stop.child_token())?;
        self.plans
            .try_send(job)
            .map_err(|_| "目录检查队列已满或连接已结束。")?;
        Ok(task)
    }

    pub fn delete_tree(&self, plan: TreeDeletePlan) -> Reply<TreeDeleteTask> {
        let (job, task) = TreeDelete::new(plan, &self.owner, self.stop.child_token())?;
        self.writes
            .try_send(WriteJob::DeleteTree(job))
            .map_err(|_| "远端写入队列已满或连接已结束。")?;
        Ok(task)
    }

    pub fn delete(&self, directory: &str, confirmed: &Entry) -> Reply<ChangeTask> {
        let (job, task) = Change::delete(directory, confirmed, self.stop.child_token())?;
        self.writes
            .try_send(WriteJob::Change(job))
            .map_err(|_| "远端写入队列已满或连接已结束。")?;
        Ok(task)
    }

    pub fn create_empty(&self, directory: &str, name: &str) -> Reply<ChangeTask> {
        let (job, task) = Change::create_empty(directory, name, self.stop.child_token())?;
        self.writes
            .try_send(WriteJob::Change(job))
            .map_err(|_| "远端写入队列已满或连接已结束。")?;
        Ok(task)
    }

    pub fn change(&self, directory: &str, source: Option<&str>, name: &str) -> Reply<ChangeTask> {
        let (job, task) = Change::new(directory, source, name, self.stop.child_token())?;
        self.writes
            .try_send(WriteJob::Change(job))
            .map_err(|_| "远端写入队列已满或连接已结束。")?;
        Ok(task)
    }

    fn enqueue(
        &self,
        source: UploadSource,
        directory: &str,
        destination: String,
        replacement: Option<TextBaseline>,
    ) -> Result<UploadTask, String> {
        let stop = self.stop.child_token();
        let (state, events) = watch::channel(UploadState::Queued);
        self.writes
            .try_send(WriteJob::Upload(Upload {
                source,
                directory: directory.into(),
                destination,
                replacement,
                state,
                stop: stop.clone(),
            }))
            .map_err(|_| "上传队列已满或连接已结束。")?;
        Ok(UploadTask {
            state: events,
            download: false,
            tree: false,
            remote_tree: None,
            stop,
        })
    }
}

/// Captured per-item target for queue admission. The worker still performs
/// real SFTP type/size validation and exclusive publication at dispatch.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct BatchDownloadSpec {
    pub remote: String,
    pub local: PathBuf,
    pub tree: bool,
}

/// Validate an entire mixed selection without starting any network task.
/// Names must be direct ordinary children of the same canonical directory.
/// Each selected directory is downloaded as its own bounded new tree.
pub fn batch_download_specs(
    directory: &str,
    entries: &[Entry],
    local_parent: &Path,
) -> Reply<Vec<BatchDownloadSpec>> {
    if !(2..=DOWNLOAD_BATCH_MAX).contains(&entries.len()) {
        return Err(format!(
            "请选择 2 至 {DOWNLOAD_BATCH_MAX} 个普通文件或目录。"
        ));
    }
    if directory.len() > 4096 || !canonical_path(directory) || !local_parent.is_absolute() {
        return Err("请选择同一个有效远端目录和一个本地绝对目标目录。".into());
    }
    let mut names = HashSet::with_capacity(entries.len());
    entries
        .iter()
        .map(|entry| {
            if !(entry.is_regular ^ entry.is_dir)
                || !valid_leaf(&entry.name)
                || !download::ordinary_windows_leaf(&entry.name)
                || entry.path.len() > 4096
                || entry.path != child_path(directory, &entry.name)
            {
                return Err("批量下载只接受同一目录中名称有效的普通文件或目录。".into());
            }
            // Portable early check across file and directory names. Filesystem
            // aliases beyond ASCII case are caught by exclusive publication.
            if !names.insert(entry.name.to_ascii_lowercase()) {
                return Err("同批目标名称冲突（含大小写差异），整批未入队。".into());
            }
            Ok(BatchDownloadSpec {
                remote: entry.path.clone(),
                local: local_parent.join(&entry.name),
                tree: entry.is_dir,
            })
        })
        .collect()
}

/// Kept for ordinary-file clients needing the previous tuple-only plan.
pub fn batch_download_paths(
    directory: &str,
    entries: &[Entry],
    local_parent: &Path,
) -> Reply<Vec<(String, PathBuf)>> {
    let specs = batch_download_specs(directory, entries, local_parent)?;
    if specs.iter().any(|spec| spec.tree) {
        return Err("此接口只接受普通文件。".into());
    }
    Ok(specs
        .into_iter()
        .map(|spec| (spec.remote, spec.local))
        .collect())
}

impl Drop for Client {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Worker {
    pub async fn run<H: client::Handler>(self, ssh: &client::Handle<H>) {
        let Self {
            lists,
            texts,
            properties,
            mut writes,
            mut plans,
            mut downloads,
            stop,
        } = self;
        let list_loop = read_loop(ssh, &stop, lists, read_directory, "读取目录超时，请重试。");
        let text_loop = read_loop(ssh, &stop, texts, read_text, "读取文本超时，请重试。");
        let properties_loop = read_loop(
            ssh,
            &stop,
            properties,
            properties::read_properties,
            "读取属性超时，请重试。",
        );
        let write_loop = async {
            loop {
                let Some(job) = (tokio::select! {
                    _ = stop.cancelled() => None,
                    request = writes.recv() => request,
                }) else {
                    break;
                };
                match job {
                    WriteJob::Upload(job) => {
                        let result = job.run(ssh).await;
                        job.state.send_replace(result);
                    }
                    WriteJob::Change(job) => job.run(ssh).await,
                    WriteJob::DeleteTree(job) => job.run(ssh).await,
                    WriteJob::Tree(job) => {
                        let result = job.run(ssh).await;
                        job.state.send_replace(result);
                    }
                }
            }
        };
        let plan_loop = async {
            loop {
                let Some(job) = (tokio::select! {
                    biased;
                    _ = stop.cancelled() => None,
                    request = plans.recv() => request,
                }) else {
                    break;
                };
                job.run(ssh).await;
            }
        };
        let download_loop = async {
            loop {
                let Some(job) = (tokio::select! {
                    biased;
                    _ = stop.cancelled() => None,
                    request = downloads.recv() => request,
                }) else {
                    break;
                };
                match job {
                    DownloadJob::File(job) => {
                        let result = job.run(ssh).await;
                        job.state.send_replace(result);
                    }
                    DownloadJob::Tree(job) => {
                        let result = job.run(ssh).await;
                        job.state.send_replace(result);
                    }
                }
            }
        };
        tokio::join!(
            list_loop,
            text_loop,
            properties_loop,
            write_loop,
            plan_loop,
            download_loop
        );
    }
}

fn set_transfer_state(
    state: &watch::Sender<UploadState>,
    stop: &CancellationToken,
    next: UploadState,
) -> bool {
    state.send_if_modified(|state| {
        if stop.is_cancelled() {
            return false;
        }
        *state = next;
        true
    })
}

async fn read_loop<H: client::Handler, T>(
    ssh: &client::Handle<H>,
    stop: &CancellationToken,
    mut requests: mpsc::Receiver<ReadRequest<T>>,
    read: impl AsyncFn(&Negotiated, &str) -> Reply<T>,
    timeout_message: &str,
) {
    loop {
        let Some(mut request) = (tokio::select! {
            biased;
            _ = stop.cancelled() => None,
            request = requests.recv() => request,
        }) else {
            break;
        };
        if request.reply.is_closed() {
            continue;
        }
        // russh 在 into_stream 前不会自动关闭通道。先收完开通应答，
        // 避免快速连续读取时遗留无人接收的 SSH 会话。
        let result = match open(ssh).await {
            Err(reason) => Err(reason),
            Ok(sftp) => tokio::select! {
                biased;
                _ = stop.cancelled() => break,
                _ = request.reply.closed() => continue,
                result = timeout(Duration::from_secs(30), read(&sftp, &request.path)) =>
                    result.unwrap_or_else(|_| Err(timeout_message.into())),
            },
        };
        let _ = request.reply.send(result);
    }
}

// russh-sftp 2.4 在解包前按对端声明的长度分配；在库之前限制单个响应，
// 防止不正确的帧长度触发巨额分配。流结束时两侧一并释放。
fn bounded_stream<S>(stream: S) -> io::DuplexStream
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let (app, proxy) = io::duplex(64 * 1024);
    let (mut input, mut output) = io::split(stream);
    let (mut requests, mut responses) = io::split(proxy);
    tokio::spawn(async move {
        let incoming = async {
            loop {
                let length = input.read_u32().await?;
                if !(1..=1024 * 1024).contains(&length) {
                    break;
                }
                responses.write_u32(length).await?;
                let mut packet = (&mut input).take(length.into());
                if io::copy(&mut packet, &mut responses).await? != u64::from(length) {
                    break;
                }
            }
            io::Result::Ok(())
        };
        tokio::select! {
            _ = incoming => (),
            _ = io::copy(&mut requests, &mut output) => (),
        }
    });
    app
}

struct Negotiated {
    raw: Sftp,
    posix_rename: bool,
}

impl Deref for Negotiated {
    type Target = Sftp;

    fn deref(&self) -> &Sftp {
        &self.raw
    }
}

async fn open<H: client::Handler>(ssh: &client::Handle<H>) -> Result<Negotiated, String> {
    open_cancellable(ssh, None).await
}

async fn sftp_stop_requested(stop: Option<&CancellationToken>) {
    match stop {
        Some(stop) => stop.cancelled().await,
        None => std::future::pending::<()>().await,
    }
}

async fn open_cancellable<H: client::Handler>(
    ssh: &client::Handle<H>,
    stop: Option<&CancellationToken>,
) -> Result<Negotiated, String> {
    open_cancellable_typed(ssh, stop)
        .await
        .map_err(|reason| reason.message().into())
}

async fn open_cancellable_typed<H: client::Handler>(
    ssh: &client::Handle<H>,
    stop: Option<&CancellationToken>,
) -> Result<Negotiated, SftpOpenFailure> {
    use SftpOpenFailure::*;
    // 收完开通应答再竞争取消，避免遗留还没转为可关闭 stream 的 russh 通道。
    let mut channel = timeout(Duration::from_secs(10), ssh.channel_open_session())
        .await
        .map_err(|_| ChannelTimeout)?
        .map_err(|_| ChannelUnavailable)?;
    let request = async {
        channel
            .request_subsystem(true, "sftp")
            .await
            .map_err(|_| SubsystemRequest)?;
        loop {
            match channel.wait().await {
                Some(ChannelMsg::Success) => return Ok(()),
                Some(ChannelMsg::Failure | ChannelMsg::Close | ChannelMsg::Eof) | None => {
                    return Err(SubsystemRefused);
                }
                _ => {}
            }
        }
    };
    let result = tokio::select! {
        biased;
        _ = sftp_stop_requested(stop) => Err(Cancelled),
        result = timeout(Duration::from_secs(10), request) => result.unwrap_or(Err(SubsystemTimeout)),
    };
    let stream = channel.into_stream();
    result?;
    let sftp = Sftp::new(bounded_stream(stream));
    let version = tokio::select! {
        biased;
        _ = sftp_stop_requested(stop) => return Err(Cancelled),
        result = sftp.init() => result.map_err(|_| Initialization)?,
    };
    if version.version != 3 {
        return Err(UnsupportedVersion);
    }
    Ok(Negotiated {
        raw: sftp,
        posix_rename: version.extensions.get(POSIX_RENAME).map(String::as_str) == Some("1"),
    })
}

// russh-sftp 2.4 以 U+FFFD 替代无效 UTF-8；即使是合法的同名字面字符也不猜测原始字节。
fn safe_text(value: &str) -> bool {
    !value.contains(['\u{fffd}', '\\']) && !value.chars().any(char::is_control)
}

fn valid_leaf(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.contains('/') && safe_text(name)
}

pub(crate) fn canonical_path(path: &str) -> bool {
    path == "/"
        || path
            .strip_prefix('/')
            .is_some_and(|tail| tail.split('/').all(valid_leaf))
}

fn child_path(parent: &str, name: &str) -> String {
    format!("{}/{name}", parent.trim_end_matches('/'))
}

fn remote_file_path(path: &str) -> Option<&str> {
    let (parent, name) = path.rsplit_once('/')?;
    (canonical_path(path) && valid_leaf(name)).then_some(if parent.is_empty() {
        "/"
    } else {
        parent
    })
}

async fn canonicalize(sftp: &Sftp, directory: &str) -> Result<String, String> {
    let files = sftp
        .realpath(directory)
        .await
        .map_err(|_| "服务器无法解析该目录。")?
        .files;
    if files.len() != 1 || !canonical_path(&files[0].filename) {
        return Err("服务器返回了无效或不支持的目录路径。".into());
    }
    Ok(files.into_iter().next().unwrap().filename)
}

async fn read_directory(sftp: &Negotiated, directory: &str) -> Reply<Listing> {
    let path = canonicalize(sftp, directory).await?;
    let handle = sftp
        .opendir(&path)
        .await
        .map_err(|_| "该目录不存在或无读取权限。")?
        .handle;
    let mut entries = Vec::new();
    let mut skipped = 0;
    let mut bytes = 0;
    loop {
        let batch = match sftp.readdir(&handle).await {
            Ok(names) if !names.files.is_empty() => names.files,
            Err(Error::Status(status)) if status.status_code == StatusCode::Eof => break,
            _ => return Err("读取目录失败，请刷新。".into()),
        };
        for file in batch {
            let name = file.filename;
            if name == "." || name == ".." {
                continue;
            }
            bytes += path.len() + 2 * name.len() + 1;
            if bytes > 16 * 1024 * 1024 || entries.len() + skipped >= 20_000 {
                return Err("目录过大，请直接指定子目录。".into());
            }
            if !valid_leaf(&name) {
                skipped += 1;
                continue;
            }
            entries.push(Entry {
                path: child_path(&path, &name),
                name,
                // 不跟随链接，不将特殊文件误判为可拖放的目录。
                is_dir: file.attrs.file_type().is_dir(),
                is_regular: file.attrs.file_type().is_file(),
                size: file.attrs.size,
                modified: file.attrs.mtime,
            });
        }
    }
    sftp.close(handle)
        .await
        .map_err(|_| "服务器未能确认关闭目录。")?;
    entries.sort_unstable_by(|a, b| b.is_dir.cmp(&a.is_dir).then(a.name.cmp(&b.name)));
    Ok(Listing {
        path,
        entries,
        skipped,
    })
}

fn validate_text_bytes(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() > TEXT_MAX_BYTES {
        Err(TEXT_LIMIT.into())
    } else if bytes.contains(&0) {
        Err(TEXT_ENCODING.into())
    } else {
        Ok(())
    }
}

fn regular_text_file(attrs: FileAttributes) -> Result<FileAttributes, String> {
    // 不用 is_regular() 位包含判断，S_IFLNK/S_IFSOCK 与 S_IFREG 有重叠位。
    if !attrs.file_type().is_file() {
        return Err("仅支持服务器可识别的普通文件，不能读取目录、链接或设备。".into());
    }
    if attrs.size.is_some_and(|size| size > TEXT_MAX_BYTES as u64) {
        return Err(TEXT_LIMIT.into());
    }
    Ok(attrs)
}

async fn regular_path(sftp: &Sftp, path: &str) -> Result<FileAttributes, String> {
    let attrs = sftp
        .lstat(path)
        .await
        .map_err(|_| "无法读取远端文件属性。")?;
    regular_text_file(attrs.attrs)
}

async fn regular_handle(sftp: &Sftp, handle: &str) -> Result<FileAttributes, String> {
    let attrs = sftp
        .fstat(handle)
        .await
        .map_err(|_| "无法核对已打开的文件属性。")?;
    regular_text_file(attrs.attrs)
}

fn check_directory(expected: &str, resolved: &str) -> Result<(), String> {
    if expected != resolved {
        Err("目标目录已变化，请刷新后重试。".into())
    } else {
        Ok(())
    }
}

async fn read_text(sftp: &Negotiated, path: &str) -> Reply<TextImage> {
    let directory = remote_file_path(path).ok_or("请使用有效的远端绝对文件路径。")?;
    check_directory(directory, &canonicalize(sftp, directory).await?)?;
    let original = regular_path(sftp, path).await?;
    let handle = sftp
        .open(path, OpenFlags::READ, FileAttributes::default())
        .await
        .map_err(|_| "无法打开远端文件。")?
        .handle;
    let result = read_open_text(sftp, &handle, directory, path, original).await;
    let closed = sftp
        .close(handle)
        .await
        .map_err(|_| "远端未确认文件关闭。".to_owned());
    let mut image = result?;
    closed?;
    if let Some(metadata) = image.metadata
        && (!sftp.posix_rename
            || check_replace_directory(sftp, directory, metadata.mode)
                .await
                .is_err())
    {
        image.metadata = None;
    }
    Ok(image)
}

async fn read_open_text(
    sftp: &Sftp,
    handle: &str,
    directory: &str,
    path: &str,
    original: FileAttributes,
) -> Reply<TextImage> {
    // SFTP v3 无原子 OPEN_NOFOLLOW。检查路径与句柄只能发现服务器可见的变化。
    let opened = regular_handle(sftp, handle).await?;
    check_text_revision(&original, &opened)?;
    let named_before = regular_path(sftp, path).await?;
    check_text_revision(&opened, &named_before)?;
    let mut bytes = Vec::new();
    loop {
        // 达到上限还要请求 1 字节，防止把大文件前缀误当作全文。
        let count = (TEXT_MAX_BYTES - bytes.len() + 1).min(32 * 1024);
        match sftp.read(handle, bytes.len() as u64, count as u32).await {
            Ok(chunk) if !chunk.data.is_empty() && chunk.data.len() <= count => {
                if bytes.len() + chunk.data.len() > TEXT_MAX_BYTES {
                    return Err(TEXT_LIMIT.into());
                }
                bytes.extend(chunk.data);
            }
            Err(Error::Status(status)) if status.status_code == StatusCode::Eof => break,
            _ => return Err("读取远端文件失败。".into()),
        }
    }
    let handle_after = regular_handle(sftp, handle).await?;
    let named_after = regular_path(sftp, path).await?;
    check_text_revision(&opened, &handle_after)?;
    check_text_revision(&opened, &named_after)?;
    check_directory(directory, &canonicalize(sftp, directory).await?)?;
    if opened.size.is_some_and(|size| size != bytes.len() as u64) {
        return Err("读取期间远端文件已变化，请刷新。".into());
    }
    validate_text_bytes(&bytes)?;
    let metadata = TextMetadata::from_attrs(&opened).filter(|expected| {
        [&original, &named_before, &handle_after, &named_after]
            .iter()
            .all(|attrs| TextMetadata::from_attrs(attrs) == Some(*expected))
    });
    Ok(TextImage {
        text: String::from_utf8(bytes).map_err(|_| TEXT_ENCODING.to_owned())?,
        metadata,
    })
}

fn check_text_revision(a: &FileAttributes, b: &FileAttributes) -> Result<(), String> {
    if a.size.zip(b.size).is_some_and(|(a, b)| a != b)
        || a.mtime.zip(b.mtime).is_some_and(|(a, b)| a != b)
    {
        return Err("读取期间远端文件已变化，请刷新。".into());
    }
    Ok(())
}

async fn check_replace_directory(sftp: &Sftp, directory: &str, file_mode: u32) -> Reply<()> {
    check_directory(directory, &canonicalize(sftp, directory).await?)?;
    let attrs = sftp
        .lstat(directory)
        .await
        .map_err(|_| "无法核对原文件所在目录，未覆盖。")?
        .attrs;
    if !attrs.file_type().is_dir() || attrs.permissions.is_none_or(|mode| mode & 0o022 != 0) {
        return Err("所在目录权限无法核验或允许属组／其他用户写入，未覆盖。".into());
    }
    if file_mode & 0o077 != 0 && attrs.permissions.is_some_and(|mode| mode & 0o011 != 0) {
        return Err("文件和目录权限可能暴露暂存内容，请使用另存为。".into());
    }
    Ok(())
}

enum PreparedSource<'a> {
    Local {
        file: File,
        stamp: RegularSourceStamp,
    },
    Text(std::io::Cursor<&'a [u8]>),
}

impl PreparedSource<'_> {
    fn total(&self) -> u64 {
        match self {
            Self::Local { stamp, .. } => stamp.size(),
            Self::Text(text) => text.get_ref().len() as u64,
        }
    }

    fn reader(&mut self) -> &mut (dyn AsyncRead + Send + Unpin + '_) {
        match self {
            Self::Local { file, .. } => file,
            Self::Text(text) => text,
        }
    }

    // Revalidate the original local handle and its current name before
    // publication. Keep the original handle alive through rename, including
    // Windows read-only sharing; a Unix descriptor does not freeze content.
    async fn verify(self) -> Reply<Option<std::fs::File>> {
        match self {
            Self::Text(_) => Ok(None),
            Self::Local { file, stamp } => {
                let file = file.into_std().await;
                tokio::task::spawn_blocking(move || {
                    stamp.verify(&file)?;
                    Ok(Some(file))
                })
                .await
                .map_err(|_| "本地文件核对任务中断。")?
            }
        }
    }
}

async fn source(
    path: &Path,
    admission: Option<&LocalSourceStamp>,
) -> Reply<PreparedSource<'static>> {
    let path = path.to_path_buf();
    let admission = admission.cloned();
    let opened = tokio::task::spawn_blocking(move || match admission {
        Some(stamp) if stamp.path() == path => stamp.open_regular(),
        Some(_) => Err("排队来源路径不匹配，未上传。".into()),
        None => open_regular_source(&path),
    })
    .await
    .map_err(|_| "本地文件打开任务中断。")??;
    Ok(PreparedSource::Local {
        file: File::from_std(opened.file),
        stamp: opened.stamp,
    })
}

/// Read a bounded ordinary file through the same pinned-handle validation
/// used for transfers. This does not open an SFTP or SSH channel. Private
/// key bytes are kept in a zeroizing buffer; callers map all errors to a
/// non-path-bearing authentication error.
pub(crate) fn read_local_regular_bounded(
    path: &std::path::Path,
    limit: u64,
) -> Reply<zeroize::Zeroizing<Vec<u8>>> {
    use std::io::Read as _;
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|_| "无法确定本地路径。")?
            .join(path)
    };
    let mut opened = open_regular_source(&path)?;
    let len = opened.stamp.size();
    if len == 0 || len > limit {
        return Err("本地文件长度超限。".into());
    }
    let cap = usize::try_from(len.checked_add(1).ok_or("本地文件长度超限。")?)
        .map_err(|_| "本地文件长度超限。")?;
    let mut bytes = zeroize::Zeroizing::new(Vec::with_capacity(cap));
    (&mut opened.file)
        .take(len + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "无法读取普通本地文件。")?;
    if bytes.len() as u64 != len {
        return Err("本地文件长度已变化。".into());
    }
    opened.stamp.verify(&opened.file)?;
    Ok(bytes)
}

async fn vacant(sftp: &Sftp, destination: &str) -> Result<(), String> {
    match sftp.lstat(destination).await {
        Err(Error::Status(status)) if status.status_code == StatusCode::NoSuchFile => Ok(()),
        Ok(_) => Err("远端存在同名文件、目录或链接，未覆盖。".into()),
        Err(_) => Err("无法确认目标不存在，已停止上传。".into()),
    }
}

enum UploadPrepareFailure {
    Other(String),
    Setup(SftpOpenFailure),
}

impl From<String> for UploadPrepareFailure {
    fn from(reason: String) -> Self {
        Self::Other(reason)
    }
}

impl Upload {
    async fn check_destination(&self, sftp: &Negotiated) -> Reply<()> {
        let Some(baseline) = &self.replacement else {
            return vacant(sftp, &self.destination).await;
        };
        if !sftp.posix_rename {
            return Err(NO_REPLACE.into());
        }
        check_replace_directory(sftp, &self.directory, baseline.metadata.mode).await?;
        let observed = timeout(Duration::from_secs(30), read_text(sftp, &self.destination))
            .await
            .map_err(|_| "原文件核对超时，未覆盖。")?
            .map_err(|_| CONFLICT)?;
        if observed.metadata != Some(baseline.metadata)
            || observed.text.as_str() != baseline.text.as_ref()
        {
            return Err(CONFLICT.into());
        }
        Ok(())
    }

    async fn verify_temp(
        &self,
        sftp: &Sftp,
        handle: &str,
        total: u64,
    ) -> Reply<Option<TextMetadata>> {
        let Some(baseline) = &self.replacement else {
            return Ok(None);
        };
        let wanted = baseline.metadata;
        let check = |attrs: &FileAttributes| {
            attrs.file_type().is_file()
                && attrs.uid == Some(wanted.uid)
                && attrs.gid == Some(wanted.gid)
                && attrs.size == Some(total)
        };
        let original = regular_handle(sftp, handle).await?;
        if !check(&original) {
            return Err("无法保留原文件的属主或属组，或临时文件长度不符；未覆盖。".into());
        }
        let applied = if original.permissions.map(|mode| mode & 0o7777) != Some(wanted.mode) {
            check_replace_directory(sftp, &self.directory, wanted.mode).await?;
            let attrs = FileAttributes {
                permissions: Some(wanted.mode),
                ..Default::default()
            };
            sftp.fsetstat(handle, attrs)
                .await
                .map_err(|_| "无法保留原文件的权限，未覆盖。")?;
            regular_handle(sftp, handle).await?
        } else {
            original
        };
        if !check(&applied) || applied.permissions.map(|mode| mode & 0o7777) != Some(wanted.mode) {
            return Err("服务器未保留所需权限或属性，未覆盖。".into());
        }
        TextMetadata::from_attrs(&applied)
            .map(Some)
            .ok_or_else(|| "临时文件缺少可核验属性，未覆盖。".into())
    }

    async fn prepare<H: client::Handler>(
        &self,
        ssh: &client::Handle<H>,
    ) -> Result<(Negotiated, PreparedSource<'_>), UploadPrepareFailure> {
        let reader = match &self.source {
            UploadSource::Local { path, admission } => source(path, admission.as_ref()).await?,
            UploadSource::Text(text) => PreparedSource::Text(std::io::Cursor::new(text.as_bytes())),
        };
        if self.stop.is_cancelled() {
            return Err(UploadPrepareFailure::Other("已取消上传准备。".into()));
        }
        let sftp = open_cancellable_typed(ssh, None)
            .await
            .map_err(UploadPrepareFailure::Setup)?;
        check_directory(
            &self.directory,
            &canonicalize(&sftp, &self.directory).await?,
        )?;
        self.check_destination(&sftp).await?;
        Ok((sftp, reader))
    }

    async fn run<H: client::Handler>(&self, ssh: &client::Handle<H>) -> UploadState {
        use UploadState::*;
        if self.stop.is_cancelled() {
            return Cancelled;
        }
        // 只读准备阶段收完开通应答，不因取消丢失通道；取消后不再创建远端文件。
        let (sftp, mut file) = match self.prepare(ssh).await {
            _ if self.stop.is_cancelled() => return Cancelled,
            Ok(prepared) => prepared,
            Err(UploadPrepareFailure::Other(reason)) => return Failed(reason),
            Err(UploadPrepareFailure::Setup(reason)) => {
                let eligible = self.replacement.is_none()
                    && matches!(
                        &self.source,
                        UploadSource::Local {
                            admission: Some(_),
                            ..
                        }
                    );
                return UploadState::sftp_setup_failed(reason, eligible);
            }
        };
        let total = file.total();
        if !self.enter(Running { bytes: 0, total }) {
            return Cancelled;
        }
        let temp = child_path(
            &self.directory,
            &format!(".nexaterm-{:032x}.part", rand::random::<u128>()),
        );
        let flags = OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE;
        let attrs = FileAttributes {
            permissions: Some(0o600),
            ..Default::default()
        };
        // 等待独占创建确认。未取得句柄时不清理，避免误删其他任务的文件。
        let handle = match sftp.open(&temp, flags, attrs).await {
            Ok(handle) => handle.handle,
            Err(Error::Status(_)) => return Failed("无法创建远端临时文件。".into()),
            Err(_) => return Failed(format!("未收到创建确认，请核对临时文件：{temp}")),
        };
        let copied = tokio::select! {
            biased;
            _ = self.stop.cancelled() => Ok(None),
            result = async {
                self.copy(&sftp, file.reader(), &handle, total).await?;
                self.verify_temp(&sftp, &handle, total).await
            } => result,
        };
        let closed = sftp
            .close(handle)
            .await
            .map_err(|_| "远端未确认文件关闭。".to_owned());
        let (result, keep_temp) = match copied.and_then(|temporary| closed.map(|_| temporary)) {
            Err(reason) => (Failed(reason), false),
            Ok(_) if self.stop.is_cancelled() => (Cancelled, false),
            Ok(temporary) => self.publish(&sftp, &temp, temporary, file).await,
        };
        if keep_temp && self.replacement.is_some() {
            return match result {
                Failed(reason) => Failed(format!("{reason} 请核对临时路径（若仍存在）：{temp}")),
                state => state,
            };
        }
        if result != Complete && sftp.remove(&temp).await.is_err() {
            return Failed(format!(
                "{} 请检查临时文件：{temp}",
                match result {
                    Failed(reason) => reason,
                    _ => "已停止，但临时文件清理未确认。".into(),
                }
            ));
        }
        result
    }

    async fn copy(
        &self,
        sftp: &Sftp,
        file: &mut (impl AsyncRead + Unpin + ?Sized),
        handle: &str,
        total: u64,
    ) -> Result<(), String> {
        let mut bytes = 0;
        let mut buf = vec![0; 32 * 1024];
        loop {
            let count = file
                .read(&mut buf)
                .await
                .map_err(|_| "读取本地文件失败。")?;
            if count == 0 {
                break;
            }
            if count as u64 > total - bytes {
                return Err("上传期间本地文件变大。".into());
            }
            sftp.write(handle, bytes, buf[..count].to_vec())
                .await
                .map_err(|_| "远端写入失败。")?;
            bytes += count as u64;
            self.state
                .send_replace(UploadState::Running { bytes, total });
        }
        if bytes != total {
            return Err("上传期间本地文件缩短。".into());
        }
        Ok(())
    }

    fn enter(&self, next: UploadState) -> bool {
        set_transfer_state(&self.state, &self.stop, next)
    }

    async fn publish(
        &self,
        sftp: &Negotiated,
        temp: &str,
        temporary: Option<TextMetadata>,
        source: PreparedSource<'_>,
    ) -> (UploadState, bool) {
        use UploadState::*;
        // 核对与 rename 之间仍有竞争窗口；协议没有条件替换。
        if let Err(reason) = self.check_destination(sftp).await {
            return (Failed(reason), false);
        }
        if self.replacement.is_some() {
            let named = regular_path(sftp, temp)
                .await
                .ok()
                .and_then(|attrs| TextMetadata::from_attrs(&attrs));
            if temporary.is_none() || temporary != named {
                return (Failed("无法确认远端临时文件仍匹配，未覆盖。".into()), true);
            }
        }
        let _source_guard = match source.verify().await {
            Ok(guard) => guard,
            Err(reason) => return (Failed(reason), false),
        };
        if !self.enter(Publishing) {
            return (Cancelled, false);
        }
        if self.replacement.is_some() {
            return match sftp
                .extended(POSIX_RENAME, rename_payload(temp, &self.destination))
                .await
            {
                Ok(Packet::Status(status)) if status.status_code == StatusCode::Ok => {
                    (Complete, false)
                }
                Ok(Packet::Status(_)) => (Failed("服务器拒绝原子替换，未覆盖。".into()), false),
                _ => (Failed(UNKNOWN.into()), true),
            };
        }
        // 使用 v3 标准 RENAME 的同名拒绝语义，不用允许覆盖的 posix-rename 扩展。
        match sftp.rename(temp, &self.destination).await {
            Ok(_) => (Complete, false),
            Err(Error::Status(_)) => (Failed("发布失败，请检查权限或同名冲突。".into()), false),
            Err(_) => (Failed(UNKNOWN.into()), true),
        }
    }
}

fn rename_payload(from: &str, to: &str) -> Vec<u8> {
    let mut payload = Vec::new();
    for path in [from, to] {
        payload.extend_from_slice(&(path.len() as u32).to_be_bytes());
        payload.extend_from_slice(path.as_bytes());
    }
    payload
}

#[cfg(test)]
mod replacement_tests {
    use super::{TextMetadata, rename_payload};
    use russh_sftp::protocol::FileAttributes;

    #[test]
    fn replacement_metadata_rejects_links_special_modes_shared_writes_and_missing_attrs() {
        let mut attrs = FileAttributes {
            permissions: Some(0o100644),
            uid: Some(1000),
            gid: Some(100),
            size: Some(10),
            mtime: Some(100),
            ..Default::default()
        };
        assert!(TextMetadata::from_attrs(&attrs).is_some());
        for mode in [0o120644, 0o104644, 0o102644, 0o101644, 0o100664, 0o100646] {
            attrs.permissions = Some(mode);
            assert!(TextMetadata::from_attrs(&attrs).is_none(), "mode {mode:o}");
        }
        attrs.permissions = Some(0o100600);
        attrs.gid = None;
        assert!(TextMetadata::from_attrs(&attrs).is_none());
    }

    #[test]
    fn posix_rename_payload_uses_two_ssh_strings_with_utf8_byte_lengths() {
        assert_eq!(
            rename_payload("/a", "/中文"),
            b"\0\0\0\x02/a\0\0\0\x07/\xe4\xb8\xad\xe6\x96\x87"
        );
    }
}

#[cfg(test)]
mod download_batch_tests {
    use super::*;

    fn entry(name: &str) -> Entry {
        Entry {
            name: name.into(),
            path: format!("/remote/{name}"),
            is_dir: false,
            is_regular: true,
            size: Some(1),
            modified: None,
        }
    }

    #[test]
    fn batch_validates_all_names_and_bindings_before_admission() {
        let local = std::env::temp_dir();
        for names in [
            ["Report", "report"],
            ["ok", "a:stream"],
            ["ok", ".."],
            ["ok", "NUL.txt"],
        ] {
            assert!(batch_download_paths("/remote", &names.map(entry), &local).is_err());
        }
        let mut changed = entry("safe");
        changed.path = "/other/safe".into();
        assert!(batch_download_paths("/remote", &[entry("other"), changed], &local).is_err());
        let mut folder = entry("safe");
        folder.is_dir = true;
        assert!(batch_download_paths("/remote", &[entry("other"), folder], &local).is_err());
        let valid = batch_download_paths("/remote", &[entry("空 格"), entry("a")], &local).unwrap();
        assert_eq!(valid[0], ("/remote/空 格".into(), local.join("空 格")));
        assert_eq!(valid[1], ("/remote/a".into(), local.join("a")));
    }

    #[test]
    fn mixed_specs_preserve_exact_type_order_and_reject_cross_kind_aliases() {
        let local = std::env::temp_dir();
        let mut folder = entry("目录");
        folder.is_dir = true;
        folder.is_regular = false;
        folder.size = None;
        let chosen = [entry("first.bin"), folder.clone(), entry("尾.bin")];
        let specs = batch_download_specs("/remote", &chosen, &local).unwrap();
        assert_eq!(
            specs.iter().map(|spec| spec.tree).collect::<Vec<_>>(),
            [false, true, false]
        );
        for (entry, spec) in chosen.iter().zip(&specs) {
            assert_eq!(spec.remote, entry.path);
            assert_eq!(spec.local, local.join(&entry.name));
        }
        assert!(batch_download_paths("/remote", &chosen, &local).is_err());
        let mut alias = folder.clone();
        alias.name = "FIRST.BIN".into();
        alias.path = "/remote/FIRST.BIN".into();
        assert!(batch_download_specs("/remote", &[chosen[0].clone(), alias], &local).is_err());
        let mut special = folder.clone();
        special.is_dir = false;
        assert!(batch_download_specs("/remote", &[chosen[0].clone(), special], &local).is_err());
        let mut forged = folder;
        forged.path = "/other/目录".into();
        assert!(batch_download_specs("/remote", &[chosen[0].clone(), forged], &local).is_err());
    }

    #[test]
    fn mixed_batch_reserves_all_slots_and_maps_tree_job_without_prefix() {
        let (client, mut worker) = pair();
        let temp = tempfile::tempdir().unwrap();
        let local = temp.path().to_path_buf();
        let keepers: Vec<_> = (0..31)
            .map(|_| client.download("/remote/old", local.join("old")).unwrap())
            .collect();
        let mut dir = entry("dir");
        dir.is_regular = false;
        dir.is_dir = true;
        let items = [entry("first"), dir];
        assert!(client.download_batch("/remote", &items, &local).is_err());
        assert_eq!(worker.downloads.len(), 31);
        worker.downloads.try_recv().unwrap();
        let accepted = client.download_batch("/remote", &items, &local).unwrap();
        assert_eq!(accepted.len(), 2);
        for _ in 0..30 {
            worker.downloads.try_recv().unwrap();
        }
        assert!(
            matches!(worker.downloads.try_recv(), Ok(DownloadJob::File(job)) if job.remote=="/remote/first")
        );
        assert!(
            matches!(worker.downloads.try_recv(), Ok(DownloadJob::Tree(job)) if job.remote=="/remote/dir")
        );
        assert!(matches!(
            worker.downloads.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        drop((keepers, accepted));
    }

    #[test]
    fn full_queue_rejects_batch_without_enqueuing_prefix_then_reuses_permits() {
        let (client, mut worker) = pair();
        let temp = tempfile::tempdir().unwrap();
        let local = temp.path().to_path_buf();
        let keepers: Vec<_> = (0..31)
            .map(|_| {
                client
                    .download("/remote/other", local.join("other"))
                    .unwrap()
            })
            .collect();
        let items = [entry("a"), entry("b")];
        assert!(client.download_batch("/remote", &items, &local).is_err());
        assert_eq!(worker.downloads.len(), 31);
        assert!(matches!(
            worker.downloads.try_recv(),
            Ok(DownloadJob::File(_))
        ));
        let admitted = client.download_batch("/remote", &items, &local).unwrap();
        assert_eq!(admitted.len(), 2);
        for _ in 0..30 {
            assert!(matches!(
                worker.downloads.try_recv(),
                Ok(DownloadJob::File(_))
            ));
        }
        let next = |worker: &mut Worker| match worker.downloads.try_recv() {
            Ok(DownloadJob::File(job)) => job.remote,
            _ => panic!("expected an ordinary batch member"),
        };
        assert_eq!(next(&mut worker), "/remote/a");
        assert_eq!(next(&mut worker), "/remote/b");
        assert!(matches!(
            worker.downloads.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        drop((keepers, admitted));
    }
}
