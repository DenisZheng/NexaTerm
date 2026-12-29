//! 单窗格连接生命周期。每一代的传输、队列和终端状态只属于该窗格。

use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use terminal_runtime::{Frame, MouseInput, MouseKind, Terminal, Viewport};

use crate::{
    AttemptSecret, Connection, Input, KeyPassphrase, PasteError, RemoteDirectories, SendError,
    SshPassword, Status, Target, TargetAuth,
};

const SECRET_LAYOUT_TTL: Duration = Duration::from_secs(20);

#[derive(Debug, PartialEq, Eq)]
pub enum PaneStatus {
    WaitingForLayout,
    Connecting,
    Connected,
    PassphraseRequired,
    PassphraseRejected,
    PasswordRequired,
    PasswordRejected,
    Disconnecting,
    Closed(Option<u32>),
    Failed(String),
}

impl PaneStatus {
    pub fn can_disconnect(&self) -> bool {
        matches!(
            self,
            Self::WaitingForLayout
                | Self::Connecting
                | Self::Connected
                | Self::PassphraseRequired
                | Self::PassphraseRejected
                | Self::PasswordRequired
                | Self::PasswordRejected
        )
    }

    pub fn awaits_secret(&self) -> bool {
        matches!(
            self,
            Self::PassphraseRequired
                | Self::PassphraseRejected
                | Self::PasswordRequired
                | Self::PasswordRejected
        )
    }

    pub fn can_reconnect(&self) -> bool {
        matches!(self, Self::Closed(_) | Self::Failed(_))
    }
}

pub struct PaneSession {
    target: Option<Target>,
    local_program: crate::local::LocalProgram,
    serial: Option<crate::serial::SerialConfig>,
    state: PaneStatus,
    connection: Option<Connection>,
    frame: Arc<Frame>,
    stop_error: Option<&'static str>,
    notice: Option<PasteError>,
    generation: u64,
    observed_ready_generation: Option<u64>,
    pending_ready: Option<Instant>,
    batch: Option<crate::batch_launch::BatchLaunch>,
    secret: Option<(Instant, AttemptSecret)>,
}

impl PaneSession {
    pub fn new(target: Target) -> Self {
        Self::with_target(Some(target))
    }

    /// A shell is started only after a UI action creates and lays out this pane.
    pub fn new_local() -> Self {
        Self::with_target(None)
    }

    #[cfg(windows)]
    pub fn new_wsl(launch: crate::wsl::WslLaunch) -> Self {
        let mut pane = Self::new_local();
        pane.local_program = crate::local::LocalProgram::Wsl(launch);
        pane
    }

    pub fn new_serial(config: crate::serial::SerialConfig) -> Self {
        let mut pane = Self::with_target(None);
        pane.serial = Some(config);
        pane
    }

    pub fn is_serial(&self) -> bool {
        self.serial.is_some()
    }

    pub fn may_reconnect(&self) -> bool {
        !self.is_serial() && self.state.can_reconnect()
    }

    pub fn is_ssh(&self) -> bool {
        self.target.is_some()
    }

    fn with_target(target: Option<Target>) -> Self {
        Self {
            target,
            local_program: crate::local::LocalProgram::default(),
            serial: None,
            state: PaneStatus::WaitingForLayout,
            connection: None,
            frame: blank(Viewport::new(2, 2)),
            stop_error: None,
            notice: None,
            generation: 0,
            observed_ready_generation: None,
            pending_ready: None,
            batch: None,
            secret: None,
        }
    }

    pub fn bind_batch_launch(&mut self, batch: crate::batch_launch::BatchLaunch) -> bool {
        if !self.is_ssh()
            || self.state != PaneStatus::WaitingForLayout
            || self.generation != 0
            || self.connection.is_some()
            || self.batch.is_some()
            || batch.snapshot().decision != crate::batch_launch::Decision::Pending
        {
            return false;
        }
        self.batch = Some(batch);
        true
    }

    pub fn matches_batch_launch(&self, batch: &crate::batch_launch::BatchLaunch) -> bool {
        self.batch
            .as_ref()
            .is_some_and(|current| current.same(batch))
    }

    fn batch_allows_attempt(&self) -> bool {
        self.batch
            .as_ref()
            .is_none_or(|b| b.snapshot().decision == crate::batch_launch::Decision::Pending)
    }

