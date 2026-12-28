//! Bounded, create-only folder upload via SFTP v3. No remote rollback or retries.
use russh::client;
use std::{future::Future, path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    io::AsyncReadExt,
    sync::watch,
    task::spawn_blocking,
    time::{Instant, timeout_at},
};
use tokio_util::sync::CancellationToken;

use super::{
    Error, FileAttributes, OpenFlags, Reply, Sftp, UploadState, canonical_path, canonicalize,
    check_directory, child_path,
    local_tree_manifest::{LocalSourceStamp, LocalTreeManifest},
    open_cancellable, remote_file_path, set_transfer_state, vacant,
};

const LIMIT: Duration = Duration::from_secs(45 * 60);
const REQUEST_LIMIT: Duration = Duration::from_secs(30);
const CANCELED: &str = "目录上传已取消。";

pub(super) struct TreeUpload {
    pub(super) local: PathBuf,
    pub(super) admission: Option<LocalSourceStamp>,
    pub(super) directory: String,
    pub(super) root: String,
    pub(super) state: watch::Sender<UploadState>,
    pub(super) stop: CancellationToken,
}

impl TreeUpload {
    pub(super) async fn run<H: client::Handler>(&self, ssh: &client::Handle<H>) -> UploadState {
        use UploadState::*;
        if !set_transfer_state(&self.state, &self.stop, TreeScanning) {
            return Cancelled;
        }
        let root = self.local.clone();
        let stop = self.stop.clone();
        let admission = self.admission.clone();
        let manifest = match spawn_blocking(move || match admission {
            Some(stamp) => LocalTreeManifest::scan_checked(&root, &stop, Some(&stamp)),
            None => LocalTreeManifest::scan(&root, &stop),
        })
        .await
        {
            _ if self.stop.is_cancelled() => return Cancelled,
            Ok(Ok(manifest)) => Arc::new(manifest),
            Ok(Err(reason)) => return Failed(reason),
            Err(_) => return Failed("无法扫描本地目录。".into()),
        };
        if let Err(reason) = self.validate_destination(&manifest) {
            return Failed(reason);
        }
        let sftp = match open_cancellable(ssh, Some(&self.stop)).await {
            _ if self.stop.is_cancelled() => return Cancelled,
            Ok(sftp) => sftp,
            Err(reason) => return Failed(reason),
        };
        self.populate(&sftp, manifest).await
    }

    fn validate_destination(&self, manifest: &LocalTreeManifest) -> Reply<()> {
        if child_path(&self.directory, &manifest.root_name) != self.root {
            return Err("本地目录名称已变化。".into());
        }
        for relative in manifest
            .directories
            .iter()
            .map(|dir| &dir.relative)
            .chain(manifest.files.iter().map(|file| &file.relative))
        {
            let destination = join(&self.root, relative);
            if destination.len() > 4096 || !canonical_path(&destination) {
                return Err("远端目标路径过长或不受支持，未创建任何目录。".into());
            }
        }
        Ok(())
    }

    async fn populate(&self, sftp: &Sftp, manifest: Arc<LocalTreeManifest>) -> UploadState {
        use UploadState::*;
        let deadline = Instant::now() + LIMIT;
        let ready = async {
            self.verify_local_directory(&manifest, 0).await?;
            self.check_parent(sftp, &self.directory, deadline).await?;
            self.read_request(deadline, vacant(sftp, &self.root)).await
        }
        .await;
        if self.stop.is_cancelled() {
            return Cancelled;
        }
        if let Err(reason) = ready {
            return Failed(reason);
        }
        // From this point onward the root can become visible. A cancelled or
        // interrupted task can leave partial contents. No destructive cleanup.
        if !set_transfer_state(&self.state, &self.stop, Self::progress(&manifest, 0, 0)) {
            return Cancelled;
        }
        let result = async {
            self.make_directory(sftp, &self.root, deadline).await?;
            for (index, directory) in manifest.directories.iter().enumerate().skip(1) {
                let path = join(&self.root, &directory.relative);
                self.verify_local_directory(&manifest, index).await?;
                self.prepare_child(sftp, &path, deadline).await?;
                self.make_directory(sftp, &path, deadline).await?;
            }

            let mut uploaded = 0;
            for index in 0..manifest.files.len() {
                let size = manifest.files[index].size;
                self.copy_one(sftp, &manifest, index, uploaded, deadline)
                    .await?;
                uploaded += size;
                self.state
                    .send_replace(Self::progress(&manifest, uploaded, index + 1));
            }

            for (index, directory) in manifest.directories.iter().enumerate() {
                self.verify_local_directory(&manifest, index).await?;
                self.check_parent(sftp, &join(&self.root, &directory.relative), deadline)
                    .await?;
            }
            self.not_cancelled()?;
            Ok::<(), String>(())
        }
        .await;
        match result {
            Ok(()) => Complete,
            Err(reason) => Failed(format!(
                "{reason} 请核对远端目录：{}，可能已有部分内容。不会自动重试或清理。",
                self.root
            )),
        }
    }

