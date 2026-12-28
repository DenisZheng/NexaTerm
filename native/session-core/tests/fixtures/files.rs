//! 回环 SSH 的内存 SFTP 子系统。可控屏障覆盖响应乱序、取消、同名竞争及重连。
use super::{Fixture, Seen, wait_pane};
use russh_sftp::protocol::{
    Attrs, Data, File, FileAttributes, Handle, Name, OpenFlags, Packet, Status, StatusCode, Version,
};
use session_core::{
    Input, PaneSession, PaneStatus,
    sftp::{
        ChangeState, ChangeTask, Entry, ListTask, Listing, TEXT_MAX_BYTES, TextSnapshot, TextTask,
        TreeDeletePhase, TreeDeletePlan, TreeDeleteReceipt, TreeDeleteStatus, TreeDeleteTask,
        UploadState, UploadTask,
        delete_batch::{Batch as DeleteBatch, Receipt as DeleteReceipt},
    },
};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use terminal_runtime::Viewport;
use tokio::{sync::Notify, time::timeout};

const LIMIT: Duration = Duration::from_secs(6);

#[derive(Default)]
struct Barrier {
    reached: Notify,
    resume: Notify,
}

impl Barrier {
    async fn pause(&self) {
        self.reached.notify_one();
        self.resume.notified().await;
    }

    async fn wait(&self) {
        timeout(LIMIT, self.reached.notified()).await.unwrap();
    }

    fn release(&self) {
        self.resume.notify_one();
    }
}

#[derive(Default)]
pub(super) struct Remote {
    disabled: AtomicBool,
    posix: AtomicBool,
    permissions: Mutex<HashMap<String, u32>>,
    replacements: AtomicUsize,
    files: Mutex<HashMap<String, Vec<u8>>>,
    folders: Mutex<HashSet<String>>,
    sent_changes: AtomicUsize,
    delete_requests: Mutex<Vec<(bool, String)>>,
    delete_mtimes: Mutex<HashMap<String, u32>>,
    delete_aliases: Mutex<HashMap<String, String>>,
    empty_requests: Mutex<Vec<(&'static str, String)>>,
    empty_race: Barrier,
    empty_reply: Barrier,
    list: Barrier,
    read: Barrier,
    open_download: Barrier,
    close_download: Barrier,
    opened_reads: AtomicUsize,
    opened_uploads: AtomicUsize,
    initialized_sftp: AtomicUsize,
    first_owned_tree_read: Mutex<Option<String>>,
    closed_reads: AtomicUsize,
    write: Barrier,
    publish: Barrier,
}

impl Remote {
    pub(super) fn disabled(&self) -> bool {
        self.disabled.load(Ordering::SeqCst)
    }

    fn put(&self, path: &str, bytes: impl Into<Vec<u8>>) {
        self.files.lock().unwrap().insert(path.into(), bytes.into());
    }

    fn bump_delete_parent(&self, path: &str) {
        if path.starts_with("/delete/") {
            let parent = path.rsplit_once('/').unwrap().0;
            *self
                .delete_mtimes
                .lock()
                .unwrap()
                .entry(parent.into())
                .or_insert(42) += 1;
        }
    }

    fn attrs(&self, path: &str) -> Result<FileAttributes, StatusCode> {
        let (mode, size) = if path.ends_with("/link") {
            (0o120777, None)
        } else if self.folders.lock().unwrap().contains(path) {
            (0o040755, None)
        } else if matches!(path, "/owned" | "/pause" | "/drop-replace") {
            (0o040700, None)
        } else if path.ends_with("/dir") || path == "/public-read" {
            (0o040755, None)
        } else if path == "/public-write" {
            (0o040777, None)
        } else if path.ends_with("/socket") {
            (0o140777, None)
        } else {
            let files = self.files.lock().unwrap();
            let bytes = files.get(path).ok_or_else(|| {
                if path.starts_with("/denied/") {
                    StatusCode::PermissionDenied
                } else {
                    StatusCode::NoSuchFile
                }
            })?;
            (
                0o100644,
                (!path.ends_with(".nosize")).then_some(bytes.len() as u64),
            )
        };
        let mode = self
            .permissions
            .lock()
            .unwrap()
            .get(path)
            .map_or(mode, |bits| (mode & !0o7777) | bits);
        Ok(FileAttributes {
            permissions: Some(mode),
            uid: Some(if path.starts_with("/owned/file-with-other-owner") {
                2000
            } else {
                1000
            }),
            gid: Some(100),
            atime: Some(28),
            mtime: Some(*self.delete_mtimes.lock().unwrap().get(path).unwrap_or(&42)),
            size,
            ..Default::default()
        })
    }
}

pub(super) struct Backend {
    remote: Arc<Remote>,
    generation: usize,
    listed: bool,
}

impl Backend {
    pub(super) fn new(remote: Arc<Remote>, generation: usize) -> Self {
        Self {
            remote,
            generation,
            listed: false,
        }
    }
}

fn success(id: u32) -> Status {
    Status {
        id,
        status_code: StatusCode::Ok,
        error_message: String::new(),
        language_tag: String::new(),
    }
}

impl russh_sftp::server::Handler for Backend {
    type Error = StatusCode;

    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported
    }

    async fn init(
        &mut self,
        _version: u32,
        _extensions: HashMap<String, String>,
    ) -> Result<Version, Self::Error> {
        self.remote.initialized_sftp.fetch_add(1, Ordering::SeqCst);
        let mut version = Version::new();
        if self.remote.posix.load(Ordering::SeqCst) {
            version
                .extensions
                .insert("posix-rename@openssh.com".into(), "1".into());
        }
        Ok(version)
    }

    async fn realpath(&mut self, id: u32, path: String) -> Result<Name, Self::Error> {
        let alias = self
            .remote
            .delete_aliases
            .lock()
            .unwrap()
            .get(&path)
            .cloned();
        let resolved = match path.as_str() {
            "." => format!("/mnt/localhome/test-{}", self.generation),
            "/moved" => "/substituted".to_string(),
            _ => alias.unwrap_or(path),
        };
        Ok(Name {
            id,
            files: vec![File::dummy(resolved)],
        })
    }

    async fn opendir(&mut self, id: u32, path: String) -> Result<Handle, Self::Error> {
        if path == "/later" {
            return Err(StatusCode::NoSuchFile);
        }
        if path.starts_with("/trees/") || path.starts_with("/delete/") || path == "/delete" {
            self.listed = false;
        }
        Ok(Handle { id, handle: path })
    }

    async fn readdir(&mut self, id: u32, handle: String) -> Result<Name, Self::Error> {
        if self.listed {
            return Err(StatusCode::Eof);
        }
        if handle == "/slow" {
            self.remote.list.pause().await;
        }
        self.listed = true;
        if handle.starts_with("/trees/") || handle.starts_with("/delete/") {
            let prefix = format!("{handle}/");
            let mut paths: Vec<_> = self.remote.files.lock().unwrap().keys().cloned().collect();
            paths.extend(self.remote.folders.lock().unwrap().iter().cloned());
            if handle == "/trees/link-case" {
                paths.push(format!("{handle}/link"));
            }
            let mut files = vec![File::dummy("."), File::dummy("..")];
            files.extend(paths.into_iter().filter_map(|path| {
                let leaf = path.strip_prefix(&prefix)?;
                (!leaf.contains('/')).then(|| File::new(leaf, self.remote.attrs(&path).unwrap()))
            }));
            return Ok(Name { id, files });
        }
        if handle == "/delete" {
            let mut paths = {
                let files = self.remote.files.lock().unwrap();
                files.keys().cloned().collect::<Vec<_>>()
            };
            paths.extend(self.remote.folders.lock().unwrap().iter().cloned());
            paths.extend(["/delete/link".into(), "/delete/socket".into()]);
            let files = paths
                .into_iter()
                .filter_map(|path| {
                    let leaf = path.strip_prefix("/delete/")?;
                    if leaf.contains('/') {
                        return None;
                    }
                    Some(File::new(leaf.to_owned(), self.remote.attrs(&path).ok()?))
                })
                .collect();
            return Ok(Name { id, files });
        }
        let entry = |name, mode| {
            File::new(
                name,
                FileAttributes {
                    permissions: Some(mode),
                    size: Some(123),
                    ..Default::default()
                },
            )
        };
        Ok(Name {
            id,
            files: vec![
                File::dummy("."),
                File::dummy(".."),
                entry("a.txt", 0o100644),
                entry("资料 A", 0o040755),
                entry("link", 0o120777),
                entry("../outside", 0o040755),
                entry("bad\u{fffd}", 0o040755),
                entry("bad\nname", 0o040755),
                entry("device", 0o060644),
            ],
        })
    }

    async fn lstat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
        Ok(Attrs {
            id,
            attrs: self.remote.attrs(&path)?,
        })
    }

    async fn fstat(&mut self, id: u32, handle: String) -> Result<Attrs, Self::Error> {
        let mut attrs = self.remote.attrs(&handle)?;
        if handle == "/changed-type" {
            attrs.permissions = Some(0o060644);
        }
        Ok(Attrs { id, attrs })
    }

    async fn open(
        &mut self,
        id: u32,
        filename: String,
        flags: OpenFlags,
        attrs: FileAttributes,
    ) -> Result<Handle, Self::Error> {
        if flags.bits() == OpenFlags::READ.bits() {
            if filename == "/slow-download-open" {
                self.remote.open_download.pause().await;
            }
            assert!(attrs.permissions.is_none());
            assert!(self.remote.attrs(&filename)?.file_type().is_file());
            self.remote.opened_reads.fetch_add(1, Ordering::SeqCst);
            return Ok(Handle {
                id,
                handle: filename,
            });
        }
        if filename.starts_with("/create-empty/") {
            assert_eq!(
                flags.bits(),
                (OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE).bits()
            );
            assert_eq!(attrs.permissions, Some(0o600));
            self.remote
                .empty_requests
                .lock()
                .unwrap()
                .push(("open", filename.clone()));
            if filename.ends_with("/race") {
                self.remote.empty_race.pause().await;
            }
            if self.remote.attrs(&filename).is_ok() {
                return Err(StatusCode::Failure);
            }
            {
                use std::collections::hash_map::Entry;
                let mut files = self.remote.files.lock().unwrap();
                let Entry::Vacant(entry) = files.entry(filename.clone()) else {
                    return Err(StatusCode::Failure);
                };
                entry.insert(Vec::new());
            }
            if filename.ends_with("/open-lost") {
                self.remote.empty_reply.pause().await;
            }
            return Ok(Handle {
                id,
                handle: filename,
            });
        }
        self.remote.opened_uploads.fetch_add(1, Ordering::SeqCst);
        assert!(filename.contains("/.nexaterm-") && filename.ends_with(".part"));
        assert_eq!(
            flags.bits(),
            (OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE).bits()
        );
        assert_eq!(attrs.permissions, Some(0o600));
        let mut files = self.remote.files.lock().unwrap();
        assert!(files.insert(filename.clone(), Vec::new()).is_none());
        self.remote
            .permissions
            .lock()
            .unwrap()
            .insert(filename.clone(), 0o600);
        Ok(Handle {
            id,
            handle: filename,
        })
    }

    async fn read(
        &mut self,
        id: u32,
        handle: String,
        offset: u64,
        len: u32,
    ) -> Result<Data, Self::Error> {
        let first_owned = if handle.starts_with("/trees/owned/") && offset == 0 {
            let mut first = self.remote.first_owned_tree_read.lock().unwrap();
            if first.is_none() {
                *first = Some(handle.clone());
                true
            } else {
                false
            }
        } else {
            false
        };
        if (matches!(handle.as_str(), "/slow-read" | "/trees/cancel/a.bin") && offset == 0)
            || first_owned
        {
            self.remote.read.pause().await;
        }
        let files = self.remote.files.lock().unwrap();
        let bytes = files.get(&handle).ok_or(StatusCode::NoSuchFile)?;
        let start = offset as usize;
        if start >= bytes.len() {
            return Err(StatusCode::Eof);
        }
        let end = (start + len as usize).min(bytes.len());
        Ok(Data {
            id,
            data: bytes[start..end].to_vec(),
        })
    }

    async fn write(
        &mut self,
        id: u32,
        handle: String,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<Status, Self::Error> {
        assert!(!handle.starts_with("/create-empty/"));
        if offset >= 32768 && handle.starts_with("/pause/") {
            self.remote.write.pause().await;
        }
        if handle.starts_with("/full/") {
            return Err(StatusCode::Failure);
        }
        let mut files = self.remote.files.lock().unwrap();
        let bytes = files.get_mut(&handle).unwrap();
        assert_eq!(bytes.len() as u64, offset);
        bytes.extend(data);
        Ok(success(id))
    }

    async fn close(&mut self, id: u32, handle: String) -> Result<Status, Self::Error> {
        if handle.starts_with("/create-empty/") {
            self.remote
                .empty_requests
                .lock()
                .unwrap()
                .push(("close", handle.clone()));
            if handle.ends_with("/close-lost") {
                self.remote.empty_reply.pause().await;
            }
            if handle.ends_with("/close-rejected") {
                return Err(StatusCode::Failure);
            }
            return Ok(success(id));
        }
        if handle == "/slow-download-close" {
            self.remote.close_download.pause().await;
        }
        if handle.starts_with("/bad-close/") {
            return Err(StatusCode::Failure);
        }
        if !handle.contains("/.nexaterm-")
            && self.remote.files.lock().unwrap().contains_key(&handle)
        {
            self.remote.closed_reads.fetch_add(1, Ordering::SeqCst);
        }
        Ok(success(id))
    }

    async fn mkdir(
        &mut self,
        id: u32,
        path: String,
        attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        self.remote.sent_changes.fetch_add(1, Ordering::SeqCst);
        assert!(attrs.permissions.is_none());
        if path.starts_with("/delayed/") {
            self.remote.publish.pause().await;
        }
        if self.remote.attrs(&path).is_ok() {
            return Err(StatusCode::Failure);
        }
        self.remote.folders.lock().unwrap().insert(path);
        Ok(success(id))
    }

    async fn rename(&mut self, id: u32, old: String, new: String) -> Result<Status, Self::Error> {
        if !old.contains("/.nexaterm-") {
            self.remote.sent_changes.fetch_add(1, Ordering::SeqCst);
        }
        if new.starts_with("/delayed/") {
            self.remote.publish.pause().await;
        }
        if self.remote.attrs(&new).is_ok() {
            return Err(StatusCode::Failure);
        }
        {
            let mut folders = self.remote.folders.lock().unwrap();
            if folders.remove(&old) {
                folders.insert(new);
                return Ok(success(id));
            }
        }
        {
            let mut files = self.remote.files.lock().unwrap();
            let data = files.remove(&old).ok_or(StatusCode::NoSuchFile)?;
            let mut permissions = self.remote.permissions.lock().unwrap();
            if let Some(mode) = permissions.remove(&old) {
                permissions.insert(new.clone(), mode);
            }
            files.insert(new.clone(), data);
        }
        if new == "/unknown/applied" {
            self.remote.publish.pause().await;
        }
        Ok(success(id))
    }

    async fn fsetstat(
        &mut self,
        id: u32,
        handle: String,
        attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        if !handle.contains("/.nexaterm-")
            || !self.remote.files.lock().unwrap().contains_key(&handle)
        {
            return Err(StatusCode::Failure);
        }
        assert!(attrs.uid.is_none() && attrs.gid.is_none() && attrs.size.is_none());
        let mode = attrs.permissions.ok_or(StatusCode::BadMessage)?;
        assert_eq!(mode & !0o777, 0);
        self.remote.permissions.lock().unwrap().insert(handle, mode);
        Ok(success(id))
    }

    async fn extended(
        &mut self,
        id: u32,
        request: String,
        data: Vec<u8>,
    ) -> Result<Packet, Self::Error> {
        if request != "posix-rename@openssh.com" || !self.remote.posix.load(Ordering::SeqCst) {
            return Err(StatusCode::OpUnsupported);
        }
        fn path(data: &[u8]) -> Option<(&str, &[u8])> {
            let n = u32::from_be_bytes(data.get(..4)?.try_into().ok()?) as usize;
            let rest = data.get(4..)?;
            Some((std::str::from_utf8(rest.get(..n)?).ok()?, rest.get(n..)?))
        }
        let (source, rest) = path(&data).ok_or(StatusCode::BadMessage)?;
        let (target, trailing) = path(rest).ok_or(StatusCode::BadMessage)?;
        assert!(trailing.is_empty() && source.contains("/.nexaterm-"));
        {
            let mut files = self.remote.files.lock().unwrap();
            let mut permissions = self.remote.permissions.lock().unwrap();
            let bytes = files.remove(source).ok_or(StatusCode::NoSuchFile)?;
            let mode = permissions.remove(source).unwrap();
            files.insert(target.into(), bytes);
            permissions.insert(target.into(), mode);
            self.remote.replacements.fetch_add(1, Ordering::SeqCst);
        }
        if target.starts_with("/drop-replace/") {
            self.remote.publish.pause().await;
        }
        Ok(Packet::Status(success(id)))
    }

    async fn remove(&mut self, id: u32, name: String) -> Result<Status, Self::Error> {
        if !name.contains("/.nexaterm-") {
            assert!(name.starts_with("/delete/"), "unexpected delete: {name}");
            self.remote
                .delete_requests
                .lock()
                .unwrap()
                .push((false, name.clone()));
            if name.ends_with("/b-denied") {
                return Err(StatusCode::PermissionDenied);
            }
            if !self.remote.attrs(&name)?.file_type().is_file() {
                return Err(StatusCode::Failure);
            }
        } else {
            assert!(name.ends_with(".part"));
        }
        self.remote
            .files
            .lock()
            .unwrap()
            .remove(&name)
            .ok_or(StatusCode::NoSuchFile)?;
        self.remote.permissions.lock().unwrap().remove(&name);
        self.remote.bump_delete_parent(&name);
        if name == "/delete/drop-reply"
            || name.ends_with("/drop-reply")
            || name.ends_with("/a-pause")
        {
            self.remote.publish.pause().await;
        }
        Ok(success(id))
    }

    async fn rmdir(&mut self, id: u32, path: String) -> Result<Status, Self::Error> {
        assert!(path.starts_with("/delete/"), "unexpected rmdir: {path}");
        self.remote
            .delete_requests
            .lock()
            .unwrap()
            .push((true, path.clone()));
        let prefix = format!("{path}/");
        let mut folders = self.remote.folders.lock().unwrap();
        if !folders.contains(&path)
            || folders
                .iter()
                .any(|candidate| candidate.starts_with(&prefix))
            || self
                .remote
                .files
                .lock()
                .unwrap()
                .keys()
                .any(|candidate| candidate.starts_with(&prefix))
        {
            return Err(StatusCode::Failure);
        }
        folders.remove(&path);
        self.remote.bump_delete_parent(&path);
        Ok(success(id))
    }
}