    pub fn cancel_batch_launch(&mut self, batch: &crate::batch_launch::BatchLaunch) -> bool {
        if !self.matches_batch_launch(batch) || !batch.cancel_pending() {
            return false;
        }
        self.disconnect();
        true
    }

    pub fn status(&self) -> &PaneStatus {
        &self.state
    }

    pub fn frame(&self) -> &Frame {
        &self.frame
    }

    pub fn snapshot(&self) -> Arc<Frame> {
        self.frame.clone()
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// A real SSH shell ACK, once per connection attempt, even if the status
    /// changed again before the UI polled. Only the latest unconsumed success
    /// in this pane is needed for the same saved profile's recency.
    pub fn take_ssh_ready(&mut self) -> Option<Instant> {
        self.observe_ready();
        self.pending_ready.take()
    }

    fn observe_ready(&mut self) {
        if self.observed_ready_generation != Some(self.generation)
            && let Some(ready) = self.connection.as_ref().and_then(Connection::shell_ready)
        {
            self.observed_ready_generation = Some(self.generation);
            self.pending_ready = Some(ready);
        }
    }

    pub fn reported_directories(&self) -> RemoteDirectories {
        match (&self.state, &self.connection) {
            (PaneStatus::Connected, Some(connection)) => connection.reported_directories(),
            _ => RemoteDirectories::default(),
        }
    }

    fn files(&self) -> Result<&crate::sftp::Client, String> {
        match (&self.state, &self.connection) {
            (PaneStatus::Connected, Some(connection)) => connection
                .files
                .as_ref()
                .ok_or_else(|| "本地终端不使用远程文件面板。".into()),
            _ => Err("SSH 尚未连接，无法使用远程文件。".into()),
        }
    }

    /// 首次打开用 "."，后续使用本窗格实际列出的绝对路径。
    pub fn delete_remote(
        &self,
        directory: &str,
        confirmed: &crate::sftp::Entry,
    ) -> Result<crate::sftp::ChangeTask, String> {
        self.files()?.delete(directory, confirmed)
    }

    /// Read-only bounded tree plan; no deletion occurs until the same connection
    /// consumes the returned opaque plan by explicit delete_tree.
    pub fn plan_delete_tree(
        &self,
        directory: &str,
        root: &crate::sftp::Entry,
    ) -> Result<crate::sftp::TreeDeletePlanTask, String> {
        self.files()?.plan_delete_tree(directory, root)
    }

    pub fn delete_tree(
        &self,
        plan: crate::sftp::TreeDeletePlan,
    ) -> Result<crate::sftp::TreeDeleteTask, String> {
        self.files()?.delete_tree(plan)
    }

    pub fn create_empty_remote(
        &self,
        directory: &str,
        name: &str,
    ) -> Result<crate::sftp::ChangeTask, String> {
        self.files()?.create_empty(directory, name)
    }

    pub fn change_remote(
        &self,
        directory: &str,
        source: Option<&str>,
        name: &str,
    ) -> Result<crate::sftp::ChangeTask, String> {
        self.files()?.change(directory, source, name)
    }

    pub fn list(&self, path: &str) -> Result<crate::sftp::ListTask, String> {
        self.files()?.list(path)
    }

    /// 只读取这一代 SSH 的 SFTP LSTAT 属性，不跟随末级符号链接。
    /// 调用方按连接代次与请求身份校验迟到的结果。
    pub fn file_properties(&self, path: &str) -> Result<crate::sftp::PropertiesTask, String> {
        self.files()?.file_properties(path)
    }

    /// 路径来自本窗格的列表。调用方按连接代次校验迟到的结果。
    pub fn read_text(&self, path: &str) -> Result<crate::sftp::TextTask, String> {
        self.files()?.read_text(path)
    }

    /// 只创建新文件；目标已存在时沿用上传的拒绝覆盖语义。
    pub fn save_text_as(
        &self,
        path: &str,
        text: String,
    ) -> Result<crate::sftp::UploadTask, String> {
        self.files()?.save_text_as(path, text)
    }

    pub fn save_text(
        &self,
        path: &str,
        baseline: &crate::sftp::TextBaseline,
        text: String,
    ) -> Result<crate::sftp::UploadTask, String> {
        self.files()?.save_text(path, baseline, text)
    }

    pub fn upload(
        &self,
        local: std::path::PathBuf,
        directory: &str,
    ) -> Result<crate::sftp::UploadTask, String> {
        self.files()?.upload(local, directory)
    }

    pub fn upload_tree(
        &self,
        local: std::path::PathBuf,
        directory: &str,
    ) -> Result<crate::sftp::UploadTask, String> {
        self.files()?.upload_tree(local, directory)
    }

    pub fn upload_stamped(
        &self,
        stamp: crate::sftp::LocalSourceStamp,
        directory: &str,
    ) -> Result<crate::sftp::UploadTask, String> {
        self.files()?.upload_stamped(stamp, directory)
    }
    pub fn upload_tree_stamped(
        &self,
        stamp: crate::sftp::LocalSourceStamp,
        directory: &str,
    ) -> Result<crate::sftp::UploadTask, String> {
        self.files()?.upload_tree_stamped(stamp, directory)
    }

    pub fn download(
        &self,
        remote: &str,
        local: std::path::PathBuf,
    ) -> Result<crate::sftp::UploadTask, String> {
        self.files()?.download(remote, local)
    }

    pub fn download_tree(
        &self,
        remote: &str,
        local: std::path::PathBuf,
    ) -> Result<crate::sftp::UploadTask, String> {
        self.files()?.download_tree(remote, local)
    }

    pub fn download_stamped(
        &self,
        remote: &str,
        local: crate::sftp::LocalDestinationStamp,
    ) -> Result<crate::sftp::UploadTask, String> {
        self.files()?.download_stamped(remote, local)
    }

    pub fn download_stamped_checked(
        &self,
        remote: &str,
        local: crate::sftp::LocalDestinationStamp,
        expected: crate::sftp::RemoteDownloadStamp,
    ) -> Result<crate::sftp::UploadTask, String> {
        self.files()?
            .download_stamped_checked(remote, local, expected)
    }

    pub fn download_tree_stamped(
        &self,
        remote: &str,
        local: crate::sftp::LocalDestinationStamp,
    ) -> Result<crate::sftp::UploadTask, String> {
        self.files()?.download_tree_stamped(remote, local)
    }

    pub fn download_batch(
        &self,
        directory: &str,
        entries: &[crate::sftp::Entry],
        local_parent: &std::path::Path,
    ) -> Result<Vec<crate::sftp::UploadTask>, String> {
        self.files()?
            .download_batch(directory, entries, local_parent)
    }

    /// 只从已连接的这一代窗格读取，调用方按代次校验迟到的结果。
    pub fn request_history(&self) -> Result<crate::HistoryRequest, SendError> {
        match (&self.state, &self.connection) {
            (PaneStatus::Connected, Some(connection)) => connection.request_history(),
            _ => Err(SendError::Closed),
        }
    }

    pub fn take_notice(&mut self) -> Option<PasteError> {
        self.notice.take()
    }

    pub fn reconnect(&mut self) -> bool {
        if !self.may_reconnect() {
            return false;
        }
        self.batch = None; // User reconnect is a distinct, nonbatch attempt.
        self.next_attempt(None)
    }

    /// 接受且消费当前窗格当前代次的一次性口令；只在有效布局后开始新握手。
    pub fn retry_with_passphrase(
        &mut self,
        expected_generation: u64,
        passphrase: KeyPassphrase,
    ) -> bool {
        if self.generation != expected_generation
            || !self.batch_allows_attempt()
            || !matches!(
                self.state,
                PaneStatus::PassphraseRequired | PaneStatus::PassphraseRejected
            )
        {
            return false;
        }
        self.next_attempt(Some(AttemptSecret::KeyPassphrase(passphrase)))
    }

    pub fn retry_with_password(&mut self, expected_generation: u64, password: SshPassword) -> bool {
        if self.generation != expected_generation
            || !self.batch_allows_attempt()
            || !matches!(
                self.state,
                PaneStatus::PasswordRequired | PaneStatus::PasswordRejected
            )
        {
            return false;
        }
        self.next_attempt(Some(AttemptSecret::Password(password)))
    }

    fn next_attempt(&mut self, secret: Option<AttemptSecret>) -> bool {
        let Some(generation) = self.generation.checked_add(1) else {
            return false;
        };
        self.generation = generation;
        self.notice = None;
        self.frame = blank(Viewport::new(2, 2));
        self.secret = secret.map(|secret| (Instant::now() + SECRET_LAYOUT_TTL, secret));
        self.state = PaneStatus::WaitingForLayout;
        true
    }

    pub fn disconnect(&mut self) -> bool {
        if (self.state.can_disconnect() || self.state.awaits_secret())
            && let Some(batch) = &self.batch
        {
            batch.cancel_pending();
        }
        match self.state {
            PaneStatus::WaitingForLayout
            | PaneStatus::PassphraseRequired
            | PaneStatus::PassphraseRejected
            | PaneStatus::PasswordRequired
            | PaneStatus::PasswordRejected => {
                self.secret = None;
                self.state = PaneStatus::Closed(None);
            }
            PaneStatus::Connecting | PaneStatus::Connected => self.begin_stop(None),
            _ => return false,
        }
        true
    }

    // 返回事件是否被当前连接消费。失败时撤销当前连接，不丢给另一格，也不重放。
    pub fn input(&mut self, input: Input) -> bool {
        if self.state != PaneStatus::Connected {
            return false;
        }
        let connection = self.connection.as_ref().expect("连接态持有当前传输");
        let motion = matches!(
            &input,
            Input::Mouse(MouseInput {
                kind: MouseKind::Move { .. },
                ..
            })
        );
        if let Err(error) = connection.input(input) {
            if motion && error == SendError::Full {
                return true;
            }
            let message = match error {
                SendError::Full => "发送队列已满，连接已停止，本次按键未发送。",
                SendError::Closed => "连接已关闭，本次按键未发送。",
            };
            self.begin_stop(Some(message));
        }
        true
    }

    fn begin_stop(&mut self, error: Option<&'static str>) {
        let connection = self.connection.as_mut().expect("运行态持有当前传输");
        self.stop_error = error;
        self.state = PaneStatus::Disconnecting;
        connection.cancel();
    }

    // 返回可见状态或画面是否变化。无有效布局时不自动用整窗/旧尺寸建立连接。
    pub fn poll(&mut self, viewport: Option<Viewport>) -> bool {
        if self.state == PaneStatus::WaitingForLayout {
            if !self.batch_allows_attempt() {
                self.secret = None;
                self.state = PaneStatus::Closed(None);
                return true;
            }
            if self
                .secret
                .as_ref()
                .is_some_and(|(deadline, _)| Instant::now() >= *deadline)
            {
                self.secret = None;
                self.state = match self.target.as_ref().map(|target| &target.auth) {
                    Some(TargetAuth::Password) => PaneStatus::PasswordRequired,
                    Some(TargetAuth::PrivateKey(_)) => PaneStatus::PassphraseRequired,
                    None => PaneStatus::Failed("本地终端没有 SSH 认证输入。".into()),
                };
                return true;
            }
            let Some(size) = viewport else {
                return false;
            };
            let start = if let Some(target) = self.target.clone() {
                Connection::start_attempt_with_batch(
                    target,
                    size,
                    self.secret.take().map(|(_, secret)| secret),
                    self.batch.clone(),
                )
            } else if let Some(config) = self.serial.clone() {
                Connection::start_serial(size, config)
            } else {
                Connection::start_local(size, self.local_program.clone())
            };
            match start {
                Ok(connection) => {
                    self.connection = Some(connection);
                    self.frame = blank(size);
                    self.state = PaneStatus::Connecting;
                }
                Err(_) => {
                    let message = if self.is_ssh() {
                        "无法启动 SSH 后台任务。"
                    } else {
                        "无法启动本地终端后台任务。"
                    };
                    self.state = PaneStatus::Failed(message.into());
                }
            }
            return true;
        }

        let local = !self.is_ssh();
        let Some(connection) = self.connection.as_mut() else {
            return false;
        };
        let stopping = self.state == PaneStatus::Disconnecting;
        if !stopping && let Some(size) = viewport {
            connection.resize(size);
        }

        // 先观察终态后读取最后的完整快照；手动断开时则冻结断开前已显示的画面。
        let (status, frame) = connection.take_update();
        if self.observed_ready_generation != Some(self.generation)
            && let Some(ready) = connection.shell_ready()
        {
            self.observed_ready_generation = Some(self.generation);
            self.pending_ready = Some(ready);
        }
        if stopping {
            if !matches!(
                status,
                Some(
                    Status::Closed(_)
                        | Status::Failed(_)
                        | Status::PassphraseRequired
                        | Status::PassphraseRejected
                        | Status::PasswordRequired
                        | Status::PasswordRejected
                )
            ) {
                return false;
            }
            self.connection = None;
            if local && let Some(Status::Failed(reason)) = status {
                self.stop_error = None;
                self.state = PaneStatus::Failed(reason);
                return true;
            }
            self.state = self
                .stop_error
                .take()
                .map_or(PaneStatus::Closed(None), |message| {
                    PaneStatus::Failed(message.into())
                });
            return true;
        }

        let notice = connection.take_notice();
        let mut changed = notice.is_some();
        if let Some(notice) = notice {
            self.notice = Some(notice);
        }
        if let Some(status) = status {
            let next = match status {
                Status::Connecting => PaneStatus::Connecting,
                Status::Connected => PaneStatus::Connected,
                Status::PassphraseRequired => PaneStatus::PassphraseRequired,
                Status::PassphraseRejected => PaneStatus::PassphraseRejected,
                Status::PasswordRequired => PaneStatus::PasswordRequired,
                Status::PasswordRejected => PaneStatus::PasswordRejected,
                Status::Closed(code) => PaneStatus::Closed(code),
                Status::Failed(error) => PaneStatus::Failed(error),
            };
            changed |= self.state != next;
            self.state = next;
        }
        if let Some(frame) = frame {
            self.frame = frame;
            changed = true;
        }
        if self.state.can_reconnect() || self.state.awaits_secret() {
            self.connection = None;
        }
        changed
    }
}

impl Drop for PaneSession {
    fn drop(&mut self) {
        if let Some(batch) = &self.batch {
            batch.cancel_pending();
        }
    }
}

fn blank(size: Viewport) -> Arc<Frame> {
    Arc::new(Terminal::new(size).frame())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Fingerprint;

    #[test]
    fn closed_serial_pane_requires_explicit_new_port_selection() {
        let mut pane = PaneSession::new_serial(crate::serial::SerialConfig::default());
        assert!(pane.is_serial());
        assert!(!pane.is_ssh());
        assert!(pane.disconnect());
        assert_eq!(pane.status(), &PaneStatus::Closed(None));
        assert!(!pane.may_reconnect());
        assert!(!pane.reconnect());
        assert!(!pane.poll(Some(Viewport::new(24, 10))));
        assert!(pane.connection.is_none());
    }

    #[test]
    fn expired_phrase_waiting_for_layout_is_dropped_without_starting_ssh() {
        let mut pane = PaneSession::new(Target {
            address: "never-used.invalid:22".into(),
            user: "fixture".into(),
            auth: TargetAuth::PrivateKey("never-opened".into()),
            host_key: Fingerprint::Sha256([0; 32]),
        });
        pane.secret = Some((
            Instant::now(),
            AttemptSecret::KeyPassphrase(KeyPassphrase::new("synthetic".into()).unwrap()),
        ));
        assert!(pane.poll(None));
        assert!(pane.secret.is_none());
        assert!(pane.connection.is_none());
        assert_eq!(pane.status(), &PaneStatus::PassphraseRequired);
    }

    // Add to pane.rs's existing #[cfg(test)] module.
    #[test]
    #[ignore = "requires native PTY/ConPTY and the platform default shell"]
    fn local_shell_uses_pty_without_ssh_and_exits() {
        let mut pane = PaneSession::new_local();
        assert!(!pane.is_ssh());
        assert!(!pane.poll(None));
        assert_eq!(pane.status(), &PaneStatus::WaitingForLayout);
        assert!(pane.list(".").is_err());

        let size = Viewport::new(80, 22);
        let wait = |pane: &mut PaneSession, size, done: &dyn Fn(&PaneSession) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(8);
            while Instant::now() < deadline {
                pane.poll(Some(size));
                if done(pane) {
                    return;
                }
                if pane.status().can_reconnect() {
                    panic!("local shell closed early: {:?}", pane.status());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!(
                "local shell did not reach expected state: {:?}",
                pane.status()
            );
        };
        wait(&mut pane, size, &|pane| {
            *pane.status() == PaneStatus::Connected
        });
        assert!(pane.list(".").is_err());

        let changed = Viewport::new(73, 28);
        // Echoed command omits the literal marker; only its executed output has it.
        #[cfg(unix)]
        let command = b"printf '\\116EXATERM-LOCAL\\n'\r";
        #[cfg(windows)]
        let command = b"Write-Output ([string][char]78 + 'EXATERM-LOCAL')\r";
        assert!(pane.input(Input::Bytes(command.to_vec())));
        wait(&mut pane, changed, &|pane| {
            pane.frame().rows.len() == usize::from(changed.rows())
                && pane.frame().rows.iter().any(|row| {
                    row.iter()
                        .map(|run| run.text.as_str())
                        .collect::<String>()
                        .contains("NEXATERM-LOCAL")
                })
        });
        assert!(pane.input(Input::Bytes(b"exit\r".to_vec())));
        wait(&mut pane, changed, &|pane| {
            *pane.status() == PaneStatus::Closed(Some(0))
        });
        assert!(pane.reconnect());
        wait(&mut pane, changed, &|pane| {
            *pane.status() == PaneStatus::Connected
        });
        assert!(pane.disconnect());
        wait(&mut pane, changed, &|pane| {
            *pane.status() == PaneStatus::Closed(None)
        });
    }

    #[test]
    #[ignore = "requires the supported native PTY and shell"]
    fn local_shell_stops_under_output_load_without_growing_windows_handles() {
        #[cfg(windows)]
        fn handle_count() -> u32 {
            use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
            let mut count = 0;
            // The current-process pseudo-handle stays valid for the call.
            assert_ne!(
                unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) },
                0
            );
            count
        }

        let cycle = || {
            let mut pane = PaneSession::new_local();
            let size = Viewport::new(80, 24);
            let wait = |pane: &mut PaneSession, done: &dyn Fn(&PaneSession) -> bool| {
                let deadline = Instant::now() + Duration::from_secs(12);
                while Instant::now() < deadline {
                    pane.poll(Some(size));
                    if done(pane) {
                        return;
                    }
                    if pane.status().can_reconnect() {
                        panic!("local PTY stopped early: {:?}", pane.status());
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                panic!("local PTY close or startup stalled: {:?}", pane.status());
            };
            wait(&mut pane, &|pane| pane.status() == &PaneStatus::Connected);
            #[cfg(unix)]
            let output: &[u8] = b"while :; do printf '\\116XT-PTY-LOAD\\n'; done\r";
            #[cfg(windows)]
            let output: &[u8] =
                b"while ($true) { [Console]::WriteLine([string][char]78 + 'XT-PTY-LOAD') }\r";
            assert!(pane.input(Input::Bytes(output.to_vec())));
            wait(&mut pane, &|pane| {
                pane.frame().rows.iter().any(|row| {
                    row.iter()
                        .map(|run| run.text.as_str())
                        .collect::<String>()
                        .contains("NXT-PTY-LOAD")
                })
            });
            assert!(pane.disconnect());
            wait(&mut pane, &|pane| {
                pane.status() == &PaneStatus::Closed(None)
            });
        };

        cycle(); // warm platform libraries before sampling handle counts
        #[cfg(windows)]
        let baseline = handle_count();
        for _ in 0..8 {
            cycle();
        }
        #[cfg(windows)]
        assert!(
            handle_count() <= baseline + 4,
            "local shell cycles leaked Windows handles"
        );
    }

    #[test]
    #[ignore = "requires native PTY/ConPTY and the platform default shell"]
    fn local_shell_reports_tail_and_nonzero_status_after_same_command() {
        let mut pane = PaneSession::new_local();
        let size = Viewport::new(80, 24);
        let deadline = Instant::now() + Duration::from_secs(12);
        while pane.status() != &PaneStatus::Connected {
            pane.poll(Some(size));
            assert!(!pane.status().can_reconnect(), "{:?}", pane.status());
            assert!(Instant::now() < deadline, "local shell startup timed out");
            std::thread::sleep(Duration::from_millis(10));
        }
        // Generate across multiple PTY read chunks, then emit the marker
        // from the same command that exits. Its literal is absent from echo.
        #[cfg(unix)]
        let command = b"i=0; while [ $i -lt 700 ]; do printf 'bounded-tail-fixture-data\\n'; i=$((i+1)); done; printf '\\116EXATERM-TAIL\\n'; exit 23\r";
        #[cfg(windows)]
        let command = b"for ($i=0; $i -lt 700; $i++) { [Console]::WriteLine('bounded-tail-fixture-data') }; [Console]::WriteLine([string][char]78 + 'EXATERM-TAIL'); exit 23\r";
        assert!(pane.input(Input::Bytes(command.to_vec())));
        let deadline = Instant::now() + Duration::from_secs(12);
        while !pane.status().can_reconnect() {
            pane.poll(Some(size));
            assert!(Instant::now() < deadline, "local shell exit timed out");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(pane.status(), &PaneStatus::Closed(Some(23)));
        assert!(pane.frame().rows.iter().any(|row| {
            row.iter()
                .map(|run| run.text.as_str())
                .collect::<String>()
                .contains("NEXATERM-TAIL")
        }));
    }
}