    fn not_cancelled(&self) -> Reply<()> {
        if self.stop.is_cancelled() {
            Err(CANCELED.into())
        } else {
            Ok(())
        }
    }

    async fn read_request<T>(
        &self,
        deadline: Instant,
        future: impl Future<Output = Reply<T>>,
    ) -> Reply<T> {
        tokio::select! {
            biased;
            _ = self.stop.cancelled() => Err(CANCELED.into()),
            result = timeout_at(deadline.min(Instant::now() + REQUEST_LIMIT), future) =>
                result.unwrap_or_else(|_| Err("读取远端属性超时。".into())),
        }
    }

    async fn mutation<T>(
        &self,
        deadline: Instant,
        path: &str,
        operation: &str,
        future: impl Future<Output = Result<T, Error>>,
    ) -> Reply<T> {
        tokio::select! {
            biased;
            _ = self.stop.cancelled() => Err(format!("已取消，{operation}结果可能未知：{path}。")),
            result = timeout_at(deadline.min(Instant::now() + REQUEST_LIMIT), future) => {
                match result {
                    Ok(Ok(value)) => Ok(value),
                    Ok(Err(Error::Status(_))) => Err(format!("服务器拒绝{operation}：{path}。")),
                    _ => Err(format!("未收到{operation}确认，结果未知：{path}。")),
                }
            }
        }
    }

    /// We cannot atomically bind a directory or inode via SFTP v3. Refuse
    /// symlinks and changed reported paths, including a substituted ancestor.
    async fn check_parent(&self, sftp: &Sftp, directory: &str, deadline: Instant) -> Reply<()> {
        self.read_request(deadline, async {
            check_directory(directory, &canonicalize(sftp, directory).await?)
        })
        .await?;
        self.read_request(deadline, async {
            let attrs = sftp
                .lstat(directory)
                .await
                .map_err(|_| "无法核对远端目录。")?
                .attrs;
            if attrs.permissions.map(|mode| mode & 0o170000) != Some(0o040000) {
                return Err("远端目标不是可核验的普通目录。".into());
            }
            Ok(())
        })
        .await
    }

    async fn prepare_child(&self, sftp: &Sftp, path: &str, deadline: Instant) -> Reply<()> {
        let parent = remote_file_path(path).ok_or("远端目标路径无效。")?;
        self.check_parent(sftp, parent, deadline).await?;
        self.read_request(deadline, vacant(sftp, path)).await
    }

    async fn make_directory(&self, sftp: &Sftp, path: &str, deadline: Instant) -> Reply<()> {
        let attrs = FileAttributes {
            permissions: Some(0o700),
            ..Default::default()
        };
        self.mutation(deadline, path, "独占创建目录", sftp.mkdir(path, attrs))
            .await?;
        self.check_parent(sftp, path, deadline).await
    }

    async fn verify_local_directory(
        &self,
        manifest: &Arc<LocalTreeManifest>,
        index: usize,
    ) -> Reply<()> {
        self.not_cancelled()?;
        let manifest = manifest.clone();
        spawn_blocking(move || manifest.verify_directory(&manifest.directories[index]))
            .await
            .map_err(|_| "无法核对本地目录。")??;
        self.not_cancelled()
    }

