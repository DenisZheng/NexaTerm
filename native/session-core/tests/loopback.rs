//! 只监听回环地址。运行时生成密钥；服务端没有执行系统命令的能力。
#[path = "fixtures/auth_proxy.rs"]
mod auth_proxy;
#[path = "fixtures/files.rs"]
mod files;
use auth_proxy::{
    AuthProxyReply, authenticated_proxy_fixture, authenticated_proxy_fixture_n,
    synthetic_proxy_credential,
};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use russh::{
    Channel, ChannelId, MethodKind, MethodSet, Pty,
    keys::{Algorithm, HashAlg, PrivateKey, PublicKey, ssh_key::LineEnding},
    server::{self, Auth, Msg, Session},
};
use session_core::{
    Connection, Fingerprint, Input, KeyPassphrase, PaneSession, PaneStatus, Paste, PasteError,
    SshPassword, Status, Target, TargetAuth,
};
use terminal_runtime::{CellPoint, MouseInput, MouseKind, Viewport};
use tokio::{net::TcpListener, sync::mpsc, task::JoinHandle, time::timeout};

#[derive(Debug, PartialEq, Eq)]
enum Seen {
    Auth,
    PasswordAttempt,
    ShellRequested,
    OtherAuth,
    Pty(u32, u32),
    Exec(Vec<u8>),
    Bytes(Vec<u8>),
    Resize(u32, u32),
    Closed,
}

const PASSWORD_SENTINEL: &str = "  synthetic authentication fixture 雪  ";

#[derive(Clone, Copy)]
enum PasswordReply {
    Password,
    Delayed,
    OtherMethods,
}

#[derive(Clone, Copy)]
enum ShellReply {
    Normal,
    SearchFinalMarker,
    Delayed,
    ImmediateClose,
    Reject,
    LegacyGbk,
}

struct Peer {
    channel_count: Arc<std::sync::atomic::AtomicUsize>,
    user_key: PublicKey,
    password_reply: Option<PasswordReply>,
    cwd_reports: Option<bool>,
    seen: mpsc::UnboundedSender<Seen>,
    reject_pty: bool,
    shell_reply: ShellReply,
    generation: usize,
    channels: HashMap<ChannelId, Channel<Msg>>,
    shell: Option<ChannelId>,
    remote: Arc<files::Remote>,
}