async fn start(attempts: usize) -> (Fixture, PaneSession) {
    let mut fixture = Fixture::with_attempts(false, attempts, false).await;
    let mut pane = PaneSession::new(fixture.target.clone());
    assert!(pane.list(".").is_err());
    wait_pane(&mut pane, Viewport::new(45, 13), |p| {
        *p.status() == PaneStatus::Connected
    })
    .await;
    assert_eq!(fixture.event().await, Seen::Auth);
    assert_eq!(fixture.event().await, Seen::Pty(45, 13));
    assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
    (fixture, pane)
}

fn local(fixture: &Fixture, name: &str, data: &[u8]) -> PathBuf {
    let path = fixture._tmp.path().join(name);
    std::fs::write(&path, data).unwrap();
    path
}

async fn listing(mut task: ListTask) -> Result<Listing, String> {
    timeout(LIMIT, async {
        loop {
            if let Some(result) = task.poll() {
                assert!(task.poll().is_none());
                return result;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn pty_cwd_and_sftp_start_are_distinct_and_later_hint_can_be_missing() {
    let fixture = Fixture::start(false, 1, false, None, None, Some(true)).await;
    let mut pane = PaneSession::new(fixture.target.clone());
    let size = Viewport::new(80, 24);
    wait_pane(&mut pane, size, |p| {
        p.reported_directories().initial.is_some()
    })
    .await;
    let initial = pane.reported_directories().initial.unwrap();
    assert_eq!(
        listing(pane.list(".").unwrap()).await.unwrap().path,
        "/mnt/localhome/test-0"
    );
    assert_eq!(
        listing(pane.list(&initial).unwrap()).await.unwrap().path,
        "/mnt/localhome/Snow 雪"
    );
    assert!(pane.input(Input::Bytes(b"report-directory".to_vec())));
    wait_pane(&mut pane, size, |p| {
        p.reported_directories().latest.as_deref() == Some("/later")
    })
    .await;
    let later = pane.reported_directories().latest.unwrap();
    assert!(listing(pane.list(&later).unwrap()).await.is_err());
    assert_eq!(
        listing(pane.list(&initial).unwrap()).await.unwrap().path,
        "/mnt/localhome/Snow 雪"
    );
}

async fn finished(task: &UploadTask) -> UploadState {
    timeout(LIMIT, async {
        loop {
            let state = task.state();
            if state.is_finished() {
                return state;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn actual_sftp_setup_failure_is_typed_only_for_safe_ordinary_files_no_automatic_replay() {
    use session_core::sftp::{
        LocalDestinationStamp, LocalSourceStamp, RemoteDownloadStamp, SftpOpenFailure,
    };
    let (fixture, pane) = start(1).await;
    fixture
        .remote
        .folders
        .lock()
        .unwrap()
        .insert("/trees/retry".into());
    fixture.remote.put("/trees/retry/remote.bin", b"observed");
    let listed = listing(pane.list("/trees/retry").unwrap()).await.unwrap();
    let remote_stamp = RemoteDownloadStamp::capture(by_name(&listed, "remote.bin")).unwrap();
    let source = local(&fixture, "retry-source", b"upload");
    let source_stamp = LocalSourceStamp::capture(&source, false).unwrap();
    let tree = fixture._tmp.path().join("local-tree");
    std::fs::create_dir(&tree).unwrap();
    std::fs::write(tree.join("child"), b"child").unwrap();
    let tree_stamp = LocalSourceStamp::capture(&tree, true).unwrap();
    let destination = tempfile::tempdir().unwrap();
    let target = destination.path().join("result");
    let stamp = LocalDestinationStamp::capture(&target).unwrap();
    let before = fixture.remote.initialized_sftp.load(Ordering::SeqCst);
    fixture.remote.disabled.store(true, Ordering::SeqCst);
    let upload = pane.upload_stamped(source_stamp.clone(), "/owned").unwrap();
    let download = pane
        .download_stamped("/trees/retry/remote.bin", stamp.clone())
        .unwrap();
    for task in [&upload, &download] {
        assert_eq!(
            finished(task).await,
            UploadState::FailedBeforeWrite(SftpOpenFailure::SubsystemRefused)
        );
        assert_eq!(
            task.state().retry_before_write(),
            Some(SftpOpenFailure::SubsystemRefused)
        );
    }
    let ordinary_no_stamp = pane.upload(source, "/owned").unwrap();
    let editor = pane.save_text_as("/owned/editor", "draft".into()).unwrap();
    let directory_up = pane.upload_tree_stamped(tree_stamp, "/owned").unwrap();
    let directory_down = pane
        .download_tree("/trees/retry", destination.path().join("folder"))
        .unwrap();
    for task in [&ordinary_no_stamp, &editor, &directory_up, &directory_down] {
        assert!(matches!(finished(task).await, UploadState::Failed(_)));
        assert!(task.state().retry_before_write().is_none());
    }
    assert_eq!(
        fixture.remote.initialized_sftp.load(Ordering::SeqCst),
        before
    );
    assert_eq!(fixture.remote.opened_uploads.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.remote.opened_reads.load(Ordering::SeqCst), 0);
    assert!(
        !fixture
            .remote
            .files
            .lock()
            .unwrap()
            .contains_key("/owned/retry-source")
    );
    assert!(!target.exists());
    assert_eq!(std::fs::read_dir(destination.path()).unwrap().count(), 0);

    fixture.remote.disabled.store(false, Ordering::SeqCst);
    // Restoring server availability does not re-dispatch any failed task.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        fixture.remote.initialized_sftp.load(Ordering::SeqCst),
        before
    );
    let fresh_up = pane.upload_stamped(source_stamp.clone(), "/owned").unwrap();
    let fresh_down = pane
        .download_stamped_checked(
            "/trees/retry/remote.bin",
            stamp.clone(),
            remote_stamp.clone(),
        )
        .unwrap();
    assert_eq!(finished(&fresh_up).await, UploadState::Complete);
    assert_eq!(finished(&fresh_down).await, UploadState::Complete);
    assert_eq!(
        fixture.remote.files.lock().unwrap()["/owned/retry-source"],
        b"upload"
    );
    assert_eq!(std::fs::read(&target).unwrap(), b"observed");
    assert_eq!(
        fixture.remote.initialized_sftp.load(Ordering::SeqCst),
        before + 2
    );
    // Explicit new selections hitting now occupied targets are NOT classified
    // retryable even though an earlier attempt on these paths was eligible.
    let occupied_upload = pane.upload_stamped(source_stamp, "/owned").unwrap();
    let occupied_download = pane
        .download_stamped_checked("/trees/retry/remote.bin", stamp, remote_stamp)
        .unwrap();
    for task in [&occupied_upload, &occupied_download] {
        assert!(
            matches!(finished(task).await, UploadState::Failed(reason) if reason.contains("未覆盖"))
        );
        assert!(task.state().retry_before_write().is_none());
    }
    assert_eq!(
        fixture.remote.files.lock().unwrap()["/owned/retry-source"],
        b"upload"
    );
    assert_eq!(std::fs::read(&target).unwrap(), b"observed");
    // Original terminal receipts never get rewritten by a new attempt.
    assert_eq!(
        upload.state(),
        UploadState::FailedBeforeWrite(SftpOpenFailure::SubsystemRefused)
    );
    assert_eq!(
        download.state(),
        UploadState::FailedBeforeWrite(SftpOpenFailure::SubsystemRefused)
    );
}

#[tokio::test]
async fn explicit_retry_rejects_replaced_local_identity_before_init_and_changed_remote_metadata_before_stage()
 {
    use session_core::sftp::{
        LocalDestinationStamp, LocalSourceStamp, RemoteDownloadStamp, SftpOpenFailure,
    };
    let (fixture, pane) = start(1).await;
    fixture
        .remote
        .folders
        .lock()
        .unwrap()
        .insert("/trees/retry".into());
    fixture.remote.put("/trees/retry/remote.bin", b"original");
    let listed = listing(pane.list("/trees/retry").unwrap()).await.unwrap();
    let remote_stamp = RemoteDownloadStamp::capture(by_name(&listed, "remote.bin")).unwrap();
    let temp = tempfile::tempdir().unwrap();
    let original_source = temp.path().join("file");
    std::fs::write(&original_source, b"same").unwrap();
    let source_stamp = LocalSourceStamp::capture(&original_source, false).unwrap();
    let original_parent = temp.path().join("parent");
    std::fs::create_dir(&original_parent).unwrap();
    let dest = LocalDestinationStamp::capture(&original_parent.join("result")).unwrap();
    let other = LocalDestinationStamp::capture(&temp.path().join("remote-changed")).unwrap();
    fixture.remote.disabled.store(true, Ordering::SeqCst);
    let old_up = pane.upload_stamped(source_stamp.clone(), "/owned").unwrap();
    let old_down = pane
        .download_stamped("/trees/retry/remote.bin", dest.clone())
        .unwrap();
    let old_remote = pane
        .download_stamped("/trees/retry/remote.bin", other.clone())
        .unwrap();
    for task in [&old_up, &old_down, &old_remote] {
        assert_eq!(
            finished(task).await,
            UploadState::FailedBeforeWrite(SftpOpenFailure::SubsystemRefused)
        );
    }
    std::fs::rename(&original_source, temp.path().join("old-file")).unwrap();
    std::fs::write(&original_source, b"same").unwrap();
    std::fs::rename(&original_parent, temp.path().join("old-directory")).unwrap();
    std::fs::create_dir(&original_parent).unwrap();
    std::fs::write(original_parent.join("foreign"), b"keep").unwrap();
    assert!(source_stamp.verify_regular_identity().is_err());
    assert!(dest.verify_parent_identity().is_err());
    fixture.remote.disabled.store(false, Ordering::SeqCst);
    let before = fixture.remote.initialized_sftp.load(Ordering::SeqCst);
    let again_up = pane.upload_stamped(source_stamp, "/owned").unwrap();
    let again_down = pane
        .download_stamped_checked("/trees/retry/remote.bin", dest, remote_stamp.clone())
        .unwrap();
    for task in [&again_up, &again_down] {
        assert!(matches!(finished(task).await, UploadState::Failed(_)));
        assert!(task.state().retry_before_write().is_none());
    }
    assert_eq!(
        fixture.remote.initialized_sftp.load(Ordering::SeqCst),
        before
    );
    assert_eq!(
        std::fs::read(original_parent.join("foreign")).unwrap(),
        b"keep"
    );
    assert_eq!(std::fs::read_dir(&original_parent).unwrap().count(), 1);
    assert!(
        !fixture
            .remote
            .files
            .lock()
            .unwrap()
            .contains_key("/owned/file")
    );

    // Remote path still exists but its observed length changed. A new attempt
    // may open a read-only SFTP channel for reinspection, never create stage
    // or open remote content when the original metadata no longer matches.
    fixture
        .remote
        .put("/trees/retry/remote.bin", b"longer remote replacement");
    let changed = pane
        .download_stamped_checked("/trees/retry/remote.bin", other, remote_stamp.clone())
        .unwrap();
    assert!(
        matches!(finished(&changed).await, UploadState::Failed(reason) if reason.contains("属性已变化"))
    );
    assert!(changed.state().retry_before_write().is_none());
    assert_eq!(
        fixture.remote.initialized_sftp.load(Ordering::SeqCst),
        before + 1
    );
    assert_eq!(fixture.remote.opened_reads.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.remote.opened_uploads.load(Ordering::SeqCst), 0);
    assert!(!temp.path().join("remote-changed").exists());
    assert!(std::fs::read_dir(temp.path()).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".nexaterm-download-")
    }));
    let fresh_listing = listing(pane.list("/trees/retry").unwrap()).await.unwrap();
    assert!(!remote_stamp.matches_listing(&fresh_listing));
    assert_eq!(
        old_up.state().retry_before_write(),
        Some(SftpOpenFailure::SubsystemRefused)
    );
    assert_eq!(
        old_remote.state().retry_before_write(),
        Some(SftpOpenFailure::SubsystemRefused)
    );
}

#[tokio::test]
async fn batch_download_preserves_order_and_continues_after_per_file_conflict() {
    let (fixture, pane) = start(1).await;
    fixture
        .remote
        .folders
        .lock()
        .unwrap()
        .insert("/trees/batch".into());
    fixture.remote.put("/trees/batch/first", [1, 2, 3]);
    fixture.remote.put("/trees/batch/existing", b"do not use");
    fixture.remote.put("/trees/batch/末 尾.bin", [4, 0, 255]);
    let listing = listing(pane.list("/trees/batch").unwrap()).await.unwrap();
    let chosen: Vec<_> = ["first", "existing", "末 尾.bin"]
        .into_iter()
        .map(|name| {
            listing
                .entries
                .iter()
                .find(|entry| entry.name == name)
                .unwrap()
                .clone()
        })
        .collect();
    let destination = tempfile::tempdir().unwrap();
    let marker = destination.path().join("existing");
    std::fs::write(&marker, b"sentinel").unwrap();
    let tasks = pane
        .download_batch(&listing.path, &chosen, destination.path())
        .unwrap();
    assert_eq!(tasks.len(), 3);
    assert_eq!(finished(&tasks[0]).await, UploadState::Complete);
    assert!(
        matches!(finished(&tasks[1]).await, UploadState::Failed(reason) if reason.contains("未覆盖"))
    );
    assert_eq!(finished(&tasks[2]).await, UploadState::Complete);
    assert_eq!(
        std::fs::read(destination.path().join("first")).unwrap(),
        [1, 2, 3]
    );
    assert_eq!(std::fs::read(marker).unwrap(), b"sentinel");
    assert_eq!(
        std::fs::read(destination.path().join("末 尾.bin")).unwrap(),
        [4, 0, 255]
    );
    assert_eq!(std::fs::read_dir(destination.path()).unwrap().count(), 3);
    assert_eq!(fixture.remote.opened_reads.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn mixed_batch_download_preserves_tree_bytes_empty_dirs_and_per_item_conflicts() {
    let (fixture, pane) = start(1).await;
    fixture.remote.folders.lock().unwrap().extend(
        [
            "/trees/mixed-batch",
            "/trees/mixed-batch/occupied",
            "/trees/mixed-batch/目录",
            "/trees/mixed-batch/目录/empty",
        ]
        .map(str::to_owned),
    );
    fixture
        .remote
        .put("/trees/mixed-batch/first.bin", [1, 2, 3]);
    fixture
        .remote
        .put("/trees/mixed-batch/occupied/remote.txt", b"must not merge");
    fixture
        .remote
        .put("/trees/mixed-batch/目录/child.bin", [0, 255, 7]);
    fixture.remote.put("/trees/mixed-batch/tail.txt", b"tail");
    let listed = listing(pane.list("/trees/mixed-batch").unwrap())
        .await
        .unwrap();
    let chosen: Vec<_> = ["first.bin", "occupied", "目录", "tail.txt"]
        .into_iter()
        .map(|name| by_name(&listed, name).clone())
        .collect();
    let destination = tempfile::tempdir().unwrap();
    std::fs::create_dir(destination.path().join("occupied")).unwrap();
    std::fs::write(destination.path().join("occupied/local.txt"), b"keep").unwrap();
    let tasks = pane
        .download_batch(&listed.path, &chosen, destination.path())
        .unwrap();
    assert_eq!(tasks.len(), 4);
    assert_eq!(finished(&tasks[0]).await, UploadState::Complete);
    assert!(
        matches!(finished(&tasks[1]).await, UploadState::Failed(reason) if reason.contains("未覆盖"))
    );
    assert_eq!(finished(&tasks[2]).await, UploadState::Complete);
    assert_eq!(finished(&tasks[3]).await, UploadState::Complete);
    assert_eq!(
        std::fs::read(destination.path().join("first.bin")).unwrap(),
        [1, 2, 3]
    );
    assert_eq!(
        std::fs::read(destination.path().join("occupied/local.txt")).unwrap(),
        b"keep"
    );
    assert!(!destination.path().join("occupied/remote.txt").exists());
    assert_eq!(
        std::fs::read(destination.path().join("目录/child.bin")).unwrap(),
        [0, 255, 7]
    );
    assert!(destination.path().join("目录/empty").is_dir());
    assert_eq!(
        std::fs::read(destination.path().join("tail.txt")).unwrap(),
        b"tail"
    );
    assert_eq!(std::fs::read_dir(destination.path()).unwrap().count(), 4);
    assert_eq!(fixture.remote.sent_changes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn bounded_tree_download_preserves_topology_and_bytes() {
    let (fixture, pane) = start(1).await;
    fixture.remote.folders.lock().unwrap().extend(
        [
            "/trees/complete",
            "/trees/complete/资料",
            "/trees/complete/empty",
        ]
        .map(str::to_owned),
    );
    fixture
        .remote
        .put("/trees/complete/资料/日志.bin", [0, 10, 255]);
    fixture.remote.put("/trees/complete/root.txt", b"end");
    let destination = tempfile::tempdir().unwrap();
    let target = destination.path().join("complete");
    let task = pane
        .download_tree("/trees/complete", target.clone())
        .unwrap();
    assert_eq!(finished(&task).await, UploadState::Complete);
    assert_eq!(
        std::fs::read(target.join("资料/日志.bin")).unwrap(),
        [0, 10, 255]
    );
    assert_eq!(std::fs::read(target.join("root.txt")).unwrap(), b"end");
    assert!(target.join("empty").is_dir());
    assert_eq!(std::fs::read_dir(&target).unwrap().count(), 3);
    assert_eq!(std::fs::read_dir(destination.path()).unwrap().count(), 1);
    assert_eq!(fixture.remote.sent_changes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn tree_refuses_directory_and_mixed_sibling_collision_or_symlink() {
    let (fixture, pane) = start(1).await;
    fixture.remote.folders.lock().unwrap().extend(
        [
            "/trees/case",
            "/trees/case/Logs",
            "/trees/case/logs",
            "/trees/mixed",
            "/trees/mixed/report",
            "/trees/link-case",
        ]
        .map(str::to_owned),
    );
    fixture.remote.put("/trees/case/Logs/today.txt", b"today");
    fixture
        .remote
        .put("/trees/case/logs/yesterday.txt", b"yesterday");
    fixture.remote.put("/trees/mixed/Report", b"file");
    fixture
        .remote
        .put("/trees/mixed/report/unrelated.txt", b"directory child");
    fixture
        .remote
        .put("/trees/link-case/file.txt", b"good control");
    let destination = tempfile::tempdir().unwrap();
    let marker = destination.path().join("existing");
    std::fs::write(&marker, b"sentinel").unwrap();
    for (name, error) in [
        ("case", "名称冲突"),
        ("mixed", "名称冲突"),
        ("link-case", "普通文件"),
    ] {
        let target = destination.path().join(name);
        let task = pane
            .download_tree(&format!("/trees/{name}"), target.clone())
            .unwrap();
        assert!(
            matches!(finished(&task).await, UploadState::Failed(reason) if reason.contains(error))
        );
        assert!(!target.exists());
    }
    assert_eq!(std::fs::read(marker).unwrap(), b"sentinel");
    assert_eq!(std::fs::read_dir(destination.path()).unwrap().count(), 1);
    assert_eq!(fixture.remote.opened_reads.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn cancelling_tree_before_publish_removes_stage_and_never_exposes_target() {
    let (fixture, pane) = start(1).await;
    fixture
        .remote
        .folders
        .lock()
        .unwrap()
        .insert("/trees/cancel".into());
    fixture.remote.put("/trees/cancel/a.bin", vec![7; 64_000]);
    let destination = tempfile::tempdir().unwrap();
    let target = destination.path().join("cancel");
    let task = pane.download_tree("/trees/cancel", target.clone()).unwrap();
    fixture.remote.read.wait().await;
    assert!(!target.exists());
    task.cancel();
    assert_eq!(finished(&task).await, UploadState::Cancelled);
    fixture.remote.read.release();
    assert!(!target.exists());
    assert_eq!(std::fs::read_dir(destination.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn tree_publish_race_does_not_replace_or_merge_existing_directory() {
    let (fixture, pane) = start(1).await;
    fixture
        .remote
        .folders
        .lock()
        .unwrap()
        .insert("/trees/cancel".into());
    fixture.remote.put("/trees/cancel/a.bin", b"remote bytes");
    let destination = tempfile::tempdir().unwrap();
    let target = destination.path().join("raced");
    let task = pane.download_tree("/trees/cancel", target.clone()).unwrap();
    fixture.remote.read.wait().await;
    std::fs::create_dir(&target).unwrap();
    std::fs::write(target.join("marker"), b"sentinel").unwrap();
    fixture.remote.read.release();
    assert!(
        matches!(finished(&task).await, UploadState::Failed(reason) if reason.contains("未覆盖"))
    );
    assert_eq!(std::fs::read(target.join("marker")).unwrap(), b"sentinel");
    assert!(!target.join("a.bin").exists());
    assert_eq!(std::fs::read_dir(destination.path()).unwrap().count(), 1);
}

async fn read_result(mut task: TextTask) -> Result<String, String> {
    timeout(LIMIT, async {
        loop {
            if let Some(result) = task.poll() {
                assert!(task.poll().is_none());
                return result;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap()
}

async fn changed(task: &ChangeTask) -> ChangeState {
    timeout(LIMIT, async {
        loop {
            let state = task.state();
            if !matches!(state, ChangeState::Queued | ChangeState::Publishing) {
                return state;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn new_directory_and_file_or_folder_rename_use_same_directory_without_posix_extension() {
    let (fixture, pane) = start(1).await;
    assert_eq!(
        changed(&pane.change_remote("/", None, "资料 A").unwrap()).await,
        ChangeState::Complete
    );
    assert!(
        fixture
            .remote
            .attrs("/资料 A")
            .unwrap()
            .file_type()
            .is_dir()
    );
    assert_eq!(
        changed(&pane.change_remote("/", Some("资料 A"), "资料 B").unwrap()).await,
        ChangeState::Complete
    );
    assert!(fixture.remote.attrs("/资料 A").is_err());
    assert!(
        fixture
            .remote
            .attrs("/资料 B")
            .unwrap()
            .file_type()
            .is_dir()
    );
    fixture.remote.put("/test/from", b"content");
    assert_eq!(
        changed(&pane.change_remote("/test", Some("from"), "to").unwrap()).await,
        ChangeState::Complete
    );
    assert!(
        !fixture
            .remote
            .files
            .lock()
            .unwrap()
            .contains_key("/test/from")
    );
    assert_eq!(fixture.remote.files.lock().unwrap()["/test/to"], b"content");
    assert_eq!(fixture.remote.sent_changes.load(Ordering::SeqCst), 3);
    assert_eq!(fixture.remote.replacements.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn remote_change_rejects_bad_paths_existing_links_and_unverifiable_destinations() {
    let (fixture, pane) = start(1).await;
    for name in [
        "", ".", "..", "a/b", "a\\b", "a
", "bad�",
    ] {
        assert!(pane.change_remote("/", None, name).is_err());
    }
    assert!(pane.change_remote("relative", None, "new").is_err());
    assert!(pane.change_remote("/test", Some("same"), "same").is_err());
    assert!(pane.change_remote("/test", Some("../out"), "new").is_err());
    fixture.remote.put("/from", b"old");
    fixture.remote.put("/existing", b"existing");
    for (directory, source, name) in [
        ("/moved", None, "a"),
        ("/", None, "existing"),
        ("/", None, "link"),
        ("/", Some("from"), "link"),
        ("/", Some("link"), "a"),
        ("/denied", None, "absent"),
    ] {
        let outcome = changed(&pane.change_remote(directory, source, name).unwrap()).await;
        assert!(matches!(outcome, ChangeState::Rejected(_)), "{outcome:?}");
    }
    assert_eq!(fixture.remote.sent_changes.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.remote.files.lock().unwrap()["/from"], b"old");
    assert_eq!(
        fixture.remote.files.lock().unwrap()["/existing"],
        b"existing"
    );
}

#[tokio::test]
async fn standard_rename_and_mkdir_never_overwrite_destinations_that_appear_after_preflight() {
    let (fixture, pane) = start(1).await;
    fixture.remote.put("/delayed/from", b"source");
    for (source, target) in [(None, "new-folder"), (Some("from"), "new-file")] {
        let job = pane.change_remote("/delayed", source, target).unwrap();
        fixture.remote.publish.wait().await;
        assert_eq!(job.state(), ChangeState::Publishing);
        let path = format!("/delayed/{target}");
        fixture.remote.put(&path, b"racing destination");
        fixture.remote.publish.release();
        assert!(matches!(changed(&job).await, ChangeState::Rejected(_)));
        assert_eq!(
            fixture.remote.files.lock().unwrap()[&path],
            b"racing destination"
        );
    }
    assert_eq!(
        fixture.remote.files.lock().unwrap()["/delayed/from"],
        b"source"
    );
    assert_eq!(fixture.remote.replacements.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn reconnect_keeps_an_unacknowledged_published_change_unknown_and_cancels_the_queue() {
    let (mut fixture, mut pane) = start(2).await;
    fixture.remote.put("/unknown/from", b"committed");
    let sent = pane
        .change_remote("/unknown", Some("from"), "applied")
        .unwrap();
    fixture.remote.publish.wait().await;
    assert_eq!(sent.state(), ChangeState::Publishing);
    let queued = pane.change_remote("/unknown", None, "not-sent").unwrap();
    assert!(pane.disconnect());
    let grid = Viewport::new(45, 13);
    wait_pane(&mut pane, grid, |p| *p.status() == PaneStatus::Closed(None)).await;
    assert_eq!(fixture.event().await, Seen::Closed);
    assert_eq!(changed(&sent).await, ChangeState::Unknown);
    assert_eq!(changed(&queued).await, ChangeState::Cancelled);
    fixture.remote.publish.release();
    assert!(pane.reconnect());
    wait_pane(&mut pane, grid, |p| *p.status() == PaneStatus::Connected).await;
    assert_eq!(
        fixture.remote.files.lock().unwrap()["/unknown/applied"],
        b"committed"
    );
    assert!(fixture.remote.attrs("/unknown/not-sent").is_err());
    assert_eq!(fixture.remote.sent_changes.load(Ordering::SeqCst), 1);
}

fn no_download_temp(fixture: &Fixture) -> bool {
    std::fs::read_dir(fixture._tmp.path())
        .unwrap()
        .all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".nexaterm-download-")
        })
}

#[tokio::test]
async fn download_streams_binary_and_empty_files_and_refuses_special_sources() {
    let (fixture, pane) = start(1).await;
    let data: Vec<u8> = (0..100_000).map(|i| (i % 256) as u8).collect();
    fixture.remote.put("/binary", data.clone());
    fixture.remote.put("/empty", Vec::new());
    fixture.remote.put("/unknown.nosize", b"no length");
    for (remote, file, expected) in [
        ("/binary", "binary-local.bin", data.as_slice()),
        ("/empty", "empty-local.bin", &[]),
    ] {
        let path = fixture._tmp.path().join(file);
        let task = pane.download(remote, path.clone()).unwrap();
        assert_eq!(finished(&task).await, UploadState::Complete);
        assert_eq!(std::fs::read(path).unwrap(), expected);
        task.cancel();
        assert_eq!(task.state(), UploadState::Complete);
    }
    for remote in ["/a/link", "/a/socket", "/a/dir", "/unknown.nosize"] {
        let path = fixture._tmp.path().join("must-not-create");
        let task = pane.download(remote, path.clone()).unwrap();
        assert!(matches!(finished(&task).await, UploadState::Failed(_)));
        assert!(!path.exists());
    }
    assert!(pane.download("/binary", PathBuf::from("relative")).is_err());
    assert!(no_download_temp(&fixture));
}

#[tokio::test]
async fn download_late_collision_and_cancellation_do_not_publish_or_leave_temp() {
    let (fixture, pane) = start(1).await;
    fixture.remote.put("/slow-read", vec![0xbd; 64_000]);
    let path = fixture._tmp.path().join("out");
    let task = pane.download("/slow-read", path.clone()).unwrap();
    fixture.remote.read.wait().await;
    assert!(!path.exists());
    std::fs::write(&path, b"existing").unwrap();
    fixture.remote.read.release();
    assert!(matches!(finished(&task).await, UploadState::Failed(_)));
    assert_eq!(std::fs::read(&path).unwrap(), b"existing");
    assert!(no_download_temp(&fixture));

    let task = pane.download("/slow-read", path.clone()).unwrap();
    assert!(matches!(finished(&task).await, UploadState::Failed(_)));
    assert_eq!(std::fs::read(&path).unwrap(), b"existing");
    let second = fixture._tmp.path().join("cancelled");
    let task = pane.download("/slow-read", second.clone()).unwrap();
    fixture.remote.read.wait().await;
    task.cancel();
    fixture.remote.read.release();
    assert_eq!(finished(&task).await, UploadState::Cancelled);
    assert!(!second.exists());
    assert!(no_download_temp(&fixture));
}

#[tokio::test]
async fn replaced_download_parent_rejects_queued_file_tree_and_mixed_batch_before_sftp_init() {
    use session_core::sftp::LocalDestinationParent;
    let (fixture, pane) = start(1).await;
    fixture.remote.put("/slow-read", b"hold");
    fixture.remote.put("/remote/file", b"file");
    fixture.remote.put("/remote/next", b"next");
    fixture
        .remote
        .folders
        .lock()
        .unwrap()
        .insert("/trees/queued".into());
    fixture.remote.put("/trees/queued/child", b"child");
    let temp = tempfile::tempdir().unwrap();
    let selected = temp.path().join("parent");
    std::fs::create_dir(&selected).unwrap();
    let binding = LocalDestinationParent::capture(&selected).unwrap();
    let ui_stamp = binding.target(&selected.join("paused-ui")).unwrap();
    let ui_tree = binding.target(&selected.join("paused-dir")).unwrap();
    let blocker = pane
        .download("/slow-read", temp.path().join("blocker"))
        .unwrap();
    fixture.remote.read.wait().await;
    let before = fixture.remote.initialized_sftp.load(Ordering::SeqCst);
    let queued_file = pane
        .download("/remote/file", selected.join("ordinary"))
        .unwrap();
    let queued_dir = pane
        .download_tree("/trees/queued", selected.join("directory"))
        .unwrap();
    let batch_entries = [
        Entry {
            name: "next".into(),
            path: "/remote/next".into(),
            is_dir: false,
            is_regular: true,
            size: Some(4),
            modified: Some(42),
        },
        Entry {
            name: "tree".into(),
            path: "/remote/tree".into(),
            is_dir: true,
            is_regular: false,
            size: None,
            modified: Some(42),
        },
    ];
    let batch = pane
        .download_batch("/remote", &batch_entries, &selected)
        .unwrap();
    // UI paused rows still retain their ORIGINAL binding, not one captured
    // at eventual core submission. All direct jobs above are already queued.
    std::fs::rename(&selected, temp.path().join("old")).unwrap();
    std::fs::create_dir(&selected).unwrap();
    std::fs::write(selected.join("marker"), b"external").unwrap();
    let submitted_ui = pane.download_stamped("/remote/file", ui_stamp).unwrap();
    let submitted_ui_tree = pane
        .download_tree_stamped("/trees/queued", ui_tree)
        .unwrap();
    fixture.remote.read.release();
    assert_eq!(finished(&blocker).await, UploadState::Complete);
    for task in [queued_file, queued_dir, submitted_ui, submitted_ui_tree]
        .iter()
        .chain(batch.iter())
    {
        assert!(
            matches!(finished(task).await, UploadState::Failed(reason) if reason.contains("父目录已变化"))
        );
    }
    assert_eq!(
        fixture.remote.initialized_sftp.load(Ordering::SeqCst),
        before
    );
    assert_eq!(std::fs::read_dir(&selected).unwrap().count(), 1);
    assert_eq!(std::fs::read(selected.join("marker")).unwrap(), b"external");
    assert_eq!(
        std::fs::read_dir(temp.path().join("old")).unwrap().count(),
        0
    );
    // An explicit new selection is a different admission, not a retry.
    let fresh = pane
        .download("/remote/file", selected.join("fresh"))
        .unwrap();
    assert_eq!(finished(&fresh).await, UploadState::Complete);
    assert_eq!(std::fs::read(selected.join("fresh")).unwrap(), b"file");
    assert_eq!(
        fixture.remote.initialized_sftp.load(Ordering::SeqCst),
        before + 1
    );
}

fn find_stage(parent: &std::path::Path, prefix: &str) -> PathBuf {
    std::fs::read_dir(parent)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(prefix)
        })
        .expect("real staged local destination")
}

#[cfg(unix)]
#[tokio::test]
async fn in_flight_parent_swap_keeps_external_temp_spelling_and_reports_cancel_cleanup_failure() {
    let (fixture, pane) = start(1).await;
    fixture.remote.put("/slow-read", b"own data");
    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().join("destination");
    std::fs::create_dir(&parent).unwrap();
    let output = parent.join("out");
    let task = pane.download("/slow-read", output.clone()).unwrap();
    fixture.remote.read.wait().await;
    let stage = find_stage(&parent, ".nexaterm-download-");
    let old = temp.path().join("old-parent");
    std::fs::rename(&parent, &old).unwrap();
    std::fs::create_dir(&parent).unwrap();
    // Deliberately reuse the old stage spelling in a foreign directory.
    std::fs::create_dir(&stage).unwrap();
    std::fs::write(stage.join("payload"), b"external keep").unwrap();
    task.cancel();
    fixture.remote.read.release();
    assert!(
        matches!(finished(&task).await, UploadState::Failed(reason) if reason.contains("清理"))
    );
    assert_eq!(
        std::fs::read(stage.join("payload")).unwrap(),
        b"external keep"
    );
    assert!(old.join(stage.file_name().unwrap()).exists()); // conservative residual
    assert!(!output.exists());
    assert!(!old.join("out").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn in_flight_file_stage_root_swap_is_neither_published_nor_removed() {
    let (fixture, pane) = start(1).await;
    fixture.remote.put("/slow-read", b"local download");
    let temp = tempfile::tempdir().unwrap();
    let output = temp.path().join("out");
    let task = pane.download("/slow-read", output.clone()).unwrap();
    fixture.remote.read.wait().await;
    let stage = find_stage(temp.path(), ".nexaterm-download-");
    let old = temp.path().join("old-stage");
    std::fs::rename(&stage, &old).unwrap();
    std::fs::create_dir(&stage).unwrap();
    std::fs::write(stage.join("payload"), b"external keep").unwrap();
    fixture.remote.read.release();
    assert!(matches!(finished(&task).await, UploadState::Failed(_)));
    assert_eq!(
        std::fs::read(stage.join("payload")).unwrap(),
        b"external keep"
    );
    assert_eq!(
        std::fs::read(old.join("payload")).unwrap(),
        b"local download"
    );
    assert!(!output.exists());
}

#[tokio::test]
async fn tree_replaced_reserved_next_file_is_not_opened_written_or_cleaned() {
    let (fixture, pane) = start(1).await;
    fixture
        .remote
        .folders
        .lock()
        .unwrap()
        .insert("/trees/owned".into());
    fixture.remote.put("/trees/owned/a.bin", b"first");
    fixture.remote.put("/trees/owned/b.bin", b"second");
    let temp = tempfile::tempdir().unwrap();
    let output = temp.path().join("out");
    let task = pane.download_tree("/trees/owned", output.clone()).unwrap();
    fixture.remote.read.wait().await;
    let stage = find_stage(temp.path(), ".nexaterm-tree-");
    let first = fixture
        .remote
        .first_owned_tree_read
        .lock()
        .unwrap()
        .clone()
        .unwrap();
    let next = match first.as_str() {
        "/trees/owned/a.bin" => "b.bin",
        "/trees/owned/b.bin" => "a.bin",
        _ => panic!("unexpected first remote read"),
    };
    // Server directory order is not a contract. The barrier proves the
    // other reserved file has not yet been opened or downloaded.
    let before = fixture.remote.opened_reads.load(Ordering::SeqCst);
    assert_eq!(before, 1);
    assert_eq!(std::fs::metadata(stage.join(next)).unwrap().len(), 0);
    let old = temp.path().join("old-reserved");
    std::fs::rename(stage.join(next), &old).unwrap();
    std::fs::write(stage.join(next), b"external keep").unwrap();
    fixture.remote.read.release();
    assert!(matches!(finished(&task).await, UploadState::Failed(_)));
    assert_eq!(fixture.remote.opened_reads.load(Ordering::SeqCst), before);
    assert_eq!(std::fs::read(stage.join(next)).unwrap(), b"external keep");
    assert_eq!(std::fs::read(old).unwrap(), b"");
    assert!(!output.exists());
}

#[tokio::test]
async fn tree_unplanned_stage_child_never_publishes_or_recursively_cleans() {
    let (fixture, pane) = start(1).await;
    fixture
        .remote
        .folders
        .lock()
        .unwrap()
        .insert("/trees/owned".into());
    fixture.remote.put("/trees/owned/a.bin", b"first");
    let temp = tempfile::tempdir().unwrap();
    let output = temp.path().join("out");
    let task = pane.download_tree("/trees/owned", output.clone()).unwrap();
    fixture.remote.read.wait().await;
    let stage = find_stage(temp.path(), ".nexaterm-tree-");
    std::fs::create_dir(stage.join("external")).unwrap();
    std::fs::write(stage.join("external/keep"), b"preserve").unwrap();
    fixture.remote.read.release();
    assert!(
        matches!(finished(&task).await, UploadState::Failed(reason) if reason.contains("清理"))
    );
    assert_eq!(
        std::fs::read(stage.join("external/keep")).unwrap(),
        b"preserve"
    );
    assert!(!output.exists());
}

#[tokio::test]
async fn download_rejects_growing_file_and_remote_close_failure() {
    let (fixture, pane) = start(1).await;
    fixture.remote.put("/slow-read", b"short");
    let path = fixture._tmp.path().join("must-not-publish");
    let task = pane.download("/slow-read", path.clone()).unwrap();
    fixture.remote.read.wait().await;
    fixture.remote.put("/slow-read", b"much larger");
    fixture.remote.read.release();
    assert!(matches!(finished(&task).await, UploadState::Failed(_)));
    assert!(!path.exists());
    fixture.remote.put("/bad-close/binary", b"content");
    let task = pane.download("/bad-close/binary", path.clone()).unwrap();
    assert!(matches!(finished(&task).await, UploadState::Failed(_)));
    assert!(!path.exists());
    assert!(no_download_temp(&fixture));
}

#[tokio::test]
async fn cancel_does_not_wait_for_stalled_remote_file_open_or_close() {
    let (fixture, pane) = start(1).await;
    fixture.remote.put("/fast-download", b"next");
    for (remote, barrier) in [
        ("/slow-download-open", &fixture.remote.open_download),
        ("/slow-download-close", &fixture.remote.close_download),
    ] {
        fixture.remote.put(remote, b"cancel");
        let output = fixture._tmp.path().join("cancelled");
        let first = pane.download(remote, output.clone()).unwrap();
        barrier.wait().await;
        first.cancel();
        assert_eq!(finished(&first).await, UploadState::Cancelled);
        assert!(!output.exists());
        assert!(no_download_temp(&fixture));
        let next = pane.download("/fast-download", output.clone()).unwrap();
        assert_eq!(finished(&next).await, UploadState::Complete);
        assert_eq!(std::fs::read(&output).unwrap(), b"next");
        std::fs::remove_file(output).unwrap();
        barrier.release();
    }
}

#[tokio::test]
async fn reconnect_does_not_publish_download_from_old_pane_generation() {
    let (mut fixture, mut pane) = start(2).await;
    fixture.remote.put("/slow-read", b"old");
    fixture.remote.put("/fast", b"new");
    let output = fixture._tmp.path().join("old-generation");
    let stale = pane.download("/slow-read", output.clone()).unwrap();
    fixture.remote.read.wait().await;
    assert!(pane.disconnect());
    assert!(pane.download("/fast", output.clone()).is_err());
    let grid = Viewport::new(45, 13);
    wait_pane(&mut pane, grid, |p| *p.status() == PaneStatus::Closed(None)).await;
    assert_eq!(fixture.event().await, Seen::Closed);
    fixture.remote.read.release();
    assert_ne!(finished(&stale).await, UploadState::Complete);
    assert!(!output.exists());
    assert!(no_download_temp(&fixture));
    assert!(pane.reconnect());
    wait_pane(&mut pane, grid, |p| *p.status() == PaneStatus::Connected).await;
    let fresh = pane.download("/fast", output.clone()).unwrap();
    assert_eq!(finished(&fresh).await, UploadState::Complete);
    assert_eq!(std::fs::read(output).unwrap(), b"new");
}

#[tokio::test]
async fn remote_editor_reads_bounded_utf8_and_only_regular_files() {
    let (fixture, pane) = start(1).await;
    let text = "\u{feff}中文\r\n二\r\n";
    fixture.remote.put("/稿件.txt", text.as_bytes());
    fixture.remote.put("/empty", []);
    fixture.remote.put("/exact", vec![b'a'; TEXT_MAX_BYTES]);
    fixture
        .remote
        .put("/oversize", vec![b'a'; TEXT_MAX_BYTES + 1]);
    fixture
        .remote
        .put("/oversize.nosize", vec![b'a'; TEXT_MAX_BYTES + 1]);
    fixture.remote.put("/invalid", [0xff]);
    fixture.remote.put("/nul", b"a\0b");
    fixture.remote.put("/changed-type", b"irrelevant");
    fixture.remote.put("/moved/file.txt", b"wrong destination");

    assert_eq!(
        read_result(pane.read_text("/稿件.txt").unwrap())
            .await
            .unwrap(),
        text
    );
    assert!(
        read_result(pane.read_text("/empty").unwrap())
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        read_result(pane.read_text("/exact").unwrap())
            .await
            .unwrap()
            .len(),
        TEXT_MAX_BYTES
    );
    for path in ["/oversize", "/oversize.nosize"] {
        assert!(
            read_result(pane.read_text(path).unwrap())
                .await
                .unwrap_err()
                .contains("1 MiB")
        );
    }
    for path in ["/invalid", "/nul"] {
        assert!(
            read_result(pane.read_text(path).unwrap())
                .await
                .unwrap_err()
                .contains("UTF-8")
        );
    }
    for path in ["/link", "/dir", "/socket", "/changed-type"] {
        assert!(
            read_result(pane.read_text(path).unwrap())
                .await
                .unwrap_err()
                .contains("普通文件")
        );
    }
    assert!(
        read_result(pane.read_text("/moved/file.txt").unwrap())
            .await
            .unwrap_err()
            .contains("已变化")
    );
    for path in ["/", "relative", "/a/../b", "/a//b", "/a/"] {
        assert!(pane.read_text(path).is_err());
    }
    assert_eq!(fixture.remote.opened_reads.load(Ordering::SeqCst), 7);
    assert_eq!(fixture.remote.closed_reads.load(Ordering::SeqCst), 7);
}

#[tokio::test]
async fn pending_text_read_does_not_block_pty_or_listing_and_can_be_dropped() {
    let (mut fixture, mut pane) = start(1).await;
    fixture.remote.put("/slow-read", b"old");
    fixture.remote.put("/fast", b"new");
    let old = pane.read_text("/slow-read").unwrap();
    fixture.remote.read.wait().await;
    assert!(pane.input(Input::Bytes(b"terminal".to_vec())));
    assert_eq!(fixture.event().await, Seen::Bytes(b"terminal".to_vec()));
    assert!(listing(pane.list(".").unwrap()).await.is_ok());
    drop(old);
    assert_eq!(
        read_result(pane.read_text("/fast").unwrap()).await.unwrap(),
        "new"
    );
    fixture.remote.read.release();
}

#[tokio::test]
async fn text_reader_refuses_observed_remote_change_instead_of_loading_partial_text() {
    let (fixture, pane) = start(1).await;
    fixture.remote.put("/slow-read", b"old");
    let pending = pane.read_text("/slow-read").unwrap();
    fixture.remote.read.wait().await;
    fixture.remote.put("/slow-read", b"new, longer");
    fixture.remote.read.release();
    assert!(read_result(pending).await.unwrap_err().contains("已变化"));
    assert_eq!(fixture.remote.closed_reads.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn reconnect_rejects_results_from_previous_text_reader() {
    let (mut fixture, mut pane) = start(2).await;
    fixture.remote.put("/slow-read", b"old");
    fixture.remote.put("/fast", b"new");
    let buffered = pane.read_text("/fast").unwrap();
    let stale = pane.read_text("/slow-read").unwrap();
    fixture.remote.read.wait().await;
    assert!(pane.disconnect());
    assert!(pane.read_text("/fast").is_err());
    let grid = Viewport::new(45, 13);
    wait_pane(&mut pane, grid, |p| *p.status() == PaneStatus::Closed(None)).await;
    assert_eq!(fixture.event().await, Seen::Closed);
    assert!(read_result(stale).await.unwrap_err().contains("已中止"));
    assert!(read_result(buffered).await.unwrap_err().contains("已中止"));
    fixture.remote.read.release();
    assert!(pane.reconnect());
    wait_pane(&mut pane, grid, |p| *p.status() == PaneStatus::Connected).await;
    assert_eq!(
        read_result(pane.read_text("/fast").unwrap()).await.unwrap(),
        "new"
    );
}

#[tokio::test]
async fn editor_save_as_round_trips_bytes_and_refuses_existing_or_racing_names() {
    let (fixture, pane) = start(1).await;
    let text = "\u{feff}中文\r\n";
    let created = pane.save_text_as("/draft.txt", text.into()).unwrap();
    assert_eq!(finished(&created).await, UploadState::Complete);
    assert_eq!(
        read_result(pane.read_text("/draft.txt").unwrap())
            .await
            .unwrap(),
        text
    );
    for same in ["/draft.txt", "/link", "/dir", "/socket"] {
        let duplicate = pane.save_text_as(same, "replacement".into()).unwrap();
        assert!(matches!(finished(&duplicate).await, UploadState::Failed(_)));
    }
    assert_eq!(
        read_result(pane.read_text("/draft.txt").unwrap())
            .await
            .unwrap(),
        text
    );
    assert!(pane.save_text_as("/bad/../draft", "".into()).is_err());
    assert!(
        pane.save_text_as("/big", "x".repeat(TEXT_MAX_BYTES + 1))
            .is_err()
    );
    assert!(pane.save_text_as("/nul", "x\0".into()).is_err());
    let racing = pane.save_text_as("/delayed/racing", text.into()).unwrap();
    fixture.remote.publish.wait().await;
    assert_eq!(racing.state(), UploadState::Publishing);
    fixture.remote.put("/delayed/racing", b"external");
    fixture.remote.publish.release();
    assert!(matches!(finished(&racing).await, UploadState::Failed(_)));
    let files = fixture.remote.files.lock().unwrap();
    assert_eq!(files.len(), 2);
    assert_eq!(files["/delayed/racing"], b"external");
    assert_eq!(files["/draft.txt"], text.as_bytes());
}

#[tokio::test]
async fn server_home_listing_and_superseded_requests_do_not_block_pty() {
    let (mut fixture, mut pane) = start(1).await;
    let first = listing(pane.list(".").unwrap()).await.unwrap();
    assert_eq!(first.path, "/mnt/localhome/test-0");
    assert_eq!(first.skipped, 3);
    assert_eq!(first.entries.len(), 4);
    assert_eq!(first.entries[0].path, "/mnt/localhome/test-0/资料 A");
    assert!(first.entries[0].is_dir);
    assert!(first.entries[1..].iter().all(|entry| !entry.is_dir));
    assert_eq!(first.entries[1].size, Some(123));
    assert!(pane.list("relative").is_err());
    let old = pane.list("/slow").unwrap();
    fixture.remote.list.wait().await;
    assert!(pane.input(Input::Bytes(b"terminal".to_vec())));
    assert_eq!(fixture.event().await, Seen::Bytes(b"terminal".to_vec()));
    drop(old);
    assert_eq!(
        listing(pane.list("/").unwrap()).await.unwrap().entries[0].path,
        "/资料 A"
    );
    fixture.remote.list.release();
    fixture.remote.disabled.store(true, Ordering::SeqCst);
    assert!(listing(pane.list("/").unwrap()).await.is_err());
    assert!(pane.input(Input::Bytes(b"still-alive".to_vec())));
    assert_eq!(fixture.event().await, Seen::Bytes(b"still-alive".to_vec()));
    drop(pane);
    fixture.done().await;
}

#[tokio::test]
async fn upload_captures_destination_and_progress_without_blocking_listing() {
    let (fixture, pane) = start(1).await;
    let data = vec![65; 40_000];
    let path = local(&fixture, "中文 a.txt", &data);
    let running = pane.upload(path.clone(), "/pause").unwrap();
    fixture.remote.write.wait().await;
    assert_eq!(
        running.state(),
        UploadState::Running {
            bytes: 32768,
            total: 40_000
        }
    );
    let queued = pane.upload(path.clone(), "/elsewhere").unwrap();
    assert_eq!(queued.state(), UploadState::Queued);
    queued.cancel();
    assert_eq!(queued.state(), UploadState::Cancelled);
    assert_eq!(
        listing(pane.list("/elsewhere").unwrap())
            .await
            .unwrap()
            .path,
        "/elsewhere"
    );
    fixture.remote.write.release();
    assert_eq!(finished(&running).await, UploadState::Complete);
    let duplicate = pane.upload(path, "/pause").unwrap();
    assert!(matches!(finished(&duplicate).await, UploadState::Failed(_)));
    let files = fixture.remote.files.lock().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files["/pause/中文 a.txt"], data);
}

#[tokio::test]
async fn admitted_upload_sources_replaced_while_queued_fail_before_sftp_init() {
    use session_core::sftp::LocalSourceStamp;
    let (fixture, pane) = start(1).await;
    let path = local(&fixture, "stamped.txt", b"same");
    let stamped = LocalSourceStamp::capture(&path, false).unwrap();
    let root = fixture._tmp.path().join("tree-source");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("child"), b"known").unwrap();
    let stamped_tree = LocalSourceStamp::capture(&root, true).unwrap();
    let before = fixture.remote.initialized_sftp.load(Ordering::SeqCst);
    assert!(pane.upload_tree_stamped(stamped.clone(), "/owned").is_err());
    assert!(pane.upload_stamped(stamped_tree.clone(), "/owned").is_err());
    std::fs::rename(&path, fixture._tmp.path().join("original-file")).unwrap();
    std::fs::write(&path, b"same").unwrap();
    std::fs::rename(&root, fixture._tmp.path().join("original-root")).unwrap();
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("different"), b"not selected").unwrap();
    let file = pane.upload_stamped(stamped, "/owned").unwrap();
    let tree = pane.upload_tree_stamped(stamped_tree, "/owned").unwrap();
    assert!(matches!(finished(&file).await, UploadState::Failed(_)));
    assert!(matches!(finished(&tree).await, UploadState::Failed(_)));
    assert_eq!(
        fixture.remote.initialized_sftp.load(Ordering::SeqCst),
        before
    );
    assert!(fixture.remote.files.lock().unwrap().is_empty());
    assert_eq!(fixture.remote.opened_uploads.load(Ordering::SeqCst), 0);
    let control = pane
        .upload_stamped(LocalSourceStamp::capture(&path, false).unwrap(), "/owned")
        .unwrap();
    assert_eq!(finished(&control).await, UploadState::Complete);
    assert_eq!(
        fixture.remote.initialized_sftp.load(Ordering::SeqCst),
        before + 1
    );
    assert_eq!(
        fixture.remote.files.lock().unwrap()["/owned/stamped.txt"],
        b"same"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn ordinary_upload_rejects_non_regular_sources_before_remote_create() {
    use std::os::unix::fs::symlink;

    let (fixture, pane) = start(1).await;
    let before = fixture.remote.initialized_sftp.load(Ordering::SeqCst);
    assert!(pane.upload(PathBuf::from("relative"), "/owned").is_err());
    let original = local(&fixture, "original", b"readable");
    let alias = fixture._tmp.path().join("alias");
    symlink(&original, &alias).unwrap();
    let invalid = vec![alias, fixture._tmp.path().join("missing")];
    #[cfg(target_os = "linux")]
    let invalid = {
        let mut invalid = invalid;
        use rustix::fs::{CWD, Mode, mkfifoat};
        let fifo = fixture._tmp.path().join("pipe");
        mkfifoat(CWD, &fifo, Mode::RUSR | Mode::WUSR).unwrap();
        invalid.push(fifo);
        invalid
    };
    for path in invalid {
        let task = pane.upload(path, "/owned").unwrap();
        assert!(matches!(finished(&task).await, UploadState::Failed(_)));
    }
    assert_eq!(fixture.remote.opened_uploads.load(Ordering::SeqCst), 0);
    assert_eq!(
        fixture.remote.initialized_sftp.load(Ordering::SeqCst),
        before
    );
    assert!(fixture.remote.files.lock().unwrap().is_empty());
    let control = pane.upload(original, "/owned").unwrap();
    assert_eq!(finished(&control).await, UploadState::Complete);
    assert_eq!(fixture.remote.opened_uploads.load(Ordering::SeqCst), 1);
    assert_eq!(
        fixture.remote.initialized_sftp.load(Ordering::SeqCst),
        before + 1
    );
    assert_eq!(
        fixture.remote.files.lock().unwrap()["/owned/original"],
        b"readable"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn ordinary_upload_changed_local_source_is_not_published() {
    use std::fs::File;

    let (fixture, pane) = start(1).await;
    fixture.remote.put("/pause/preserve", b"unrelated");
    let path = local(&fixture, "changing", &vec![65; 40_000]);
    let old_time = std::fs::metadata(&path).unwrap().modified().unwrap();
    let running = pane.upload(path.clone(), "/pause").unwrap();
    fixture.remote.write.wait().await;
    // The second SFTP write is held by the fixture; mutate the original
    // inode without changing its length, then force a distinct timestamp.
    std::fs::write(&path, vec![66; 40_000]).unwrap();
    File::open(&path)
        .unwrap()
        .set_modified(old_time + Duration::from_secs(10))
        .unwrap();
    fixture.remote.write.release();
    assert!(matches!(finished(&running).await, UploadState::Failed(_)));
    assert_eq!(fixture.remote.opened_uploads.load(Ordering::SeqCst), 1);
    let files = fixture.remote.files.lock().unwrap();
    assert!(!files.contains_key("/pause/changing"));
    assert_eq!(files.len(), 1);
    assert_eq!(files["/pause/preserve"], b"unrelated");
}

#[cfg(windows)]
#[tokio::test]
async fn ordinary_upload_with_conflicting_writer_is_rejected_before_remote_create() {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    let (fixture, pane) = start(1).await;
    let path = local(&fixture, "locked.txt", b"locked");
    let writer = std::fs::OpenOptions::new()
        .write(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(&path)
        .unwrap();
    let failed = pane.upload(path.clone(), "/owned").unwrap();
    assert!(matches!(finished(&failed).await, UploadState::Failed(_)));
    assert_eq!(fixture.remote.opened_uploads.load(Ordering::SeqCst), 0);
    drop(writer);
    let control = pane.upload(path, "/owned").unwrap();
    assert_eq!(finished(&control).await, UploadState::Complete);
    assert_eq!(fixture.remote.opened_uploads.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn cancelled_and_failed_uploads_clean_up_only_their_own_temporary_files() {
    let (fixture, pane) = start(1).await;
    let path = local(&fixture, "payload", &vec![90; 40_000]);
    let running = pane.upload(path.clone(), "/pause").unwrap();
    fixture.remote.write.wait().await;
    running.cancel();
    fixture.remote.write.release();
    assert_eq!(finished(&running).await, UploadState::Cancelled);
    for dir in ["/denied", "/moved", "/full", "/bad-close"] {
        let task = pane.upload(path.clone(), dir).unwrap();
        assert!(matches!(finished(&task).await, UploadState::Failed(_)));
    }
    assert!(pane.upload(path, "/bad/../destination").is_err());
    let link = pane.upload(local(&fixture, "link", b""), "/").unwrap();
    assert!(matches!(finished(&link).await, UploadState::Failed(_)));
    let directory = pane.upload(fixture._tmp.path().to_owned(), "/").unwrap();
    assert!(matches!(finished(&directory).await, UploadState::Failed(_)));
    assert!(fixture.remote.files.lock().unwrap().is_empty());
}

#[tokio::test]
async fn publish_is_not_cancellable_and_never_overwrites_racing_destination() {
    let (fixture, pane) = start(1).await;
    for conflict in [true, false] {
        let name = if conflict { "racing" } else { "empty" };
        let task = pane.upload(local(&fixture, name, b""), "/delayed").unwrap();
        fixture.remote.publish.wait().await;
        assert_eq!(task.state(), UploadState::Publishing);
        task.cancel();
        if conflict {
            fixture
                .remote
                .files
                .lock()
                .unwrap()
                .insert("/delayed/racing".into(), b"other".to_vec());
        }
        fixture.remote.publish.release();
        if conflict {
            assert!(matches!(finished(&task).await, UploadState::Failed(_)));
        } else {
            assert_eq!(finished(&task).await, UploadState::Complete);
        }
    }
    let files = fixture.remote.files.lock().unwrap();
    assert_eq!(files.len(), 2);
    assert_eq!(files["/delayed/racing"], b"other");
    assert!(files["/delayed/empty"].is_empty());
}

#[tokio::test]
async fn stamped_upload_publication_collision_and_missing_reply_never_offer_retry() {
    use session_core::sftp::LocalSourceStamp;
    {
        let (fixture, pane) = start(1).await;
        let source = local(&fixture, "stamped-race", b"our content");
        let stamp = LocalSourceStamp::capture(&source, false).unwrap();
        let task = pane.upload_stamped(stamp, "/delayed").unwrap();
        fixture.remote.publish.wait().await;
        assert_eq!(task.state(), UploadState::Publishing);
        fixture.remote.put("/delayed/stamped-race", b"external");
        fixture.remote.publish.release();
        assert!(matches!(finished(&task).await, UploadState::Failed(_)));
        assert!(task.state().retry_before_write().is_none());
        assert_eq!(
            fixture.remote.files.lock().unwrap()["/delayed/stamped-race"],
            b"external"
        );
    }
    {
        let (fixture, mut pane) = start(1).await;
        let source = local(&fixture, "stamped-unknown", b"our content");
        let stamp = LocalSourceStamp::capture(&source, false).unwrap();
        let task = pane.upload_stamped(stamp, "/delayed").unwrap();
        fixture.remote.publish.wait().await;
        assert_eq!(task.state(), UploadState::Publishing);
        assert!(pane.disconnect());
        wait_pane(&mut pane, Viewport::new(45, 13), |p| {
            *p.status() == PaneStatus::Closed(None)
        })
        .await;
        assert!(
            matches!(finished(&task).await, UploadState::Failed(reason) if reason.contains("核对"))
        );
        assert!(task.state().retry_before_write().is_none());
        fixture.remote.publish.release();
    }
}

#[tokio::test]
async fn reconnect_cannot_adopt_previous_list_or_queue() {
    let (mut fixture, mut pane) = start(2).await;
    let stale = pane.list("/slow").unwrap();
    fixture.remote.list.wait().await;
    let path = local(&fixture, "payload", &vec![90; 40_000]);
    let old = pane.upload(path.clone(), "/pause").unwrap();
    fixture.remote.write.wait().await;
    let queued = pane.upload(path, "/other").unwrap();
    assert!(pane.disconnect());
    assert!(pane.list(".").is_err());
    fixture.remote.write.release();
    let grid = Viewport::new(45, 13);
    wait_pane(&mut pane, grid, |p| *p.status() == PaneStatus::Closed(None)).await;
    assert_eq!(fixture.event().await, Seen::Closed);
    assert!(listing(stale).await.is_err());
    fixture.remote.list.release();
    assert_eq!(finished(&old).await, UploadState::Cancelled);
    assert_eq!(finished(&queued).await, UploadState::Cancelled);
    assert!(pane.reconnect());
    wait_pane(&mut pane, grid, |p| *p.status() == PaneStatus::Connected).await;
    assert_eq!(
        listing(pane.list(".").unwrap()).await.unwrap().path,
        "/mnt/localhome/test-1"
    );
    assert!(fixture.remote.files.lock().unwrap().is_empty());
}

#[tokio::test]
async fn disconnect_without_rename_reply_reports_unknown_not_cancelled() {
    let (fixture, mut pane) = start(1).await;
    let task = pane
        .upload(local(&fixture, "uncertain", b"data"), "/delayed")
        .unwrap();
    fixture.remote.publish.wait().await;
    assert_eq!(task.state(), UploadState::Publishing);
    assert!(pane.disconnect());
    wait_pane(&mut pane, Viewport::new(45, 13), |p| {
        *p.status() == PaneStatus::Closed(None)
    })
    .await;
    assert!(
        matches!(finished(&task).await, UploadState::Failed(reason) if reason.contains("核对"))
    );
    fixture.remote.publish.release();
}

async fn snapshot(pane: &PaneSession, path: &str) -> TextSnapshot {
    let mut task = pane.read_text(path).unwrap();
    timeout(LIMIT, async {
        loop {
            if let Some(result) = task.poll_snapshot() {
                return result.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn replaces_only_with_negotiated_extension_and_preserves_posix_attributes() {
    let (fixture, pane) = start(1).await;
    let remote = &fixture.remote;
    for (path, mode) in [("/owned/run.sh", 0o750), ("/owned/config", 0o600)] {
        remote.put(path, b"original");
        remote.permissions.lock().unwrap().insert(path.into(), mode);
        assert!(snapshot(&pane, path).await.baseline.is_none());
        remote.posix.store(true, Ordering::SeqCst);
        let baseline = snapshot(&pane, path).await.baseline.unwrap();
        assert!(
            pane.save_text("/owned/wrong", &baseline, "wrong".into())
                .is_err()
        );
        let wire = "﻿中
";
        let save = pane.save_text(path, &baseline, wire.into()).unwrap();
        assert_eq!(finished(&save).await, UploadState::Complete);
        let after = remote.attrs(path).unwrap();
        assert_eq!(after.permissions, Some(0o100000 | mode));
        assert_eq!((after.uid, after.gid), (Some(1000), Some(100)));
        assert_eq!(snapshot(&pane, path).await.text, wire);
        let stale = pane
            .save_text(path, &baseline, "never reuse old snapshot".into())
            .unwrap();
        assert!(matches!(finished(&stale).await, UploadState::Failed(e) if e.contains("已变化")));
        remote.posix.store(false, Ordering::SeqCst);
    }
    assert_eq!(remote.replacements.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn final_compare_catches_same_size_same_mtime_change_during_upload() {
    let (fixture, pane) = start(1).await;
    let remote = &fixture.remote;
    remote.posix.store(true, Ordering::SeqCst);
    let path = "/pause/config";
    remote.put(path, b"base");
    let baseline = snapshot(&pane, path).await.baseline.unwrap();
    let save = pane.save_text(path, &baseline, "x".repeat(40_000)).unwrap();
    remote.write.wait().await;
    let before = remote.attrs(path).unwrap();
    remote.put(path, b"racy");
    let after = remote.attrs(path).unwrap();
    assert_eq!((before.size, before.mtime), (after.size, after.mtime));
    remote.write.release();
    assert!(matches!(finished(&save).await, UploadState::Failed(e) if e.contains("已变化")));
    assert_eq!(snapshot(&pane, path).await.text, "racy");
    assert_eq!(remote.replacements.load(Ordering::SeqCst), 0);
    assert_eq!(remote.files.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn permission_drift_unpreservable_owner_and_capability_change_never_publish() {
    let (fixture, pane) = start(1).await;
    let remote = &fixture.remote;
    remote.posix.store(true, Ordering::SeqCst);
    let path = "/owned/target";
    remote.put(path, b"original");
    let baseline = snapshot(&pane, path).await.baseline.unwrap();
    remote
        .permissions
        .lock()
        .unwrap()
        .insert(path.into(), 0o600);
    let save = pane.save_text(path, &baseline, "changed".into()).unwrap();
    assert!(matches!(finished(&save).await, UploadState::Failed(e) if e.contains("已变化")));
    let current = snapshot(&pane, path).await.baseline.unwrap();
    remote.posix.store(false, Ordering::SeqCst);
    let save = pane.save_text(path, &current, "changed".into()).unwrap();
    assert!(matches!(finished(&save).await, UploadState::Failed(e) if e.contains("另存为")));
    remote.posix.store(true, Ordering::SeqCst);
    let other = "/owned/file-with-other-owner";
    remote.put(other, b"other owner's original");
    let baseline = snapshot(&pane, other).await.baseline.unwrap();
    let save = pane.save_text(other, &baseline, "changed".into()).unwrap();
    assert!(matches!(finished(&save).await, UploadState::Failed(e) if e.contains("属主")));
    assert_eq!(snapshot(&pane, path).await.text, "original");
    assert_eq!(snapshot(&pane, other).await.text, "other owner's original");
    assert_eq!(remote.replacements.load(Ordering::SeqCst), 0);
    assert_eq!(remote.files.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn rejects_unsafe_shared_staging_directories() {
    let (fixture, pane) = start(1).await;
    let remote = &fixture.remote;
    remote.posix.store(true, Ordering::SeqCst);
    for path in ["/public-write/config", "/public-read/config"] {
        remote.put(path, b"original");
        if let Some(baseline) = snapshot(&pane, path).await.baseline {
            let save = pane.save_text(path, &baseline, "changed".into()).unwrap();
            assert!(matches!(finished(&save).await, UploadState::Failed(_)));
        }
        assert_eq!(snapshot(&pane, path).await.text, "original");
    }
    assert_eq!(remote.replacements.load(Ordering::SeqCst), 0);
    assert_eq!(remote.files.lock().unwrap().len(), 2);
    let group_writable = "/owned/group-writable";
    remote.put(group_writable, b"original");
    remote
        .permissions
        .lock()
        .unwrap()
        .insert(group_writable.into(), 0o660);
    assert!(snapshot(&pane, group_writable).await.baseline.is_none());
}

#[tokio::test]
async fn replaced_but_lost_ack_reports_unknown_without_resubmitting() {
    let (fixture, mut pane) = start(1).await;
    let remote = &fixture.remote;
    remote.posix.store(true, Ordering::SeqCst);
    let path = "/drop-replace/config";
    remote.put(path, b"original");
    let baseline = snapshot(&pane, path).await.baseline.unwrap();
    let save = pane.save_text(path, &baseline, "submitted".into()).unwrap();
    remote.publish.wait().await;
    assert_eq!(save.state(), UploadState::Publishing);
    assert!(pane.disconnect());
    wait_pane(&mut pane, Viewport::new(45, 13), |p| {
        *p.status() == PaneStatus::Closed(None)
    })
    .await;
    assert!(matches!(finished(&save).await, UploadState::Failed(e) if e.contains("核对")));
    remote.publish.release();
    assert_eq!(remote.replacements.load(Ordering::SeqCst), 1);
    let files = remote.files.lock().unwrap();
    assert_eq!(files[path], b"submitted");
    assert_eq!(files.len(), 1);
}

async fn delete_listing(pane: &PaneSession) -> Listing {
    listing(pane.list("/delete").unwrap()).await.unwrap()
}

fn by_name<'a>(listing: &'a Listing, name: &str) -> &'a Entry {
    listing
        .entries
        .iter()
        .find(|entry| entry.name == name)
        .unwrap()
}

async fn drive_delete_batch(
    pane: &PaneSession,
    batch: &mut DeleteBatch<Entry, ChangeTask>,
    live: bool,
) {
    timeout(LIMIT, async {
        while batch.has_pending() {
            batch.step(
                live,
                |task| task.state().into(),
                |entry| pane.delete_remote("/delete", entry),
            );
            if batch.has_pending() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn native_delete_batch_reuses_real_remove_rmdir_in_exact_order() {
    let (fixture, pane) = start(1).await;
    fixture.remote.put("/delete/a", b"file");
    fixture
        .remote
        .folders
        .lock()
        .unwrap()
        .insert("/delete/empty".into());
    fixture.remote.put("/delete/keep", b"unselected");
    let listed = delete_listing(&pane).await;
    let mut batch: DeleteBatch<Entry, ChangeTask> = DeleteBatch::new(vec![
        by_name(&listed, "a").clone(),
        by_name(&listed, "empty").clone(),
    ])
    .unwrap();
    assert!(fixture.remote.delete_requests.lock().unwrap().is_empty());
    drive_delete_batch(&pane, &mut batch, true).await;
    assert_eq!(
        batch.receipts(),
        &[DeleteReceipt::Complete, DeleteReceipt::Complete]
    );
    assert_eq!(
        *fixture.remote.delete_requests.lock().unwrap(),
        [(false, "/delete/a".into()), (true, "/delete/empty".into())]
    );
    assert!(fixture.remote.attrs("/delete/a").is_err());
    assert!(fixture.remote.attrs("/delete/empty").is_err());
    assert_eq!(
        fixture.remote.files.lock().unwrap()["/delete/keep"],
        b"unselected"
    );
    assert!(!batch.step(true, |task| task.state().into(), |_| panic!("never replay")));
}

#[tokio::test]
async fn native_delete_batch_stops_after_nonempty_dir_rejection_and_retains_prior_success() {
    let (fixture, pane) = start(1).await;
    fixture.remote.put("/delete/a", b"first");
    fixture
        .remote
        .folders
        .lock()
        .unwrap()
        .insert("/delete/nonempty".into());
    fixture.remote.put("/delete/nonempty/child", b"child");
    fixture.remote.put("/delete/tail", b"tail");
    let listed = delete_listing(&pane).await;
    let mut batch: DeleteBatch<Entry, ChangeTask> = DeleteBatch::new(vec![
        by_name(&listed, "a").clone(),
        by_name(&listed, "nonempty").clone(),
        by_name(&listed, "tail").clone(),
    ])
    .unwrap();
    drive_delete_batch(&pane, &mut batch, true).await;
    assert_eq!(batch.receipts()[0], DeleteReceipt::Complete);
    assert!(matches!(batch.receipts()[1], DeleteReceipt::Rejected(_)));
    assert!(matches!(batch.receipts()[2], DeleteReceipt::NotSent(_)));
    assert_eq!(
        *fixture.remote.delete_requests.lock().unwrap(),
        [
            (false, "/delete/a".into()),
            (true, "/delete/nonempty".into())
        ]
    );
    assert!(fixture.remote.attrs("/delete/a").is_err());
    assert_eq!(
        fixture.remote.files.lock().unwrap()["/delete/nonempty/child"],
        b"child"
    );
    assert_eq!(
        fixture.remote.files.lock().unwrap()["/delete/tail"],
        b"tail"
    );
}

#[tokio::test]
async fn native_delete_batch_keeps_real_completion_when_original_display_becomes_stale() {
    let (fixture, pane) = start(1).await;
    fixture.remote.put("/delete/drop-reply", b"removed");
    fixture.remote.put("/delete/tail", b"not sent");
    let listed = delete_listing(&pane).await;
    let mut batch: DeleteBatch<Entry, ChangeTask> = DeleteBatch::new(vec![
        by_name(&listed, "drop-reply").clone(),
        by_name(&listed, "tail").clone(),
    ])
    .unwrap();
    assert!(batch.step(
        true,
        |task| task.state().into(),
        |entry| pane.delete_remote("/delete", entry)
    ));
    fixture.remote.publish.wait().await;
    assert!(batch.step(
        false,
        |task| task.state().into(),
        |_| panic!("display changed")
    ));
    assert_eq!(batch.receipts()[0], DeleteReceipt::Accepted);
    fixture.remote.publish.release();
    drive_delete_batch(&pane, &mut batch, false).await;
    assert_eq!(batch.receipts()[0], DeleteReceipt::Complete);
    assert!(matches!(batch.receipts()[1], DeleteReceipt::NotSent(_)));
    assert!(!batch.step(
        true,
        |task| task.state().into(),
        |_| panic!("view restored must not resume batch")
    ));
    assert_eq!(
        fixture.remote.files.lock().unwrap()["/delete/tail"],
        b"not sent"
    );
    assert_eq!(
        *fixture.remote.delete_requests.lock().unwrap(),
        [(false, "/delete/drop-reply".into())]
    );
}

#[tokio::test]
async fn native_delete_batch_keeps_real_unknown_on_disconnect_and_never_replays_tail() {
    let (mut fixture, mut pane) = start(2).await;
    fixture
        .remote
        .put("/delete/drop-reply", b"removed without receipt");
    fixture.remote.put("/delete/tail", b"not sent");
    let listed = delete_listing(&pane).await;
    let mut batch: DeleteBatch<Entry, ChangeTask> = DeleteBatch::new(vec![
        by_name(&listed, "drop-reply").clone(),
        by_name(&listed, "tail").clone(),
    ])
    .unwrap();
    assert!(batch.step(
        true,
        |task| task.state().into(),
        |entry| pane.delete_remote("/delete", entry)
    ));
    fixture.remote.publish.wait().await;
    assert_eq!(batch.receipts()[0], DeleteReceipt::Accepted);
    // Same reducer used by the native UI when connection generation resets.
    batch.stop_tail("connection generation changed");
    assert!(pane.disconnect());
    let grid = Viewport::new(45, 13);
    wait_pane(&mut pane, grid, |p| *p.status() == PaneStatus::Closed(None)).await;
    assert_eq!(fixture.event().await, Seen::Closed);
    drive_delete_batch(&pane, &mut batch, false).await;
    assert_eq!(batch.receipts()[0], DeleteReceipt::Unknown);
    assert!(matches!(batch.receipts()[1], DeleteReceipt::NotSent(_)));
    assert!(batch.needs_acknowledgement());
    fixture.remote.publish.release();
    assert!(pane.reconnect());
    wait_pane(&mut pane, grid, |p| *p.status() == PaneStatus::Connected).await;
    assert!(!batch.step(
        true,
        |task| task.state().into(),
        |_| panic!("must not replay on reconnect")
    ));
    assert!(
        !delete_listing(&pane)
            .await
            .entries
            .iter()
            .any(|entry| entry.name == "drop-reply")
    );
    assert_eq!(
        fixture.remote.files.lock().unwrap()["/delete/tail"],
        b"not sent"
    );
    assert_eq!(
        *fixture.remote.delete_requests.lock().unwrap(),
        [(false, "/delete/drop-reply".into())]
    );
}

async fn tree_plan(pane: &PaneSession, root: &str) -> TreeDeletePlan {
    let listing = delete_listing(pane).await;
    let mut task = pane
        .plan_delete_tree("/delete", by_name(&listing, root))
        .unwrap();
    timeout(LIMIT, async {
        loop {
            if let Some(result) = task.poll() {
                return result.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap()
}

async fn tree_done(task: &TreeDeleteTask) -> TreeDeleteStatus {
    timeout(LIMIT, async {
        loop {
            let status = task.state();
            if status.phase == TreeDeletePhase::Finished {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap()
}

fn seed_delete_tree(remote: &Remote, names: &[&str]) {
    let mut dirs = remote.folders.lock().unwrap();
    dirs.insert("/delete".into());
    dirs.extend(names.iter().map(|s| s.to_string()));
}

#[tokio::test]
async fn recursive_delete_review_zero_mutations_then_exact_postorder_with_parent_mtime_changes() {
    let (fixture, pane) = start(1).await;
    let r = &fixture.remote;
    seed_delete_tree(
        r,
        &["/delete/tree", "/delete/tree/nested", "/delete/tree/empty"],
    );
    r.put("/delete/tree/a", b"abc");
    r.put("/delete/tree/nested/b", b"defg");
    r.put("/delete/keep", b"unselected");
    let plan = tree_plan(&pane, "tree").await;
    assert_eq!(plan.root(), "/delete/tree");
    assert_eq!(plan.total_bytes(), 7);
    assert_eq!(
        plan.items()
            .iter()
            .map(|i| (i.is_dir, i.path.as_str()))
            .collect::<Vec<_>>(),
        [
            (false, "/delete/tree/a"),
            (false, "/delete/tree/nested/b"),
            (true, "/delete/tree/empty"),
            (true, "/delete/tree/nested"),
            (true, "/delete/tree")
        ]
    );
    assert!(r.delete_requests.lock().unwrap().is_empty());
    let task = pane.delete_tree(plan).unwrap();
    let receipt = tree_done(&task).await;
    assert_eq!(
        receipt.receipts,
        vec![TreeDeleteReceipt::Complete; 5],
        "{receipt:?}"
    );
    assert_eq!(
        r.delete_requests.lock().unwrap().as_slice(),
        &[
            (false, "/delete/tree/a".into()),
            (false, "/delete/tree/nested/b".into()),
            (true, "/delete/tree/empty".into()),
            (true, "/delete/tree/nested".into()),
            (true, "/delete/tree".into())
        ]
    );
    assert!(r.attrs("/delete/tree").is_err());
    assert_eq!(r.files.lock().unwrap()["/delete/keep"], b"unselected");
    assert!(r.delete_mtimes.lock().unwrap()["/delete/tree"] > 42);
}

#[tokio::test]
async fn recursive_delete_rejects_changed_review_and_symlink_without_mutations() {
    let (fixture, pane) = start(1).await;
    let r = &fixture.remote;
    seed_delete_tree(
        r,
        &["/delete/tree-add", "/delete/tree-link", "/delete/tree-size"],
    );
    r.put("/delete/tree-add/a", b"a");
    r.put("/delete/tree-size/a", b"a");
    r.put("/delete/tree-link/link", b"synthetic link");
    let plan = tree_plan(&pane, "tree-add").await;
    // Keep original mtime intentionally: namespace comparison must detect the new node.
    r.put("/delete/tree-add/unplanned", b"keep");
    let status = tree_done(&pane.delete_tree(plan).unwrap()).await;
    assert!(
        status
            .receipts
            .iter()
            .all(|x| matches!(x, TreeDeleteReceipt::NotSent(_))),
        "{status:?}"
    );
    let plan = tree_plan(&pane, "tree-size").await;
    r.put("/delete/tree-size/a", b"changed length");
    assert!(
        tree_done(&pane.delete_tree(plan).unwrap())
            .await
            .receipts
            .iter()
            .all(|x| matches!(x, TreeDeleteReceipt::NotSent(_)))
    );
    let listing = delete_listing(&pane).await;
    let mut task = pane
        .plan_delete_tree("/delete", by_name(&listing, "tree-link"))
        .unwrap();
    let result = timeout(LIMIT, async {
        loop {
            if let Some(result) = task.poll() {
                break result;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(result.is_err());
    assert!(r.delete_requests.lock().unwrap().is_empty());
    assert_eq!(
        r.files.lock().unwrap()["/delete/tree-add/unplanned"],
        b"keep"
    );
}

#[tokio::test]
async fn recursive_delete_stops_after_real_permission_rejection() {
    let (fixture, pane) = start(1).await;
    let r = &fixture.remote;
    seed_delete_tree(r, &["/delete/tree-reject"]);
    for path in ["a", "b-denied", "c-tail"] {
        r.put(&format!("/delete/tree-reject/{path}"), b"keep");
    }
    let plan = tree_plan(&pane, "tree-reject").await;
    let status = tree_done(&pane.delete_tree(plan).unwrap()).await;
    assert_eq!(status.receipts[0], TreeDeleteReceipt::Complete);
    assert!(
        matches!(status.receipts[1], TreeDeleteReceipt::Rejected(_)),
        "{status:?}"
    );
    assert!(
        status.receipts[2..]
            .iter()
            .all(|x| matches!(x, TreeDeleteReceipt::NotSent(_)))
    );
    assert_eq!(
        r.delete_requests.lock().unwrap().as_slice(),
        &[
            (false, "/delete/tree-reject/a".into()),
            (false, "/delete/tree-reject/b-denied".into())
        ]
    );
    assert_eq!(
        r.files.lock().unwrap()["/delete/tree-reject/c-tail"],
        b"keep"
    );
    assert!(r.attrs("/delete/tree-reject").is_ok());
}

#[tokio::test]
async fn recursive_delete_stops_on_unplanned_child_after_confirmed_first_remove() {
    let (fixture, pane) = start(1).await;
    let r = &fixture.remote;
    seed_delete_tree(r, &["/delete/tree-race"]);
    r.put("/delete/tree-race/a-pause", b"removed");
    r.put("/delete/tree-race/tail", b"keep");
    let task = pane
        .delete_tree(tree_plan(&pane, "tree-race").await)
        .unwrap();
    r.publish.wait().await;
    assert_eq!(task.state().receipts[0], TreeDeleteReceipt::Publishing);
    r.put("/delete/tree-race/unplanned", b"new");
    r.bump_delete_parent("/delete/tree-race/unplanned");
    r.publish.release();
    let status = tree_done(&task).await;
    assert_eq!(status.receipts[0], TreeDeleteReceipt::Complete);
    assert!(
        status.receipts[1..]
            .iter()
            .all(|x| matches!(x, TreeDeleteReceipt::NotSent(_))),
        "{status:?}"
    );
    assert_eq!(
        r.delete_requests.lock().unwrap().as_slice(),
        &[(false, "/delete/tree-race/a-pause".into())]
    );
    assert_eq!(
        r.files.lock().unwrap()["/delete/tree-race/unplanned"],
        b"new"
    );
    assert_eq!(r.files.lock().unwrap()["/delete/tree-race/tail"], b"keep");
}

#[tokio::test]
async fn recursive_delete_rejects_stable_parent_alias_after_confirmed_first_remove() {
    let (fixture, pane) = start(1).await;
    let r = &fixture.remote;
    seed_delete_tree(r, &["/delete/tree-alias", "/delete/tree-alias/nested"]);
    r.put("/delete/tree-alias/a-pause", b"removed");
    r.put("/delete/tree-alias/nested/tail", b"keep");
    let task = pane
        .delete_tree(tree_plan(&pane, "tree-alias").await)
        .unwrap();
    r.publish.wait().await;
    r.delete_aliases
        .lock()
        .unwrap()
        .insert("/delete/tree-alias/nested".into(), "/outside".into());
    r.publish.release();
    let status = tree_done(&task).await;
    assert_eq!(status.receipts[0], TreeDeleteReceipt::Complete);
    assert!(
        status.receipts[1..]
            .iter()
            .all(|x| matches!(x, TreeDeleteReceipt::NotSent(_))),
        "{status:?}"
    );
    assert_eq!(
        r.delete_requests.lock().unwrap().as_slice(),
        &[(false, "/delete/tree-alias/a-pause".into())]
    );
    assert_eq!(
        r.files.lock().unwrap()["/delete/tree-alias/nested/tail"],
        b"keep"
    );
}

#[tokio::test]
async fn recursive_delete_lost_reply_unknown_and_old_plan_never_replayed_on_reconnect() {
    let (mut fixture, mut pane) = start(2).await;
    let r = fixture.remote.clone();
    seed_delete_tree(&r, &["/delete/tree-unknown", "/delete/tree-old"]);
    r.put("/delete/tree-unknown/drop-reply", b"removed");
    r.put("/delete/tree-unknown/tail", b"keep");
    let old = tree_plan(&pane, "tree-old").await;
    let task = pane
        .delete_tree(tree_plan(&pane, "tree-unknown").await)
        .unwrap();
    r.publish.wait().await;
    assert_eq!(task.state().receipts[0], TreeDeleteReceipt::Publishing);
    assert!(pane.disconnect());
    let grid = Viewport::new(45, 13);
    wait_pane(&mut pane, grid, |p| *p.status() == PaneStatus::Closed(None)).await;
    assert_eq!(fixture.event().await, Seen::Closed);
    let status = tree_done(&task).await;
    assert_eq!(status.receipts[0], TreeDeleteReceipt::Unknown);
    assert!(
        status.receipts[1..]
            .iter()
            .all(|x| matches!(x, TreeDeleteReceipt::NotSent(_)))
    );
    r.publish.release();
    assert!(pane.reconnect());
    wait_pane(&mut pane, grid, |p| *p.status() == PaneStatus::Connected).await;
    assert!(pane.delete_tree(old).is_err());
    assert_eq!(
        r.delete_requests.lock().unwrap().as_slice(),
        &[(false, "/delete/tree-unknown/drop-reply".into())]
    );
    assert!(r.attrs("/delete/tree-unknown/drop-reply").is_err());
    assert_eq!(
        r.files.lock().unwrap()["/delete/tree-unknown/tail"],
        b"keep"
    );
}

#[tokio::test]
async fn recursive_delete_review_lane_is_read_only_and_queued_cancellation_has_no_tree_mutations() {
    let (fixture, pane) = start(1).await;
    let r = &fixture.remote;
    seed_delete_tree(r, &["/delete/tree-queued"]);
    r.put("/delete/tree-queued/a", b"keep");
    r.put("/delete/drop-reply", b"separate existing delete");
    let listed = delete_listing(&pane).await;
    // Hold the existing write lane in a published operation. The dedicated
    // read-only review lane must still finish, without issuing tree mutations.
    let first = pane
        .delete_remote("/delete", by_name(&listed, "drop-reply"))
        .unwrap();
    r.publish.wait().await;
    let reviewed = tree_plan(&pane, "tree-queued").await;
    assert_eq!(
        r.delete_requests.lock().unwrap().as_slice(),
        &[(false, "/delete/drop-reply".into())]
    );
    let task = pane.delete_tree(reviewed).unwrap();
    assert_eq!(task.state().phase, TreeDeletePhase::Queued);
    task.cancel_remaining();
    r.publish.release();
    assert_eq!(changed(&first).await, ChangeState::Complete);
    let status = tree_done(&task).await;
    assert!(
        status
            .receipts
            .iter()
            .all(|x| matches!(x, TreeDeleteReceipt::NotSent(_))),
        "{status:?}"
    );
    assert_eq!(
        r.delete_requests.lock().unwrap().as_slice(),
        &[(false, "/delete/drop-reply".into())]
    );
    assert_eq!(r.files.lock().unwrap()["/delete/tree-queued/a"], b"keep");
}

#[tokio::test]
async fn recursive_delete_cancel_during_publication_retains_actual_success_but_no_tail() {
    let (fixture, pane) = start(1).await;
    let r = &fixture.remote;
    seed_delete_tree(r, &["/delete/tree-cancel"]);
    r.put("/delete/tree-cancel/a-pause", b"removed");
    r.put("/delete/tree-cancel/tail", b"keep");
    let task = pane
        .delete_tree(tree_plan(&pane, "tree-cancel").await)
        .unwrap();
    r.publish.wait().await;
    task.cancel_remaining();
    assert_eq!(task.state().receipts[0], TreeDeleteReceipt::Publishing);
    r.publish.release();
    let status = tree_done(&task).await;
    assert_eq!(status.receipts[0], TreeDeleteReceipt::Complete);
    assert!(
        status.receipts[1..]
            .iter()
            .all(|x| matches!(x, TreeDeleteReceipt::NotSent(_)))
    );
    assert_eq!(
        r.delete_requests.lock().unwrap().as_slice(),
        &[(false, "/delete/tree-cancel/a-pause".into())]
    );
    assert_eq!(r.files.lock().unwrap()["/delete/tree-cancel/tail"], b"keep");
}

#[tokio::test]
async fn delete_dispatches_only_the_confirmed_file_or_empty_directory() {
    let (fixture, pane) = start(1).await;
    fixture
        .remote
        .put("/delete/ 资料\u{200B} 文件 ", b"selected");
    fixture.remote.put("/delete/keep", b"keep me");
    fixture
        .remote
        .folders
        .lock()
        .unwrap()
        .insert("/delete/empty".into());
    let listed = delete_listing(&pane).await;
    let file = by_name(&listed, " 资料\u{200B} 文件 ");
    let empty = by_name(&listed, "empty");
    assert!(fixture.remote.delete_requests.lock().unwrap().is_empty());
    assert!(file.is_regular && !file.is_dir);
    assert!(empty.is_dir && !empty.is_regular);
    assert_eq!(
        changed(&pane.delete_remote(&listed.path, file).unwrap()).await,
        ChangeState::Complete
    );
    assert_eq!(
        changed(&pane.delete_remote(&listed.path, empty).unwrap()).await,
        ChangeState::Complete
    );
    assert_eq!(
        *fixture.remote.delete_requests.lock().unwrap(),
        [
            (false, "/delete/ 资料\u{200B} 文件 ".into()),
            (true, "/delete/empty".into()),
        ]
    );
    let after = delete_listing(&pane).await;
    assert!(
        after
            .entries
            .iter()
            .all(|entry| entry.name != " 资料\u{200B} 文件 " && entry.name != "empty")
    );
    assert_eq!(
        fixture.remote.files.lock().unwrap()["/delete/keep"],
        b"keep me"
    );
}

#[tokio::test]
async fn nonempty_directory_is_refused_and_its_children_are_never_touched() {
    let (fixture, pane) = start(1).await;
    fixture
        .remote
        .folders
        .lock()
        .unwrap()
        .insert("/delete/nonempty".into());
    fixture
        .remote
        .put("/delete/nonempty/keep", b"do not remove");
    let listed = delete_listing(&pane).await;
    let directory = by_name(&listed, "nonempty");
    assert!(matches!(
        changed(&pane.delete_remote(&listed.path, directory).unwrap()).await,
        ChangeState::Rejected(_)
    ));
    assert!(
        fixture
            .remote
            .attrs("/delete/nonempty")
            .unwrap()
            .file_type()
            .is_dir()
    );
    assert_eq!(
        fixture.remote.files.lock().unwrap()["/delete/nonempty/keep"],
        b"do not remove"
    );
    assert_eq!(
        *fixture.remote.delete_requests.lock().unwrap(),
        [(true, "/delete/nonempty".into())]
    );
}

#[tokio::test]
async fn delete_rejects_unconfirmed_paths_links_special_and_changed_entries_before_sending() {
    let (fixture, pane) = start(1).await;
    fixture.remote.put("/delete/listed", b"before");
    let listed = delete_listing(&pane).await;
    for name in ["link", "socket"] {
        let entry = by_name(&listed, name);
        assert!(!entry.allows_delete());
        assert!(pane.delete_remote("/delete", entry).is_err());
        // Even a stale/custom UI snapshot that calls this a regular file is rechecked.
        let mut claimed_file = entry.clone();
        claimed_file.is_regular = true;
        assert!(matches!(
            changed(&pane.delete_remote("/delete", &claimed_file).unwrap()).await,
            ChangeState::Rejected(_)
        ));
    }
    let mut forged = by_name(&listed, "listed").clone();
    forged.path = "/another/listed".into();
    assert!(pane.delete_remote("/delete", &forged).is_err());
    forged.path = "/delete/nonmatching\u{202e}".into();
    assert!(pane.delete_remote("/delete", &forged).is_err());
    fixture.remote.put("/delete/listed", b"changed length");
    assert!(matches!(
        changed(
            &pane
                .delete_remote("/delete", by_name(&listed, "listed"))
                .unwrap()
        )
        .await,
        ChangeState::Rejected(_)
    ));
    assert!(fixture.remote.delete_requests.lock().unwrap().is_empty());
    assert_eq!(
        fixture.remote.files.lock().unwrap()["/delete/listed"],
        b"changed length"
    );
}

#[tokio::test]
async fn single_change_retained_task_keeps_known_complete_across_reconnect_without_replay() {
    let (mut fixture, mut pane) = start(2).await;
    fixture.remote.put("/delete/done", b"selected");
    fixture.remote.put("/delete/keep", b"unrelated");
    let listed = delete_listing(&pane).await;
    let task = pane
        .delete_remote(&listed.path, by_name(&listed, "done"))
        .unwrap();
    assert_eq!(changed(&task).await, ChangeState::Complete);
    assert!(pane.disconnect());
    let grid = Viewport::new(45, 13);
    wait_pane(&mut pane, grid, |p| *p.status() == PaneStatus::Closed(None)).await;
    assert_eq!(fixture.event().await, Seen::Closed);
    // The UI may not have polled the completed receipt before disconnect.
    assert_eq!(task.state(), ChangeState::Complete);
    assert!(pane.reconnect());
    wait_pane(&mut pane, grid, |p| *p.status() == PaneStatus::Connected).await;
    assert_eq!(task.state(), ChangeState::Complete);
    assert!(
        !delete_listing(&pane)
            .await
            .entries
            .iter()
            .any(|entry| entry.name == "done")
    );
    assert_eq!(
        *fixture.remote.delete_requests.lock().unwrap(),
        [(false, "/delete/done".into())]
    );
    assert_eq!(
        fixture.remote.files.lock().unwrap()["/delete/keep"],
        b"unrelated"
    );
}

#[tokio::test]
async fn lost_delete_reply_is_unknown_and_reconnect_does_not_replay_or_send_queued_delete() {
    let (mut fixture, mut pane) = start(2).await;
    fixture
        .remote
        .put("/delete/drop-reply", b"deleted before reply");
    fixture.remote.put("/delete/queued", b"not sent");
    let listed = delete_listing(&pane).await;
    let first = pane
        .delete_remote("/delete", by_name(&listed, "drop-reply"))
        .unwrap();
    fixture.remote.publish.wait().await;
    assert_eq!(first.state(), ChangeState::Publishing);
    let queued = pane
        .delete_remote("/delete", by_name(&listed, "queued"))
        .unwrap();
    assert!(pane.disconnect());
    let grid = Viewport::new(45, 13);
    wait_pane(&mut pane, grid, |p| *p.status() == PaneStatus::Closed(None)).await;
    assert_eq!(fixture.event().await, Seen::Closed);
    assert_eq!(changed(&first).await, ChangeState::Unknown);
    assert_eq!(changed(&queued).await, ChangeState::Cancelled);
    fixture.remote.publish.release();
    assert!(pane.reconnect());
    wait_pane(&mut pane, grid, |p| *p.status() == PaneStatus::Connected).await;
    let current = delete_listing(&pane).await;
    assert!(
        current
            .entries
            .iter()
            .all(|entry| entry.name != "drop-reply")
    );
    assert!(by_name(&current, "queued").is_regular);
    assert_eq!(
        *fixture.remote.delete_requests.lock().unwrap(),
        [(false, "/delete/drop-reply".into())]
    );
}

#[tokio::test]
async fn empty_file_create_is_exclusive_and_closes_without_writing() {
    let (fixture, pane) = start(1).await;
    let d = "/create-empty";
    let remote = &fixture.remote;
    remote.put("/create-empty/file", b"keep");
    remote
        .folders
        .lock()
        .unwrap()
        .insert("/create-empty/folder".into());
    assert!(pane.create_empty_remote(d, "../escape").is_err());
    for (parent, name) in [
        (d, "file"),
        (d, "folder"),
        (d, "link"),
        ("/moved", "fresh"),
        ("/denied", "fresh"),
    ] {
        assert!(matches!(
            changed(&pane.create_empty_remote(parent, name).unwrap()).await,
            ChangeState::Rejected(_)
        ));
    }
    assert!(remote.empty_requests.lock().unwrap().is_empty());
    assert_eq!(
        changed(&pane.create_empty_remote(d, "new file").unwrap()).await,
        ChangeState::Complete
    );
    assert!(remote.files.lock().unwrap()["/create-empty/new file"].is_empty());
    let collision = pane.create_empty_remote(d, "race").unwrap();
    remote.empty_race.wait().await;
    remote.put("/create-empty/race", b"other writer");
    remote.empty_race.release();
    assert_eq!(changed(&collision).await, ChangeState::Unknown);
    assert_eq!(
        remote.files.lock().unwrap()["/create-empty/race"],
        b"other writer"
    );
    assert_eq!(remote.files.lock().unwrap()["/create-empty/file"], b"keep");
    assert_eq!(
        *remote.empty_requests.lock().unwrap(),
        [
            ("open", "/create-empty/new file".into()),
            ("close", "/create-empty/new file".into()),
            ("open", "/create-empty/race".into()),
        ]
    );
}

#[tokio::test]
async fn empty_file_create_does_not_undo_a_failed_close() {
    let (fixture, pane) = start(1).await;
    let task = pane
        .create_empty_remote("/create-empty", "close-rejected")
        .unwrap();
    assert_eq!(changed(&task).await, ChangeState::Unknown);
    assert!(fixture.remote.files.lock().unwrap()["/create-empty/close-rejected"].is_empty());
    assert_eq!(
        *fixture.remote.empty_requests.lock().unwrap(),
        [
            ("open", "/create-empty/close-rejected".into()),
            ("close", "/create-empty/close-rejected".into()),
        ]
    );
}

#[tokio::test]
async fn empty_file_lost_open_or_close_does_not_replay_after_reconnect() {
    for stalled in ["open-lost", "close-lost"] {
        let (mut fixture, mut pane) = start(2).await;
        let dir = "/create-empty";
        let path = format!("{dir}/{stalled}");
        let job = pane.create_empty_remote(dir, stalled).unwrap();
        fixture.remote.empty_reply.wait().await;
        assert_eq!(job.state(), ChangeState::Publishing);
        let queued = pane.create_empty_remote(dir, "queued").unwrap();
        assert!(pane.disconnect());
        let grid = Viewport::new(45, 13);
        wait_pane(&mut pane, grid, |p| *p.status() == PaneStatus::Closed(None)).await;
        assert_eq!(fixture.event().await, Seen::Closed);
        assert_eq!(changed(&job).await, ChangeState::Unknown);
        assert_eq!(changed(&queued).await, ChangeState::Cancelled);
        fixture.remote.empty_reply.release();
        assert!(pane.reconnect());
        wait_pane(&mut pane, grid, |p| *p.status() == PaneStatus::Connected).await;
        assert!(fixture.remote.files.lock().unwrap()[&path].is_empty());
        assert!(fixture.remote.attrs("/create-empty/queued").is_err());
        let mut expected = vec![("open", path.clone())];
        if stalled == "close-lost" {
            expected.push(("close", path));
        }
        assert_eq!(*fixture.remote.empty_requests.lock().unwrap(), expected);
    }
}