    async fn open_local_file(
        &self,
        manifest: &Arc<LocalTreeManifest>,
        index: usize,
    ) -> Reply<tokio::fs::File> {
        self.not_cancelled()?;
        let manifest = manifest.clone();
        let file = spawn_blocking(move || manifest.open_file(&manifest.files[index]))
            .await
            .map_err(|_| "无法打开本地文件。")??;
        self.not_cancelled()?;
        Ok(tokio::fs::File::from_std(file))
    }

    async fn copy_one(
        &self,
        sftp: &Sftp,
        manifest: &Arc<LocalTreeManifest>,
        index: usize,
        uploaded: u64,
        deadline: Instant,
    ) -> Reply<()> {
        let node = &manifest.files[index];
        let path = join(&self.root, &node.relative);
        let mut file = self.open_local_file(manifest, index).await?;
        self.prepare_child(sftp, &path, deadline).await?;
        let attrs = FileAttributes {
            permissions: Some(0o600),
            ..Default::default()
        };
        let flags = OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE;
        let handle = self
            .mutation(
                deadline,
                &path,
                "独占创建文件",
                sftp.open(&path, flags, attrs),
            )
            .await?
            .handle;
        let mut bytes = 0;
        let mut buffer = vec![0; 32 * 1024];
        loop {
            let count = self
                .read_request(deadline, async {
                    file.read(&mut buffer)
                        .await
                        .map_err(|_| "读取本地文件失败。".into())
                })
                .await?;
            if count == 0 {
                break;
            }
            if count as u64 > node.size - bytes {
                return Err("上传期间本地文件变大。".into());
            }
            self.mutation(
                deadline,
                &path,
                "写入文件",
                sftp.write(&handle, bytes, buffer[..count].to_vec()),
            )
            .await?;
            bytes += count as u64;
            self.state
                .send_replace(Self::progress(manifest, uploaded + bytes, index));
        }
        if bytes != node.size {
            return Err("上传期间本地文件缩短。".into());
        }
        // Never issue CLOSE or any further request after an unknown mutation
        // or source error above. The dedicated SFTP channel is dropped instead.
        self.mutation(deadline, &path, "关闭文件", sftp.close(handle))
            .await?;
        drop(self.open_local_file(manifest, index).await?);
        self.check_parent(
            sftp,
            remote_file_path(&path).ok_or("远端目标路径无效。")?,
            deadline,
        )
        .await?;
        self.read_request(deadline, async {
            let attrs = sftp
                .lstat(&path)
                .await
                .map_err(|_| "无法核对已上传文件。")?
                .attrs;
            if attrs.permissions.map(|mode| mode & 0o170000) != Some(0o100000)
                || attrs.size != Some(node.size)
            {
                return Err("已上传文件的类型或长度不匹配。".into());
            }
            Ok(())
        })
        .await
    }

    fn progress(manifest: &LocalTreeManifest, bytes: u64, files: usize) -> UploadState {
        UploadState::TreeRunning {
            bytes,
            total: manifest.total_bytes,
            files,
            file_count: manifest.files.len(),
        }
    }
}

fn join(root: &str, relative: &[String]) -> String {
    relative
        .iter()
        .fold(root.to_owned(), |path, leaf| child_path(&path, leaf))
}

#[cfg(test)]
mod tests {
    use super::*;
    use russh_sftp::{
        protocol::{Attrs, File, Handle, Name, Status, StatusCode},
        server::Handler,
    };
    use std::{
        collections::{HashMap, HashSet},
        sync::Mutex,
    };
    use tokio::sync::Notify;

    #[derive(Default)]
    struct Remote {
        directories: HashSet<String>,
        files: HashMap<String, Vec<u8>>,
        writes: Vec<(String, String)>,
        deny_mkdir: Option<String>,
        pause_close: bool,
    }

    struct Server {
        remote: Arc<Mutex<Remote>>,
        close_started: Arc<Notify>,
    }

