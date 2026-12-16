//! 每一代 SSH 连接独立持有 Files 队列。列表可被替换，上传串行推进，
//! 两者与 PTY 共用已认证的连接，均不执行 shell 命令。
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use russh::{ChannelMsg, client};
use russh_sftp::{
    client::{RawSftpSession as Sftp, error::Error},
    protocol::{FileAttributes, OpenFlags, StatusCode},
};
use tokio::{
    fs::{self, File},
    io::{self, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{mpsc, oneshot, watch},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Entry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: Option<u64>,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Listing {
    pub path: String,
    pub entries: Vec<Entry>,
    pub skipped: usize,
}

type Reply = Result<Listing, String>;

/// 每次刷新都使用新的返回通道。切换目录时丢弃旧任务即可取消旧列表。
pub struct ListTask(Option<oneshot::Receiver<Reply>>);

impl ListTask {
    pub fn poll(&mut self) -> Option<Reply> {
        let result = match self.0.as_mut()?.try_recv() {
            Ok(result) => result,
            Err(oneshot::error::TryRecvError::Empty) => return None,
            Err(oneshot::error::TryRecvError::Closed) => Err("SFTP 列表请求已中止。".into()),
        };
        self.0 = None;
        Some(result)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UploadState {
    Queued,
    Running { bytes: u64, total: u64 },
    Publishing,
    Complete,
    Cancelled,
    Failed(String),
}

impl UploadState {
    pub fn is_finished(&self) -> bool {
        matches!(self, Self::Complete | Self::Cancelled | Self::Failed(_))
    }
}

const UNKNOWN: &str = "未收到发布确认，请刷新远端目录核对结果。";

pub struct UploadTask {
    state: watch::Receiver<UploadState>,
    stop: CancellationToken,
}

impl UploadTask {
    pub fn state(&self) -> UploadState {
        let closed = self.state.has_changed().is_err();
        let state = self.state.borrow().clone();
        match state {
            UploadState::Queued if self.stop.is_cancelled() || closed => UploadState::Cancelled,
            UploadState::Running { .. } if closed => {
                UploadState::Failed("上传中断，远端可能留有临时文件。".into())
            }
            UploadState::Publishing if closed => UploadState::Failed(UNKNOWN.into()),
            other => other,
        }
    }

    /// 与开始发布共用同一状态锁。已经发起的 RENAME 只能等待结果，不能承诺撤销。
    pub fn cancel(&self) {
        let state = self.state.borrow();
        if matches!(*state, UploadState::Queued | UploadState::Running { .. }) {
            self.stop.cancel();
        }
    }
}

impl Drop for UploadTask {
    fn drop(&mut self) {
        self.cancel();
    }
}

struct List {
    path: String,
    reply: oneshot::Sender<Reply>,
}

struct Upload {
    local: PathBuf,
    directory: String,
    destination: String,
    state: watch::Sender<UploadState>,
    stop: CancellationToken,
}

pub(crate) struct Client {
    lists: mpsc::Sender<List>,
    uploads: mpsc::Sender<Upload>,
    stop: CancellationToken,
}

pub(crate) struct Worker {
    lists: mpsc::Receiver<List>,
    uploads: mpsc::Receiver<Upload>,
    pub stop: CancellationToken,
}

pub(crate) fn pair() -> (Client, Worker) {
    let (list_tx, lists) = mpsc::channel(8);
    let (upload_tx, uploads) = mpsc::channel(32);
    let stop = CancellationToken::new();
    (
        Client {
            lists: list_tx,
            uploads: upload_tx,
            stop: stop.clone(),
        },
        Worker {
            lists,
            uploads,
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
            .try_send(List {
                path: path.into(),
                reply,
            })
            .map_err(|_| "列表请求繁忙或连接已结束，请刷新。")?;
        Ok(ListTask(Some(response)))
    }

    pub fn upload(&self, local: PathBuf, directory: &str) -> Result<UploadTask, String> {
        if !canonical_path(directory) {
            return Err("请先定位到有效的远端目录。".into());
        }
        let name = local
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| valid_leaf(name))
            .ok_or("不支持该文件名。")?;
        let destination = child_path(directory, name);
        let stop = self.stop.child_token();
        let (state, events) = watch::channel(UploadState::Queued);
        self.uploads
            .try_send(Upload {
                local,
                directory: directory.into(),
                destination,
                state,
                stop: stop.clone(),
            })
            .map_err(|_| "上传队列已满或连接已结束。")?;
        Ok(UploadTask {
            state: events,
            stop,
        })
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Worker {
    pub async fn run<H: client::Handler>(self, ssh: &client::Handle<H>) {
        let Self {
            mut lists,
            mut uploads,
            stop,
        } = self;
        let list_loop = async {
            loop {
                let Some(mut request) = (tokio::select! {
                    _ = stop.cancelled() => None,
                    request = lists.recv() => request,
                }) else {
                    break;
                };
                if request.reply.is_closed() {
                    continue;
                }
                // russh 在 into_stream 前不会自动关闭通道。先收完开通应答，
                // 避免快速连续刷新时遗留无人接收的 SSH 会话。
                let result = match open(ssh).await {
                    Err(reason) => Err(reason),
                    Ok(sftp) => tokio::select! {
                        biased;
                        _ = stop.cancelled() => break,
                        _ = request.reply.closed() => continue,
                        result = timeout(Duration::from_secs(30), read_directory(&sftp, request.path)) =>
                            result.unwrap_or_else(|_| Err("读取目录超时，请重试。".into())),
                    },
                };
                let _ = request.reply.send(result);
            }
        };
        let upload_loop = async {
            loop {
                let Some(job) = (tokio::select! {
                    _ = stop.cancelled() => None,
                    request = uploads.recv() => request,
                }) else {
                    break;
                };
                let result = job.run(ssh).await;
                job.state.send_replace(result);
            }
        };
        tokio::join!(list_loop, upload_loop);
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

async fn open<H: client::Handler>(ssh: &client::Handle<H>) -> Result<Sftp, String> {
    let mut channel = timeout(Duration::from_secs(10), ssh.channel_open_session())
        .await
        .map_err(|_| "打开 SFTP 通道超时。")?
        .map_err(|_| "无法打开 SFTP 通道。")?;
    let request = async {
        channel
            .request_subsystem(true, "sftp")
            .await
            .map_err(|_| "无法请求 SFTP。")?;
        loop {
            match channel.wait().await {
                Some(ChannelMsg::Success) => return Ok(()),
                Some(ChannelMsg::Failure | ChannelMsg::Close | ChannelMsg::Eof) | None => {
                    return Err("服务器未启用 SFTP 或拒绝了请求。");
                }
                _ => {}
            }
        }
    };
    let result = timeout(Duration::from_secs(10), request).await;
    let stream = channel.into_stream();
    result.map_err(|_| "请求 SFTP 超时。")??;
    let sftp = Sftp::new(bounded_stream(stream));
    let version = sftp.init().await.map_err(|_| "SFTP 初始化失败。")?;
    if version.version != 3 {
        return Err("服务器未协商 SFTP v3。".into());
    }
    Ok(sftp)
}

// russh-sftp 2.4 以 U+FFFD 替代无效 UTF-8；即使是合法的同名字面字符也不猜测原始字节。
fn safe_text(value: &str) -> bool {
    !value.contains(['\u{fffd}', '\\']) && !value.chars().any(char::is_control)
}

fn valid_leaf(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.contains('/') && safe_text(name)
}

fn canonical_path(path: &str) -> bool {
    path == "/"
        || path
            .strip_prefix('/')
            .is_some_and(|tail| tail.split('/').all(valid_leaf))
}

fn child_path(parent: &str, name: &str) -> String {
    format!("{}/{name}", parent.trim_end_matches('/'))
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

async fn read_directory(sftp: &Sftp, directory: String) -> Reply {
    let path = canonicalize(sftp, &directory).await?;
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
                size: file.attrs.size,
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

async fn source(path: &Path) -> Result<(File, u64), String> {
    let metadata = fs::symlink_metadata(path)
        .await
        .map_err(|_| "无法读取本地文件信息。")?;
    if !metadata.is_file() {
        return Err("仅支持普通文件，不能上传目录、链接或设备。".into());
    }
    let mut options = File::options();
    options.read(true);
    #[cfg(windows)]
    options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    let file = options.open(path).await.map_err(|_| "无法打开本地文件。")?;
    let opened = file
        .metadata()
        .await
        .map_err(|_| "无法读取本地文件信息。")?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if opened.file_attributes() & 0x400 != 0 {
            return Err("不能上传重解析点。".into());
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (metadata.dev(), metadata.ino()) != (opened.dev(), opened.ino()) {
            return Err("本地文件路径已变化。".into());
        }
    }
    if !opened.is_file() {
        return Err("本地文件类型已变化。".into());
    }
    Ok((file, opened.len()))
}

async fn vacant(sftp: &Sftp, destination: &str) -> Result<(), String> {
    match sftp.lstat(destination).await {
        Err(Error::Status(status)) if status.status_code == StatusCode::NoSuchFile => Ok(()),
        Ok(_) => Err("远端存在同名文件、目录或链接，未覆盖。".into()),
        Err(_) => Err("无法确认目标不存在，已停止上传。".into()),
    }
}

impl Upload {
    async fn prepare<H: client::Handler>(
        &self,
        ssh: &client::Handle<H>,
    ) -> Result<(Sftp, File, u64), String> {
        let (file, total) = source(&self.local).await?;
        let sftp = open(ssh).await?;
        if canonicalize(&sftp, &self.directory).await? != self.directory {
            return Err("目标目录已变化，请刷新后重试。".into());
        }
        vacant(&sftp, &self.destination).await?;
        Ok((sftp, file, total))
    }

    async fn run<H: client::Handler>(&self, ssh: &client::Handle<H>) -> UploadState {
        use UploadState::*;
        if self.stop.is_cancelled() {
            return Cancelled;
        }
        // 只读准备阶段收完开通应答，不因取消丢失通道；取消后不再创建远端文件。
        let (sftp, mut file, total) = match self.prepare(ssh).await {
            _ if self.stop.is_cancelled() => return Cancelled,
            Ok(prepared) => prepared,
            Err(reason) => return Failed(reason),
        };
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
            _ = self.stop.cancelled() => Ok(()),
            result = self.copy(&sftp, &mut file, &handle, total) => result,
        };
        let closed = sftp
            .close(handle)
            .await
            .map_err(|_| "远端未确认文件关闭。".to_owned());
        let result = match copied.and(closed) {
            Err(reason) => Failed(reason),
            Ok(_) if self.stop.is_cancelled() => Cancelled,
            Ok(_) => self.publish(&sftp, &temp).await,
        };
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
        file: &mut File,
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
        self.state.send_if_modified(|state| {
            if self.stop.is_cancelled() {
                return false;
            }
            *state = next;
            true
        })
    }

    async fn publish(&self, sftp: &Sftp, temp: &str) -> UploadState {
        use UploadState::*;
        if let Err(reason) = vacant(sftp, &self.destination).await {
            return Failed(reason);
        }
        if !self.enter(Publishing) {
            return Cancelled;
        }
        // 使用 v3 标准 RENAME 的同名拒绝语义，不用允许覆盖的 posix-rename 扩展。
        match sftp.rename(temp, &self.destination).await {
            Ok(_) => Complete,
            Err(Error::Status(_)) => Failed("发布失败，请检查权限或同名冲突。".into()),
            Err(_) => Failed(UNKNOWN.into()),
        }
    }
}