impl server::Handler for Peer {
    type Error = russh::Error;

    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
        let _ = self.seen.send(Seen::PasswordAttempt);
        if matches!(self.password_reply, Some(PasswordReply::Delayed)) {
            tokio::time::sleep(Duration::from_millis(1600)).await;
        }
        Ok(match self.password_reply {
            Some(PasswordReply::Password | PasswordReply::Delayed)
                if user == "fixture" && password == PASSWORD_SENTINEL =>
            {
                Auth::Accept
            }
            Some(PasswordReply::Password | PasswordReply::Delayed) => Auth::Reject {
                proceed_with_methods: Some(MethodSet::from(
                    &[MethodKind::Password, MethodKind::KeyboardInteractive][..],
                )),
                partial_success: false,
            },
            _ => Auth::Reject {
                proceed_with_methods: Some(MethodSet::from(
                    &[MethodKind::KeyboardInteractive, MethodKind::PublicKey][..],
                )),
                partial_success: false,
            },
        })
    }

    async fn auth_none(&mut self, _: &str) -> Result<Auth, Self::Error> {
        let _ = self.seen.send(Seen::OtherAuth);
        Ok(Auth::reject())
    }

    async fn auth_keyboard_interactive<'a>(
        &'a mut self,
        _: &str,
        _: &str,
        _: Option<server::Response<'a>>,
    ) -> Result<Auth, Self::Error> {
        let _ = self.seen.send(Seen::OtherAuth);
        Ok(Auth::reject())
    }

    async fn auth_publickey_offered(
        &mut self,
        user: &str,
        key: server::PublicKeyOffer<'_>,
    ) -> Result<Auth, Self::Error> {
        let _ = self.seen.send(Seen::Auth);
        Ok(if user == "fixture" && key.public_key == &self.user_key {
            Auth::Accept
        } else {
            Auth::reject()
        })
    }

    async fn auth_publickey(
        &mut self,
        user: &str,
        key: server::VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        Ok(if user == "fixture" && key.public_key == &self.user_key {
            Auth::Accept
        } else {
            Auth::reject()
        })
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: server::ChannelOpenHandle,
        _: &mut Session,
    ) -> Result<(), Self::Error> {
        self.channel_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.channels.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        id: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let channel = self.channels.remove(&id).unwrap();
        if name != "sftp" || self.remote.disabled() {
            return session.channel_failure(id);
        }
        session.channel_success(id)?;
        let sftp = files::Backend::new(self.remote.clone(), self.generation);
        russh_sftp::server::run(channel.into_stream(), sftp).await;
        Ok(())
    }

    async fn exec_request(
        &mut self,
        id: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        // Fixture only: never execute arbitrary command text or spawn a process.
        assert_ne!(self.shell, Some(id));
        self.channels.remove(&id).expect("separate exec channel");
        let _ = self.seen.send(Seen::Exec(data.to_vec()));
        match data {
            b"fixture-ok" => {
                session.channel_success(id)?;
                session.data(id, b"stdout fixture".as_slice())?;
                session.extended_data(id, 1, b"stderr fixture".as_slice())?;
                session.exit_status_request(id, 7)?;
                session.eof(id)?;
                session.close(id)
            }
            b"fixture-no-status" => {
                session.channel_success(id)?;
                session.data(id, b"partial".as_slice())?;
                session.eof(id)?;
                session.close(id)
            }
            b"fixture-over-limit" => {
                session.channel_success(id)?;
                for _ in 0..9 {
                    session.data(id, vec![b'x'; 32 * 1024])?;
                }
                session.exit_status_request(id, 0)?;
                session.eof(id)?;
                session.close(id)
            }
            b"fixture-pre-ack" => {
                session.data(id, b"not acknowledged".as_slice())?;
                session.channel_success(id)?;
                session.exit_status_request(id, 0)?;
                session.eof(id)?;
                session.close(id)
            }
            b"fixture-hold" => session.channel_success(id),
            data if data == session_core::scheduled_inventory::READ_COMMAND.as_bytes() => {
                // Synthetic managed metadata only; never invoke crontab.
                use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
                let body = format!(
                    "# unmanaged\n# MXTERM-SCHEDULE-BEGIN\n# id=fixture\n# name={}\n# cron={}\n# command={}\n# enabled=true\n# updated_at=2026-12-28T00:00:00Z\n*/5 * * * * fixture-wrapper\n# MXTERM-SCHEDULE-END\n",
                    URL_SAFE_NO_PAD.encode(b"fixture"),
                    URL_SAFE_NO_PAD.encode(b"*/5 * * * *"),
                    URL_SAFE_NO_PAD.encode(b"echo synthetic")
                );
                session.channel_success(id)?;
                session.data(id, body.into_bytes())?;
                session.exit_status_request(id, 0)?;
                session.eof(id)?;
                session.close(id)
            }
            data if data
                == session_core::docker_inventory::Kind::Containers
                    .command_preview()
                    .as_bytes() =>
            {
                // Synthetic output only. Never run Docker or any shell.
                session.channel_success(id)?;
                session.data(id, br#"{"ID":"0123456789ab","Names":"fixture","Image":"fixture:latest","State":"running","Status":"Up","Ports":"","CreatedAt":"today","RunningFor":"1h"}"#.as_slice())?;
                session.exit_status_request(id, 0)?;
                session.eof(id)?;
                session.close(id)
            }
            data if data
                == session_core::docker_inventory::Kind::Images
                    .command_preview()
                    .as_bytes() =>
            {
                session.channel_success(id)?;
                session.data(id, br#"{"ID":"sha256:0123456789abcdef","Repository":"fixture","Tag":"latest","CreatedAt":"today","CreatedSince":"1h","Size":"12MB"}"#.as_slice())?;
                session.exit_status_request(id, 0)?;
                session.eof(id)?;
                session.close(id)
            }
            data if data
                == session_core::docker_inventory::Kind::Networks
                    .command_preview()
                    .as_bytes() =>
            {
                session.channel_success(id)?;
                session.data(
                    id,
                    br#"{"ID":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","Name":"fixture","Driver":"bridge","Scope":"local"}"#
                        .as_slice(),
                )?;
                session.exit_status_request(id, 0)?;
                session.eof(id)?;
                session.close(id)
            }
            data if data.starts_with(b"sh -c 'LC_ALL=C; export LC_ALL")
                && data
                    .windows(b"MXDFSTATUS".len())
                    .any(|w| w == b"MXDFSTATUS") =>
            {
                // Recognize only for a synthetic typed sample. This fixture
                // never executes a command or reads the real host.
                session.channel_success(id)?;
                session.data(
                    id,
                    b"MXBEGIN\thost\nhostname\tfixture-host\nuptime\t123.75\nMXEND\thost\nMXBEGIN\tos_release\nMXEND\tos_release\nMXBEGIN\tcpu_stat\nMXEND\tcpu_stat\nMXBEGIN\tloadavg\n0.10 0.20 0.30\nMXEND\tloadavg\nMXBEGIN\tmeminfo\nMemTotal: 1024 kB\nMemAvailable: 256 kB\nSwapTotal: 512 kB\nSwapFree: 128 kB\nMXEND\tmeminfo\nMXBEGIN\tdf\nFilesystem 1-blocks Used Available Capacity Mounted on\n//UNEXPORTED-source 100 40 60 40% /fixture mount\nMXDFSTATUS\t0\nMXEND\tdf\n".as_slice(),
                )?;
                session.exit_status_request(id, 0)?;
                session.eof(id)?;
                session.close(id)
            }
            data if data.starts_with(b"sh -c 'LC_ALL=C; export LC_ALL") => {
                // Fixed monitor command is recognized only to return a fully
                // synthetic sample. Never spawn a shell on the test server.
                session.channel_success(id)?;
                session.data(id, b"MXBEGIN\thost\nhostname\tfixture-monitor\nuptime\t12.5\nuname\tLinux 6.1 x86_64\nMXEND\thost\nMXBEGIN\tos_release\nPRETTY_NAME=\"Fixture Linux\"\nMXEND\tos_release\nMXBEGIN\tcpu_stat\ncpu 10 0 10 80\ncpu0 10 0 10 80\nMXEND\tcpu_stat\nMXBEGIN\tloadavg\n0.10 0.20 0.30 1/10 1\nMXEND\tloadavg\nMXBEGIN\tmeminfo\nMemTotal: 1024 kB\nMemAvailable: 512 kB\nMXEND\tmeminfo\n".as_slice())?;
                if data.windows(b"lscpu".len()).any(|w| w == b"lscpu") {
                    session.data(id, b"MXBEGIN	lscpu
Model name: Fixture CPU
Socket(s): 1
Core(s) per socket: 1
MXEND	lscpu
MXBEGIN	cpuinfo
MXEND	cpuinfo
MXBEGIN	cpu_freq
scaling_cur_freq	0	1500000
MXEND	cpu_freq
MXBEGIN	temp
45000
MXEND	temp
MXBEGIN	gpu
MXEND	gpu
MXBEGIN	df
Filesystem 1-blocks Used Available Capacity Mounted on
/dev/sda1 1000 100 800 12% /
MXEND	df
MXBEGIN	lsblk
NAME=\"sda\" TYPE=\"disk\" SIZE=\"1000\" MODEL=\"Fixture Disk\" TRAN=\"sata\"
MXEND	lsblk
MXBEGIN	diskstats
8 0 sda 1 0 10 3 1 0 20 5 0 10 5
MXEND	diskstats
MXBEGIN	net_route
MXEND	net_route
MXBEGIN	net_addr
MXEND	net_addr
MXBEGIN	net_sys
en0	2	up	1000
MXEND	net_sys
MXBEGIN	net_dev
Inter-| Receive | Transmit
 face |bytes packets errs drop fifo frame compressed multicast|bytes packets errs drop fifo colls carrier compressed
en0: 1000 0 0 0 0 0 0 0 2000 0 0 0 0 0 0 0
MXEND	net_dev
MXBEGIN	processes
100 1 fixture 12.3 2.5 64 S Wed Dec 30 12:34:56 2026 process name
MXEND	processes
".as_slice())?;
                }
                session.exit_status_request(id, 0)?;
                session.eof(id)?;
                session.close(id)
            }
            _ => {
                session.channel_failure(id)?;
                session.close(id)
            }
        }
    }

    async fn pty_request(
        &mut self,
        id: ChannelId,
        term: &str,
        cols: u32,
        rows: u32,
        _: u32,
        _: u32,
        _: &[(Pty, u32)],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.shell = Some(id);
        self.channels.remove(&id);
        assert_eq!(term, "xterm-256color");
        let _ = self.seen.send(Seen::Pty(cols, rows));
        if self.reject_pty {
            session.channel_failure(id)
        } else {
            if matches!(self.shell_reply, ShellReply::LegacyGbk) {
                // First lead byte arrives before the PTY acknowledgement.
                session.data(id, [0xc4].as_slice())?;
            }
            session.channel_success(id)
        }
    }

    async fn shell_request(
        &mut self,
        id: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        match self.shell_reply {
            ShellReply::Reject => return session.channel_failure(id),
            ShellReply::ImmediateClose => {
                session.channel_success(id)?;
                session.exit_status_request(id, 0)?;
                session.eof(id)?;
                return session.close(id);
            }
            ShellReply::Delayed => {
                let _ = self.seen.send(Seen::ShellRequested);
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            ShellReply::Normal | ShellReply::SearchFinalMarker => {}
            ShellReply::LegacyGbk => {
                // Same decoder must survive both acknowledgement phases.
                session.data(id, [0xe3].as_slice())?;
                session.channel_success(id)?;
                session.data(id, b"\x1b[31m".as_slice())?;
                session.data(id, [0xba].as_slice())?;
                session.extended_data(id, 1, [0xc3].as_slice())?;
                session.data(
                    id,
                    b"\x1b[0m\x1b]7;file:///legacy/%E9%9B%AA\x07\x1b[?2004h\x1b[6n".as_slice(),
                )?;
                return Ok(());
            }
        }
        if self.cwd_reports.is_some() {
            session.data(id, b"\x1b]7;file:///before-shell\x07".as_slice())?;
        }
        session.channel_success(id)?;
        if let Some(at_login) = self.cwd_reports {
            session.extended_data(id, 1, b"\x1b]7;file:///extended\x07".as_slice())?;
            if at_login && self.generation == 0 {
                session.data(
                    id,
                    b"\x1b]7;file://fixture/mnt/localhome/Snow%20".as_slice(),
                )?;
                session.data(id, b"%E9%9B%AA\x1b\\".as_slice())?;
            } else if at_login {
                session.data(id, b"\x1b]7;file:///reconnected\x07".as_slice())?;
            }
        }
        if self.generation == 0 {
            session.data(id, b"fixture $ \x1b[6".as_slice())?;
            if matches!(self.shell_reply, ShellReply::SearchFinalMarker) {
                session.data(id, b"n\x1b[?1h\r\nsearch-ready".as_slice())
            } else {
                session.data(id, b"n\x1b[?1h".as_slice())
            }
        } else {
            session.data(id, b"fresh   $ \x1b[6n".as_slice())
        }
    }

    async fn window_change_request(
        &mut self,
        id: ChannelId,
        cols: u32,
        rows: u32,
        _: u32,
        _: u32,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let _ = self.seen.send(Seen::Resize(cols, rows));
        session.data(id, b"\r\nresized".as_slice())
    }

    async fn data(
        &mut self,
        id: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if self.shell != Some(id) {
            return Ok(());
        }
        let _ = self.seen.send(Seen::Bytes(data.to_vec()));
        if data == b"enable-mouse" {
            session.data(id, b"\x1b[?1000;1006h\r\nMOUSE-READY".as_slice())?;
        }
        if data == b"enable-paste" {
            session.data(id, b"\x1b[?2004h\r\nPASTE-READY".as_slice())?;
        }
        if data == b"disable-paste" {
            session.data(id, b"\x1b[?2004l\r\nPASTE-OFF".as_slice())?;
        }
        if data == b"only-left" || data == b"only-right" {
            session.data(id, b"\r\n".as_slice())?;
            session.data(id, data.to_vec())?;
        }
        if data == b"old-frame" {
            session.data(id, b"\r\nold-frame".as_slice())?;
        }
        if data == b"report-directory" && self.cwd_reports.is_some() {
            session.data(id, b"\x1b]7;file:///later\x07".as_slice())?;
        }
        if matches!(self.shell_reply, ShellReply::LegacyGbk) {
            if data == b"log-gbk" {
                session.data(id, b"\r\n\x1b[32m\xd6".as_slice())?;
                session.extended_data(id, 1, b"\xd0\xce\xc4".as_slice())?;
                session.data(id, b"\x1b[0m\x1b[6n".as_slice())?;
            }
            if data == b"truncate-output" {
                session.data(id, [0xc4].as_slice())?;
                session.eof(id)?;
                return session.close(id);
            }
            if data == b"malformed-output" {
                session.data(id, b"BAD-MARK\x81 ".as_slice())?;
                session.eof(id)?;
                return session.close(id);
            }
        }
        if data == b"exit\r" {
            session.data(id, b"\r\nbye".as_slice())?;
            session.exit_status_request(id, 0)?;
            session.eof(id)?;
            session.close(id)?;
        }
        Ok(())
    }
}

struct Fixture {
    channel_count: Arc<std::sync::atomic::AtomicUsize>,
    _tmp: tempfile::TempDir,
    target: Target,
    events: mpsc::UnboundedReceiver<Seen>,
    task: JoinHandle<()>,
    remote: Arc<files::Remote>,
}

impl Fixture {
    async fn new(reject_pty: bool) -> Self {
        Self::with_attempts(reject_pty, 1, false).await
    }

    async fn with_attempts(reject_pty: bool, attempts: usize, rotate_host_key: bool) -> Self {
        Self::with_key(reject_pty, attempts, rotate_host_key, None).await
    }

    async fn with_key(
        reject_pty: bool,
        attempts: usize,
        rotate_host_key: bool,
        passphrase: Option<&str>,
    ) -> Self {
        Self::with_auth(reject_pty, attempts, rotate_host_key, passphrase, None).await
    }

    async fn with_password(attempts: usize, rotate_host_key: bool, reply: PasswordReply) -> Self {
        Self::with_auth(false, attempts, rotate_host_key, None, Some(reply)).await
    }

    fn identity(&self) -> &std::path::Path {
        match &self.target.auth {
            TargetAuth::PrivateKey(path) => path,
            TargetAuth::Password => panic!("key fixture required"),
        }
    }

    async fn with_auth(
        reject_pty: bool,
        attempts: usize,
        rotate_host_key: bool,
        passphrase: Option<&str>,
        password_reply: Option<PasswordReply>,
    ) -> Self {
        Self::start(
            reject_pty,
            attempts,
            rotate_host_key,
            passphrase,
            password_reply,
            None,
        )
        .await
    }

    async fn start(
        reject_pty: bool,
        attempts: usize,
        rotate_host_key: bool,
        passphrase: Option<&str>,
        password_reply: Option<PasswordReply>,
        cwd_reports: Option<bool>,
    ) -> Self {
        Self::start_with_shell(
            reject_pty,
            attempts,
            rotate_host_key,
            passphrase,
            password_reply,
            cwd_reports,
            ShellReply::Normal,
        )
        .await
    }

    async fn start_with_shell(
        reject_pty: bool,
        attempts: usize,
        rotate_host_key: bool,
        passphrase: Option<&str>,
        password_reply: Option<PasswordReply>,
        cwd_reports: Option<bool>,
        shell_reply: ShellReply,
    ) -> Self {
        Self::start_with_identity(
            reject_pty,
            attempts,
            rotate_host_key,
            passphrase,
            password_reply,
            cwd_reports,
            shell_reply,
            None,
        )
        .await
    }

    async fn with_ppk(
        attempts: usize,
        rotate_host_key: bool,
        encoded: &str,
        public_example: &str,
    ) -> Self {
        Self::start_with_identity(
            false,
            attempts,
            rotate_host_key,
            None,
            None,
            None,
            ShellReply::Normal,
            Some((encoded, public_example)),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_with_identity(
        reject_pty: bool,
        attempts: usize,
        rotate_host_key: bool,
        passphrase: Option<&str>,
        password_reply: Option<PasswordReply>,
        cwd_reports: Option<bool>,
        shell_reply: ShellReply,
        ppk: Option<(&str, &str)>,
    ) -> Self {
        let host_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let user_key = if let Some((_, public_example)) = ppk {
            PrivateKey::from_ppk(public_example, None).unwrap()
        } else {
            PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap()
        };
        let tmp = tempfile::tempdir().unwrap();
        let identity = tmp.path().join("test-key");
        if let Some((encoded, _)) = ppk {
            std::fs::write(&identity, encoded).unwrap();
        } else if let Some(phrase) = passphrase {
            user_key
                .encrypt(&mut rand::rng(), phrase)
                .unwrap()
                .write_openssh_file(&identity, LineEnding::LF)
                .unwrap();
        } else {
            user_key
                .write_openssh_file(&identity, LineEnding::LF)
                .unwrap();
        }
        let mut user_key = user_key.public_key().clone();
        // SSH wire public keys carry only key data, never the source comment.
        user_key.set_comment("");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = Target {
            address: listener.local_addr().unwrap().to_string(),
            user: "fixture".into(),
            auth: if password_reply.is_some() {
                TargetAuth::Password
            } else {
                TargetAuth::PrivateKey(identity)
            },
            host_key: host_key.public_key().fingerprint(HashAlg::Sha256),
            proxy: None,
        };
        let mut cfg = server::Config::default();
        cfg.keys = vec![host_key];
        let cfg = Arc::new(cfg);
        let (seen, events) = mpsc::unbounded_channel();
        let remote = Arc::new(files::Remote::default());
        let channel_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let server_channel_count = channel_count.clone();
        let server_remote = remote.clone();
        let task = tokio::spawn(async move {
            for generation in 0..attempts {
                let (stream, _) = listener.accept().await.unwrap();
                let session_cfg = if generation > 0 && rotate_host_key {
                    let mut config = server::Config::default();
                    config.keys =
                        vec![PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap()];
                    Arc::new(config)
                } else {
                    cfg.clone()
                };
                if let Ok(session) = server::run_stream(
                    session_cfg,
                    stream,
                    Peer {
                        channel_count: server_channel_count.clone(),
                        user_key: user_key.clone(),
                        password_reply,
                        cwd_reports,
                        seen: seen.clone(),
                        reject_pty,
                        shell_reply,
                        generation,
                        channels: HashMap::new(),
                        shell: None,
                        remote: server_remote.clone(),
                    },
                )
                .await
                {
                    let _ = session.await;
                }
                let _ = seen.send(Seen::Closed);
            }
        });
        Self {
            channel_count,
            _tmp: tmp,
            target,
            events,
            task,
            remote,
        }
    }

    async fn done_with_all_events_drained(mut self) {
        timeout(Duration::from_secs(5), &mut self.task)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            self.events.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        ));
    }

    async fn event(&mut self) -> Seen {
        timeout(Duration::from_secs(5), self.events.recv())
            .await
            .unwrap()
            .unwrap()
    }

    async fn done(mut self) {
        assert_eq!(self.event().await, Seen::Closed);
        (&mut self.task).await.unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn wait_status(conn: &mut Connection, done: impl Fn(&Status) -> bool) -> Status {
    timeout(Duration::from_secs(5), async {
        loop {
            if let Some(value) = conn.take_status()
                && done(&value)
            {
                return value;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn cwd_is_connection_scoped_and_only_initial_before_user_input() {
    let (left, right) = tokio::join!(
        Fixture::start(false, 2, false, None, None, Some(true)),
        Fixture::start(false, 1, false, None, None, Some(false)),
    );
    let viewport = Viewport::new(80, 24);
    let mut a = Connection::start(left.target.clone(), viewport).unwrap();
    let mut b = Connection::start(right.target.clone(), viewport).unwrap();
    for conn in [&mut a, &mut b] {
        assert_eq!(
            wait_status(conn, |s| *s != Status::Connecting).await,
            Status::Connected
        );
    }
    timeout(Duration::from_secs(5), async {
        while a.reported_directories().latest.is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let start = "/mnt/localhome/Snow 雪";
    assert_eq!(a.reported_directories().initial.as_deref(), Some(start));
    assert_eq!(a.reported_directories().latest.as_deref(), Some(start));
    for conn in [&a, &b] {
        conn.input(Input::Bytes(b"report-directory".to_vec()))
            .unwrap();
        timeout(Duration::from_secs(5), async {
            loop {
                if conn.reported_directories().latest.as_deref() == Some("/later") {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }
    assert_eq!(a.reported_directories().initial.as_deref(), Some(start));
    assert!(b.reported_directories().initial.is_none());
    drop(a);
    let mut a = Connection::start(left.target.clone(), viewport).unwrap();
    assert_eq!(
        wait_status(&mut a, |s| *s != Status::Connecting).await,
        Status::Connected
    );
    timeout(Duration::from_secs(5), async {
        while a.reported_directories().initial.is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        a.reported_directories().latest.as_deref(),
        Some("/reconnected")
    );
    assert_eq!(b.reported_directories().latest.as_deref(), Some("/later"));
}

#[tokio::test]
async fn pty_keys_query_resize_exit_and_final_output() {
    let mut fixture = Fixture::new(false).await;
    let mut conn = Connection::start(fixture.target.clone(), Viewport::new(80, 24)).unwrap();
    assert_eq!(fixture.event().await, Seen::Auth);
    assert_eq!(fixture.event().await, Seen::Pty(80, 24));
    assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
    assert_eq!(
        wait_status(&mut conn, |s| *s != Status::Connecting).await,
        Status::Connected
    );
    let history = timeout(Duration::from_secs(2), conn.request_history().unwrap())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(history.find_literal("fixture $", 10).len(), 1);
    conn.input(Input::Cursor(b'A')).unwrap();
    assert_eq!(fixture.event().await, Seen::Bytes(b"\x1bOA".to_vec()));
    conn.resize(Viewport::new(91, 31));
    assert_eq!(fixture.event().await, Seen::Resize(91, 31));
    conn.input(Input::Bytes(b"exit\r".to_vec())).unwrap();
    assert_eq!(fixture.event().await, Seen::Bytes(b"exit\r".to_vec()));
    // 窗口轮询可能与工作线程给出最终画面和关闭状态交错。
    fixture.done().await;
    let frame = timeout(Duration::from_secs(5), async {
        let mut latest = None;
        loop {
            let (status, frame) = conn.take_update();
            latest = frame.or(latest);
            match status {
                Some(Status::Closed(Some(0))) => break latest.expect("断开前必须取得最终画面"),
                Some(Status::Failed(error)) => panic!("SSH 未正常退出：{error}"),
                _ => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(frame.rows.len(), 31);
    assert_eq!(frame.rows[0].iter().map(|r| r.columns).sum::<usize>(), 91);
    for marker in ["fixture", "resized", "bye"] {
        assert!(frame.rows.iter().flatten().any(|r| r.text.contains(marker)));
    }
}

#[tokio::test]
async fn actual_live_search_navigation_is_local_and_exact_owner() {
    use terminal_runtime::search::SearchQuery;
    let mut fixture = Fixture::start_with_shell(
        false,
        1,
        false,
        None,
        None,
        None,
        ShellReply::SearchFinalMarker,
    )
    .await;
    let mut pane = PaneSession::new(fixture.target.clone());
    let size = Viewport::new(80, 24);
    wait_pane(&mut pane, size, |p| {
        // The second fragment also updates the grid revision. A DSR reply
        // can reach the peer before this pane observes the final frame.
        p.status() == &PaneStatus::Connected
            && has_marker(p, "fixture $")
            && has_marker(p, "search-ready")
    })
    .await;
    assert_eq!(fixture.event().await, Seen::Auth);
    assert_eq!(fixture.event().await, Seen::Pty(80, 24));
    assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
    let generation = pane.generation();
    let stamp = pane.frame().grid_stamp().unwrap();
    let query = SearchQuery::new("fixture $", true).unwrap();
    assert!(
        pane.request_search(generation + 1, stamp, query.clone())
            .is_err()
    );
    let mut search = pane.request_search(generation, stamp, query).unwrap();
    let plan = timeout(Duration::from_secs(3), async {
        loop {
            if let Some(result) = search.poll() {
                break result.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(plan.count(), 1);
    let mut nav = pane.request_search_navigation(generation, plan, 0).unwrap();
    let receipt = timeout(Duration::from_secs(3), async {
        loop {
            if let Some(result) = nav.poll() {
                break result.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(receipt.stamp, stamp);
    pane.poll(Some(size));
    assert_eq!(pane.frame().grid_stamp(), Some(stamp));
    assert!(pane.request_select_all(generation + 1, stamp).is_err());
    let mut select_all = pane.request_select_all(generation, stamp).unwrap();
    let selected = timeout(Duration::from_secs(3), async {
        loop {
            if let Some(result) = select_all.poll() {
                break result.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(selected.stamp(), stamp);
    assert_eq!(
        selected.completeness(),
        terminal_runtime::CopyCompleteness::Complete
    );
    assert!(selected.as_str().contains("fixture $"));
    assert!(selected.as_str().contains("search-ready"));
    assert!(pane.request_verify_copy(generation + 1, &selected).is_err());
    let mut verify = pane.request_verify_copy(generation, &selected).unwrap();
    let receipt = timeout(Duration::from_secs(3), async {
        loop {
            if let Some(result) = verify.poll() {
                break result.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(receipt.stamp(), stamp);
    assert!(
        timeout(Duration::from_millis(80), fixture.events.recv())
            .await
            .is_err()
    );
    drop(pane);
    fixture.done().await;
}

fn advanced_options(connect_ms: u32, auth_ms: u32) -> session_core::ssh_advanced::AdvancedOptions {
    session_core::ssh_advanced::AdvancedOptions::new(
        connect_ms,
        auth_ms,
        5000,
        session_core::terminal_encoding::TerminalEncoding::Utf8,
    )
    .unwrap()
}

#[tokio::test]
async fn advanced_direct_success_uses_existing_exact_pin_pty_input_and_close() {
    let mut fixture = Fixture::new(false).await;
    let mut connection = Connection::start_direct_advanced(
        fixture.target.clone(),
        Viewport::new(80, 24),
        session_core::AttemptInputs::new(),
        advanced_options(4000, 4000),
    )
    .unwrap();
    assert_eq!(fixture.event().await, Seen::Auth);
    assert_eq!(fixture.event().await, Seen::Pty(80, 24));
    assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
    assert_eq!(
        wait_status(&mut connection, |s| *s != Status::Connecting).await,
        Status::Connected
    );
    connection.input(Input::Bytes(b"exit\r".to_vec())).unwrap();
    assert_eq!(fixture.event().await, Seen::Bytes(b"exit\r".to_vec()));
    fixture.done().await;
}

fn gbk_options() -> session_core::ssh_advanced::AdvancedOptions {
    session_core::ssh_advanced::AdvancedOptions::new(
        4000,
        4000,
        5000,
        session_core::terminal_encoding::TerminalEncoding::Gbk,
    )
    .unwrap()
}

async fn legacy_frame(connection: &mut Connection) -> Arc<terminal_runtime::Frame> {
    timeout(Duration::from_secs(5), async {
        loop {
            if let Some(frame) = connection.take_update().1
                && frame
                    .rows
                    .iter()
                    .flatten()
                    .map(|run| run.text.as_str())
                    .collect::<String>()
                    .contains("你好")
            {
                return frame;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap()
}

async fn legacy_notice(connection: &mut Connection, expected: PasteError) {
    timeout(Duration::from_secs(5), async {
        loop {
            if let Some(notice) = connection.take_notice() {
                assert_eq!(notice, expected);
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn advanced_direct_gbk_exact_packets_typed_wire_and_eof_no_replay() {
    use session_core::terminal_encoding::TerminalText;
    let mut fixture =
        Fixture::start_with_shell(false, 3, false, None, None, None, ShellReply::LegacyGbk).await;
    for end in ["truncate-output", "malformed-output", "exit\r"] {
        let mut connection = Connection::start_direct_advanced(
            fixture.target.clone(),
            Viewport::new(80, 24),
            session_core::AttemptInputs::new(),
            gbk_options(),
        )
        .unwrap();
        assert_eq!(fixture.event().await, Seen::Auth);
        assert_eq!(fixture.event().await, Seen::Pty(80, 24));
        // DSR response is raw ASCII; two decoded wide characters occupy four cells.
        assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;5R".to_vec()));
        assert_eq!(
            wait_status(&mut connection, |s| *s != Status::Connecting).await,
            Status::Connected
        );
        let frame = legacy_frame(&mut connection).await;
        assert_eq!(
            connection.reported_directories().latest.as_deref(),
            Some("/legacy/雪")
        );
        assert!(
            frame
                .rows
                .iter()
                .flatten()
                .any(|r| r.text.contains('好') && r.foreground.is_some())
        );

        if end == "truncate-output" {
            connection
                .input(Input::Text(TerminalText::new("你好".into()).unwrap()))
                .unwrap();
            assert_eq!(
                fixture.event().await,
                Seen::Bytes(vec![0xc4, 0xe3, 0xba, 0xc3])
            );
            connection.input(Input::Bytes(vec![3])).unwrap();
            assert_eq!(fixture.event().await, Seen::Bytes(vec![3]));
            connection
                .input(Input::Paste(Paste::new("你好\n".into()).unwrap().unwrap()))
                .unwrap();
            assert_eq!(
                fixture.event().await,
                Seen::Bytes(b"\x1b[200~\xc4\xe3\xba\xc3\n\x1b[201~".to_vec())
            );
            connection
                .input(Input::Text(TerminalText::new("🙂".into()).unwrap()))
                .unwrap();
            legacy_notice(&mut connection, PasteError::EncodingText).await;
            connection
                .input(Input::Paste(Paste::new("🙂".into()).unwrap().unwrap()))
                .unwrap();
            legacy_notice(&mut connection, PasteError::EncodingText).await;
            connection.input(Input::Bytes(vec![0xc4, 0xe3])).unwrap();
            legacy_notice(&mut connection, PasteError::LegacyRawBytes).await;
            connection
                .input(Input::Paste(
                    Paste::path_token("'/fixture/path'".into())
                        .unwrap()
                        .unwrap(),
                ))
                .unwrap();
            legacy_notice(&mut connection, PasteError::LegacyPathUnsupported).await;
            assert!(
                timeout(Duration::from_millis(100), fixture.events.recv())
                    .await
                    .is_err()
            );
        }
        connection
            .input(Input::Bytes(end.as_bytes().to_vec()))
            .unwrap();
        assert_eq!(fixture.event().await, Seen::Bytes(end.as_bytes().to_vec()));
        let status = wait_status(&mut connection, |s| {
            matches!(s, Status::Closed(_) | Status::Failed(_))
        })
        .await;
        match end {
            "truncate-output" => assert!(
                matches!(status, Status::Failed(s) if s.contains("EOF") && !s.contains('�'))
            ),
            "malformed-output" => {
                assert!(matches!(status, Status::Failed(s) if s.contains("严格解码")));
                let last = connection.take_update().1.unwrap();
                let text = last
                    .rows
                    .iter()
                    .flatten()
                    .map(|r| r.text.as_str())
                    .collect::<String>();
                assert!(!text.contains("BAD-MARK"));
            }
            _ => assert_eq!(status, Status::Closed(Some(0))),
        }
        assert_eq!(fixture.event().await, Seen::Closed);
    }
    fixture.done_with_all_events_drained().await;
}

fn saved_advanced_fixture(
    fixture: &Fixture,
) -> (
    tempfile::TempDir,
    session_core::profiles::ProfileStore,
    session_core::profiles::SavedProfile,
) {
    use session_core::profiles::{Profile, ProfileAuth, ProfileStore};
    let tmp = tempfile::tempdir().unwrap();
    let mut store = ProfileStore::at(tmp.path().join("profiles.json")).unwrap();
    let (auth, identity) = match &fixture.target.auth {
        TargetAuth::PrivateKey(path) => (ProfileAuth::PrivateKey, Some(path.clone())),
        TargetAuth::Password => (ProfileAuth::Password, None),
    };
    let id = store
        .insert_with_id(Profile {
            label: "saved advanced fixture".into(),
            address: fixture.target.address.clone(),
            user: fixture.target.user.clone(),
            auth,
            identity,
            host_key: fixture.target.host_key.to_string(),
            proxy: None,
            jump_profile_id: None,
            vault_password_ref: None,
            advanced: Some(Box::new(gbk_options())),
            initial_dir: None,
        })
        .unwrap();
    let row = store.get_by_id(&id).unwrap().clone();
    (tmp, store, row)
}

#[tokio::test]
async fn mixed_saved_pair_independent_explicit_measured_direct_admission() {
    use session_core::{
        AttemptInputs,
        profiles::{Profile, ProfileAuth},
        terminal_encoding::TerminalText,
    };
    let mut legacy = Fixture::new(false).await;
    let mut advanced =
        Fixture::start_with_shell(false, 1, false, None, None, None, ShellReply::LegacyGbk).await;
    let (_tmp, mut store, row_b) = saved_advanced_fixture(&advanced);
    let id = store
        .insert_with_id(Profile {
            label: "ordinary peer".into(),
            address: legacy.target.address.clone(),
            user: legacy.target.user.clone(),
            auth: ProfileAuth::PrivateKey,
            identity: Some(legacy.identity().to_owned()),
            host_key: legacy.target.host_key.to_string(),
            proxy: None,
            jump_profile_id: None,
            vault_password_ref: None,
            advanced: None,
            initial_dir: None,
        })
        .unwrap();
    let row_a = store.get_by_id(&id).unwrap().clone();
    let plan = store.review_mixed_saved_layout(&[row_a, row_b]).unwrap();
    let mut slots = plan.into_slots().into_iter();
    let mut a = PaneSession::new_parked_mixed_saved(slots.next().unwrap()).unwrap();
    let mut b = PaneSession::new_parked_mixed_saved(slots.next().unwrap()).unwrap();
    let size_a = Viewport::new(80, 24);
    let size_b = Viewport::new(90, 26);
    assert!(!a.poll(Some(size_a)) && !b.poll(Some(size_b)));
    let a_id = a.mixed_saved_review_id().unwrap();
    let b_id = b.mixed_saved_review_id().unwrap();
    let a_review = a
        .begin_mixed_saved_review(0, a_id, &store, Some(size_a))
        .unwrap();
    assert!(!b.admit_mixed_saved(0, a_review, &store, Some(size_b), AttemptInputs::new()));
    assert!(a.admit_mixed_saved(0, a_review, &store, Some(size_a), AttemptInputs::new()));
    assert_eq!(legacy.event().await, Seen::Auth);
    assert_eq!(legacy.event().await, Seen::Pty(80, 24));
    assert_eq!(legacy.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
    wait_pane(&mut a, size_a, |p| p.status() == &PaneStatus::Connected).await;
    assert_eq!(a.generation(), 1);
    assert!(!b.poll(Some(size_b)));
    assert_eq!(b.generation(), 0);
    assert!(
        timeout(Duration::from_millis(100), advanced.events.recv())
            .await
            .is_err()
    );
    let b_review = b
        .begin_mixed_saved_review(0, b_id, &store, Some(size_b))
        .unwrap();
    assert!(b.admit_mixed_saved(0, b_review, &store, Some(size_b), AttemptInputs::new()));
    assert_eq!(advanced.event().await, Seen::Auth);
    assert_eq!(advanced.event().await, Seen::Pty(90, 26));
    assert_eq!(advanced.event().await, Seen::Bytes(b"\x1b[1;5R".to_vec()));
    wait_pane(&mut b, size_b, |p| p.status() == &PaneStatus::Connected).await;
    assert_eq!(b.generation(), 1);
    assert!(b.input(Input::Text(TerminalText::new("你好".into()).unwrap())));
    assert_eq!(
        advanced.event().await,
        Seen::Bytes(b"\xc4\xe3\xba\xc3".to_vec())
    );
    assert!(a.input(Input::Bytes(b"ordinary".to_vec())));
    assert_eq!(legacy.event().await, Seen::Bytes(b"ordinary".to_vec()));
    assert!(a.input(Input::Bytes(b"exit\r".to_vec())));
    assert_eq!(legacy.event().await, Seen::Bytes(b"exit\r".to_vec()));
    wait_pane(&mut a, size_a, |p| {
        matches!(p.status(), PaneStatus::Closed(_))
    })
    .await;
    assert_eq!(legacy.event().await, Seen::Closed);
    assert_eq!(b.status(), &PaneStatus::Connected);
    assert!(b.input(Input::Bytes(b"exit\r".to_vec())));
    assert_eq!(advanced.event().await, Seen::Bytes(b"exit\r".to_vec()));
    wait_pane(&mut b, size_b, |p| {
        matches!(p.status(), PaneStatus::Closed(_))
    })
    .await;
    assert_eq!(advanced.event().await, Seen::Closed);
    legacy.done_with_all_events_drained().await;
    advanced.done_with_all_events_drained().await;
}

#[tokio::test]
async fn saved_advanced_pane_exact_layout_raw_log_gbk_and_reconnect() {
    use session_core::{
        session_log::{DEFAULT_LOG_BYTES, Format, PreparedDestination, State},
        terminal_encoding::TerminalText,
    };
    let size = Viewport::new(80, 24);
    let mut fixture =
        Fixture::start_with_shell(false, 2, false, None, None, None, ShellReply::LegacyGbk).await;
    let (tmp, mut store, row) = saved_advanced_fixture(&fixture);
    let reviewed = || store.review_saved_advanced(&row).unwrap();
    let mut hidden = PaneSession::new_parked_saved_advanced(reviewed());
    let other = hidden.saved_advanced_review_id().unwrap();
    assert!(hidden.is_ssh() && !hidden.is_default_local());
    assert!(!hidden.poll(Some(size)) && !hidden.reconnect());
    assert!(!hidden.admit_saved_advanced(1, other, &store, Some(size)));
    assert!(hidden.pending_saved_advanced());
    assert!(!hidden.admit_saved_advanced(0, other, &store, None));
    assert!(!hidden.admit_saved_advanced(0, other, &store, Some(size)));
    let mut cancelled = PaneSession::new_parked_saved_advanced(reviewed());
    let cancelled_id = cancelled.saved_advanced_review_id().unwrap();
    assert!(cancelled.disconnect());
    assert!(!cancelled.admit_saved_advanced(0, cancelled_id, &store, Some(size)));
    let mut stale = PaneSession::new_parked_saved_advanced(reviewed());
    let mut edited = row.profile.clone();
    edited.label = "temporary change".into();
    store.save(&row, edited).unwrap();
    let changed = store.get_by_id(&row.id).unwrap().clone();
    store.save(&changed, row.profile.clone()).unwrap(); // exact-row ABA, persisted review revision changes
    let stale_id = stale.saved_advanced_review_id().unwrap();
    assert!(!stale.admit_saved_advanced(0, stale_id, &store, Some(size)));
    assert!(matches!(stale.status(), PaneStatus::Failed(_)));
    assert!(
        timeout(Duration::from_millis(100), fixture.events.recv())
            .await
            .is_err()
    );

    let reviewed = || store.review_saved_advanced(&row).unwrap();
    let mut pane = PaneSession::new_parked_saved_advanced(reviewed());
    let owner_id = pane.saved_advanced_review_id().unwrap();
    assert!(pane.bind_output_log_pane(12901));
    assert!(!pane.admit_saved_advanced(0, other, &store, Some(size)));
    assert!(pane.pending_saved_advanced());
    assert!(pane.admit_saved_advanced(0, owner_id, &store, Some(size)));
    assert_eq!(fixture.event().await, Seen::Auth);
    assert_eq!(fixture.event().await, Seen::Pty(80, 24));
    assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;5R".to_vec()));
    let has = |p: &PaneSession, marker: &str| {
        p.frame()
            .rows
            .iter()
            .flatten()
            .map(|r| r.text.as_str())
            .collect::<String>()
            .contains(marker)
    };
    wait_pane(&mut pane, size, |p| {
        p.status() == &PaneStatus::Connected && has(p, "你好")
    })
    .await;
    assert_eq!(pane.generation(), 1);
    // New-tab review from this exact saved row does not clone an admitted
    // worker or its credentials, and cannot consume the source's nonce.
    let mut second = PaneSession::new_parked_saved_advanced(reviewed());
    let second_id = second.saved_advanced_review_id().unwrap();
    assert_ne!(owner_id, second_id);
    assert!(second.saved_advanced_profile() == Some(&row));
    assert_eq!(second.generation(), 0);
    assert!(!second.poll(Some(size)));
    assert!(!second.admit_saved_advanced(0, owner_id, &store, Some(size)));
    assert!(second.pending_saved_advanced());
    assert!(second.cancel_pending_saved_advanced());
    assert!(!second.admit_saved_advanced(0, second_id, &store, Some(size)));
    assert_eq!(pane.generation(), 1);
    assert_eq!(pane.status(), &PaneStatus::Connected);
    assert!(
        timeout(Duration::from_millis(100), fixture.events.recv())
            .await
            .is_err()
    );
    assert!(!pane.reviewed_input_ready(1));
    assert_eq!(
        pane.queue_ssh_command(
            1,
            &session_core::multi_exec::CommandText::new("fixture", false).unwrap()
        ),
        session_core::multi_exec::QueueReceipt::NotConnected
    );
    assert!(!pane.reconnect());
    let owner = pane.output_log_owner().unwrap();
    #[cfg(unix)]
    let path = tmp.path().canonicalize().unwrap().join("gbk-wire.log");
    #[cfg(not(unix))]
    let path = tmp.path().join("gbk-wire.log");
    assert_eq!(pane.output_log_format(), Format::RawBytes);
    assert!(
        pane.start_output_log(
            PreparedDestination::prepare(path.clone())
                .unwrap()
                .review(owner, true, DEFAULT_LOG_BYTES)
                .unwrap()
        )
        .is_err()
    );
    assert!(!path.exists());
    let ticket = pane
        .start_output_log(
            PreparedDestination::prepare(path.clone())
                .unwrap()
                .review_with_format(owner, true, DEFAULT_LOG_BYTES, Format::RawBytes)
                .unwrap(),
        )
        .unwrap();
    wait_pane(&mut pane, size, |p| {
        p.output_log_status()
            .is_some_and(|s| s.state == State::Recording)
    })
    .await;
    assert!(pane.input(Input::Text(TerminalText::new("你好".into()).unwrap())));
    assert_eq!(
        fixture.event().await,
        Seen::Bytes(b"\xc4\xe3\xba\xc3".to_vec())
    );
    assert!(pane.input(Input::Text(TerminalText::new("🙂".into()).unwrap())));
    timeout(Duration::from_secs(4), async {
        loop {
            pane.poll(Some(size));
            if let Some(notice) = pane.take_notice() {
                assert_eq!(notice, PasteError::EncodingText);
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        timeout(Duration::from_millis(100), fixture.events.recv())
            .await
            .is_err()
    );
    assert!(pane.input(Input::Bytes(b"log-gbk".to_vec())));
    assert_eq!(fixture.event().await, Seen::Bytes(b"log-gbk".to_vec()));
    assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[2;5R".to_vec()));
    wait_pane(&mut pane, size, |p| has(p, "中文")).await;
    pane.stop_output_log(ticket).unwrap();
    wait_pane(&mut pane, size, |p| {
        p.output_log_status().is_some_and(|s| !s.state.active())
    })
    .await;
    let expected = b"\r\n\x1b[32m\xd6\xd0\xce\xc4\x1b[0m\x1b[6n";
    assert_eq!(std::fs::read(&path).unwrap(), expected);
    assert_eq!(
        pane.output_log_status().unwrap().bytes_written,
        expected.len() as u64
    );
    pane.clear_output_log(ticket).unwrap();
    assert!(pane.input(Input::Bytes(b"exit\r".to_vec())));
    assert_eq!(fixture.event().await, Seen::Bytes(b"exit\r".to_vec()));
    wait_pane(&mut pane, size, |p| {
        matches!(p.status(), PaneStatus::Closed(_))
    })
    .await;
    assert_eq!(fixture.event().await, Seen::Closed);
    assert!(!pane.may_reconnect() && !pane.reconnect());
    assert!(!pane.reconnect_saved_advanced(0, owner_id, &store, reviewed(), Some(size)));
    assert!(!pane.reconnect_saved_advanced(1, owner_id, &store, reviewed(), None));
    assert!(pane.reconnect_saved_advanced(1, owner_id, &store, reviewed(), Some(size)));
    assert_eq!(fixture.event().await, Seen::Auth);
    assert_eq!(fixture.event().await, Seen::Pty(80, 24));
    assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;5R".to_vec()));
    wait_pane(&mut pane, size, |p| {
        p.status() == &PaneStatus::Connected && has(p, "你好")
    })
    .await;
    assert_eq!(pane.generation(), 2);
    assert_eq!(pane.output_log_owner().unwrap().generation, 2);
    assert!(pane.output_log_status().is_none());
    assert!(pane.input(Input::Bytes(b"exit\r".to_vec())));
    assert_eq!(fixture.event().await, Seen::Bytes(b"exit\r".to_vec()));
    wait_pane(&mut pane, size, |p| {
        matches!(p.status(), PaneStatus::Closed(_))
    })
    .await;
    assert_eq!(fixture.event().await, Seen::Closed);
    fixture.done_with_all_events_drained().await;
}

#[tokio::test]
async fn saved_advanced_pane_password_retry_fresh_review_and_layout() {
    let size = Viewport::new(80, 24);
    let mut fixture = Fixture::start_with_shell(
        false,
        3,
        false,
        None,
        Some(PasswordReply::Password),
        None,
        ShellReply::LegacyGbk,
    )
    .await;
    let (_tmp, mut store, row) = saved_advanced_fixture(&fixture);
    let mut pane =
        PaneSession::new_parked_saved_advanced(store.review_saved_advanced(&row).unwrap());
    let owner_id = pane.saved_advanced_review_id().unwrap();
    assert!(pane.admit_saved_advanced(0, owner_id, &store, Some(size)));
    password_prompt(&mut pane).await;
    assert_eq!(fixture.event().await, Seen::Closed);
    let generation = pane.generation();
    assert!(!pane.retry_with_password(generation, password(PASSWORD_SENTINEL)));
    assert!(!pane.retry_saved_advanced(
        generation,
        owner_id,
        &store,
        store.review_saved_advanced(&row).unwrap(),
        None,
        session_core::AttemptInputs::new().with_password(password(PASSWORD_SENTINEL))
    ));
    assert_eq!(pane.status(), &PaneStatus::PasswordRequired);
    let stale = store.review_saved_advanced(&row).unwrap();
    let mut changed = row.profile.clone();
    changed.label = "changed".into();
    store.save(&row, changed).unwrap();
    let after = store.get_by_id(&row.id).unwrap().clone();
    store.save(&after, row.profile.clone()).unwrap();
    assert!(!pane.retry_saved_advanced(
        generation,
        owner_id,
        &store,
        stale,
        Some(size),
        session_core::AttemptInputs::new().with_password(password(PASSWORD_SENTINEL))
    ));
    assert!(matches!(pane.status(), PaneStatus::Failed(_)));
    assert!(
        timeout(Duration::from_millis(100), fixture.events.recv())
            .await
            .is_err()
    );
    // Stale prompt fails closed; no secret or automatic retry. A completely
    // fresh explicit pane review must acquire the password again.
    drop(pane);
    let mut pane =
        PaneSession::new_parked_saved_advanced(store.review_saved_advanced(&row).unwrap());
    let owner_id = pane.saved_advanced_review_id().unwrap();
    assert!(pane.admit_saved_advanced(0, owner_id, &store, Some(size)));
    password_prompt(&mut pane).await;
    assert_eq!(fixture.event().await, Seen::Closed);
    assert!(pane.retry_saved_advanced(
        pane.generation(),
        owner_id,
        &store,
        store.review_saved_advanced(&row).unwrap(),
        Some(size),
        session_core::AttemptInputs::new().with_password(password(PASSWORD_SENTINEL))
    ));
    assert_eq!(fixture.event().await, Seen::PasswordAttempt);
    assert_eq!(fixture.event().await, Seen::Pty(80, 24));
    assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;5R".to_vec()));
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Connected).await;
    assert_eq!(pane.generation(), 2);
    assert!(pane.input(Input::Bytes(b"exit\r".to_vec())));
    assert_eq!(fixture.event().await, Seen::Bytes(b"exit\r".to_vec()));
    wait_pane(&mut pane, size, |p| {
        matches!(p.status(), PaneStatus::Closed(_))
    })
    .await;
    assert_eq!(fixture.event().await, Seen::Closed);
    fixture.done_with_all_events_drained().await;
}

#[tokio::test]
async fn advanced_direct_connect_timeout_stops_stalled_handshake_before_auth() {
    use tokio::io::AsyncReadExt;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let target = Target {
        address: listener.local_addr().unwrap().to_string(),
        user: "fixture".into(),
        auth: TargetAuth::PrivateKey(tmp.path().join("absent-key")),
        host_key: PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
            .unwrap()
            .public_key()
            .fingerprint(HashAlg::Sha256),
        proxy: None,
    };
    let mut connection = Connection::start_direct_advanced(
        target,
        Viewport::new(80, 24),
        session_core::AttemptInputs::new(),
        advanced_options(1000, 4000),
    )
    .unwrap();
    let (mut stalled, _) = timeout(Duration::from_secs(2), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let status = wait_status(&mut connection, |s| *s != Status::Connecting).await;
    assert!(
        matches!(status,Status::Failed(message) if message.contains("连接或握手超时") && message.contains("未启动认证"))
    );
    // An actual loopback socket, never an external service. Only client
    // banner may have reached it; the transport thread drops its runtime.
    let mut received = Vec::new();
    let closed = timeout(Duration::from_secs(3), stalled.read_to_end(&mut received))
        .await
        .unwrap();
    assert!(
        closed.is_ok()
            || closed.as_ref().is_err_and(|error| matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::BrokenPipe
            ))
    );
    assert!(received.len() < 1024);
}

#[tokio::test]
async fn advanced_direct_auth_timeout_reports_possible_password_submission_without_shell() {
    let mut fixture = Fixture::with_password(1, false, PasswordReply::Delayed).await;
    let inputs = session_core::AttemptInputs::new()
        .with_password(SshPassword::new(PASSWORD_SENTINEL.into()).unwrap());
    let mut connection = Connection::start_direct_advanced(
        fixture.target.clone(),
        Viewport::new(80, 24),
        inputs,
        advanced_options(4000, 1000),
    )
    .unwrap();
    assert_eq!(fixture.event().await, Seen::PasswordAttempt);
    let status = wait_status(&mut connection, |s| *s != Status::Connecting).await;
    assert!(
        matches!(status,Status::Failed(message) if message.contains("认证超时") && message.contains("可能已发出") && message.contains("未重试"))
    );
    // No second password, PTY or shell request. The next fixture event is closure.
    fixture.done().await;
}

#[tokio::test]
async fn advanced_direct_wrong_pin_never_reads_key_and_unsupported_route_never_connects() {
    let fixture = Fixture::new(false).await;
    let mut wrong = fixture.target.clone();
    wrong.host_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
        .unwrap()
        .public_key()
        .fingerprint(HashAlg::Sha256);
    wrong.auth = TargetAuth::PrivateKey(fixture.identity().with_file_name("does-not-exist"));
    let mut connection = Connection::start_direct_advanced(
        wrong,
        Viewport::new(80, 24),
        session_core::AttemptInputs::new(),
        advanced_options(4000, 4000),
    )
    .unwrap();
    let status = wait_status(&mut connection, |s| *s != Status::Connecting).await;
    assert!(matches!(status,Status::Failed(message) if message.contains("指纹不匹配")));
    fixture.done().await;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = Target {
        address: listener.local_addr().unwrap().to_string(),
        user: "fixture".into(),
        auth: TargetAuth::Password,
        host_key: PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
            .unwrap()
            .public_key()
            .fingerprint(HashAlg::Sha256),
        proxy: None,
    };
    let non_utf8 = session_core::ssh_advanced::AdvancedOptions::new(
        30000,
        45000,
        20000,
        session_core::terminal_encoding::TerminalEncoding::Gbk,
    )
    .unwrap();
    assert!(
        session_core::ssh_advanced::AdvancedOptions::new(
            30000,
            45000,
            20000,
            session_core::terminal_encoding::TerminalEncoding::Iso2022Jp,
        )
        .is_err()
    );
    let mut proxied = target;
    proxied.proxy = Some(session_core::proxy::ProxyRoute {
        kind: session_core::proxy::ProxyKind::HttpConnect,
        address: listener.local_addr().unwrap().to_string(),
        auth_mode: session_core::proxy::ProxyAuthMode::NoAuth,
    });
    assert!(
        matches!(Connection::start_direct_advanced(proxied.clone(),Viewport::new(80,24),session_core::AttemptInputs::new(),advanced_options(1000,1000)),Err(error) if error.kind()==std::io::ErrorKind::InvalidInput)
    );
    assert!(
        matches!(Connection::start_direct_advanced(proxied, Viewport::new(80,24), session_core::AttemptInputs::new(), non_utf8),Err(error) if error.kind()==std::io::ErrorKind::InvalidInput)
    );
    assert!(
        timeout(Duration::from_millis(100), listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn wrong_fingerprint_rejected_before_auth_or_reading_identity() {
    let fixture = Fixture::new(false).await;
    let mut target = fixture.target.clone();
    target.host_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
        .unwrap()
        .public_key()
        .fingerprint(HashAlg::Sha256);
    target.auth = TargetAuth::PrivateKey(fixture.identity().with_file_name("does-not-exist"));
    let mut conn = Connection::start(target, Viewport::new(80, 24)).unwrap();
    let status = wait_status(&mut conn, |s| *s != Status::Connecting).await;
    assert!(matches!(status, Status::Failed(error) if error.contains("指纹不匹配")));
    fixture.done().await;
}

#[tokio::test]
async fn pty_rejection_is_not_connected() {
    let mut fixture = Fixture::new(true).await;
    let mut conn = Connection::start(fixture.target.clone(), Viewport::new(80, 24)).unwrap();
    assert_eq!(fixture.event().await, Seen::Auth);
    assert_eq!(fixture.event().await, Seen::Pty(80, 24));
    let status = wait_status(&mut conn, |s| *s != Status::Connecting).await;
    assert!(matches!(status, Status::Failed(error) if error.contains("拒绝 PTY")));
    fixture.done().await;
}

#[tokio::test]
async fn dropping_connection_closes_transport() {
    let mut fixture = Fixture::new(false).await;
    let mut conn = Connection::start(fixture.target.clone(), Viewport::new(80, 24)).unwrap();
    assert_eq!(fixture.event().await, Seen::Auth);
    assert_eq!(fixture.event().await, Seen::Pty(80, 24));
    assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
    assert_eq!(
        wait_status(&mut conn, |s| *s != Status::Connecting).await,
        Status::Connected
    );
    drop(conn);
    fixture.done().await;
}

#[tokio::test]
async fn two_connections_keep_input_replies_pty_and_close_independent() {
    let (mut left, mut right) = tokio::join!(Fixture::new(false), Fixture::new(false));
    let mut a = Connection::start(left.target.clone(), Viewport::new(40, 13)).unwrap();
    let mut b = Connection::start(right.target.clone(), Viewport::new(61, 13)).unwrap();

    for (fixture, cols) in [(&mut left, 40), (&mut right, 61)] {
        assert_eq!(fixture.event().await, Seen::Auth);
        assert_eq!(fixture.event().await, Seen::Pty(cols, 13));
        assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
    }
    for connection in [&mut a, &mut b] {
        assert_eq!(
            wait_status(connection, |s| *s != Status::Connecting).await,
            Status::Connected
        );
    }
    // 模拟仅拖动分隔条：总列数不变，两个远端收到不同尺寸。
    a.resize(Viewport::new(32, 13));
    b.resize(Viewport::new(69, 13));
    assert_eq!(left.event().await, Seen::Resize(32, 13));
    assert_eq!(right.event().await, Seen::Resize(69, 13));

    b.input(Input::Bytes(b"only-right".to_vec())).unwrap();
    assert_eq!(right.event().await, Seen::Bytes(b"only-right".to_vec()));
    a.input(Input::Bytes(b"only-left".to_vec())).unwrap();
    assert_eq!(left.event().await, Seen::Bytes(b"only-left".to_vec()));

    for (connection, own, other) in [
        (&a, "only-left", "only-right"),
        (&b, "only-right", "only-left"),
    ] {
        let snapshot = timeout(Duration::from_secs(5), async {
            loop {
                let history = connection
                    .request_history()
                    .unwrap()
                    .await
                    .unwrap()
                    .unwrap();
                if !history.find_literal(own, 1).is_empty() {
                    break history;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(snapshot.find_literal(other, 1).is_empty());
    }

    drop(a);
    left.done().await;
    b.input(Input::Bytes(b"still-right".to_vec())).unwrap();
    assert_eq!(right.event().await, Seen::Bytes(b"still-right".to_vec()));
    drop(b);
    right.done().await;
}

async fn wait_pane(pane: &mut PaneSession, size: Viewport, ready: impl Fn(&PaneSession) -> bool) {
    timeout(Duration::from_secs(5), async {
        while !ready(pane) {
            pane.poll(Some(size));
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("窗格未进入预期状态");
}

fn has_marker(pane: &PaneSession, marker: &str) -> bool {
    pane.frame()
        .rows
        .iter()
        .flatten()
        .any(|run| run.text.contains(marker))
}

#[tokio::test]
async fn manual_reconnect_reuses_only_its_target_and_starts_clean() {
    let (mut left, mut right) =
        tokio::join!(Fixture::with_attempts(false, 2, false), Fixture::new(false));
    let mut a = PaneSession::new(left.target.clone());
    let mut b = PaneSession::new(right.target.clone());
    let initial = Viewport::new(43, 15);
    let changed = Viewport::new(52, 15);

    // 尚未有布局时也能取消；布局出现后不能自行连接。
    assert!(!a.poll(None));
    assert!(a.disconnect());
    assert!(!a.poll(Some(initial)));
    assert!(a.reconnect());
    assert!(!a.reconnect());
    assert!(!a.poll(None));

    for (pane, fixture) in [(&mut a, &mut left), (&mut b, &mut right)] {
        wait_pane(pane, initial, |p| *p.status() == PaneStatus::Connected).await;
        assert_eq!(fixture.event().await, Seen::Auth);
        assert_eq!(fixture.event().await, Seen::Pty(43, 15));
        assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
    }

    assert!(a.input(Input::Cursor(b'A')));
    assert_eq!(left.event().await, Seen::Bytes(b"\x1bOA".to_vec()));
    assert!(a.input(Input::Bytes(b"old-frame".to_vec())));
    assert_eq!(left.event().await, Seen::Bytes(b"old-frame".to_vec()));
    wait_pane(&mut a, initial, |p| has_marker(p, "old-frame")).await;

    assert!(a.disconnect());
    assert_eq!(*a.status(), PaneStatus::Disconnecting);
    assert!(!a.reconnect());
    assert!(!a.input(Input::Bytes(b"after-stop".to_vec())));
    assert!(b.input(Input::Bytes(b"right-keeps-working".to_vec())));
    assert_eq!(
        right.event().await,
        Seen::Bytes(b"right-keeps-working".to_vec())
    );
    wait_pane(&mut a, changed, |p| *p.status() == PaneStatus::Closed(None)).await;
    assert_eq!(left.event().await, Seen::Closed);
    assert!(has_marker(&a, "old-frame"));

    assert!(a.reconnect());
    assert!(!has_marker(&a, "old-frame"));
    wait_pane(&mut a, changed, |p| {
        *p.status() == PaneStatus::Connected && has_marker(p, "fresh")
    })
    .await;
    assert_eq!(left.event().await, Seen::Auth);
    assert_eq!(left.event().await, Seen::Pty(52, 15));
    assert_eq!(left.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
    assert!(a.input(Input::Cursor(b'A')));
    assert_eq!(left.event().await, Seen::Bytes(b"\x1b[A".to_vec()));
    assert_eq!(*b.status(), PaneStatus::Connected);

    drop(a);
    drop(b);
    left.done().await;
    right.done().await;
}

#[tokio::test]
async fn reconnect_rejects_a_rotated_host_key_without_authenticating() {
    let mut fixture = Fixture::with_attempts(false, 2, true).await;
    let mut pane = PaneSession::new(fixture.target.clone());
    let size = Viewport::new(43, 15);
    wait_pane(&mut pane, size, |p| *p.status() == PaneStatus::Connected).await;
    assert_eq!(fixture.event().await, Seen::Auth);
    assert_eq!(fixture.event().await, Seen::Pty(43, 15));
    assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
    assert!(pane.input(Input::Bytes(b"exit\r".to_vec())));
    assert_eq!(fixture.event().await, Seen::Bytes(b"exit\r".to_vec()));
    wait_pane(&mut pane, size, |p| {
        *p.status() == PaneStatus::Closed(Some(0))
    })
    .await;
    assert_eq!(fixture.event().await, Seen::Closed);
    assert!(has_marker(&pane, "bye"));
    assert!(pane.reconnect());
    wait_pane(&mut pane, size, |p| {
        matches!(p.status(), PaneStatus::Failed(_))
    })
    .await;
    assert!(matches!(pane.status(), PaneStatus::Failed(error) if error.contains("指纹不匹配")));
    fixture.done().await; // 相同地址的新主机密钥不被信任；没有第二次 Seen::Auth。
}

#[tokio::test]
async fn paste_uses_only_its_live_session_mode() {
    let (mut left, mut right) = tokio::join!(Fixture::new(false), Fixture::new(false));
    let size = Viewport::new(45, 13);
    let mut a = PaneSession::new(left.target.clone());
    let mut b = PaneSession::new(right.target.clone());
    for (pane, fixture) in [(&mut a, &mut left), (&mut b, &mut right)] {
        wait_pane(pane, size, |p| *p.status() == PaneStatus::Connected).await;
        assert_eq!(fixture.event().await, Seen::Auth);
        assert_eq!(fixture.event().await, Seen::Pty(45, 13));
        assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
    }
    assert!(a.input(Input::Bytes(b"enable-paste".to_vec())));
    assert_eq!(left.event().await, Seen::Bytes(b"enable-paste".to_vec()));
    wait_pane(&mut a, size, |p| has_marker(p, "PASTE-READY")).await;
    let text = Paste::new("第一行\r\n第二行".into()).unwrap().unwrap();
    assert!(a.input(Input::Paste(text.clone())));
    assert!(b.input(Input::Paste(text)));
    assert_eq!(
        left.event().await,
        Seen::Bytes("\x1b[200~第一行\n第二行\x1b[201~".as_bytes().to_vec())
    );
    assert!(b.input(Input::Bytes(b"right-marker".to_vec())));
    assert_eq!(right.event().await, Seen::Bytes(b"right-marker".to_vec()));
    // 收到同一队列的哨兵后，之前被拒绝的粘贴不可能延后进入网线。
    b.poll(Some(size));
    assert_eq!(b.take_notice(), Some(PasteError::NeedsBracketedMode));
    drop(a);
    drop(b);
    left.done().await;
    right.done().await;
}

#[tokio::test]
async fn path_insertion_requires_each_panes_live_bracketed_mode() {
    let (mut left, mut right) = tokio::join!(Fixture::new(false), Fixture::new(false));
    let size = Viewport::new(45, 13);
    let mut a = PaneSession::new(left.target.clone());
    let mut b = PaneSession::new(right.target.clone());
    for (pane, fixture) in [(&mut a, &mut left), (&mut b, &mut right)] {
        wait_pane(pane, size, |p| *p.status() == PaneStatus::Connected).await;
        assert_eq!(fixture.event().await, Seen::Auth);
        assert_eq!(fixture.event().await, Seen::Pty(45, 13));
        assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
    }
    assert!(a.input(Input::Bytes(b"enable-paste".to_vec())));
    assert_eq!(left.event().await, Seen::Bytes(b"enable-paste".to_vec()));
    wait_pane(&mut a, size, |p| has_marker(p, "PASTE-READY")).await;

    let token = "'/a b'";
    let path = Paste::path_token(token.into()).unwrap().unwrap();
    assert!(a.input(Input::Paste(path.clone())));
    assert!(b.input(Input::Paste(path.clone())));
    assert_eq!(
        left.event().await,
        Seen::Bytes(b"\x1b[200~'/a b'\x1b[201~".to_vec())
    );
    // Same single line accepted as ordinary clipboard input; receiving this
    // witness also proves the previous path insertion was rejected, not sent late.
    assert!(b.input(Input::Paste(Paste::new(token.into()).unwrap().unwrap())));
    assert_eq!(right.event().await, Seen::Bytes(token.as_bytes().to_vec()));
    b.poll(Some(size));
    assert_eq!(b.take_notice(), Some(PasteError::PathNeedsBracketedMode));

    assert!(a.input(Input::Bytes(b"disable-paste".to_vec())));
    assert_eq!(left.event().await, Seen::Bytes(b"disable-paste".to_vec()));
    wait_pane(&mut a, size, |p| has_marker(p, "PASTE-OFF")).await;
    assert!(a.input(Input::Paste(path)));
    assert!(a.input(Input::Bytes(b"left-marker".to_vec())));
    assert_eq!(left.event().await, Seen::Bytes(b"left-marker".to_vec()));
    a.poll(Some(size));
    assert_eq!(a.take_notice(), Some(PasteError::PathNeedsBracketedMode));

    drop(a);
    drop(b);
    left.done().await;
    right.done().await;
}

#[tokio::test]
async fn remote_mouse_is_scoped_to_live_mode_and_pty_size() {
    let (mut left, mut right) = tokio::join!(Fixture::new(false), Fixture::new(false));
    let size = Viewport::new(45, 13);
    let mut a = PaneSession::new(left.target.clone());
    let mut b = PaneSession::new(right.target.clone());
    for (pane, fixture) in [(&mut a, &mut left), (&mut b, &mut right)] {
        wait_pane(pane, size, |p| *p.status() == PaneStatus::Connected).await;
        assert_eq!(fixture.event().await, Seen::Auth);
        assert_eq!(fixture.event().await, Seen::Pty(45, 13));
        assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
    }
    assert!(a.input(Input::Bytes(b"enable-mouse".to_vec())));
    assert_eq!(left.event().await, Seen::Bytes(b"enable-mouse".to_vec()));
    wait_pane(&mut a, size, |p| has_marker(p, "MOUSE-READY")).await;
    let mut mouse = MouseInput {
        at: CellPoint { row: 3, col: 4 },
        grid: Viewport::new(55, 13),
        kind: MouseKind::PrimaryDown,
        alt: false,
        control: false,
        local: false,
    };
    assert!(a.input(Input::Mouse(mouse))); // 旧布局不能点击当前远端应用。
    mouse.grid = size;
    assert!(a.input(Input::Mouse(mouse)));
    assert_eq!(left.event().await, Seen::Bytes(b"\x1b[<0;5;4M".to_vec()));
    assert!(b.input(Input::Mouse(mouse))); // 右格未启用 SGR，不能收到转投。
    assert!(b.input(Input::Bytes(b"right-marker".to_vec())));
    assert_eq!(right.event().await, Seen::Bytes(b"right-marker".to_vec()));
    mouse.kind = MouseKind::PrimaryUp;
    assert!(a.input(Input::Mouse(mouse)));
    assert_eq!(left.event().await, Seen::Bytes(b"\x1b[<0;5;4m".to_vec()));
    drop(a);
    drop(b);
    left.done().await;
    right.done().await;
}

const SYNTHETIC_PASSPHRASE: &str = " \u{6d4b}\u{8bd5} fixture only ";

fn phrase(value: &str) -> KeyPassphrase {
    KeyPassphrase::new(value.to_owned()).unwrap()
}

#[test]
fn passphrase_constructor_limits_utf8_bytes_without_trimming() {
    assert!(KeyPassphrase::new(String::new()).is_none());
    assert!(KeyPassphrase::new(" ".into()).is_some());
    assert!(KeyPassphrase::new("é".repeat(2048)).is_some());
    assert!(KeyPassphrase::new("é".repeat(2049)).is_none());
}

#[tokio::test]
async fn encrypted_identity_requires_a_new_attempt_and_only_correct_phrase_authenticates() {
    let mut fixture = Fixture::with_key(false, 3, false, Some(SYNTHETIC_PASSPHRASE)).await;
    let mut pane = PaneSession::new(fixture.target.clone());
    let size = Viewport::new(80, 24);
    wait_pane(&mut pane, size, |p| {
        p.status() == &PaneStatus::PassphraseRequired
    })
    .await;
    assert_eq!(fixture.event().await, Seen::Closed);
    assert!(!pane.reconnect());
    assert!(!pane.input(Input::Bytes(b"not sent".to_vec())));
    assert!(pane.list(".").is_err());
    let first = pane.generation();

    assert!(pane.retry_with_passphrase(first, phrase(SYNTHETIC_PASSPHRASE.trim())));
    let second = pane.generation();
    assert_ne!(second, first);
    wait_pane(&mut pane, size, |p| {
        p.status() == &PaneStatus::PassphraseRejected
    })
    .await;
    assert_eq!(fixture.event().await, Seen::Closed);
    assert!(!pane.retry_with_passphrase(first, phrase(SYNTHETIC_PASSPHRASE)));
    assert_eq!(pane.generation(), second);

    assert!(pane.retry_with_passphrase(second, phrase(SYNTHETIC_PASSPHRASE)));
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Connected).await;
    assert_eq!(fixture.event().await, Seen::Auth);
    assert_eq!(fixture.event().await, Seen::Pty(80, 24));
    assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
    assert!(pane.disconnect());
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Closed(None)).await;
    fixture.done().await;
}

#[tokio::test]
async fn retried_pin_is_checked_before_reading_identity_or_authenticating() {
    let mut fixture = Fixture::with_key(false, 2, true, Some(SYNTHETIC_PASSPHRASE)).await;
    let mut pane = PaneSession::new(fixture.target.clone());
    let size = Viewport::new(80, 24);
    wait_pane(&mut pane, size, |p| {
        p.status() == &PaneStatus::PassphraseRequired
    })
    .await;
    assert_eq!(fixture.event().await, Seen::Closed);

    // 第二次如果先读取私钥，会报文件缺失，而不是可信指纹不匹配。
    std::fs::remove_file(fixture.identity()).unwrap();
    assert!(pane.retry_with_passphrase(pane.generation(), phrase(SYNTHETIC_PASSPHRASE)));
    wait_pane(
        &mut pane,
        size,
        |p| matches!(p.status(), PaneStatus::Failed(message) if message.contains("主机指纹不匹配")),
    )
    .await;
    fixture.done().await;
}

#[tokio::test]
async fn retry_never_uses_an_unencrypted_replacement_identity() {
    let mut fixture = Fixture::with_key(false, 2, false, Some(SYNTHETIC_PASSPHRASE)).await;
    let mut pane = PaneSession::new(fixture.target.clone());
    let size = Viewport::new(80, 24);
    wait_pane(&mut pane, size, |p| {
        p.status() == &PaneStatus::PassphraseRequired
    })
    .await;
    assert_eq!(fixture.event().await, Seen::Closed);

    PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
        .unwrap()
        .write_openssh_file(fixture.identity(), LineEnding::LF)
        .unwrap();
    assert!(pane.retry_with_passphrase(pane.generation(), phrase(SYNTHETIC_PASSPHRASE)));
    wait_pane(
        &mut pane,
        size,
        |p| matches!(p.status(), PaneStatus::Failed(message) if message.contains("私钥已变更")),
    )
    .await;
    fixture.done().await;
}

#[tokio::test]
async fn prompt_and_queued_retry_can_be_cancelled_ignoring_stale_submissions() {
    let mut fixture = Fixture::with_key(false, 3, false, Some(SYNTHETIC_PASSPHRASE)).await;
    let mut pane = PaneSession::new(fixture.target.clone());
    let size = Viewport::new(80, 24);
    wait_pane(&mut pane, size, |p| {
        p.status() == &PaneStatus::PassphraseRequired
    })
    .await;
    assert_eq!(fixture.event().await, Seen::Closed);
    let cancelled = pane.generation();
    assert!(pane.disconnect());
    assert!(!pane.retry_with_passphrase(cancelled, phrase(SYNTHETIC_PASSPHRASE)));
    assert!(pane.reconnect());

    wait_pane(&mut pane, size, |p| {
        p.status() == &PaneStatus::PassphraseRequired
    })
    .await;
    assert_eq!(fixture.event().await, Seen::Closed);
    assert!(!pane.retry_with_passphrase(cancelled, phrase(SYNTHETIC_PASSPHRASE)));
    assert!(pane.retry_with_passphrase(pane.generation(), phrase("wrong test phrase")));
    wait_pane(&mut pane, size, |p| {
        p.status() == &PaneStatus::PassphraseRejected
    })
    .await;
    let wrong = pane.generation();
    assert!(pane.disconnect());
    assert!(!pane.retry_with_passphrase(wrong, phrase(SYNTHETIC_PASSPHRASE)));
    fixture.done().await;

    let fixture = Fixture::with_key(false, 1, false, Some(SYNTHETIC_PASSPHRASE)).await;
    let mut pane = PaneSession::new(fixture.target.clone());
    wait_pane(&mut pane, size, |p| {
        p.status() == &PaneStatus::PassphraseRequired
    })
    .await;
    assert!(pane.retry_with_passphrase(pane.generation(), phrase(SYNTHETIC_PASSPHRASE)));
    assert_eq!(pane.status(), &PaneStatus::WaitingForLayout);
    assert!(!pane.poll(None));
    assert!(pane.disconnect());
    assert!(!pane.poll(Some(size)));
    assert_eq!(pane.status(), &PaneStatus::Closed(None));
    fixture.done().await;
}

fn password(value: &str) -> SshPassword {
    SshPassword::new(value.into()).unwrap()
}

async fn password_prompt(pane: &mut PaneSession) {
    wait_pane(pane, Viewport::new(80, 24), |p| {
        p.status() == &PaneStatus::PasswordRequired
    })
    .await;
}

#[tokio::test]
async fn explicit_password_success_is_single_attempt_and_reconnect_requires_fresh_input() {
    use std::sync::atomic::{AtomicBool, Ordering};
    struct Probe {
        saw_info: AtomicBool,
        leaked: AtomicBool,
        raw: String,
    }
    impl log::Log for Probe {
        fn enabled(&self, _: &log::Metadata<'_>) -> bool {
            true
        }

        fn log(&self, record: &log::Record<'_>) {
            let message = record.args().to_string();
            if message.contains(PASSWORD_SENTINEL.trim()) || message.contains(&self.raw) {
                self.leaked.store(true, Ordering::Relaxed);
            }
            if record.target() == "native-auth-log-probe" {
                self.saw_info.store(true, Ordering::Relaxed);
            }
        }

        fn flush(&self) {}
    }

    // Enable all runtime verbosity and inspect only a boolean; never print log contents.
    let raw = PASSWORD_SENTINEL
        .as_bytes()
        .iter()
        .map(u8::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let probe = Box::leak(Box::new(Probe {
        saw_info: false.into(),
        leaked: false.into(),
        raw,
    }));
    log::set_logger(probe).unwrap();
    log::set_max_level(log::LevelFilter::Trace);
    log::info!(target: "native-auth-log-probe", "receipt");
    assert!(probe.saw_info.load(Ordering::Relaxed));
    assert!(log::STATIC_MAX_LEVEL <= log::LevelFilter::Info);

    let mut fixture = Fixture::with_password(3, false, PasswordReply::Password).await;
    let mut pane = PaneSession::new(fixture.target.clone());
    let size = Viewport::new(80, 24);
    password_prompt(&mut pane).await;
    assert_eq!(fixture.event().await, Seen::Closed);
    let first = pane.generation();
    assert!(pane.retry_with_password(first, password(PASSWORD_SENTINEL)));
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Connected).await;
    assert_eq!(fixture.event().await, Seen::PasswordAttempt);
    assert_eq!(fixture.event().await, Seen::Pty(80, 24));
    assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));

    let mut list = pane.list(".").unwrap();
    timeout(Duration::from_secs(4), async {
        loop {
            if let Some(result) = list.poll() {
                assert!(result.is_ok());
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    assert!(pane.disconnect());
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Closed(None)).await;
    assert_eq!(fixture.event().await, Seen::Closed);
    assert!(pane.reconnect());
    password_prompt(&mut pane).await;
    assert_eq!(fixture.event().await, Seen::Closed);
    assert!(pane.generation() > first);
    assert!(!pane.retry_with_password(first, password(PASSWORD_SENTINEL)));
    assert!(!pane.retry_with_passphrase(pane.generation(), phrase("unrelated")));
    fixture.done_with_all_events_drained().await;
    assert!(!probe.leaked.load(Ordering::Relaxed));
}

#[tokio::test]
async fn rejected_password_does_not_try_again_or_switch_authentication_method() {
    let mut fixture = Fixture::with_password(2, false, PasswordReply::Password).await;
    let mut pane = PaneSession::new(fixture.target.clone());
    let size = Viewport::new(80, 24);
    password_prompt(&mut pane).await;
    assert_eq!(fixture.event().await, Seen::Closed);
    assert!(pane.retry_with_password(pane.generation(), password("synthetic mismatch")));
    wait_pane(&mut pane, size, |p| {
        p.status() == &PaneStatus::PasswordRejected
    })
    .await;
    assert_eq!(fixture.event().await, Seen::PasswordAttempt);
    assert_eq!(fixture.event().await, Seen::Closed);
    assert!(pane.list(".").is_err());
    assert!(!pane.reconnect());
    fixture.done_with_all_events_drained().await;
}

#[tokio::test]
async fn password_mode_refuses_other_server_methods_without_fallback() {
    let mut fixture = Fixture::with_password(2, false, PasswordReply::OtherMethods).await;
    let mut pane = PaneSession::new(fixture.target.clone());
    let size = Viewport::new(80, 24);
    password_prompt(&mut pane).await;
    assert_eq!(fixture.event().await, Seen::Closed);
    assert!(pane.retry_with_password(pane.generation(), password(PASSWORD_SENTINEL)));
    wait_pane(
        &mut pane,
        size,
        |p| matches!(p.status(), PaneStatus::Failed(reason) if reason.contains("不自动尝试")),
    )
    .await;
    assert_eq!(fixture.event().await, Seen::PasswordAttempt);
    assert_eq!(fixture.event().await, Seen::Closed);
    assert!(pane.list(".").is_err());
    fixture.done_with_all_events_drained().await;
}

#[tokio::test]
async fn password_mode_wrong_and_rotated_pins_send_no_credentials() {
    let size = Viewport::new(80, 24);
    let mut fixture = Fixture::with_password(1, false, PasswordReply::Password).await;
    let mut target = fixture.target.clone();
    target.host_key = session_core::Fingerprint::Sha256([0; 32]);
    let mut pane = PaneSession::new(target);
    wait_pane(
        &mut pane,
        size,
        |p| matches!(p.status(), PaneStatus::Failed(reason) if reason.contains("指纹不匹配")),
    )
    .await;
    assert_eq!(fixture.event().await, Seen::Closed);
    assert!(!pane.retry_with_password(pane.generation(), password(PASSWORD_SENTINEL)));
    fixture.done_with_all_events_drained().await;

    let mut fixture = Fixture::with_password(2, true, PasswordReply::Password).await;
    let mut pane = PaneSession::new(fixture.target.clone());
    password_prompt(&mut pane).await;
    assert_eq!(fixture.event().await, Seen::Closed);
    assert!(pane.retry_with_password(pane.generation(), password(PASSWORD_SENTINEL)));
    wait_pane(
        &mut pane,
        size,
        |p| matches!(p.status(), PaneStatus::Failed(reason) if reason.contains("指纹不匹配")),
    )
    .await;
    assert_eq!(fixture.event().await, Seen::Closed);
    fixture.done_with_all_events_drained().await;
}

#[tokio::test]
async fn password_mode_cancel_drops_queued_secret_without_authenticating() {
    let mut fixture = Fixture::with_password(2, false, PasswordReply::Password).await;
    let mut pane = PaneSession::new(fixture.target.clone());
    password_prompt(&mut pane).await;
    assert_eq!(fixture.event().await, Seen::Closed);
    let closed = pane.generation();
    assert!(pane.disconnect());
    assert!(!pane.retry_with_password(closed, password(PASSWORD_SENTINEL)));
    assert!(pane.reconnect());
    password_prompt(&mut pane).await;
    assert_eq!(fixture.event().await, Seen::Closed);
    assert!(!pane.retry_with_password(closed, password(PASSWORD_SENTINEL)));
    assert!(pane.retry_with_password(pane.generation(), password(PASSWORD_SENTINEL)));
    assert!(!pane.poll(None));
    assert!(pane.disconnect());
    assert!(matches!(pane.status(), PaneStatus::Closed(None)));
    assert!(!pane.retry_with_password(pane.generation(), password(PASSWORD_SENTINEL)));
    fixture.done_with_all_events_drained().await;
}

#[tokio::test]
async fn ssh_ready_receipt_survives_coalesced_close_and_reconnect_but_is_once_per_attempt() {
    let mut fixture = Fixture::start_with_shell(
        false,
        2,
        false,
        None,
        None,
        None,
        ShellReply::ImmediateClose,
    )
    .await;
    let mut pane = PaneSession::new(fixture.target.clone());
    let size = Viewport::new(40, 12);
    let mut last = None;
    for attempt in 0..2 {
        assert_eq!(pane.generation(), attempt);
        assert_eq!(pane.take_ssh_ready(), None);
        pane.poll(Some(size)); // Launch, then deliberately don't poll until the worker closes.
        assert_eq!(fixture.event().await, Seen::Auth);
        assert_eq!(fixture.event().await, Seen::Pty(40, 12));
        assert_eq!(fixture.event().await, Seen::Closed);
        wait_pane(&mut pane, size, |p| {
            p.status() == &PaneStatus::Closed(Some(0))
        })
        .await;
        let stamp = pane.take_ssh_ready().expect("actual shell ACK");
        assert!(last.is_none_or(|previous| stamp >= previous));
        last = Some(stamp);
        assert_eq!(pane.take_ssh_ready(), None);
        pane.poll(Some(size));
        assert_eq!(pane.take_ssh_ready(), None);
        if attempt == 0 {
            assert!(pane.reconnect());
        }
    }
}

#[tokio::test]
async fn ssh_ready_receipt_requires_shell_ack_not_authentication_or_pty() {
    let mut fixture =
        Fixture::start_with_shell(false, 1, false, None, None, None, ShellReply::Reject).await;
    let mut pane = PaneSession::new(fixture.target.clone());
    let size = Viewport::new(40, 12);
    wait_pane(&mut pane, size, |p| {
        matches!(p.status(), PaneStatus::Failed(_))
    })
    .await;
    assert_eq!(fixture.event().await, Seen::Auth);
    assert_eq!(fixture.event().await, Seen::Pty(40, 12));
    assert_eq!(pane.take_ssh_ready(), None);
    fixture.done().await;
}

#[tokio::test]
async fn batch_gate_cancel_pre_layout_never_connects_and_cannot_retarget() {
    use session_core::batch_launch::{BatchLaunch, Decision};
    let mut fixture = Fixture::new(false).await;
    let mut pane = PaneSession::new(fixture.target.clone());
    let gate = BatchLaunch::new();
    assert!(pane.bind_batch_launch(gate.clone()));
    assert!(!pane.cancel_batch_launch(&BatchLaunch::new()));
    assert!(!pane.poll(None));
    assert!(pane.cancel_batch_launch(&gate));
    assert!(!pane.poll(Some(Viewport::new(40, 12))));
    assert_eq!(gate.snapshot().decision, Decision::Cancel);
    assert_eq!(gate.snapshot().workers, 0);
    assert!(
        timeout(Duration::from_millis(50), fixture.events.recv())
            .await
            .is_err()
    );
    assert_eq!(pane.take_ssh_ready(), None);
}

#[tokio::test]
async fn batch_gate_real_ack_wins_cancel_and_manual_reconnect_detaches() {
    use session_core::batch_launch::{BatchLaunch, Decision};
    let mut fixture = Fixture::with_attempts(false, 2, false).await;
    let mut pane = PaneSession::new(fixture.target.clone());
    let gate = BatchLaunch::new();
    assert!(pane.bind_batch_launch(gate.clone()));
    let size = Viewport::new(40, 12);
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Connected).await;
    assert!(matches!(gate.snapshot().decision, Decision::Ack(_)));
    assert!(!pane.cancel_batch_launch(&gate));
    assert_eq!(pane.status(), &PaneStatus::Connected);
    assert!(pane.input(Input::Bytes(b"exit\r".to_vec())));
    wait_pane(&mut pane, size, |p| {
        p.status() == &PaneStatus::Closed(Some(0))
    })
    .await;
    while fixture.event().await != Seen::Closed {}
    assert!(pane.reconnect());
    assert!(!pane.matches_batch_launch(&gate));
    assert!(!pane.cancel_batch_launch(&gate));
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Connected).await;
    assert!(pane.input(Input::Bytes(b"exit\r".to_vec())));
    wait_pane(&mut pane, size, |p| {
        p.status() == &PaneStatus::Closed(Some(0))
    })
    .await;
    while fixture.event().await != Seen::Closed {}
    fixture.done_with_all_events_drained().await;
}

#[tokio::test]
async fn batch_gate_cancel_before_delayed_real_ack_never_publishes_success() {
    use session_core::batch_launch::{BatchLaunch, Decision};
    let mut fixture =
        Fixture::start_with_shell(false, 1, false, None, None, None, ShellReply::Delayed).await;
    let mut pane = PaneSession::new(fixture.target.clone());
    let gate = BatchLaunch::new();
    assert!(pane.bind_batch_launch(gate.clone()));
    let size = Viewport::new(40, 12);
    pane.poll(Some(size));
    assert_eq!(fixture.event().await, Seen::Auth);
    assert_eq!(fixture.event().await, Seen::Pty(40, 12));
    assert_eq!(fixture.event().await, Seen::ShellRequested);
    assert!(pane.cancel_batch_launch(&gate));
    wait_pane(&mut pane, size, |p| {
        matches!(p.status(), PaneStatus::Closed(_))
    })
    .await;
    assert_eq!(gate.snapshot().decision, Decision::Cancel);
    assert_eq!(gate.snapshot().workers, 0);
    assert_eq!(pane.take_ssh_ready(), None);
    fixture.done().await;
}

#[tokio::test]
async fn batch_gate_explicit_password_continuation_is_same_row_until_real_ack() {
    use session_core::batch_launch::{BatchLaunch, Decision};
    let mut fixture = Fixture::with_password(2, false, PasswordReply::Password).await;
    let mut pane = PaneSession::new(fixture.target.clone());
    let gate = BatchLaunch::new();
    assert!(pane.bind_batch_launch(gate.clone()));
    password_prompt(&mut pane).await;
    while fixture.event().await != Seen::Closed {}
    assert_eq!(gate.snapshot().decision, Decision::Pending);
    assert_eq!(gate.snapshot().workers, 0);
    assert!(pane.retry_with_password(pane.generation(), password(PASSWORD_SENTINEL)));
    let size = Viewport::new(40, 12);
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Connected).await;
    assert!(pane.matches_batch_launch(&gate));
    assert!(matches!(gate.snapshot().decision, Decision::Ack(_)));
    assert!(!pane.cancel_batch_launch(&gate));
    assert!(pane.input(Input::Bytes(b"exit\r".to_vec())));
    wait_pane(&mut pane, size, |p| {
        p.status() == &PaneStatus::Closed(Some(0))
    })
    .await;
    while fixture.event().await != Seen::Closed {}
    fixture.done_with_all_events_drained().await;
}

#[tokio::test]
async fn temporary_origin_promotion_saves_exact_target_without_reconnecting_or_retroactive_recent()
{
    use session_core::profiles::{Profile, ProfileAuth, ProfileStore, TemporaryOrigin};
    let mut fixture = Fixture::with_attempts(false, 2, false).await;
    let profile = Profile {
        label: "临时连接".into(),
        address: fixture.target.address.clone(),
        user: fixture.target.user.clone(),
        auth: ProfileAuth::PrivateKey,
        identity: Some(fixture.identity().to_path_buf()),
        host_key: fixture.target.host_key.to_string(),
        proxy: None,
        jump_profile_id: None,
        vault_password_ref: None,
        advanced: None,
        initial_dir: Some("/fixture".into()),
    };
    let origin = TemporaryOrigin::new(profile.clone()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("profiles.json");
    let mut store = ProfileStore::at(path.clone()).unwrap();
    let mut pane = PaneSession::new(origin.target());
    let size = Viewport::new(40, 12);
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Connected).await;
    assert!(!path.exists()); // opening temporary never stores anything
    assert!(store.search_records("").is_empty());
    let generation = pane.generation();
    let first_ack = pane
        .take_ssh_ready()
        .expect("temporary shell ACK drained when saving");
    let id = store
        .insert_with_id(origin.promoted("Saved").unwrap())
        .unwrap();
    let saved = store.get_by_id(&id).unwrap().clone();
    assert!(origin.accepts(&saved));
    let mut wrong = saved.clone();
    wrong.profile.address = "changed.invalid:22".into();
    assert!(!origin.accepts(&wrong));
    let before = std::fs::read(&path).unwrap();
    assert!(
        store
            .insert_with_id(origin.promoted("Saved").unwrap())
            .is_err()
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(store.organization(&id).recent.is_none());
    assert_eq!(pane.generation(), generation);
    assert_eq!(pane.status(), &PaneStatus::Connected);
    assert_eq!(pane.take_ssh_ready(), None);
    assert!(pane.input(Input::Bytes(b"exit\r".to_vec())));
    wait_pane(&mut pane, size, |p| {
        p.status() == &PaneStatus::Closed(Some(0))
    })
    .await;
    let mut auth = 0;
    loop {
        match fixture.event().await {
            Seen::Closed => break,
            Seen::Auth => auth += 1,
            _ => {}
        }
    }
    assert_eq!(auth, 1, "promotion must not start a second SSH attempt");
    assert!(pane.reconnect());
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Connected).await;
    assert!(pane.take_ssh_ready().is_some_and(|next| next >= first_ack));
    store.mark_connected(&saved).unwrap();
    assert!(store.organization(&id).recent.is_some());
    assert!(pane.input(Input::Bytes(b"exit\r".to_vec())));
    wait_pane(&mut pane, size, |p| {
        p.status() == &PaneStatus::Closed(Some(0))
    })
    .await;
    while fixture.event().await != Seen::Closed {}
    fixture.done_with_all_events_drained().await;
}

#[cfg(unix)]
#[tokio::test]
async fn pinned_ssh_rejects_private_key_symlink_and_fifo_without_auth_requests() {
    use std::os::unix::fs::symlink;
    for fifo in [false, true] {
        let mut fixture = Fixture::new(false).await;
        let invalid = fixture
            .identity()
            .with_file_name(if fifo { "key-fifo" } else { "key-link" });
        if fifo {
            // The POSIX utility is available on Linux and macOS; rustix
            // does not expose mknodat on Apple targets. No shell is involved.
            let status = std::process::Command::new("/usr/bin/mkfifo")
                .args(["-m", "600"])
                .arg(&invalid)
                .status()
                .unwrap();
            assert!(status.success());
            use std::os::unix::fs::FileTypeExt;
            assert!(
                std::fs::symlink_metadata(&invalid)
                    .unwrap()
                    .file_type()
                    .is_fifo()
            );
        } else {
            symlink(fixture.identity(), &invalid).unwrap();
        }
        let mut target = fixture.target.clone();
        target.auth = TargetAuth::PrivateKey(invalid);
        let mut pane = PaneSession::new(target);
        wait_pane(&mut pane, Viewport::new(40, 12), |p| {
            matches!(p.status(), PaneStatus::Failed(_))
        })
        .await;
        assert_eq!(fixture.event().await, Seen::Closed); // no auth offer or PTY
        fixture.done_with_all_events_drained().await;
    }
}

#[tokio::test]
async fn pinned_ssh_rejects_oversized_private_key_before_auth() {
    let mut fixture = Fixture::new(false).await;
    let invalid = fixture.identity().with_file_name("big-key");
    std::fs::write(&invalid, vec![b'x'; 1024 * 1024 + 1]).unwrap();
    let mut target = fixture.target.clone();
    target.auth = TargetAuth::PrivateKey(invalid);
    let mut pane = PaneSession::new(target);
    wait_pane(&mut pane, Viewport::new(40, 12), |p| {
        matches!(p.status(), PaneStatus::Failed(_))
    })
    .await;
    assert_eq!(fixture.event().await, Seen::Closed);
    fixture.done_with_all_events_drained().await;
}

async fn await_connection_test(mut task: session_core::TestTask) -> session_core::TestOutcome {
    timeout(Duration::from_secs(5), async {
        loop {
            if let Some(outcome) = task.poll() {
                assert!(task.poll().is_none());
                return outcome;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn connection_test_observation_pin_and_login_never_open_session_channel() {
    use session_core::{
        TestOutcome, TestSecret, discover_host,
        profiles::{Profile, ProfileAuth},
        test_login, verify_host,
    };
    use std::sync::atomic::Ordering;
    let mut f = Fixture::with_password(6, false, PasswordReply::Password).await;
    let expected = f.target.host_key;
    let profile = Profile {
        label: "test".into(),
        address: f.target.address.clone(),
        user: f.target.user.clone(),
        auth: ProfileAuth::Password,
        identity: None,
        host_key: expected.to_string(),
        proxy: None,
        jump_profile_id: None,
        vault_password_ref: None,
        advanced: None,
        initial_dir: None,
    };
    assert_eq!(
        await_connection_test(discover_host(&profile.address).unwrap()).await,
        TestOutcome::ObservedUnverified(expected)
    );
    assert_eq!(f.event().await, Seen::Closed);
    let mut wrong = profile.clone();
    wrong.host_key = Fingerprint::Sha256([2; 32]).to_string();
    assert_eq!(
        await_connection_test(
            test_login(
                &wrong,
                Some(TestSecret::Password(password(PASSWORD_SENTINEL)))
            )
            .unwrap()
        )
        .await,
        TestOutcome::PinMismatch(expected)
    );
    assert_eq!(f.event().await, Seen::Closed);
    assert_eq!(
        await_connection_test(verify_host(&profile.address, expected).unwrap()).await,
        TestOutcome::PinVerified
    );
    assert_eq!(f.event().await, Seen::Closed);
    assert_eq!(
        await_connection_test(test_login(&profile, None).unwrap()).await,
        TestOutcome::PasswordRequired
    );
    assert_eq!(f.event().await, Seen::Closed);
    assert_eq!(
        await_connection_test(
            test_login(
                &profile,
                Some(TestSecret::Password(password("wrong-fixture")))
            )
            .unwrap()
        )
        .await,
        TestOutcome::PasswordRejected
    );
    assert_eq!(f.event().await, Seen::PasswordAttempt);
    assert_eq!(f.event().await, Seen::Closed);
    assert_eq!(
        await_connection_test(
            test_login(
                &profile,
                Some(TestSecret::Password(password(PASSWORD_SENTINEL)))
            )
            .unwrap()
        )
        .await,
        TestOutcome::Authenticated
    );
    assert_eq!(f.event().await, Seen::PasswordAttempt);
    assert_eq!(f.event().await, Seen::Closed);
    assert_eq!(f.channel_count.load(Ordering::Relaxed), 0);
    f.done_with_all_events_drained().await;

    let mut key = Fixture::new(false).await;
    let profile = Profile {
        label: "key-test".into(),
        address: key.target.address.clone(),
        user: key.target.user.clone(),
        auth: ProfileAuth::PrivateKey,
        identity: Some(key.identity().to_path_buf()),
        host_key: key.target.host_key.to_string(),
        proxy: None,
        jump_profile_id: None,
        vault_password_ref: None,
        advanced: None,
        initial_dir: None,
    };
    assert_eq!(
        await_connection_test(test_login(&profile, None).unwrap()).await,
        TestOutcome::Authenticated
    );
    assert_eq!(key.event().await, Seen::Auth);
    assert_eq!(key.event().await, Seen::Closed);
    assert_eq!(key.channel_count.load(Ordering::Relaxed), 0);
    key.done_with_all_events_drained().await;
    connection_test_through_proxy_fixture().await;
    authenticated_saved_proxy_test_api_fixture().await;
    advanced_direct_diagnostic_fixture().await;
}

// Three accepted connections with exactly the same host key, port, username
// and client key. Every server handler has its own event recorder so data
// attributed to A cannot be mistaken for B or A's fresh generation.
struct MultiExecFixture {
    _tmp: tempfile::TempDir,
    target: Target,
    events: [mpsc::UnboundedReceiver<Seen>; 3],
    task: JoinHandle<()>,
}

impl MultiExecFixture {
    async fn new() -> Self {
        let host_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let user_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let identity = tmp.path().join("test-key");
        user_key
            .write_openssh_file(&identity, LineEnding::LF)
            .unwrap();
        let user_key = user_key.public_key().clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = Target {
            address: listener.local_addr().unwrap().to_string(),
            user: "fixture".into(),
            auth: TargetAuth::PrivateKey(identity),
            host_key: host_key.public_key().fingerprint(HashAlg::Sha256),
            proxy: None,
        };
        let mut cfg = server::Config::default();
        cfg.keys = vec![host_key];
        let cfg = Arc::new(cfg);
        let channels = std::array::from_fn::<_, 3, _>(|_| mpsc::unbounded_channel());
        let [(a_tx, a_rx), (b_tx, b_rx), (new_a_tx, new_a_rx)] = channels;
        let task = tokio::spawn(async move {
            let mut sessions = tokio::task::JoinSet::new();
            for (generation, seen) in [a_tx, b_tx, new_a_tx].into_iter().enumerate() {
                let (stream, _) = listener.accept().await.unwrap();
                let cfg = cfg.clone();
                let user_key = user_key.clone();
                sessions.spawn(async move {
                    let session = server::run_stream(
                        cfg,
                        stream,
                        Peer {
                            user_key,
                            password_reply: None,
                            cwd_reports: None,
                            seen: seen.clone(),
                            reject_pty: false,
                            shell_reply: ShellReply::Normal,
                            channel_count: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                            generation,
                            channels: HashMap::new(),
                            shell: None,
                            remote: Arc::new(files::Remote::default()),
                        },
                    )
                    .await
                    .unwrap();
                    let _ = session.await;
                    seen.send(Seen::Closed).unwrap();
                });
            }
            while let Some(result) = sessions.join_next().await {
                result.unwrap();
            }
        });
        Self {
            _tmp: tmp,
            target,
            events: [a_rx, b_rx, new_a_rx],
            task,
        }
    }

    async fn event(&mut self, connection: usize) -> Seen {
        timeout(Duration::from_secs(5), self.events[connection].recv())
            .await
            .unwrap()
            .unwrap()
    }

    async fn connected(&mut self, connection: usize, pane: &mut PaneSession) {
        wait_pane(pane, Viewport::new(40, 12), |p| {
            *p.status() == PaneStatus::Connected
        })
        .await;
        assert_eq!(self.event(connection).await, Seen::Auth);
        assert_eq!(self.event(connection).await, Seen::Pty(40, 12));
        assert_eq!(
            self.event(connection).await,
            Seen::Bytes(b"\x1b[1;11R".to_vec())
        );
    }

    async fn no_event(&mut self, connection: usize) {
        assert!(
            timeout(Duration::from_millis(150), self.events[connection].recv())
                .await
                .is_err(),
            "unexpected event on independent connection {connection}"
        );
    }
}

impl Drop for MultiExecFixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[tokio::test]
async fn explicit_multi_exec_same_profile_raw_text_and_generation_are_independent() {
    use session_core::multi_exec::{CommandText, QueueReceipt};
    let mut fixture = MultiExecFixture::new().await;
    // Same exact target (as with two split panes opening the same profile).
    let mut a = PaneSession::new(fixture.target.clone());
    let mut b = PaneSession::new(fixture.target.clone());
    fixture.connected(0, &mut a).await;
    fixture.connected(1, &mut b).await;
    let a_generation = a.generation();
    let b_generation = b.generation();
    assert_eq!(a.ssh_endpoint(), b.ssh_endpoint());

    // Only A explicitly selected. A separate ordinary IME-like committed
    // UTF-8 byte input to B never fans out to A.
    let first = CommandText::new("  echo 雪  ", false).unwrap();
    assert_eq!(
        a.queue_ssh_command(a_generation, &first),
        QueueReceipt::Queued
    );
    assert_eq!(
        fixture.event(0).await,
        Seen::Bytes("  echo 雪  ".as_bytes().to_vec())
    );
    fixture.no_event(1).await;
    assert!(b.input(Input::Bytes("独立输入".as_bytes().to_vec())));
    assert_eq!(
        fixture.event(1).await,
        Seen::Bytes("独立输入".as_bytes().to_vec())
    );
    fixture.no_event(0).await;

    // Enabling bracketed paste on A does not wrap raw explicit sender bytes.
    // Standard paste and IME route remain unchanged.
    assert!(a.input(Input::Bytes(b"enable-paste".to_vec())));
    assert_eq!(
        fixture.event(0).await,
        Seen::Bytes(b"enable-paste".to_vec())
    );
    wait_pane(&mut a, Viewport::new(40, 12), |p| {
        has_marker(p, "PASTE-READY")
    })
    .await;
    let both = CommandText::new("echo 两个", true).unwrap();
    for (pane, generation) in [(&a, a_generation), (&b, b_generation)] {
        assert_eq!(
            pane.queue_ssh_command(generation, &both),
            QueueReceipt::Queued
        );
    }
    for connection in 0..2 {
        assert_eq!(
            fixture.event(connection).await,
            Seen::Bytes("echo 两个\r".as_bytes().to_vec())
        );
    }

    assert!(a.disconnect());
    assert_eq!(
        a.queue_ssh_command(a_generation, &both),
        QueueReceipt::NotConnected
    );
    wait_pane(&mut a, Viewport::new(40, 12), |p| {
        *p.status() == PaneStatus::Closed(None)
    })
    .await;
    assert_eq!(fixture.event(0).await, Seen::Closed);
    assert!(a.reconnect());
    fixture.connected(2, &mut a).await;
    assert_ne!(a.generation(), a_generation);
    // A's old selection cannot be rebound to the new connection.
    assert_eq!(
        a.queue_ssh_command(a_generation, &both),
        QueueReceipt::Stale
    );
    fixture.no_event(2).await;
    assert_eq!(
        b.queue_ssh_command(b_generation, &first),
        QueueReceipt::Queued
    );
    assert_eq!(
        fixture.event(1).await,
        Seen::Bytes("  echo 雪  ".as_bytes().to_vec())
    );
    fixture.no_event(2).await;
    // Explicit new A generation can accept independently, no old resend.
    assert_eq!(
        a.queue_ssh_command(a.generation(), &first),
        QueueReceipt::Queued
    );
    assert_eq!(
        fixture.event(2).await,
        Seen::Bytes("  echo 雪  ".as_bytes().to_vec())
    );
    fixture.no_event(1).await;

    // Remote closes B while its view state is deliberately still Connected.
    // The queue API must use real worker retirement, not report success merely
    // because the stale cached UI status accepts an event.
    assert!(b.input(Input::Bytes(b"exit\r".to_vec())));
    assert_eq!(fixture.event(1).await, Seen::Bytes(b"exit\r".to_vec()));
    assert_eq!(fixture.event(1).await, Seen::Closed);
    assert_eq!(b.status(), &PaneStatus::Connected);
    assert_eq!(
        b.queue_ssh_command(b_generation, &both),
        QueueReceipt::Closed
    );
    assert!(fixture.events[1].try_recv().is_err());
    assert_eq!(
        a.queue_ssh_command(a.generation(), &first),
        QueueReceipt::Queued
    );
    assert_eq!(
        fixture.event(2).await,
        Seen::Bytes("  echo 雪  ".as_bytes().to_vec())
    );

    drop(a);
    drop(b);
    assert_eq!(fixture.event(2).await, Seen::Closed);
    timeout(Duration::from_secs(5), &mut fixture.task)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn restored_ssh_stays_inert_until_exact_fresh_visible_admission() {
    use session_core::batch_launch::{BatchLaunch, Decision};
    let mut fixture = Fixture::new(false).await;
    let mut pane = PaneSession::new_parked_ssh(fixture.target.clone());
    let size = Viewport::new(60, 15);
    let gate = BatchLaunch::new();
    assert!(pane.is_restore_controlled());
    assert_eq!(pane.status(), &PaneStatus::Closed(None));
    assert!(!pane.reconnect());
    assert!(!pane.admit_restored(1, gate.clone(), Some(size)));
    assert!(!pane.admit_restored(0, gate.clone(), None));
    for _ in 0..8 {
        assert!(!pane.poll(Some(size)));
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(fixture.events.try_recv().is_err());
    assert_eq!(gate.snapshot().workers, 0);
    let cancelled = BatchLaunch::new();
    cancelled.cancel_pending();
    assert!(!pane.admit_restored(0, cancelled, Some(size)));
    assert!(pane.admit_restored(0, gate.clone(), Some(size)));
    assert_eq!(pane.generation(), 1);
    assert!(!pane.admit_restored(1, BatchLaunch::new(), Some(size)));
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Connected).await;
    assert!(matches!(gate.snapshot().decision, Decision::Ack(_)));
    assert_eq!(fixture.event().await, Seen::Auth);
    assert_eq!(fixture.event().await, Seen::Pty(60, 15));
    assert!(pane.disconnect());
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Closed(None)).await;
    while fixture.event().await != Seen::Closed {}
    assert!(!pane.reconnect());
    assert!(!pane.admit_restored(1, gate, Some(size)));
    assert!(!pane.poll(Some(size)));
    fixture.done_with_all_events_drained().await;
}

#[tokio::test]
async fn restored_password_requires_same_gate_generation_and_layout() {
    use session_core::batch_launch::{BatchLaunch, Decision};
    let mut fixture = Fixture::with_password(2, false, PasswordReply::Password).await;
    let mut pane = PaneSession::new_parked_ssh(fixture.target.clone());
    let size = Viewport::new(80, 24);
    let gate = BatchLaunch::new();
    assert!(pane.admit_restored(0, gate.clone(), Some(size)));
    password_prompt(&mut pane).await;
    assert_eq!(fixture.event().await, Seen::Closed);
    assert_eq!(gate.snapshot().workers, 0);
    let generation = pane.generation();
    assert!(!pane.retry_with_password(generation, password(PASSWORD_SENTINEL)));
    assert!(!pane.retry_restored_with_password(
        generation,
        &gate,
        None,
        password(PASSWORD_SENTINEL)
    ));
    assert!(!pane.retry_restored_with_password(0, &gate, Some(size), password(PASSWORD_SENTINEL)));
    assert!(!pane.retry_restored_with_password(
        generation,
        &BatchLaunch::new(),
        Some(size),
        password(PASSWORD_SENTINEL)
    ));
    assert!(!pane.retry_restored_with_passphrase(
        generation,
        &gate,
        Some(size),
        phrase("wrong type")
    ));
    assert!(!pane.poll(Some(size)));
    assert!(fixture.events.try_recv().is_err());
    assert!(pane.retry_restored_with_password(
        generation,
        &gate,
        Some(size),
        password(PASSWORD_SENTINEL)
    ));
    assert_eq!(pane.generation(), generation + 1);
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Connected).await;
    assert!(matches!(gate.snapshot().decision, Decision::Ack(_)));
    assert_eq!(fixture.event().await, Seen::PasswordAttempt);
    assert_eq!(fixture.event().await, Seen::Pty(80, 24));
    assert!(pane.disconnect());
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Closed(None)).await;
    while fixture.event().await != Seen::Closed {}
    fixture.done_with_all_events_drained().await;
}

#[tokio::test]
async fn restored_encrypted_key_rechecks_pin_before_one_shot_phrase() {
    use session_core::batch_launch::BatchLaunch;
    let mut fixture = Fixture::with_key(false, 2, true, Some(SYNTHETIC_PASSPHRASE)).await;
    let mut pane = PaneSession::new_parked_ssh(fixture.target.clone());
    let size = Viewport::new(80, 24);
    let gate = BatchLaunch::new();
    assert!(pane.admit_restored(0, gate.clone(), Some(size)));
    wait_pane(&mut pane, size, |p| {
        p.status() == &PaneStatus::PassphraseRequired
    })
    .await;
    assert_eq!(fixture.event().await, Seen::Closed);
    let generation = pane.generation();
    assert!(!pane.retry_with_passphrase(generation, phrase(SYNTHETIC_PASSPHRASE)));
    assert!(!pane.retry_restored_with_passphrase(
        generation,
        &gate,
        None,
        phrase(SYNTHETIC_PASSPHRASE)
    ));
    assert!(!pane.retry_restored_with_passphrase(
        generation - 1,
        &gate,
        Some(size),
        phrase(SYNTHETIC_PASSPHRASE)
    ));
    // A changed pin must be rejected before the vanished private key is read.
    std::fs::remove_file(fixture.identity()).unwrap();
    assert!(pane.retry_restored_with_passphrase(
        generation,
        &gate,
        Some(size),
        phrase(SYNTHETIC_PASSPHRASE)
    ));
    wait_pane(
        &mut pane,
        size,
        |p| matches!(p.status(), PaneStatus::Failed(message) if message.contains("主机指纹不匹配")),
    )
    .await;
    assert_eq!(fixture.event().await, Seen::Closed);
    assert!(!pane.reconnect());
    assert!(!pane.poll(Some(size)));
    fixture.done_with_all_events_drained().await;
}

async fn exec_outcome(
    task: &mut session_core::remote_exec::ExecTask,
) -> session_core::remote_exec::Outcome {
    timeout(Duration::from_secs(5), async {
        loop {
            if let Some(outcome) = task.poll() {
                return outcome;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn reviewed_exec_is_separate_bounded_and_exact_generation() {
    use session_core::remote_exec::{Admission, IncompleteReason, Outcome, ReviewedCommand};
    fn cmd(text: &str) -> ReviewedCommand {
        ReviewedCommand::new(text.into()).unwrap()
    }
    let mut fixture = Fixture::new(false).await;
    let mut pane = PaneSession::new(fixture.target.clone());
    let size = Viewport::new(40, 12);
    assert!(matches!(
        pane.exec_reviewed(0, cmd("fixture-ok")),
        Err(Admission::NotConnected)
    ));
    assert!(matches!(
        PaneSession::new_local().exec_reviewed(0, cmd("fixture-ok")),
        Err(Admission::NotConnected)
    ));
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Connected).await;
    assert_eq!(fixture.event().await, Seen::Auth);
    assert_eq!(fixture.event().await, Seen::Pty(40, 12));
    assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
    let generation = pane.generation();
    assert!(matches!(
        pane.exec_reviewed(generation + 1, cmd("fixture-ok")),
        Err(Admission::Stale)
    ));
    assert!(fixture.events.try_recv().is_err());

    for (command, expected) in [
        (
            "fixture-ok",
            Outcome::Completed {
                stdout: b"stdout fixture".to_vec(),
                stderr: b"stderr fixture".to_vec(),
                exit_status: 7,
            },
        ),
        ("fixture-reject", Outcome::Rejected),
        (
            "fixture-no-status",
            Outcome::Incomplete {
                reason: IncompleteReason::Protocol,
                may_have_run: true,
            },
        ),
        (
            "fixture-pre-ack",
            Outcome::Incomplete {
                reason: IncompleteReason::Protocol,
                may_have_run: true,
            },
        ),
        (
            "fixture-over-limit",
            Outcome::Incomplete {
                reason: IncompleteReason::OutputLimit,
                may_have_run: true,
            },
        ),
    ] {
        let mut job = pane
            .exec_reviewed(generation, cmd(command))
            .unwrap_or_else(|e| panic!("{command}: {e:?}"));
        assert_eq!(
            fixture.event().await,
            Seen::Exec(command.as_bytes().to_vec())
        );
        assert_eq!(exec_outcome(&mut job).await, expected);
        assert_eq!(pane.status(), &PaneStatus::Connected);
        assert!(fixture.events.try_recv().is_err());
    }
    let mut task = pane.exec_reviewed(generation, cmd("fixture-hold")).unwrap();
    assert_eq!(fixture.event().await, Seen::Exec(b"fixture-hold".to_vec()));
    assert!(matches!(
        pane.exec_reviewed(generation, cmd("fixture-ok")),
        Err(Admission::Busy)
    ));
    // PTY input and a real SFTP listing complete while an exec has no output.
    assert!(pane.input(Input::Bytes(b"only-left".to_vec())));
    assert_eq!(fixture.event().await, Seen::Bytes(b"only-left".to_vec()));
    let mut listing = pane.list(".").unwrap();
    timeout(Duration::from_secs(3), async {
        loop {
            if let Some(result) = listing.poll() {
                assert!(result.is_ok());
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    task.cancel();
    assert_eq!(
        exec_outcome(&mut task).await,
        Outcome::Incomplete {
            reason: IncompleteReason::Cancelled,
            may_have_run: true
        }
    );
    assert_eq!(pane.status(), &PaneStatus::Connected);
    // This fixture's russh server removes a client-closed channel without
    // an explicit close reply. The exec lane stays bounded, but PTY remains usable.
    assert!(matches!(
        pane.exec_reviewed(generation, cmd("fixture-ok")),
        Err(Admission::Busy)
    ));
    assert!(pane.input(Input::Bytes(b"only-right".to_vec())));
    assert_eq!(fixture.event().await, Seen::Bytes(b"only-right".to_vec()));
    assert!(pane.disconnect());
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Closed(None)).await;
    assert_eq!(fixture.event().await, Seen::Closed);
    fixture.done_with_all_events_drained().await;
}

#[tokio::test]
async fn reviewed_exec_connection_retirement_never_replays_on_fresh_generation() {
    use session_core::remote_exec::{Admission, Outcome, ReviewedCommand};
    fn cmd(text: &str) -> ReviewedCommand {
        ReviewedCommand::new(text.into()).unwrap()
    }
    let mut fixture = Fixture::with_attempts(false, 2, false).await;
    let mut pane = PaneSession::new(fixture.target.clone());
    let size = Viewport::new(40, 12);
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Connected).await;
    assert_eq!(fixture.event().await, Seen::Auth);
    assert_eq!(fixture.event().await, Seen::Pty(40, 12));
    assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
    let old = pane.generation();
    let mut task = pane.exec_reviewed(old, cmd("fixture-hold")).unwrap();
    assert_eq!(fixture.event().await, Seen::Exec(b"fixture-hold".to_vec()));
    assert!(pane.disconnect());
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Closed(None)).await;
    assert_eq!(fixture.event().await, Seen::Closed);
    assert!(matches!(
        exec_outcome(&mut task).await,
        Outcome::Incomplete {
            may_have_run: true,
            ..
        }
    ));
    assert!(pane.reconnect());
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Connected).await;
    assert_eq!(fixture.event().await, Seen::Auth);
    assert_eq!(fixture.event().await, Seen::Pty(40, 12));
    assert!(matches!(fixture.event().await, Seen::Bytes(_)));
    assert!(matches!(
        pane.exec_reviewed(old, cmd("fixture-ok")),
        Err(Admission::Stale)
    ));
    assert!(fixture.events.try_recv().is_err());
    assert!(pane.disconnect());
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Closed(None)).await;
    assert_eq!(fixture.event().await, Seen::Closed);
    fixture.done_with_all_events_drained().await;
}

#[tokio::test]
async fn reviewed_exec_absolute_timeout_does_not_stop_pty() {
    use session_core::remote_exec::{IncompleteReason, Outcome, ReviewedCommand};
    let mut fixture = Fixture::new(false).await;
    let mut pane = PaneSession::new(fixture.target.clone());
    let size = Viewport::new(40, 12);
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Connected).await;
    assert_eq!(fixture.event().await, Seen::Auth);
    assert_eq!(fixture.event().await, Seen::Pty(40, 12));
    assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
    let now = std::time::Instant::now();
    let mut task = pane
        .exec_reviewed(
            pane.generation(),
            ReviewedCommand::new("fixture-hold".into()).unwrap(),
        )
        .unwrap();
    assert_eq!(fixture.event().await, Seen::Exec(b"fixture-hold".to_vec()));
    let outcome = timeout(Duration::from_secs(13), async {
        loop {
            if let Some(outcome) = task.poll() {
                return outcome;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        outcome,
        Outcome::Incomplete {
            reason: IncompleteReason::TimedOut,
            may_have_run: true
        }
    );
    assert!(now.elapsed() >= Duration::from_secs(9));
    assert_eq!(pane.status(), &PaneStatus::Connected);
    assert!(pane.input(Input::Bytes(b"only-left".to_vec())));
    assert_eq!(fixture.event().await, Seen::Bytes(b"only-left".to_vec()));
    assert!(pane.disconnect());
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Closed(None)).await;
    assert_eq!(fixture.event().await, Seen::Closed);
    fixture.done_with_all_events_drained().await;
}

#[tokio::test]
async fn fixed_mcp_monitor_review_observes_actual_exec_and_rejects_retired_identity() {
    use session_core::{
        MonitorError, MonitorLease, MonitorTask,
        profiles::{Profile, ProfileAuth, ProfileStore},
    };
    use tokio_util::sync::CancellationToken;
    let mut fixture = Fixture::with_attempts(false, 3, false).await;
    let tmp = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    let root = tmp.path().canonicalize().unwrap();
    #[cfg(windows)]
    let root = tmp.path().to_path_buf();
    let mut store = ProfileStore::at(root.join("profiles.json")).unwrap();
    let TargetAuth::PrivateKey(identity) = &fixture.target.auth else {
        panic!("key fixture")
    };
    let id = store
        .insert_with_id(Profile {
            label: "fixed monitor fixture".into(),
            address: fixture.target.address.clone(),
            user: fixture.target.user.clone(),
            auth: ProfileAuth::PrivateKey,
            identity: Some(identity.clone()),
            host_key: fixture.target.host_key.to_string(),
            proxy: None,
            jump_profile_id: None,
            vault_password_ref: None,
            advanced: None,
            initial_dir: None,
        })
        .unwrap();
    let row = store.get_by_id(&id).unwrap().clone();
    store.verify_records(std::slice::from_ref(&row)).unwrap();
    let mut pane = PaneSession::new(fixture.target.clone());
    let size = Viewport::new(40, 12);
    let generation = {
        wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Connected).await;
        assert_eq!(fixture.event().await, Seen::Auth);
        assert_eq!(fixture.event().await, Seen::Pty(40, 12));
        assert!(matches!(fixture.event().await, Seen::Bytes(_)));
        pane.generation()
    };
    let parent = CancellationToken::new();
    let lease = || MonitorLease::new(&parent, std::time::Instant::now() + Duration::from_secs(30));
    let mut changed = row.clone();
    changed.profile.label = "changed fixture".into();
    let review = pane.prepare_mcp_monitor(&row, generation, lease()).unwrap();
    assert!(matches!(
        review.dispatch(true, &pane, &changed),
        Err(MonitorError::StaleBeforeAdmission)
    ));
    let review = pane.prepare_mcp_monitor(&row, generation, lease()).unwrap();
    assert!(matches!(
        review.dispatch(false, &pane, &row),
        Err(MonitorError::Declined)
    ));
    assert!(matches!(
        pane.prepare_mcp_monitor(
            &row,
            generation,
            MonitorLease::new(&parent, std::time::Instant::now())
        ),
        Err(MonitorError::StaleBeforeAdmission)
    ));
    let revoke_parent = CancellationToken::new();
    let review = pane
        .prepare_mcp_monitor(
            &row,
            generation,
            MonitorLease::new(
                &revoke_parent,
                std::time::Instant::now() + Duration::from_secs(30),
            ),
        )
        .unwrap();
    revoke_parent.cancel();
    assert!(matches!(
        review.dispatch(true, &pane, &row),
        Err(MonitorError::StaleBeforeAdmission)
    ));
    assert!(fixture.events.try_recv().is_err());

    let review = pane.prepare_mcp_monitor(&row, generation, lease()).unwrap();
    let expected = format!("sh -c '{}'", review.script().replace('\'', "'\\''"));
    let mut task: MonitorTask = review.dispatch(true, &pane, &row).unwrap();
    assert_eq!(fixture.event().await, Seen::Exec(expected.into_bytes()));
    let disclosure = timeout(Duration::from_secs(5), async {
        loop {
            if let Some(result) = task.poll(Some((&pane, &row))) {
                return result.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(disclosure.preview(&pane, &changed).is_none());
    let shown = disclosure.preview(&pane, &row).unwrap().to_owned();
    assert!(shown.contains("fixture-host"));
    assert!(!shown.contains("UNEXPORTED-source"));
    let approved = disclosure.approve(true, &pane, &row).unwrap();
    assert_eq!(approved.into_snapshot(&pane, &row).unwrap().json(), shown);

    let review_a = pane.prepare_mcp_monitor(&row, generation, lease()).unwrap();
    let review_b = pane.prepare_mcp_monitor(&row, generation, lease()).unwrap();
    assert!(pane.disconnect());
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Closed(None)).await;
    assert_eq!(fixture.event().await, Seen::Closed);
    assert!(pane.reconnect());
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Connected).await;
    assert_eq!(fixture.event().await, Seen::Auth);
    assert_eq!(fixture.event().await, Seen::Pty(40, 12));
    assert!(matches!(fixture.event().await, Seen::Bytes(_)));
    assert!(matches!(
        review_a.dispatch(true, &pane, &row),
        Err(MonitorError::StaleBeforeAdmission)
    ));
    assert!(fixture.events.try_recv().is_err());
    assert!(pane.disconnect());
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Closed(None)).await;
    assert_eq!(fixture.event().await, Seen::Closed);

    // Same saved row, address, key, and numeric generation in a different
    // real pane are insufficient: its shell ACK Arc has a different identity.
    let mut replacement = PaneSession::new(fixture.target.clone());
    wait_pane(&mut replacement, size, |p| {
        p.status() == &PaneStatus::Connected
    })
    .await;
    assert_eq!(fixture.event().await, Seen::Auth);
    assert_eq!(fixture.event().await, Seen::Pty(40, 12));
    assert!(matches!(fixture.event().await, Seen::Bytes(_)));
    assert_eq!(replacement.generation(), generation);
    assert!(matches!(
        review_b.dispatch(true, &replacement, &row),
        Err(MonitorError::StaleBeforeAdmission)
    ));
    assert!(fixture.events.try_recv().is_err());

    let cancel_parent = CancellationToken::new();
    let review = replacement
        .prepare_mcp_monitor(
            &row,
            generation,
            MonitorLease::new(
                &cancel_parent,
                std::time::Instant::now() + Duration::from_secs(30),
            ),
        )
        .unwrap();
    let mut cancelled = review.dispatch(true, &replacement, &row).unwrap();
    assert!(matches!(fixture.event().await, Seen::Exec(_)));
    cancel_parent.cancel();
    let result = timeout(Duration::from_secs(5), async {
        loop {
            if let Some(result) = cancelled.poll(Some((&replacement, &row))) {
                return result;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(matches!(
        result,
        Err(MonitorError::RetiredAfterAdmission { may_have_run: true })
    ));
    assert!(replacement.disconnect());
    wait_pane(&mut replacement, size, |p| {
        p.status() == &PaneStatus::Closed(None)
    })
    .await;
    assert_eq!(fixture.event().await, Seen::Closed);
    fixture.done_with_all_events_drained().await;
}

#[tokio::test]
async fn fixed_host_monitor_uses_live_exec_channel_and_returns_synthetic_metrics() {
    use session_core::remote_monitor::{command, from_outcome};
    let mut fixture = Fixture::new(false).await;
    let mut pane = PaneSession::new(fixture.target.clone());
    let size = Viewport::new(40, 12);
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Connected).await;
    assert_eq!(fixture.event().await, Seen::Auth);
    assert_eq!(fixture.event().await, Seen::Pty(40, 12));
    assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
    let mut task = pane.exec_reviewed(pane.generation(), command()).unwrap();
    let Seen::Exec(actual) = fixture.event().await else {
        panic!("Expected independent exec")
    };
    let text = std::str::from_utf8(&actual).unwrap();
    assert!(text.starts_with("sh -c 'LC_ALL=C; export LC_ALL"));
    for file in [
        "/proc/stat",
        "/proc/loadavg",
        "/proc/meminfo",
        "/etc/os-release",
    ] {
        assert!(text.contains(file));
    }
    let data = from_outcome(exec_outcome(&mut task).await).unwrap();
    assert_eq!(data.hostname.as_deref(), Some("fixture-monitor"));
    assert_eq!(data.os.as_deref(), Some("Fixture Linux"));
    assert_eq!(data.cpu.unwrap().logical_cores(), 1);
    assert_eq!(data.memory.unwrap().used_bytes(), Some(512 * 1024));
    assert!(pane.disconnect());
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Closed(None)).await;
    assert_eq!(fixture.event().await, Seen::Closed);
    fixture.done_with_all_events_drained().await;
}

#[tokio::test]
async fn detailed_monitor_reads_synthetic_sections_on_same_authenticated_connection() {
    use session_core::remote_monitor::{detailed_command, from_detailed_outcome};
    let mut fixture = Fixture::new(false).await;
    let mut pane = PaneSession::new(fixture.target.clone());
    let size = Viewport::new(40, 12);
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Connected).await;
    assert_eq!(fixture.event().await, Seen::Auth);
    assert_eq!(fixture.event().await, Seen::Pty(40, 12));
    assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
    let mut task = pane
        .exec_reviewed(pane.generation(), detailed_command())
        .unwrap();
    let Seen::Exec(actual) = fixture.event().await else {
        panic!("Expected detailed exec")
    };
    let text = std::str::from_utf8(&actual).unwrap();
    assert!(
        text.contains("/proc/diskstats")
            && text.contains("/proc/net/dev")
            && text.contains("ps -eo pid=")
    );
    assert!(!text.contains("args=") && !text.contains("kill ") && !text.contains("ip route get"));
    let d = from_detailed_outcome(exec_outcome(&mut task).await).unwrap();
    assert_eq!(d.host.hostname.as_deref(), Some("fixture-monitor"));
    assert_eq!(d.cpu_model.as_deref(), Some("Fixture CPU"));
    assert_eq!(d.current_frequency_mhz, Some(1500.));
    assert_eq!(d.mounts[0].mount_point, "/");
    assert_eq!(d.network[0].rx_bytes, Some(1000));
    assert_eq!(d.processes[0].command, "process name");
    assert!(d.section_errors.is_empty());
    assert!(pane.disconnect());
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Closed(None)).await;
    assert_eq!(fixture.event().await, Seen::Closed);
    fixture.done_with_all_events_drained().await;
}

#[path = "support/ppk_runtime.rs"]
mod ppk_runtime;

async fn wait_ppk_pane(
    pane: &mut PaneSession,
    size: Viewport,
    ready: impl Fn(&PaneSession) -> bool,
) {
    // Native handshake has its own 20s cap; allow debug-build scheduling margin.
    timeout(Duration::from_secs(25), async {
        while !ready(pane) {
            pane.poll(Some(size));
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "PPK pane did not enter expected status: {:?}",
            pane.status()
        )
    });
}

#[tokio::test]
async fn ppk_v2_rsa_and_v3_ed25519_authenticate_on_actual_ssh() {
    let size = Viewport::new(80, 24);
    let (clear, _) = ppk_runtime::ed25519_pair();
    let (rsa, _) = ppk_runtime::clear_rsa_v2();
    for text in [rsa.as_str(), clear.as_str()] {
        let mut fixture = Fixture::with_ppk(1, false, text, text).await;
        let mut pane = PaneSession::new(fixture.target.clone());
        wait_ppk_pane(&mut pane, size, |p| p.status() == &PaneStatus::Connected).await;
        assert_eq!(fixture.event().await, Seen::Auth);
        assert_eq!(fixture.event().await, Seen::Pty(80, 24));
        assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
        assert!(pane.disconnect());
        wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Closed(None)).await;
        fixture.done().await;
    }
}

#[tokio::test]
async fn ppk_encrypted_wrong_then_correct_one_shot() {
    let (clear, encrypted) = ppk_runtime::ed25519_pair();
    let mut fixture = Fixture::with_ppk(3, false, &encrypted, &clear).await;
    let size = Viewport::new(80, 24);
    let mut pane = PaneSession::new(fixture.target.clone());
    wait_ppk_pane(&mut pane, size, |p| {
        p.status() == &PaneStatus::PassphraseRequired
    })
    .await;
    assert_eq!(fixture.event().await, Seen::Closed);
    assert!(pane.retry_with_passphrase(pane.generation(), phrase("wrong")));
    wait_ppk_pane(&mut pane, size, |p| {
        p.status() == &PaneStatus::PassphraseRejected
    })
    .await;
    assert_eq!(fixture.event().await, Seen::Closed);
    assert!(pane.retry_with_passphrase(pane.generation(), phrase("123")));
    wait_ppk_pane(&mut pane, size, |p| p.status() == &PaneStatus::Connected).await;
    assert_eq!(fixture.event().await, Seen::Auth);
    assert_eq!(fixture.event().await, Seen::Pty(80, 24));
    assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
    assert!(pane.disconnect());
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Closed(None)).await;
    fixture.done().await;
}

#[tokio::test]
async fn ppk_retry_rechecks_rotated_pin_before_key_read_and_rejects_plaintext_replacement() {
    let size = Viewport::new(80, 24);
    for rotated in [true, false] {
        let (clear, encrypted) = ppk_runtime::ed25519_pair();
        let mut fixture = Fixture::with_ppk(2, rotated, &encrypted, &clear).await;
        let mut pane = PaneSession::new(fixture.target.clone());
        wait_ppk_pane(&mut pane, size, |p| {
            p.status() == &PaneStatus::PassphraseRequired
        })
        .await;
        assert_eq!(fixture.event().await, Seen::Closed);
        let reason = if rotated {
            std::fs::remove_file(fixture.identity()).unwrap();
            "主机指纹不匹配"
        } else {
            std::fs::write(fixture.identity(), clear.as_bytes()).unwrap();
            "私钥已变更"
        };
        assert!(pane.retry_with_passphrase(pane.generation(), phrase("123")));
        wait_ppk_pane(
            &mut pane,
            size,
            |p| matches!(p.status(),PaneStatus::Failed(message) if message.contains(reason)),
        )
        .await;
        // No auth, channel, PTY, or other protocol events.
        assert_eq!(fixture.event().await, Seen::Closed);
        fixture.done_with_all_events_drained().await;
    }
}

#[tokio::test]
async fn malformed_ppk_cost_is_refused_without_prompt_or_auth() {
    let (clear, encrypted) = ppk_runtime::ed25519_pair();
    let text = zeroize::Zeroizing::new(
        encrypted.replace("Argon2-Memory: 64", "Argon2-Memory: 4294967295"),
    );
    let mut fixture = Fixture::with_ppk(1, false, &text, &clear).await;
    let size = Viewport::new(80, 24);
    let mut pane = PaneSession::new(fixture.target.clone());
    wait_ppk_pane(
        &mut pane,
        size,
        |p| matches!(p.status(),PaneStatus::Failed(message) if message.contains("加密参数")),
    )
    .await;
    assert_eq!(fixture.event().await, Seen::Closed);
    assert_eq!(
        fixture
            .channel_count
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
    fixture.done_with_all_events_drained().await;
}

// Same serialized worker-permit fixture as ordinary discover/verify/login.
// All data is synthetic, loopback only, and no PTY or exec is opened.
async fn advanced_direct_diagnostic_fixture() {
    use session_core::profiles::{Profile, ProfileAuth};
    use session_core::terminal_encoding::TerminalEncoding;
    use session_core::{
        AttemptInputs, TestOutcome, discover_advanced_host, test_advanced_login_with_inputs,
        verify_advanced_host,
    };
    use std::sync::atomic::Ordering;
    use tokio::io::AsyncReadExt;

    let mut fixture = Fixture::with_password(5, false, PasswordReply::Password).await;
    let pin = fixture.target.host_key;
    let mut profile = Profile {
        label: "advanced diagnostic".into(),
        address: fixture.target.address.clone(),
        user: fixture.target.user.clone(),
        auth: ProfileAuth::Password,
        identity: None,
        host_key: pin.to_string(),
        proxy: None,
        jump_profile_id: None,
        vault_password_ref: None,
        advanced: Some(Box::new(gbk_options())),
        initial_dir: None,
    };
    let mut partial = profile.clone();
    partial.host_key.clear();
    partial.user.clear();
    partial.label.clear();
    assert_eq!(
        await_connection_test(discover_advanced_host(&partial).unwrap()).await,
        TestOutcome::ObservedUnverified(pin)
    );
    assert_eq!(fixture.event().await, Seen::Closed);
    assert_eq!(
        await_connection_test(verify_advanced_host(&profile).unwrap()).await,
        TestOutcome::PinVerified
    );
    assert_eq!(fixture.event().await, Seen::Closed);
    let mut wrong = profile.clone();
    wrong.host_key = Fingerprint::Sha256([2; 32]).to_string();
    assert_eq!(
        await_connection_test(
            test_advanced_login_with_inputs(
                &wrong,
                AttemptInputs::new().with_password(password(PASSWORD_SENTINEL))
            )
            .unwrap()
        )
        .await,
        TestOutcome::PinMismatch(pin)
    );
    assert_eq!(fixture.event().await, Seen::Closed);
    assert_eq!(
        await_connection_test(
            test_advanced_login_with_inputs(&profile, AttemptInputs::new()).unwrap()
        )
        .await,
        TestOutcome::PasswordRequired
    );
    assert_eq!(fixture.event().await, Seen::Closed);
    assert_eq!(
        await_connection_test(
            test_advanced_login_with_inputs(
                &profile,
                AttemptInputs::new().with_password(password(PASSWORD_SENTINEL))
            )
            .unwrap()
        )
        .await,
        TestOutcome::Authenticated
    );
    assert_eq!(fixture.event().await, Seen::PasswordAttempt);
    assert_eq!(fixture.event().await, Seen::Closed);
    assert_eq!(fixture.channel_count.load(Ordering::Relaxed), 0);
    fixture.done_with_all_events_drained().await;

    let mut key = Fixture::with_attempts(false, 2, false).await;
    profile.address = key.target.address.clone();
    profile.user = key.target.user.clone();
    profile.auth = ProfileAuth::PrivateKey;
    profile.identity = Some(key.identity().with_file_name("never-read-key"));
    profile.host_key = Fingerprint::Sha256([3; 32]).to_string();
    // If key reading preceded pin rejection this would report key failure.
    assert_eq!(
        await_connection_test(
            test_advanced_login_with_inputs(&profile, AttemptInputs::new()).unwrap()
        )
        .await,
        TestOutcome::PinMismatch(key.target.host_key)
    );
    assert_eq!(key.event().await, Seen::Closed);
    profile.identity = Some(key.identity().to_path_buf());
    profile.host_key = key.target.host_key.to_string();
    assert_eq!(
        await_connection_test(
            test_advanced_login_with_inputs(&profile, AttemptInputs::new()).unwrap()
        )
        .await,
        TestOutcome::Authenticated
    );
    assert_eq!(key.event().await, Seen::Auth);
    assert_eq!(key.event().await, Seen::Closed);
    assert_eq!(key.channel_count.load(Ordering::Relaxed), 0);
    key.done_with_all_events_drained().await;

    // A real stalled socket proves connect-specific deadline, before auth.
    for cancel in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        profile.address = listener.local_addr().unwrap().to_string();
        profile.advanced = Some(Box::new(
            session_core::ssh_advanced::AdvancedOptions::new(
                1000,
                3000,
                5000,
                TerminalEncoding::Gbk,
            )
            .unwrap(),
        ));
        assert!(session_core::test_login_with_inputs(&profile, AttemptInputs::new()).is_err());
        let mut unsupported = profile.clone();
        unsupported.proxy = Some(Box::new(session_core::proxy::ProxyRoute {
            kind: session_core::proxy::ProxyKind::HttpConnect,
            address: profile.address.clone(),
            auth_mode: session_core::proxy::ProxyAuthMode::NoAuth,
        }));
        assert!(discover_advanced_host(&unsupported).is_err());
        assert!(verify_advanced_host(&unsupported).is_err());
        assert!(test_advanced_login_with_inputs(&unsupported, AttemptInputs::new()).is_err());
        assert!(
            timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err()
        );
        let task = verify_advanced_host(&profile).unwrap();
        let (mut socket, _) = timeout(Duration::from_secs(2), listener.accept())
            .await
            .unwrap()
            .unwrap();
        if cancel {
            task.cancel();
        }
        assert_eq!(
            await_connection_test(task).await,
            if cancel {
                TestOutcome::AdvancedCancelledBeforeAuth
            } else {
                TestOutcome::AdvancedConnectTimedOut
            }
        );
        let mut bytes = Vec::new();
        let closed = timeout(Duration::from_secs(3), socket.read_to_end(&mut bytes))
            .await
            .unwrap();
        assert!(
            closed.is_ok()
                || closed
                    .as_ref()
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionReset)
        );
        assert!(bytes.len() < 1024); // client banner only
    }

    // Actual delayed password submission: exactly one auth attempt and
    // possible-submission receipt, no channel, retry, or alternative method.
    for cancel in [false, true] {
        let mut delayed = Fixture::with_password(1, false, PasswordReply::Delayed).await;
        profile.address = delayed.target.address.clone();
        profile.user = delayed.target.user.clone();
        profile.auth = ProfileAuth::Password;
        profile.identity = None;
        profile.host_key = delayed.target.host_key.to_string();
        profile.advanced = Some(Box::new(
            session_core::ssh_advanced::AdvancedOptions::new(
                4000,
                1000,
                5000,
                TerminalEncoding::Gbk,
            )
            .unwrap(),
        ));
        let task = test_advanced_login_with_inputs(
            &profile,
            AttemptInputs::new().with_password(password(PASSWORD_SENTINEL)),
        )
        .unwrap();
        assert_eq!(delayed.event().await, Seen::PasswordAttempt);
        if cancel {
            task.cancel();
        }
        assert_eq!(
            await_connection_test(task).await,
            if cancel {
                TestOutcome::AdvancedCancelledPossiblySubmitted
            } else {
                TestOutcome::AdvancedAuthTimedOutPossiblySubmitted
            }
        );
        assert_eq!(delayed.event().await, Seen::Closed);
        assert_eq!(delayed.channel_count.load(Ordering::Relaxed), 0);
        delayed.done_with_all_events_drained().await;
    }
}

// In the same serialized connection-test function (shared one-worker permit),
// exercise the actual russh handshake through a disposable local HTTP relay.
async fn connection_test_through_proxy_fixture() {
    use session_core::{
        TestOutcome, discover_host_routed,
        profiles::{Profile, ProfileAuth},
        proxy::{ProxyEndpoint, ProxyError, ProxyKind, ProxyRoute},
        test_login, test_login_through_proxy, verify_host_routed,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional};
    async fn proxy(address: String, allow: bool) -> (ProxyEndpoint, String, JoinHandle<()>) {
        // Fixture only, never contact an arbitrary peer supplied in CONNECT.
        let destination: std::net::SocketAddr = address.parse().unwrap();
        assert!(destination.ip().is_loopback());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            let (mut client, _) = listener.accept().await.unwrap();
            let mut header = Vec::new();
            while !header.ends_with(b"\r\n\r\n") {
                assert!(header.len() < 8192);
                header.push(client.read_u8().await.unwrap());
            }
            let text = std::str::from_utf8(&header).unwrap();
            assert!(text.starts_with(&format!("CONNECT {destination} HTTP/1.1\r\n")));
            assert!(!text.contains("Proxy-Authorization:"));
            if !allow {
                client
                    .write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n")
                    .await
                    .unwrap();
                return;
            }
            let mut upstream = tokio::net::TcpStream::connect(destination).await.unwrap();
            client
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await
                .unwrap();
            let _ = copy_bidirectional(&mut client, &mut upstream).await;
        });
        (
            ProxyEndpoint::new("127.0.0.1", port).unwrap(),
            format!("127.0.0.1:{port}"),
            task,
        )
    }
    for wrong in [false, true] {
        let mut fixture = Fixture::new(false).await;
        let fingerprint = fixture.target.host_key;
        let p = Profile {
            label: "proxy fixture".into(),
            address: fixture.target.address.clone(),
            user: fixture.target.user.clone(),
            auth: ProfileAuth::PrivateKey,
            identity: Some(fixture.identity().to_path_buf()),
            host_key: if wrong {
                Fingerprint::Sha256([0; 32]).to_string()
            } else {
                fingerprint.to_string()
            },
            proxy: None,
            jump_profile_id: None,
            vault_password_ref: None,
            advanced: None,
            initial_dir: None,
        };
        if wrong {
            std::fs::remove_file(fixture.identity()).unwrap();
        }
        let (endpoint, _, worker) = proxy(p.address.clone(), true).await;
        let outcome = await_connection_test(
            test_login_through_proxy(&p, None, endpoint, ProxyKind::HttpConnect, None).unwrap(),
        )
        .await;
        if wrong {
            assert_eq!(outcome, TestOutcome::PinMismatch(fingerprint));
        } else {
            assert_eq!(outcome, TestOutcome::Authenticated);
            assert_eq!(fixture.event().await, Seen::Auth);
        }
        assert_eq!(fixture.event().await, Seen::Closed);
        assert_eq!(
            fixture
                .channel_count
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );
        fixture.done_with_all_events_drained().await;
        timeout(Duration::from_secs(3), worker)
            .await
            .unwrap()
            .unwrap();
    }
    let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let p = Profile {
        label: "proxy rejection".into(),
        address: target.local_addr().unwrap().to_string(),
        user: "fixture".into(),
        auth: ProfileAuth::Password,
        identity: None,
        host_key: Fingerprint::Sha256([0; 32]).to_string(),
        proxy: None,
        jump_profile_id: None,
        vault_password_ref: None,
        advanced: None,
        initial_dir: None,
    };
    let (endpoint, _, worker) = proxy(p.address.clone(), false).await;
    assert_eq!(
        await_connection_test(
            test_login_through_proxy(&p, None, endpoint, ProxyKind::HttpConnect, None).unwrap()
        )
        .await,
        TestOutcome::ProxyFailed(ProxyError::HttpRejected(403))
    );
    assert!(
        timeout(Duration::from_millis(100), target.accept())
            .await
            .is_err(),
        "no direct target attempt on proxy rejection"
    );
    worker.await.unwrap();

    // A saved no-auth route is honoured by observation, pin verification,
    // login and the actual interactive connection. No local target DNS or
    // bypass to direct socket when the chosen proxy rejects the tunnel.
    for mode in 0..4 {
        let mut fixture = Fixture::new(false).await;
        let fingerprint = fixture.target.host_key;
        let (_, address, worker) = proxy(fixture.target.address.clone(), true).await;
        let mut p = Profile {
            label: "saved proxy".into(),
            address: fixture.target.address.clone(),
            user: fixture.target.user.clone(),
            auth: ProfileAuth::PrivateKey,
            identity: Some(fixture.identity().to_path_buf()),
            host_key: fingerprint.to_string(),
            proxy: Some(Box::new(ProxyRoute {
                kind: ProxyKind::HttpConnect,
                address,
                auth_mode: session_core::proxy::ProxyAuthMode::NoAuth,
            })),
            jump_profile_id: None,
            vault_password_ref: None,
            advanced: None,
            initial_dir: None,
        };
        if mode == 3 {
            p.host_key = Fingerprint::Sha256([0; 32]).to_string();
            std::fs::remove_file(fixture.identity()).unwrap();
        }
        let (task, expected) = match mode {
            0 => (
                discover_host_routed(&p.address, p.proxy.as_deref()).unwrap(),
                TestOutcome::ObservedUnverified(fingerprint),
            ),
            1 => (
                verify_host_routed(&p.address, fingerprint, p.proxy.as_deref()).unwrap(),
                TestOutcome::PinVerified,
            ),
            2 => (test_login(&p, None).unwrap(), TestOutcome::Authenticated),
            3 => (
                test_login(&p, None).unwrap(),
                TestOutcome::PinMismatch(fingerprint),
            ),
            _ => unreachable!(),
        };
        assert_eq!(await_connection_test(task).await, expected);
        if mode == 2 {
            assert_eq!(fixture.event().await, Seen::Auth);
        }
        assert_eq!(fixture.event().await, Seen::Closed);
        assert_eq!(
            fixture
                .channel_count
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );
        fixture.done_with_all_events_drained().await;
        timeout(Duration::from_secs(3), worker)
            .await
            .unwrap()
            .unwrap();
    }

    for wrong in [false, true] {
        let mut fixture = Fixture::new(false).await;
        let (_, address, worker) = proxy(fixture.target.address.clone(), true).await;
        let mut target = fixture.target.clone();
        target.proxy = Some(ProxyRoute {
            kind: ProxyKind::HttpConnect,
            address,
            auth_mode: session_core::proxy::ProxyAuthMode::NoAuth,
        });
        if wrong {
            target.host_key = Fingerprint::Sha256([0; 32]);
            std::fs::remove_file(fixture.identity()).unwrap();
        }
        let mut conn = Connection::start(target, Viewport::new(80, 24)).unwrap();
        if wrong {
            assert!(
                matches!(wait_status(&mut conn, |s| *s != Status::Connecting).await,
                Status::Failed(s) if s.contains("主机指纹不匹配"))
            );
        } else {
            assert_eq!(fixture.event().await, Seen::Auth);
            assert_eq!(fixture.event().await, Seen::Pty(80, 24));
            assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
            assert_eq!(
                wait_status(&mut conn, |s| *s != Status::Connecting).await,
                Status::Connected
            );
        }
        drop(conn);
        assert_eq!(fixture.event().await, Seen::Closed);
        fixture.done_with_all_events_drained().await;
        timeout(Duration::from_secs(3), worker)
            .await
            .unwrap()
            .unwrap();
    }

    for interactive in [false, true] {
        let (_, address, worker) = proxy(p.address.clone(), false).await;
        let mut routed = p.clone();
        routed.proxy = Some(Box::new(ProxyRoute {
            kind: ProxyKind::HttpConnect,
            address,
            auth_mode: session_core::proxy::ProxyAuthMode::NoAuth,
        }));
        if interactive {
            let mut conn =
                Connection::start(routed.target().unwrap(), Viewport::new(80, 24)).unwrap();
            assert!(
                matches!(wait_status(&mut conn, |s| *s != Status::Connecting).await,
                Status::Failed(s) if s.contains("未尝试直连"))
            );
        } else {
            assert_eq!(
                await_connection_test(test_login(&routed, None).unwrap()).await,
                TestOutcome::ProxyFailed(ProxyError::HttpRejected(403))
            );
        }
        assert!(
            timeout(Duration::from_millis(100), target.accept())
                .await
                .is_err()
        );
        worker.await.unwrap();
    }
}

#[tokio::test]
async fn authenticated_saved_proxy_requires_exact_method_before_any_socket() {
    use session_core::{
        AttemptInputs,
        proxy::{ProxyAuthMode, ProxyKind, ProxyRoute},
    };
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let routed = Target {
        address: target.local_addr().unwrap().to_string(),
        user: "fixture".into(),
        auth: TargetAuth::Password,
        host_key: Fingerprint::Sha256([0; 32]),
        proxy: Some(ProxyRoute {
            kind: ProxyKind::HttpConnect,
            address: proxy.local_addr().unwrap().to_string(),
            auth_mode: ProxyAuthMode::UserPassword,
        }),
    };
    let viewport = Viewport::new(80, 24);
    let mut missing = Connection::start(routed.clone(), viewport).unwrap();
    assert_eq!(
        wait_status(&mut missing, |s| *s != Status::Connecting).await,
        Status::ProxyCredentialRequired
    );
    let mut noauth = routed.clone();
    noauth.proxy.as_mut().unwrap().auth_mode = ProxyAuthMode::NoAuth;
    let mut invalid = Connection::start_with_inputs(
        noauth,
        viewport,
        AttemptInputs::new().with_proxy(synthetic_proxy_credential()),
    )
    .unwrap();
    assert!(matches!(
        wait_status(&mut invalid, |s| *s != Status::Connecting).await,
        Status::Failed(_)
    ));
    let mut direct = routed.clone();
    direct.proxy = None;
    let mut invalid = Connection::start_with_inputs(
        direct,
        viewport,
        AttemptInputs::new().with_proxy(synthetic_proxy_credential()),
    )
    .unwrap();
    assert!(matches!(
        wait_status(&mut invalid, |s| *s != Status::Connecting).await,
        Status::Failed(_)
    ));
    let invalid_http =
        session_core::proxy::ProxyCredential::new("bad:name".into(), "local-test-only".into())
            .unwrap();
    let mut invalid = Connection::start_with_inputs(
        routed,
        viewport,
        AttemptInputs::new().with_proxy(invalid_http),
    )
    .unwrap();
    assert!(matches!(
        wait_status(&mut invalid, |s| *s != Status::Connecting).await,
        Status::Failed(_)
    ));
    assert!(
        timeout(Duration::from_millis(100), proxy.accept())
            .await
            .is_err()
    );
    assert!(
        timeout(Duration::from_millis(100), target.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn authenticated_saved_proxy_real_ssh_fresh_pair_and_pin_first() {
    use session_core::{AttemptInputs, proxy::ProxyKind};
    let viewport = Viewport::new(80, 24);
    for kind in [ProxyKind::HttpConnect, ProxyKind::Socks5] {
        let mut fixture = Fixture::with_password(2, false, PasswordReply::Password).await;
        let (route, worker) =
            authenticated_proxy_fixture(&fixture.target.address, kind, AuthProxyReply::Accept)
                .await;
        let mut first = fixture.target.clone();
        first.proxy = Some(route);
        let mut conn = Connection::start_with_inputs(
            first,
            viewport,
            AttemptInputs::new().with_proxy(synthetic_proxy_credential()),
        )
        .unwrap();
        assert_eq!(
            wait_status(&mut conn, |s| *s != Status::Connecting).await,
            Status::PasswordRequired
        );
        assert_eq!(fixture.event().await, Seen::Closed);
        drop(conn);
        timeout(Duration::from_secs(3), worker)
            .await
            .unwrap()
            .unwrap();
        let (route, worker) =
            authenticated_proxy_fixture(&fixture.target.address, kind, AuthProxyReply::Accept)
                .await;
        let mut second = fixture.target.clone();
        second.proxy = Some(route);
        let mut conn = Connection::start_with_inputs(
            second,
            viewport,
            AttemptInputs::new()
                .with_proxy(synthetic_proxy_credential())
                .with_password(password(PASSWORD_SENTINEL)),
        )
        .unwrap();
        assert_eq!(fixture.event().await, Seen::PasswordAttempt);
        assert_eq!(fixture.event().await, Seen::Pty(80, 24));
        assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
        assert_eq!(
            wait_status(&mut conn, |s| *s != Status::Connecting).await,
            Status::Connected
        );
        drop(conn);
        assert_eq!(fixture.event().await, Seen::Closed);
        fixture.done_with_all_events_drained().await;
        timeout(Duration::from_secs(3), worker)
            .await
            .unwrap()
            .unwrap();

        let mut fixture = Fixture::new(false).await;
        std::fs::remove_file(fixture.identity()).unwrap();
        let (route, worker) =
            authenticated_proxy_fixture(&fixture.target.address, kind, AuthProxyReply::Accept)
                .await;
        let mut wrong = fixture.target.clone();
        wrong.proxy = Some(route);
        wrong.host_key = Fingerprint::Sha256([0; 32]);
        let mut conn = Connection::start_with_inputs(
            wrong,
            viewport,
            AttemptInputs::new().with_proxy(synthetic_proxy_credential()),
        )
        .unwrap();
        assert!(
            matches!(wait_status(&mut conn, |s| *s != Status::Connecting).await,Status::Failed(s) if s.contains("主机指纹不匹配"))
        );
        assert_eq!(fixture.event().await, Seen::Closed);
        assert_eq!(
            fixture
                .channel_count
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );
        fixture.done_with_all_events_drained().await;
        timeout(Duration::from_secs(3), worker)
            .await
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn authenticated_proxy_rejects_and_never_downgrades_or_connects_target() {
    use session_core::{AttemptInputs, proxy::ProxyKind};
    let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = target.local_addr().unwrap().to_string();
    for (kind, reply) in [
        (ProxyKind::HttpConnect, AuthProxyReply::Reject),
        (ProxyKind::Socks5, AuthProxyReply::Reject),
        (ProxyKind::Socks5, AuthProxyReply::Downgrade),
    ] {
        let (route, worker) = authenticated_proxy_fixture(&address, kind, reply).await;
        let mut conn = Connection::start_with_inputs(
            Target {
                address: address.clone(),
                user: "fixture".into(),
                auth: TargetAuth::Password,
                host_key: Fingerprint::Sha256([0; 32]),
                proxy: Some(route),
            },
            Viewport::new(80, 24),
            AttemptInputs::new()
                .with_proxy(synthetic_proxy_credential())
                .with_password(password(PASSWORD_SENTINEL)),
        )
        .unwrap();
        assert_eq!(
            wait_status(&mut conn, |s| *s != Status::Connecting).await,
            Status::ProxyCredentialRejected
        );
        timeout(Duration::from_secs(3), worker)
            .await
            .unwrap()
            .unwrap();
        assert!(
            timeout(Duration::from_millis(100), target.accept())
                .await
                .is_err()
        );
    }
}

// Called from the existing serialized connection test (single worker permit).
async fn authenticated_saved_proxy_test_api_fixture() {
    use session_core::{
        AttemptInputs, TestOutcome, discover_host_routed_with_credential,
        profiles::{Profile, ProfileAuth},
        proxy::ProxyKind,
        test_login_with_inputs, verify_host_routed_with_credential,
    };
    for mode in 0..3 {
        let mut fixture = Fixture::new(false).await;
        let pin = fixture.target.host_key;
        let (route, worker) = authenticated_proxy_fixture(
            &fixture.target.address,
            ProxyKind::HttpConnect,
            AuthProxyReply::Accept,
        )
        .await;
        let p = Profile {
            label: "auth-proxy-test".into(),
            address: fixture.target.address.clone(),
            user: fixture.target.user.clone(),
            auth: ProfileAuth::PrivateKey,
            identity: Some(fixture.identity().to_path_buf()),
            host_key: pin.to_string(),
            proxy: Some(Box::new(route)),
            jump_profile_id: None,
            vault_password_ref: None,
            advanced: None,
            initial_dir: None,
        };
        let (task, expected) = match mode {
            0 => (
                discover_host_routed_with_credential(
                    &p.address,
                    p.proxy.as_deref(),
                    Some(synthetic_proxy_credential()),
                )
                .unwrap(),
                TestOutcome::ObservedUnverified(pin),
            ),
            1 => (
                verify_host_routed_with_credential(
                    &p.address,
                    pin,
                    p.proxy.as_deref(),
                    Some(synthetic_proxy_credential()),
                )
                .unwrap(),
                TestOutcome::PinVerified,
            ),
            2 => (
                test_login_with_inputs(
                    &p,
                    AttemptInputs::new().with_proxy(synthetic_proxy_credential()),
                )
                .unwrap(),
                TestOutcome::Authenticated,
            ),
            _ => unreachable!(),
        };
        assert_eq!(await_connection_test(task).await, expected);
        if mode == 2 {
            assert_eq!(fixture.event().await, Seen::Auth);
        }
        assert_eq!(fixture.event().await, Seen::Closed);
        assert_eq!(
            fixture
                .channel_count
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );
        fixture.done_with_all_events_drained().await;
        timeout(Duration::from_secs(3), worker)
            .await
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn pane_proxy_prompt_requires_fresh_pair_and_exact_phase_generation() {
    use session_core::{AttemptInputs, proxy::ProxyKind};
    let size = Viewport::new(80, 24);
    let mut fixture = Fixture::with_password(2, false, PasswordReply::Password).await;
    let (route, worker) = authenticated_proxy_fixture_n(
        &fixture.target.address,
        ProxyKind::HttpConnect,
        AuthProxyReply::Accept,
        2,
    )
    .await;
    let mut target = fixture.target.clone();
    target.proxy = Some(route);
    let mut pane = PaneSession::new(target);
    wait_pane(&mut pane, size, |p| {
        p.status() == &PaneStatus::ProxyCredentialRequired
    })
    .await;
    assert!(pane.requires_proxy_credential());
    let generation = pane.generation();
    assert!(!pane.retry_with_password(generation, password(PASSWORD_SENTINEL)));
    assert!(
        !pane.retry_with_inputs(
            generation,
            AttemptInputs::new()
                .with_proxy(synthetic_proxy_credential())
                .with_password(password(PASSWORD_SENTINEL))
        )
    );
    assert!(!pane.retry_with_inputs(
        generation + 1,
        AttemptInputs::new().with_proxy(synthetic_proxy_credential())
    ));
    assert!(pane.retry_with_inputs(
        generation,
        AttemptInputs::new().with_proxy(synthetic_proxy_credential())
    ));
    wait_pane(&mut pane, size, |p| {
        p.status() == &PaneStatus::PasswordRequired
    })
    .await;
    assert_eq!(fixture.event().await, Seen::Closed);
    let generation = pane.generation();
    assert!(!pane.retry_with_password(generation, password(PASSWORD_SENTINEL)));
    assert!(!pane.retry_with_inputs(
        generation,
        AttemptInputs::new().with_proxy(synthetic_proxy_credential())
    ));
    assert!(
        !pane.retry_with_inputs(
            generation - 1,
            AttemptInputs::new()
                .with_proxy(synthetic_proxy_credential())
                .with_password(password(PASSWORD_SENTINEL))
        )
    );
    assert!(
        pane.retry_with_inputs(
            generation,
            AttemptInputs::new()
                .with_proxy(synthetic_proxy_credential())
                .with_password(password(PASSWORD_SENTINEL))
        )
    );
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Connected).await;
    assert_eq!(fixture.event().await, Seen::PasswordAttempt);
    assert_eq!(fixture.event().await, Seen::Pty(80, 24));
    assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
    assert!(pane.disconnect());
    wait_pane(&mut pane, size, |p| {
        matches!(p.status(), PaneStatus::Closed(_))
    })
    .await;
    assert_eq!(fixture.event().await, Seen::Closed);
    fixture.done_with_all_events_drained().await;
    timeout(Duration::from_secs(3), worker)
        .await
        .unwrap()
        .unwrap();
}

// Independent pinned jump fixture. Parent direct-tcpip maps only an exact
// reviewed hostname/port to a known synthetic loopback SSH endpoint.
#[derive(Default)]
struct JumpCounts {
    auth: std::sync::atomic::AtomicUsize,
    direct: std::sync::atomic::AtomicUsize,
    session: std::sync::atomic::AtomicUsize,
}
struct JumpPeer {
    key: PublicKey,
    counts: Arc<JumpCounts>,
    expected_host: String,
    child: std::net::SocketAddr,
    deny: bool,
}
impl server::Handler for JumpPeer {
    type Error = russh::Error;
    async fn auth_publickey_offered(
        &mut self,
        user: &str,
        key: server::PublicKeyOffer<'_>,
    ) -> Result<Auth, Self::Error> {
        self.counts
            .auth
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(if user == "jumper" && key.public_key == &self.key {
            Auth::Accept
        } else {
            Auth::reject()
        })
    }
    async fn auth_publickey(
        &mut self,
        user: &str,
        key: server::VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        Ok(if user == "jumper" && key.public_key == &self.key {
            Auth::Accept
        } else {
            Auth::reject()
        })
    }
    async fn channel_open_session(
        &mut self,
        _: Channel<Msg>,
        _reply: server::ChannelOpenHandle,
        _: &mut Session,
    ) -> Result<(), Self::Error> {
        self.counts
            .session
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        host: &str,
        port: u32,
        _origin: &str,
        _origin_port: u32,
        reply: server::ChannelOpenHandle,
        _: &mut Session,
    ) -> Result<(), Self::Error> {
        self.counts
            .direct
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.deny || host != self.expected_host || port != u32::from(self.child.port()) {
            return Ok(());
        }
        let target = self.child;
        reply.accept().await;
        tokio::spawn(async move {
            if let Ok(mut socket) = tokio::net::TcpStream::connect(target).await {
                let mut stream = channel.into_stream();
                let _ = tokio::io::copy_bidirectional(&mut socket, &mut stream).await;
            }
        });
        Ok(())
    }
}
struct JumpFixture {
    target: Target,
    counts: Arc<JumpCounts>,
    task: JoinHandle<()>,
    _tmp: tempfile::TempDir,
}
impl JumpFixture {
    async fn new(child: &str, host: &str, deny: bool) -> Self {
        let child: std::net::SocketAddr = child.parse().unwrap();
        assert!(child.ip().is_loopback());
        let tmp = tempfile::tempdir().unwrap();
        let identity = tmp.path().join("jump-key");
        let host_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let user_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        user_key
            .write_openssh_file(&identity, LineEnding::LF)
            .unwrap();
        let mut user_key = user_key.public_key().clone();
        user_key.set_comment("");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = Target {
            address: listener.local_addr().unwrap().to_string(),
            user: "jumper".into(),
            auth: TargetAuth::PrivateKey(identity),
            host_key: host_key.public_key().fingerprint(HashAlg::Sha256),
            proxy: None,
        };
        let counts = Arc::new(JumpCounts::default());
        let mut config = server::Config::default();
        config.keys = vec![host_key];
        let config = Arc::new(config);
        let handler = JumpPeer {
            key: user_key,
            counts: counts.clone(),
            expected_host: host.into(),
            child,
            deny,
        };
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            if let Ok(session) = server::run_stream(config, stream, handler).await {
                let _ = session.await;
            }
        });
        Self {
            target,
            counts,
            task,
            _tmp: tmp,
        }
    }
    async fn done(&mut self) {
        timeout(Duration::from_secs(5), &mut self.task)
            .await
            .unwrap()
            .unwrap();
    }
    fn assert_counts(&self, auth: usize, direct: usize) {
        use std::sync::atomic::Ordering;
        assert_eq!(self.counts.auth.load(Ordering::SeqCst), auth);
        assert_eq!(self.counts.direct.load(Ordering::SeqCst), direct);
        assert_eq!(self.counts.session.load(Ordering::SeqCst), 0);
    }
}
impl Drop for JumpFixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn jump_profiles(
    jump: &JumpFixture,
    child: &Fixture,
    alias: &str,
    wrong_parent: bool,
    wrong_child: bool,
) -> (
    tempfile::TempDir,
    session_core::profiles::ProfileStore,
    session_core::profiles::SavedProfile,
    session_core::profiles::SavedProfile,
) {
    use session_core::profiles::{Profile, ProfileAuth, ProfileStore};
    let tmp = tempfile::tempdir().unwrap();
    let mut store = ProfileStore::at(tmp.path().join("profiles.json")).unwrap();
    let TargetAuth::PrivateKey(hop_key) = &jump.target.auth else {
        unreachable!()
    };
    let child_port = child
        .target
        .address
        .parse::<std::net::SocketAddr>()
        .unwrap()
        .port();
    let parent = Profile {
        label: "jump fixture".into(),
        address: jump.target.address.clone(),
        user: jump.target.user.clone(),
        auth: ProfileAuth::PrivateKey,
        identity: Some(hop_key.clone()),
        host_key: if wrong_parent {
            Fingerprint::Sha256([0; 32])
        } else {
            jump.target.host_key
        }
        .to_string(),
        proxy: None,
        jump_profile_id: None,
        vault_password_ref: None,
        advanced: None,
        initial_dir: None,
    };
    let destination = Profile {
        label: "target fixture".into(),
        address: format!("{alias}:{child_port}"),
        user: child.target.user.clone(),
        auth: ProfileAuth::PrivateKey,
        identity: Some(child.identity().to_path_buf()),
        host_key: if wrong_child {
            Fingerprint::Sha256([0; 32])
        } else {
            child.target.host_key
        }
        .to_string(),
        proxy: None,
        jump_profile_id: None,
        vault_password_ref: None,
        advanced: None,
        initial_dir: None,
    };
    let parent_id = store.insert_with_id(parent).unwrap();
    let child_id = store.insert_with_id(destination).unwrap();
    let parent = store.get_by_id(&parent_id).unwrap().clone();
    let destination = store.get_by_id(&child_id).unwrap().clone();
    (tmp, store, parent, destination)
}

#[tokio::test]
async fn key_jump_actual_pinned_parent_and_final_pty_no_local_dns() {
    let mut child = Fixture::new(false).await;
    let mut jump = JumpFixture::new(&child.target.address, "child-fixture.invalid", false).await;
    let (_tmp, store, parent, destination) =
        jump_profiles(&jump, &child, "child-fixture.invalid", false, false);
    let mut conn =
        Connection::start_key_jump(&store, &parent, &destination, Viewport::new(80, 24)).unwrap();
    assert_eq!(child.event().await, Seen::Auth);
    assert_eq!(child.event().await, Seen::Pty(80, 24));
    assert_eq!(child.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
    assert_eq!(
        wait_status(&mut conn, |s| *s != Status::Connecting).await,
        Status::Connected
    );
    jump.assert_counts(1, 1);
    // Only the final peer sees PTY data. Keep parent alive for the whole session.
    conn.input(Input::Bytes(b"exit\r".to_vec())).unwrap();
    assert_eq!(child.event().await, Seen::Bytes(b"exit\r".to_vec()));
    assert!(matches!(
        wait_status(&mut conn, |s| matches!(
            s,
            Status::Closed(_) | Status::Failed(_)
        ))
        .await,
        Status::Closed(_)
    ));
    assert_eq!(child.event().await, Seen::Closed);
    child.done_with_all_events_drained().await;
    jump.done().await;
    jump.assert_counts(1, 1);
}

#[tokio::test]
async fn key_jump_parent_pin_and_child_pin_each_gate_private_key_reads() {
    for wrong_parent in [true, false] {
        let mut child = Fixture::new(false).await;
        let mut jump =
            JumpFixture::new(&child.target.address, "child-fixture.invalid", false).await;
        let (_tmp, store, parent, destination) = jump_profiles(
            &jump,
            &child,
            "child-fixture.invalid",
            wrong_parent,
            !wrong_parent,
        );
        let missing = if wrong_parent {
            parent.profile.identity.as_ref().unwrap()
        } else {
            destination.profile.identity.as_ref().unwrap()
        };
        std::fs::remove_file(missing).unwrap();
        let mut conn =
            Connection::start_key_jump(&store, &parent, &destination, Viewport::new(80, 24))
                .unwrap();
        assert!(
            matches!(wait_status(&mut conn,|s|*s!=Status::Connecting).await,Status::Failed(e) if e.contains("主机指纹不匹配") && e.contains(if wrong_parent{"跳板"}else{"目标"}))
        );
        if wrong_parent {
            jump.assert_counts(0, 0);
            assert!(
                timeout(Duration::from_millis(100), child.events.recv())
                    .await
                    .is_err()
            );
        } else {
            jump.assert_counts(1, 1);
            assert_eq!(child.event().await, Seen::Closed);
            assert_eq!(
                child
                    .channel_count
                    .load(std::sync::atomic::Ordering::SeqCst),
                0
            );
            child.done_with_all_events_drained().await;
        }
        jump.done().await;
    }
}

#[tokio::test]
async fn key_jump_denied_channel_does_not_fall_back_to_reachable_child_and_stale_rows_reject() {
    let mut child = Fixture::new(false).await;
    let mut jump = JumpFixture::new(&child.target.address, "127.0.0.1", true).await;
    let (_tmp, mut store, parent, destination) =
        jump_profiles(&jump, &child, "127.0.0.1", false, false);
    assert!(Connection::start_key_jump(&store, &parent, &parent, Viewport::new(80, 24)).is_err());
    let mut changed = destination.profile.clone();
    changed.label = "target fixture renamed".into();
    store.save(&destination, changed).unwrap();
    assert!(
        Connection::start_key_jump(&store, &parent, &destination, Viewport::new(80, 24)).is_err()
    );
    let destination = store.get_by_id(&destination.id).unwrap().clone();
    // A stale or unsupported profile must not even connect to the parent.
    let mut changed = destination.profile.clone();
    changed.auth = session_core::profiles::ProfileAuth::Password;
    changed.identity = None;
    store.save(&destination, changed).unwrap();
    let password_target = store.get_by_id(&destination.id).unwrap().clone();
    assert!(
        Connection::start_key_jump(&store, &parent, &password_target, Viewport::new(80, 24))
            .is_err()
    );
    assert_eq!(
        jump.counts.auth.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    store
        .save(&password_target, destination.profile.clone())
        .unwrap();
    let destination = store.get_by_id(&destination.id).unwrap().clone();
    let mut conn =
        Connection::start_key_jump(&store, &parent, &destination, Viewport::new(80, 24)).unwrap();
    assert!(
        matches!(wait_status(&mut conn,|s|*s!=Status::Connecting).await,Status::Failed(e) if e.contains("未尝试直连"))
    );
    jump.assert_counts(1, 1);
    assert!(
        timeout(Duration::from_millis(100), child.events.recv())
            .await
            .is_err()
    );
    jump.done().await;
}

#[tokio::test]
async fn docker_inventory_actual_reviewed_exec_only_exact_live_pane() {
    use session_core::{
        docker_inventory::{Kind, Outcome, Rows},
        remote_exec::Admission,
    };
    let size = Viewport::new(80, 24);
    for kind in [Kind::Containers, Kind::Images, Kind::Networks] {
        let mut fixture = Fixture::new(false).await;
        let mut pane = PaneSession::new(fixture.target.clone());
        wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Connected).await;
        assert_eq!(fixture.event().await, Seen::Auth);
        assert_eq!(fixture.event().await, Seen::Pty(80, 24));
        assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
        let generation = pane.generation();
        assert!(matches!(
            kind.start(&pane, generation + 1),
            Err(Admission::Stale)
        ));
        let mut task = kind.start(&pane, generation).unwrap();
        assert_eq!(
            fixture.event().await,
            Seen::Exec(kind.command_preview().into_bytes())
        );
        let receipt = timeout(Duration::from_secs(4), async {
            loop {
                if let Some(receipt) = task.poll() {
                    break receipt;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(receipt.kind, kind);
        assert_eq!(receipt.generation, generation);
        match (kind, receipt.outcome) {
            (
                Kind::Containers,
                Outcome::Listed {
                    rows: Rows::Containers(rows),
                    ..
                },
            ) => assert_eq!(rows[0].name, "fixture"),
            (
                Kind::Images,
                Outcome::Listed {
                    rows: Rows::Images(rows),
                    ..
                },
            ) => assert_eq!(rows[0].repository, "fixture"),
            (
                Kind::Networks,
                Outcome::Listed {
                    rows: Rows::Networks(rows),
                    ..
                },
            ) => {
                assert_eq!(rows[0].driver, "bridge");
                assert_eq!(rows[0].id, "0123456789abcdef".repeat(4));
            }
            _ => panic!("expected typed synthetic inventory"),
        }
        assert!(task.poll().is_none());
        assert_eq!(pane.status(), &PaneStatus::Connected);
        assert!(pane.disconnect());
        wait_pane(&mut pane, size, |p| {
            matches!(p.status(), PaneStatus::Closed(_))
        })
        .await;
        assert_eq!(fixture.event().await, Seen::Closed);
        fixture.done_with_all_events_drained().await;
    }
}

#[tokio::test]
async fn scheduled_inventory_actual_reviewed_exec_returns_declared_task_not_execution() {
    use session_core::{
        remote_exec::Admission,
        scheduled_inventory::{self, Outcome},
    };
    let size = Viewport::new(80, 24);
    let mut fixture = Fixture::new(false).await;
    let mut pane = PaneSession::new(fixture.target.clone());
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Connected).await;
    assert_eq!(fixture.event().await, Seen::Auth);
    assert_eq!(fixture.event().await, Seen::Pty(80, 24));
    assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
    let generation = pane.generation();
    assert!(matches!(
        scheduled_inventory::start(&pane, generation + 1),
        Err(Admission::Stale)
    ));
    let mut task = scheduled_inventory::start(&pane, generation).unwrap();
    assert_eq!(
        fixture.event().await,
        Seen::Exec(scheduled_inventory::READ_COMMAND.as_bytes().to_vec())
    );
    let receipt = timeout(Duration::from_secs(4), async {
        loop {
            if let Some(receipt) = task.poll() {
                break receipt;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(receipt.generation, generation);
    let Outcome::Listed { listing, .. } = receipt.outcome else {
        panic!("expected synthetic managed list")
    };
    assert_eq!(listing.unmanaged_lines, 1);
    assert_eq!(listing.managed.len(), 1);
    assert_eq!(listing.managed[0].id, "fixture");
    assert_eq!(listing.managed[0].command, "echo synthetic");
    assert!(listing.managed[0].prefix_consistent && listing.managed[0].declared_enabled);
    assert!(task.poll().is_none());
    assert_eq!(pane.status(), &PaneStatus::Connected);
    assert!(pane.disconnect());
    wait_pane(&mut pane, size, |p| {
        matches!(p.status(), PaneStatus::Closed(_))
    })
    .await;
    assert_eq!(fixture.event().await, Seen::Closed);
    fixture.done_with_all_events_drained().await;
}

#[tokio::test]
async fn saved_key_jump_exact_review_aba_rejects_before_socket_then_actual_transport() {
    let mut child = Fixture::new(false).await;
    let mut jump = JumpFixture::new(&child.target.address, "child-fixture.invalid", false).await;
    let (_tmp, mut store, parent, destination) =
        jump_profiles(&jump, &child, "child-fixture.invalid", false, false);
    let mut routed = destination.profile.clone();
    routed.jump_profile_id = Some(Box::new(parent.id.clone()));
    store.save(&destination, routed).unwrap();
    let destination = store.get_by_id(&destination.id).unwrap().clone();
    assert!(destination.profile.target().is_err());
    assert!(
        Connection::start_key_jump(&store, &parent, &destination, Viewport::new(80, 24)).is_err()
    );
    let review = store.review_saved_key_jump(&destination).unwrap();
    assert!(review.parent() == &parent && review.target() == &destination);
    let mut p = parent.profile.clone();
    p.label = "parent changed".into();
    store.save(&parent, p).unwrap();
    let changed = store.get_by_id(&parent.id).unwrap().clone();
    store.save(&changed, parent.profile.clone()).unwrap();
    assert!(Connection::start_saved_key_jump(&store, review, Viewport::new(80, 24)).is_err());
    jump.assert_counts(0, 0);
    assert!(
        timeout(Duration::from_millis(100), child.events.recv())
            .await
            .is_err()
    );
    let review = store.review_saved_key_jump(&destination).unwrap();
    let mut conn = Connection::start_saved_key_jump(&store, review, Viewport::new(80, 24)).unwrap();
    assert_eq!(child.event().await, Seen::Auth);
    assert_eq!(child.event().await, Seen::Pty(80, 24));
    assert_eq!(child.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
    assert_eq!(
        wait_status(&mut conn, |s| *s != Status::Connecting).await,
        Status::Connected
    );
    jump.assert_counts(1, 1);
    conn.input(Input::Bytes(b"exit\r".to_vec())).unwrap();
    assert_eq!(child.event().await, Seen::Bytes(b"exit\r".to_vec()));
    assert!(matches!(
        wait_status(&mut conn, |s| matches!(
            s,
            Status::Closed(_) | Status::Failed(_)
        ))
        .await,
        Status::Closed(_)
    ));
    assert_eq!(child.event().await, Seen::Closed);
    child.done_with_all_events_drained().await;
    jump.done().await;
    jump.assert_counts(1, 1);
}

#[tokio::test]
async fn saved_jump_pane_requires_explicit_viewport_ticket_never_reconnects() {
    let mut child = Fixture::new(false).await;
    let mut jump = JumpFixture::new(&child.target.address, "child-fixture.invalid", false).await;
    let (_tmp, mut store, parent, destination) =
        jump_profiles(&jump, &child, "child-fixture.invalid", false, false);
    let mut routed = destination.profile.clone();
    routed.jump_profile_id = Some(Box::new(parent.id.clone()));
    store.save(&destination, routed).unwrap();
    let destination = store.get_by_id(&destination.id).unwrap().clone();
    let size = Viewport::new(97, 31);

    let review = store.review_saved_key_jump(&destination).unwrap();
    let mut cancelled = PaneSession::new_parked_saved_jump(review);
    assert!(cancelled.is_ssh() && cancelled.is_saved_jump());
    assert!(!cancelled.poll(Some(size)) && !cancelled.reconnect());
    assert!(cancelled.cancel_pending_saved_jump());
    assert!(!cancelled.admit_saved_key_jump(0, &store, Some(size)));
    assert!(!cancelled.poll(Some(size)));

    let review = store.review_saved_key_jump(&destination).unwrap();
    let mut hidden = PaneSession::new_parked_saved_jump(review);
    assert!(!hidden.admit_saved_key_jump(0, &store, None));
    assert!(!hidden.admit_saved_key_jump(0, &store, Some(size)));
    assert!(!hidden.reconnect());

    let review = store.review_saved_key_jump(&destination).unwrap();
    let mut stale = PaneSession::new_parked_saved_jump(review);
    let mut edited = parent.profile.clone();
    edited.label = "parent review invalidated".into();
    store.save(&parent, edited).unwrap();
    let changed = store.get_by_id(&parent.id).unwrap().clone();
    store.save(&changed, parent.profile.clone()).unwrap(); // cooperating ABA
    assert!(!stale.admit_saved_key_jump(0, &store, Some(size)));
    assert!(matches!(stale.status(), PaneStatus::Failed(_)));
    assert!(!stale.reconnect());
    jump.assert_counts(0, 0);
    assert!(
        timeout(Duration::from_millis(100), child.events.recv())
            .await
            .is_err()
    );

    let review = store.review_saved_key_jump(&destination).unwrap();
    let mut pane = PaneSession::new_parked_saved_jump(review);
    assert!(pane.pending_saved_jump() && !pane.poll(Some(size)));
    assert!(pane.admit_saved_key_jump(0, &store, Some(size)));
    assert!(!pane.pending_saved_jump());
    assert_eq!(child.event().await, Seen::Auth);
    assert_eq!(child.event().await, Seen::Pty(97, 31));
    assert_eq!(child.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Connected).await;
    assert_eq!(
        pane.ssh_endpoint(),
        Some((
            destination.profile.user.as_str(),
            destination.profile.address.as_str()
        ))
    );
    jump.assert_counts(1, 1);
    assert_eq!(
        pane.queue_ssh_command(
            pane.generation(),
            &session_core::multi_exec::CommandText::new("fixture", false).unwrap()
        ),
        session_core::multi_exec::QueueReceipt::NotConnected
    );
    assert!(matches!(
        pane.exec_reviewed(pane.generation(), session_core::remote_monitor::command()),
        Err(session_core::remote_exec::Admission::NotConnected)
    ));
    assert!(pane.input(Input::Bytes(b"exit\r".to_vec())));
    assert_eq!(child.event().await, Seen::Bytes(b"exit\r".to_vec()));
    wait_pane(&mut pane, size, |p| {
        matches!(p.status(), PaneStatus::Closed(_))
    })
    .await;
    assert_eq!(child.event().await, Seen::Closed);
    assert!(!pane.reconnect() && !pane.may_reconnect());
    assert!(!pane.admit_saved_key_jump(pane.generation(), &store, Some(size)));
    child.done_with_all_events_drained().await;
    jump.done().await;
    jump.assert_counts(1, 1);
}

#[tokio::test]
async fn advanced_proxy_noauth_gbk_uses_one_authenticated_pty() {
    use session_core::{AttemptInputs, terminal_encoding::TerminalText};
    let mut fixture =
        Fixture::start_with_shell(false, 1, false, None, None, None, ShellReply::LegacyGbk).await;
    let (route, worker) =
        auth_proxy::noauth_http_proxy_fixture(&fixture.target.address, true).await;
    let mut target = fixture.target.clone();
    target.proxy = Some(route);
    let mut conn = Connection::start_proxy_advanced(
        target,
        Viewport::new(80, 24),
        AttemptInputs::new(),
        gbk_options(),
    )
    .unwrap();
    assert_eq!(fixture.event().await, Seen::Auth);
    assert_eq!(fixture.event().await, Seen::Pty(80, 24));
    assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;5R".to_vec()));
    assert_eq!(
        wait_status(&mut conn, |s| *s != Status::Connecting).await,
        Status::Connected
    );
    legacy_frame(&mut conn).await;
    conn.input(Input::Text(TerminalText::new("你好".into()).unwrap()))
        .unwrap();
    assert_eq!(
        fixture.event().await,
        Seen::Bytes(vec![0xc4, 0xe3, 0xba, 0xc3])
    );
    conn.input(Input::Bytes(b"exit\r".to_vec())).unwrap();
    assert_eq!(fixture.event().await, Seen::Bytes(b"exit\r".to_vec()));
    assert_eq!(fixture.event().await, Seen::Closed);
    fixture.done_with_all_events_drained().await;
    timeout(Duration::from_secs(3), worker)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn guarded_ephemeral_v6_actual_worker_revokes_after_socks_method_no_credential_bytes() {
    use session_core::{
        AttemptInputs,
        ephemeral_proxy_transfer::{EphemeralProxyTransfer, TransferPhase},
        profiles::{Profile, ProfileAuth, ProfileStore},
        proxy::{ProxyAuthMode, ProxyKind, ProxyRoute},
    };
    use std::sync::atomic::{AtomicU64, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = listener.local_addr().unwrap().to_string();
    let epoch = Arc::new(AtomicU64::new(1));
    let actor_epoch = epoch.clone();
    let actor = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = [0; 3];
        stream.read_exact(&mut request).await.unwrap();
        assert_eq!(request, [5, 1, 2]);
        // Strictly before allowing credential transfer: owner A -> B -> A
        // is represented by two monotonic epoch invalidations.
        actor_epoch.fetch_add(2, Ordering::AcqRel);
        // Worker-side cancellation may close the socket before this reply.
        let _ = stream.write_all(&[5, 2]).await;
        let read = timeout(Duration::from_secs(2), stream.read(&mut [0u8; 1]))
            .await
            .unwrap();
        assert!(
            matches!(read, Ok(0)) || read.is_err(),
            "credential bytes escaped stale gate"
        );
    });
    let dir = tempfile::tempdir().unwrap();
    let mut store = ProfileStore::at(dir.path().join("profiles.json")).unwrap();
    let id = store
        .insert_with_id(Profile {
            label: "guarded fixture".into(),
            address: "127.0.0.1:1".into(),
            user: "fixture".into(),
            auth: ProfileAuth::Password,
            identity: None,
            host_key: Fingerprint::Sha256([0; 32]).to_string(),
            proxy: Some(Box::new(ProxyRoute {
                kind: ProxyKind::Socks5,
                address: endpoint,
                auth_mode: ProxyAuthMode::UserPassword,
            })),
            jump_profile_id: None,
            vault_password_ref: None,
            advanced: None,
            initial_dir: None,
        })
        .unwrap();
    let upgrade = store.review_portable_upgrade().unwrap();
    store.enable_reviewed_portable_metadata(upgrade).unwrap();
    let row = store.get_by_id(&id).unwrap().clone();
    let review = store
        .review_ephemeral_advanced_proxy(&row, advanced_options(4000, 4000))
        .unwrap();
    let mut pane = PaneSession::new_parked_saved_advanced(review);
    let id = pane.saved_advanced_review_id().unwrap();
    let size = Viewport::new(80, 24);
    assert!(pane.admit_saved_advanced(0, id, &store, Some(size)));
    assert_eq!(pane.status(), &PaneStatus::ProxyCredentialRequired);
    let fresh = pane.fresh_ephemeral_proxy_review(&store).unwrap();
    assert!(pane.retry_guarded_ephemeral_advanced_proxy(
        1,
        id,
        &store,
        fresh,
        Some(size),
        AttemptInputs::new().with_proxy(synthetic_proxy_credential()),
        EphemeralProxyTransfer::new(move || epoch.load(Ordering::Acquire) == 1),
    ));
    wait_pane(&mut pane, size, |p| {
        matches!(p.status(), PaneStatus::Failed(_) | PaneStatus::Closed(_))
    })
    .await;
    let receipt = pane.ephemeral_proxy_transfer_receipt().unwrap();
    assert!(receipt.revoked);
    assert_eq!(receipt.phase, TransferPhase::NotDispatched);
    assert!(!pane.reconnect());
    timeout(Duration::from_secs(3), actor)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn advanced_proxy_explicit_credentials_pin_first_and_auth_timeout() {
    use session_core::{AttemptInputs, proxy::ProxyKind};
    for kind in [ProxyKind::HttpConnect, ProxyKind::Socks5] {
        let mut fixture = Fixture::with_password(1, false, PasswordReply::Password).await;
        let (route, worker) =
            authenticated_proxy_fixture(&fixture.target.address, kind, AuthProxyReply::Accept)
                .await;
        let mut target = fixture.target.clone();
        target.proxy = Some(route);
        let mut conn = Connection::start_proxy_advanced(
            target,
            Viewport::new(80, 24),
            AttemptInputs::new()
                .with_proxy(synthetic_proxy_credential())
                .with_password(password(PASSWORD_SENTINEL)),
            advanced_options(4000, 4000),
        )
        .unwrap();
        assert_eq!(fixture.event().await, Seen::PasswordAttempt);
        assert_eq!(fixture.event().await, Seen::Pty(80, 24));
        assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
        assert_eq!(
            wait_status(&mut conn, |s| *s != Status::Connecting).await,
            Status::Connected
        );
        drop(conn);
        assert_eq!(fixture.event().await, Seen::Closed);
        fixture.done_with_all_events_drained().await;
        timeout(Duration::from_secs(3), worker)
            .await
            .unwrap()
            .unwrap();

        let mut fixture = Fixture::new(false).await;
        std::fs::remove_file(fixture.identity()).unwrap();
        let (route, worker) =
            authenticated_proxy_fixture(&fixture.target.address, kind, AuthProxyReply::Accept)
                .await;
        let mut wrong = fixture.target.clone();
        wrong.proxy = Some(route);
        wrong.host_key = Fingerprint::Sha256([0; 32]);
        let mut conn = Connection::start_proxy_advanced(
            wrong,
            Viewport::new(80, 24),
            AttemptInputs::new().with_proxy(synthetic_proxy_credential()),
            advanced_options(4000, 4000),
        )
        .unwrap();
        assert!(
            matches!(wait_status(&mut conn, |s| *s != Status::Connecting).await, Status::Failed(s) if s.contains("指纹不匹配"))
        );
        assert_eq!(fixture.event().await, Seen::Closed);
        fixture.done_with_all_events_drained().await;
        timeout(Duration::from_secs(3), worker)
            .await
            .unwrap()
            .unwrap();
    }
    let mut fixture = Fixture::with_password(1, false, PasswordReply::Delayed).await;
    let (route, worker) =
        auth_proxy::noauth_http_proxy_fixture(&fixture.target.address, true).await;
    let mut target = fixture.target.clone();
    target.proxy = Some(route);
    let mut conn = Connection::start_proxy_advanced(
        target,
        Viewport::new(80, 24),
        AttemptInputs::new().with_password(password(PASSWORD_SENTINEL)),
        advanced_options(4000, 1000),
    )
    .unwrap();
    assert_eq!(fixture.event().await, Seen::PasswordAttempt);
    assert!(
        matches!(wait_status(&mut conn, |s| *s != Status::Connecting).await, Status::Failed(s) if s.contains("认证超时") && s.contains("可能已发出") && s.contains("未重试"))
    );
    fixture.done().await;
    timeout(Duration::from_secs(3), worker)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn advanced_proxy_preflight_reject_and_deadline_never_dial_direct() {
    use session_core::{
        AttemptInputs,
        proxy::{ProxyAuthMode, ProxyKind, ProxyRoute},
    };
    let destination = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut target = Target {
        address: destination.local_addr().unwrap().to_string(),
        user: "fixture".into(),
        auth: TargetAuth::Password,
        host_key: Fingerprint::Sha256([0; 32]),
        proxy: None,
    };
    let size = Viewport::new(80, 24);
    let opts = advanced_options(1000, 4000);
    assert!(
        Connection::start_proxy_advanced(target.clone(), size, AttemptInputs::new(), opts).is_err()
    );
    target.proxy = Some(ProxyRoute {
        kind: ProxyKind::HttpConnect,
        address: proxy.local_addr().unwrap().to_string(),
        auth_mode: ProxyAuthMode::UserPassword,
    });
    assert!(
        Connection::start_proxy_advanced(target.clone(), size, AttemptInputs::new(), opts).is_err()
    );
    target.proxy.as_mut().unwrap().auth_mode = ProxyAuthMode::NoAuth;
    assert!(
        Connection::start_proxy_advanced(
            target.clone(),
            size,
            AttemptInputs::new().with_proxy(synthetic_proxy_credential()),
            opts
        )
        .is_err()
    );
    assert!(
        timeout(Duration::from_millis(100), proxy.accept())
            .await
            .is_err()
    );
    let mut conn = Connection::start_proxy_advanced(
        target.clone(),
        size,
        AttemptInputs::new().with_password(password(PASSWORD_SENTINEL)),
        opts,
    )
    .unwrap();
    let (_stalled, _) = timeout(Duration::from_secs(2), proxy.accept())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(wait_status(&mut conn, |s| *s != Status::Connecting).await, Status::Failed(s) if s.contains("SSH 认证未启动") && s.contains("未重试"))
    );
    let address = target.address.clone();
    for (kind, reply) in [
        (ProxyKind::HttpConnect, AuthProxyReply::Reject),
        (ProxyKind::Socks5, AuthProxyReply::Downgrade),
    ] {
        let (route, worker) = authenticated_proxy_fixture(&address, kind, reply).await;
        target.proxy = Some(route);
        let mut conn = Connection::start_proxy_advanced(
            target.clone(),
            size,
            AttemptInputs::new()
                .with_proxy(synthetic_proxy_credential())
                .with_password(password(PASSWORD_SENTINEL)),
            advanced_options(4000, 4000),
        )
        .unwrap();
        assert_eq!(
            wait_status(&mut conn, |s| *s != Status::Connecting).await,
            Status::ProxyCredentialRejected
        );
        timeout(Duration::from_secs(3), worker)
            .await
            .unwrap()
            .unwrap();
    }
    let (route, worker) = auth_proxy::noauth_http_proxy_fixture(&address, false).await;
    target.proxy = Some(route);
    let mut conn = Connection::start_proxy_advanced(
        target,
        size,
        AttemptInputs::new(),
        advanced_options(4000, 4000),
    )
    .unwrap();
    assert!(
        matches!(wait_status(&mut conn, |s| *s != Status::Connecting).await, Status::Failed(s) if s.contains("未尝试直连"))
    );
    timeout(Duration::from_secs(3), worker)
        .await
        .unwrap()
        .unwrap();
    assert!(
        timeout(Duration::from_millis(100), destination.accept())
            .await
            .is_err()
    );
    assert!(
        timeout(Duration::from_millis(100), proxy.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn saved_advanced_proxy_noauth_exact_catalog_and_visible_pane_admission() {
    use session_core::{AttemptInputs, profiles::ProfileStore};
    let mut fixture =
        Fixture::start_with_shell(false, 1, false, None, None, None, ShellReply::LegacyGbk).await;
    let (route, worker) =
        auth_proxy::noauth_http_proxy_fixture(&fixture.target.address, true).await;
    let (tmp, mut store, direct) = saved_advanced_fixture(&fixture);
    let mut proxied = direct.profile.clone();
    proxied.proxy = Some(Box::new(route));
    assert!(proxied.target().is_err());
    assert!(session_core::discover_advanced_host(&proxied).is_err());
    assert!(session_core::verify_advanced_host(&proxied).is_err());
    assert!(session_core::test_advanced_login_with_inputs(&proxied, AttemptInputs::new()).is_err());
    store.save(&direct, proxied).unwrap();
    let mut store = ProfileStore::at(tmp.path().join("profiles.json")).unwrap();
    let saved = store.get_by_id(&direct.id).unwrap().clone();
    assert!(saved.profile.proxy.is_some());
    let mut other = saved.profile.clone();
    other.label = "other saved fixture".into();
    other.proxy = None;
    let other_id = store.insert_with_id(other).unwrap();
    assert!(
        store
            .review_mixed_saved_layout(&[
                saved.clone(),
                store.get_by_id(&other_id).unwrap().clone()
            ])
            .is_err()
    );
    let mut pane =
        PaneSession::new_parked_saved_advanced(store.review_saved_advanced(&saved).unwrap());
    let owner = pane.saved_advanced_review_id().unwrap();
    let size = Viewport::new(80, 24);
    assert!(!pane.admit_saved_advanced(1, owner, &store, Some(size)));
    assert!(!pane.admit_saved_advanced(0, owner.wrapping_add(1), &store, Some(size)));
    assert!(pane.pending_saved_advanced());
    assert!(
        timeout(Duration::from_millis(100), fixture.events.recv())
            .await
            .is_err()
    );

    let mut changed = saved.profile.clone();
    changed.label = "review changed".into();
    store.save(&saved, changed).unwrap();
    assert!(!pane.admit_saved_advanced(0, owner, &store, Some(size)));
    assert!(matches!(pane.status(), PaneStatus::Failed(_)));
    assert!(
        timeout(Duration::from_millis(100), fixture.events.recv())
            .await
            .is_err()
    );

    let current = store.get_by_id(&saved.id).unwrap().clone();
    let mut unmeasured =
        PaneSession::new_parked_saved_advanced(store.review_saved_advanced(&current).unwrap());
    let owner = unmeasured.saved_advanced_review_id().unwrap();
    assert!(!unmeasured.admit_saved_advanced(0, owner, &store, None));
    assert!(!unmeasured.admit_saved_advanced(0, owner, &store, Some(size)));
    assert!(
        timeout(Duration::from_millis(100), fixture.events.recv())
            .await
            .is_err()
    );

    let mut pane =
        PaneSession::new_parked_saved_advanced(store.review_saved_advanced(&current).unwrap());
    let owner = pane.saved_advanced_review_id().unwrap();
    assert!(pane.admit_saved_advanced(0, owner, &store, Some(size)));
    assert_eq!(fixture.event().await, Seen::Auth);
    assert_eq!(fixture.event().await, Seen::Pty(80, 24));
    assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;5R".to_vec()));
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Connected).await;
    assert!(pane.input(Input::Bytes(b"exit\r".to_vec())));
    assert_eq!(fixture.event().await, Seen::Bytes(b"exit\r".to_vec()));
    wait_pane(&mut pane, size, |p| {
        matches!(p.status(), PaneStatus::Closed(_))
    })
    .await;
    assert_eq!(fixture.event().await, Seen::Closed);
    fixture.done_with_all_events_drained().await;
    timeout(Duration::from_secs(3), worker)
        .await
        .unwrap()
        .unwrap();
}