    fn ok(id: u32) -> Status {
        Status {
            id,
            status_code: StatusCode::Ok,
            error_message: String::new(),
            language_tag: String::new(),
        }
    }

    impl Handler for Server {
        type Error = StatusCode;

        fn unimplemented(&self) -> Self::Error {
            StatusCode::OpUnsupported
        }

        async fn realpath(&mut self, id: u32, path: String) -> Result<Name, Self::Error> {
            Ok(Name {
                id,
                files: vec![File::dummy(path)],
            })
        }

        async fn lstat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
            let remote = self.remote.lock().unwrap();
            let (mode, size) = if remote.directories.contains(&path) {
                (0o040700, None)
            } else if let Some(bytes) = remote.files.get(&path) {
                (0o100600, Some(bytes.len() as u64))
            } else {
                return Err(StatusCode::NoSuchFile);
            };
            Ok(Attrs {
                id,
                attrs: FileAttributes {
                    permissions: Some(mode),
                    size,
                    ..Default::default()
                },
            })
        }

        async fn mkdir(
            &mut self,
            id: u32,
            path: String,
            _attrs: FileAttributes,
        ) -> Result<Status, Self::Error> {
            let mut remote = self.remote.lock().unwrap();
            remote.writes.push(("mkdir".into(), path.clone()));
            if remote.deny_mkdir.as_ref() == Some(&path) {
                return Err(StatusCode::PermissionDenied);
            }
            if remote.files.contains_key(&path) || !remote.directories.insert(path) {
                return Err(StatusCode::Failure);
            }
            Ok(ok(id))
        }

        async fn open(
            &mut self,
            id: u32,
            path: String,
            flags: OpenFlags,
            _attrs: FileAttributes,
        ) -> Result<Handle, Self::Error> {
            assert_eq!(
                flags.bits(),
                (OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE).bits()
            );
            let mut remote = self.remote.lock().unwrap();
            remote.writes.push(("open".into(), path.clone()));
            if remote.directories.contains(&path) || remote.files.contains_key(&path) {
                return Err(StatusCode::Failure);
            }
            remote.files.insert(path.clone(), Vec::new());
            Ok(Handle { id, handle: path })
        }

        async fn write(
            &mut self,
            id: u32,
            path: String,
            offset: u64,
            data: Vec<u8>,
        ) -> Result<Status, Self::Error> {
            let mut remote = self.remote.lock().unwrap();
            remote.writes.push(("write".into(), path.clone()));
            let bytes = remote.files.get_mut(&path).ok_or(StatusCode::Failure)?;
            assert_eq!(offset, bytes.len() as u64);
            bytes.extend(data);
            Ok(ok(id))
        }

        async fn close(&mut self, id: u32, path: String) -> Result<Status, Self::Error> {
            let wait = {
                let mut remote = self.remote.lock().unwrap();
                remote.writes.push(("close".into(), path));
                remote.pause_close
            };
            if wait {
                self.close_started.notify_one();
                std::future::pending::<()>().await;
            }
            Ok(ok(id))
        }
    }

    async fn fixture(remote: Arc<Mutex<Remote>>, close_started: Arc<Notify>) -> Sftp {
        let (stream, peer) = tokio::io::duplex(64 * 1024);
        tokio::spawn(russh_sftp::server::run(
            peer,
            Server {
                remote,
                close_started,
            },
        ));
        let raw = Sftp::new(super::super::bounded_stream(stream));
        assert_eq!(raw.init().await.unwrap().version, 3);
        raw
    }

    fn job(path: &std::path::Path) -> TreeUpload {
        let (state, _) = watch::channel(UploadState::Queued);
        TreeUpload {
            local: path.to_path_buf(),
            admission: None,
            directory: "/remote".into(),
            root: format!("/remote/{}", path.file_name().unwrap().to_str().unwrap()),
            state,
            stop: CancellationToken::new(),
        }
    }

    fn scan(job: &TreeUpload) -> Arc<LocalTreeManifest> {
        let manifest = Arc::new(LocalTreeManifest::scan(&job.local, &job.stop).unwrap());
        job.validate_destination(&manifest).unwrap();
        manifest
    }

    #[tokio::test]
    async fn empty_directories_and_file_bytes_survive_create_only_upload() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("sample");
        std::fs::create_dir_all(root.join("first").join("empty")).unwrap();
        std::fs::create_dir(root.join("also-empty")).unwrap();
        let content = [0, 2, 255, 19];
        std::fs::write(root.join("first").join("file"), content).unwrap();
        let job = job(&root);
        let manifest = scan(&job);
        let remote = Arc::new(Mutex::new(Remote {
            directories: HashSet::from(["/remote".into()]),
            ..Default::default()
        }));
        let sftp = fixture(remote.clone(), Arc::new(Notify::new())).await;
        assert_eq!(job.populate(&sftp, manifest).await, UploadState::Complete);
        {
            let remote = remote.lock().unwrap();
            assert!(remote.directories.contains("/remote/sample/first/empty"));
            assert!(remote.directories.contains("/remote/sample/also-empty"));
            assert_eq!(remote.files["/remote/sample/first/file"], content);
            assert_eq!(
                remote.writes.iter().filter(|(op, _)| op == "close").count(),
                1
            );
        }

        let empty = temp.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        let empty_job = self::job(&empty);
        assert_eq!(
            empty_job.populate(&sftp, scan(&empty_job)).await,
            UploadState::Complete
        );
        assert!(remote.lock().unwrap().directories.contains("/remote/empty"));
    }

    #[tokio::test]
    async fn existing_root_preserved_and_denied_child_stops_without_cleanup() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("sample");
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::write(root.join("z"), "later").unwrap();
        let job = job(&root);
        let manifest = scan(&job);
        let remote = Arc::new(Mutex::new(Remote {
            directories: HashSet::from(["/remote".into()]),
            files: HashMap::from([("/remote/sample".into(), vec![23])]),
            ..Default::default()
        }));
        let sftp = fixture(remote.clone(), Arc::new(Notify::new())).await;
        assert!(matches!(
            job.populate(&sftp, manifest.clone()).await,
            UploadState::Failed(_)
        ));
        {
            let mut remote = remote.lock().unwrap();
            assert_eq!(remote.files["/remote/sample"], [23]);
            assert!(remote.writes.is_empty());
            remote.files.clear();
            remote.deny_mkdir = Some("/remote/sample/a".into());
        }
        let UploadState::Failed(reason) = job.populate(&sftp, manifest).await else {
            panic!("denied child must fail upload");
        };
        assert!(reason.contains("/remote/sample/a"));
        let remote = remote.lock().unwrap();
        assert!(remote.directories.contains("/remote/sample"));
        assert_eq!(
            remote.writes,
            [
                ("mkdir".to_owned(), "/remote/sample".to_owned()),
                ("mkdir".to_owned(), "/remote/sample/a".to_owned())
            ]
        );
    }

    #[tokio::test]
    async fn cancellation_with_unconfirmed_close_leaves_partial_tree_and_no_later_requests() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("sample");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("a"), "A").unwrap();
        std::fs::write(root.join("z"), "Z").unwrap();
        let job = job(&root);
        let manifest = scan(&job);
        let remote = Arc::new(Mutex::new(Remote {
            directories: HashSet::from(["/remote".into()]),
            pause_close: true,
            ..Default::default()
        }));
        let close_started = Arc::new(Notify::new());
        let sftp = fixture(remote.clone(), close_started.clone()).await;
        let stop = job.stop.clone();
        let (state, _) = tokio::join!(job.populate(&sftp, manifest), async {
            tokio::time::timeout(Duration::from_secs(5), close_started.notified())
                .await
                .unwrap();
            stop.cancel();
        });
        let UploadState::Failed(reason) = state else {
            panic!("root published before cancelled close must remain visible");
        };
        assert!(reason.contains("结果可能未知") && reason.contains("/remote/sample/a"));
        let remote = remote.lock().unwrap();
        assert_eq!(remote.files["/remote/sample/a"], b"A");
        assert!(!remote.files.contains_key("/remote/sample/z"));
        assert_eq!(remote.writes.last().unwrap().0, "close");
    }
}
