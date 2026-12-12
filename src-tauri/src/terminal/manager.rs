use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use russh::{ChannelMsg, ChannelReadHalf};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::Mutex;

use crate::app_error::AppError;
use crate::commands::{
    LocalTerminalOpenRequest, TerminalConnectRequest, TerminalResizeRequest, TerminalWriteRequest,
};
use crate::events::{TerminalConnectProgressEvent, TerminalOutputEvent, TerminalStateChangedEvent};
use crate::terminal::local::{LocalTerminalSession, OpenLocalSession};
use crate::terminal::serial::{
    OpenSerialSession, SerialCloseSignal, SerialTerminalOpenRequest, SerialTerminalSession,
};
use crate::terminal::session::{
    OpenProgress, TerminalOutputBatcher, TerminalOutputDecoder, TerminalSession,
};
use crate::terminal::telnet::{
    OpenTelnetSession, TelnetTerminalOpenRequest, TelnetTerminalSession,
};

#[derive(Clone)]
enum ManagedTerminalSession {
    Ssh(Arc<TerminalSession>),
    Local(Arc<LocalTerminalSession>),
    Telnet(Arc<TelnetTerminalSession>),
    Serial(Arc<SerialTerminalSession>),
}

impl ManagedTerminalSession {
    async fn close(&self) -> Result<(), AppError> {
        match self {
            Self::Ssh(session) => session.close().await,
            Self::Local(session) => session.close().await,
            Self::Telnet(session) => session.close().await,
            Self::Serial(session) => session.close().await,
        }
    }

    async fn close_after_reader_exit(&self) -> Result<(), AppError> {
        // A remote EOF closes the target channel, but the local SSH client and
        // its jump chain still need an explicit shutdown attempt.
        match self {
            Self::Ssh(session) => session.close().await,
            Self::Local(_) | Self::Telnet(_) | Self::Serial(_) => Ok(()),
        }
    }
}

#[derive(Default)]
struct SessionLifecycle {
    cleanup_started: bool,
}

#[derive(Clone)]
struct SessionEntry<T> {
    session: T,
    lifecycle: Arc<Mutex<SessionLifecycle>>,
}

impl<T> SessionEntry<T> {
    fn new(session: T) -> Self {
        Self {
            session,
            lifecycle: Arc::new(Mutex::new(SessionLifecycle::default())),
        }
    }
}

type SessionMap<T> = Arc<Mutex<HashMap<String, SessionEntry<T>>>>;
type SessionStore = SessionMap<ManagedTerminalSession>;

async fn session_entry_is_current<T>(
    sessions: &SessionMap<T>,
    session_id: &str,
    entry: &SessionEntry<T>,
) -> bool {
    sessions
        .lock()
        .await
        .get(session_id)
        .map(|current| Arc::ptr_eq(&current.lifecycle, &entry.lifecycle))
        .unwrap_or(false)
}

async fn remove_session_entry_if_current<T>(
    sessions: &SessionMap<T>,
    session_id: &str,
    entry: &SessionEntry<T>,
) {
    let mut sessions = sessions.lock().await;
    let is_current = sessions
        .get(session_id)
        .map(|current| Arc::ptr_eq(&current.lifecycle, &entry.lifecycle))
        .unwrap_or(false);
    if is_current {
        sessions.remove(session_id);
    }
}

async fn close_session_entry<T, F, Fut>(
    sessions: &SessionMap<T>,
    session_id: &str,
    close: F,
) -> Result<(), AppError>
where
    T: Clone,
    F: FnOnce(T) -> Fut,
    Fut: Future<Output = Result<(), AppError>>,
{
    let entry = sessions.lock().await.get(session_id).cloned();
    let Some(entry) = entry else {
        // Closing an already-ended session is an idempotent no-op.
        return Ok(());
    };

    let mut lifecycle = entry.lifecycle.lock().await;
    if !session_entry_is_current(sessions, session_id, &entry).await {
        return Ok(());
    }

    lifecycle.cleanup_started = true;
    let result = close(entry.session.clone()).await;
    if result.is_ok() {
        remove_session_entry_if_current(sessions, session_id, &entry).await;
    }
    // On failure the entry remains registered and another close request can retry.
    result
}

async fn finish_session_reader<T, F, Fut>(
    sessions: &SessionMap<T>,
    session_id: &str,
    close: F,
) where
    T: Clone,
    F: FnOnce(T) -> Fut,
    Fut: Future<Output = Result<(), AppError>>,
{
    let entry = sessions.lock().await.get(session_id).cloned();
    let Some(entry) = entry else {
        return;
    };

    let mut lifecycle = entry.lifecycle.lock().await;
    if lifecycle.cleanup_started
        || !session_entry_is_current(sessions, session_id, &entry).await
    {
        return;
    }

    lifecycle.cleanup_started = true;
    if close(entry.session.clone()).await.is_ok() {
        remove_session_entry_if_current(sessions, session_id, &entry).await;
    }
    // Keep failed reader-exit cleanup registered so terminal_close can retry it.
}

async fn remove_session_after_reader<T: Clone>(
    sessions: &SessionMap<T>,
    session_id: &str,
) {
    let entry = sessions.lock().await.get(session_id).cloned();
    let Some(entry) = entry else {
        return;
    };

    let lifecycle = entry.lifecycle.lock().await;
    if lifecycle.cleanup_started
        || !session_entry_is_current(sessions, session_id, &entry).await
    {
        return;
    }
    remove_session_entry_if_current(sessions, session_id, &entry).await;
}

#[derive(Clone, Default)]
pub struct TerminalManager {
    sessions: SessionStore,
}

impl TerminalManager {
    pub async fn connect(
        &self,
        app: AppHandle,
        request: TerminalConnectRequest,
    ) -> Result<String, AppError> {
        validate_connect_request(&request)?;

        let request_id = request
            .request_id
            .as_ref()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let progress = request_id.clone().map(|request_id| {
            let progress_app = app.clone();
            OpenProgress::new(move |stage, message| {
                let _ = progress_app.emit(
                    crate::events::TERMINAL_CONNECT_PROGRESS,
                    TerminalConnectProgressEvent {
                        request_id: request_id.clone(),
                        stage: stage.to_string(),
                        message: message.to_string(),
                    },
                );
            })
        });
        let (session, reader) = TerminalSession::open(app.clone(), request, progress).await?;
        let session_id = session.id.clone();
        let terminal_encoding = session.terminal_encoding().to_string();
        self.sessions.lock().await.insert(
            session_id.clone(),
            SessionEntry::new(ManagedTerminalSession::Ssh(Arc::new(session))),
        );
        spawn_reader(
            app,
            session_id.clone(),
            request_id,
            reader,
            self.sessions.clone(),
            terminal_encoding,
        );

        Ok(session_id)
    }

    pub async fn connect_local(
        &self,
        app: AppHandle,
        request: LocalTerminalOpenRequest,
    ) -> Result<String, AppError> {
        let OpenLocalSession {
            session,
            reader,
            request_id,
        } = LocalTerminalSession::open(request)?;
        let session_id = session.id.clone();
        self.sessions.lock().await.insert(
            session_id.clone(),
            SessionEntry::new(ManagedTerminalSession::Local(session.clone())),
        );
        spawn_local_reader(
            app,
            session_id.clone(),
            request_id,
            reader,
            session,
            self.sessions.clone(),
        );
        Ok(session_id)
    }

    pub async fn connect_telnet(
        &self,
        app: AppHandle,
        request: TelnetTerminalOpenRequest,
    ) -> Result<String, AppError> {
        let OpenTelnetSession {
            session,
            reader,
            request_id,
        } = TelnetTerminalSession::open(request).await?;
        let session_id = session.id.clone();
        self.sessions.lock().await.insert(
            session_id.clone(),
            SessionEntry::new(ManagedTerminalSession::Telnet(session)),
        );
        spawn_telnet_reader(
            app,
            session_id.clone(),
            request_id,
            reader,
            self.sessions.clone(),
        );
        Ok(session_id)
    }

    pub async fn connect_serial(
        &self,
        app: AppHandle,
        request: SerialTerminalOpenRequest,
    ) -> Result<String, AppError> {
        let OpenSerialSession {
            session,
            reader,
            request_id,
        } = SerialTerminalSession::open(request)?;
        let session_id = session.id.clone();
        let close_signal = session.close_signal();
        self.sessions.lock().await.insert(
            session_id.clone(),
            SessionEntry::new(ManagedTerminalSession::Serial(session)),
        );
        spawn_serial_reader(
            app,
            session_id.clone(),
            request_id,
            reader,
            close_signal,
            self.sessions.clone(),
        );
        Ok(session_id)
    }

    pub async fn home_directory(&self, session_id: &str) -> Result<Option<String>, AppError> {
        match self.session(session_id).await? {
            ManagedTerminalSession::Ssh(session) => Ok(session.home_directory().await),
            _ => Ok(None),
        }
    }

    pub async fn write(&self, request: TerminalWriteRequest) -> Result<(), AppError> {
        match self.session(&request.session_id).await? {
            ManagedTerminalSession::Ssh(session) => session.write(request.data).await,
            ManagedTerminalSession::Local(session) => session.write(request.data).await,
            ManagedTerminalSession::Telnet(session) => session.write(request.data).await,
            ManagedTerminalSession::Serial(session) => session.write(request.data).await,
        }
    }

    pub async fn resize(&self, request: TerminalResizeRequest) -> Result<(), AppError> {
        validate_session_id(&request.session_id)?;
        crate::terminal::pty::validate_size(request.cols, request.rows)?;

        match self.session(&request.session_id).await? {
            ManagedTerminalSession::Ssh(session) => {
                session.resize(request.cols, request.rows).await
            }
            ManagedTerminalSession::Local(session) => {
                session.resize(request.cols, request.rows).await
            }
            ManagedTerminalSession::Telnet(session) => {
                session.resize(request.cols, request.rows).await
            }
            ManagedTerminalSession::Serial(session) => {
                session.resize(request.cols, request.rows).await
            }
        }
    }

    pub async fn start_log(
        &self,
        logs: &super::session_log_runtime::SessionLogs,
        session_id: &str,
        path: std::path::PathBuf,
    ) -> Result<super::session_log_runtime::CaptureStatus, AppError> {
        validate_session_id(session_id)?;
        let unavailable = || AppError::new(
            "terminal_log_session_unavailable", "日志目标 SSH 会话不可用。", "session unavailable", false,
        );
        let entry = self.sessions.lock().await.get(session_id).cloned().ok_or_else(unavailable)?;
        let lifecycle = entry.lifecycle.lock().await;
        if lifecycle.cleanup_started || !matches!(&entry.session, ManagedTerminalSession::Ssh(_)) {
            return Err(unavailable());
        }
        let sessions = self.sessions.lock().await;
        if !sessions.get(session_id).is_some_and(|current| Arc::ptr_eq(&current.lifecycle, &entry.lifecycle)) {
            return Err(unavailable());
        }
        logs.start(session_id, path)
    }

    pub async fn close(&self, app: &AppHandle, session_id: String) -> Result<(), AppError> {
        validate_session_id(&session_id)?;
        let logs = app.state::<super::session_log_runtime::SessionLogs>();
        close_session_entry(&self.sessions, &session_id, |session| {
            logs.close(&session_id);
            async move { session.close().await }
        })
        .await
    }

    async fn session(&self, session_id: &str) -> Result<ManagedTerminalSession, AppError> {
        validate_session_id(session_id)?;
        self.sessions
            .lock()
            .await
            .get(session_id)
            .map(|entry| entry.session.clone())
            .ok_or_else(|| {
                AppError::new(
                    "terminal_session_missing",
                    "终端会话不存在。",
                    format!("session_id={session_id}"),
                    false,
                )
            })
    }
}

pub fn validate_connect_request(request: &TerminalConnectRequest) -> Result<(), AppError> {
    if request.host.trim().is_empty() {
        return Err(AppError::new(
            "terminal_host_missing",
            "请填写 SSH 主机。",
            "host is empty",
            true,
        ));
    }

    if request.username.trim().is_empty() {
        return Err(AppError::new(
            "terminal_username_missing",
            "请填写 SSH 用户名。",
            "username is empty",
            true,
        ));
    }

    if request.port == 0 {
        return Err(AppError::new(
            "terminal_port_invalid",
            "SSH 端口无效。",
            "port is 0",
            true,
        ));
    }

    let has_password = request
        .password
        .as_ref()
        .is_some_and(|password| !password.trim().is_empty());
    let has_private_key = request
        .private_key_path
        .as_ref()
        .is_some_and(|path| !path.trim().is_empty());
    if !has_password && !has_private_key {
        return Err(AppError::new(
            "terminal_auth_missing",
            "请填写密码或选择私钥。",
            "password and private_key_path are both empty",
            true,
        ));
    }

    crate::terminal::pty::validate_size(request.cols, request.rows)?;
    Ok(())
}

fn validate_session_id(session_id: &str) -> Result<(), AppError> {
    if session_id.trim().is_empty() {
        return Err(AppError::new(
            "terminal_session_missing",
            "终端会话不存在。",
            "session_id is empty",
            false,
        ));
    }

    Ok(())
}

fn spawn_reader(
    app: AppHandle,
    session_id: String,
    request_id: Option<String>,
    mut reader: ChannelReadHalf,
    sessions: SessionStore,
    terminal_encoding: String,
) {
    tauri::async_runtime::spawn(async move {
        let mut exit_status = None;
        let mut decoder = match TerminalOutputDecoder::new(&terminal_encoding) {
            Ok(decoder) => decoder,
            Err(error) => {
                emit_terminal_error(&app, &session_id, &request_id, &error);
                let logs = app.state::<super::session_log_runtime::SessionLogs>();
                finish_session_reader(&sessions, &session_id, |session| {
                    logs.close(&session_id);
                    async move { session.close_after_reader_exit().await }
                })
                .await;
                let _ = app.emit(
                    crate::events::TERMINAL_STATE_CHANGED,
                    TerminalStateChangedEvent {
                        session_id,
                        request_id,
                        state: "closed".to_string(),
                        exit_status: None,
                    },
                );
                return;
            }
        };
        let logs = app.state::<super::session_log_runtime::SessionLogs>();
        let mut decode_error = None;
        let mut output_batcher = TerminalOutputBatcher::new();

        loop {
            let message = if let Some(deadline) = output_batcher.deadline() {
                match tokio::time::timeout_at(deadline, reader.wait()).await {
                    Ok(message) => message,
                    Err(_) => {
                        if let Some(batch) = output_batcher.flush() {
                            emit_terminal_output(&app, &session_id, &request_id, batch);
                        }
                        continue;
                    }
                }
            } else {
                reader.wait().await
            };
            let Some(message) = message else {
                break;
            };
            match message {
                ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. } => {
                    match decoder.decode(&data, false) {
                        Ok(decoded) => {
                            for batch in capture_and_batch_ssh_output(&logs, &session_id, &mut output_batcher, &decoded) {
                                emit_terminal_output(&app, &session_id, &request_id, batch);
                            }
                        }
                        Err(error) => {
                            decode_error = Some(error);
                            break;
                        }
                    }
                }
                ChannelMsg::ExitStatus { exit_status: code } => {
                    exit_status = Some(code);
                }
                ChannelMsg::Eof => {}
                ChannelMsg::Close => break,
                _ => {}
            }
        }

        match decode_error {
            Some(error) => {
                if let Some(batch) = output_batcher.flush() {
                    emit_terminal_output(&app, &session_id, &request_id, batch);
                }
                emit_terminal_error(&app, &session_id, &request_id, &error);
            }
            None => match decoder.decode(&[], true) {
                Ok(tail) => {
                    for batch in capture_and_batch_ssh_output(&logs, &session_id, &mut output_batcher, &tail) {
                        emit_terminal_output(&app, &session_id, &request_id, batch);
                    }
                    if let Some(batch) = output_batcher.flush() {
                        emit_terminal_output(&app, &session_id, &request_id, batch);
                    }
                }
                Err(error) => {
                    if let Some(batch) = output_batcher.flush() {
                        emit_terminal_output(&app, &session_id, &request_id, batch);
                    }
                    emit_terminal_error(&app, &session_id, &request_id, &error);
                }
            },
        }

        finish_session_reader(&sessions, &session_id, |session| {
            logs.close(&session_id);
            async move { session.close_after_reader_exit().await }
        })
        .await;
        let _ = app.emit(
            crate::events::TERMINAL_STATE_CHANGED,
            TerminalStateChangedEvent {
                session_id,
                request_id,
                state: "closed".to_string(),
                exit_status,
            },
        );
    });
}

fn spawn_local_reader(
    app: AppHandle,
    session_id: String,
    request_id: Option<String>,
    reader: Box<dyn std::io::Read + Send>,
    session: Arc<LocalTerminalSession>,
    sessions: SessionStore,
) {
    let app_for_thread = app.clone();
    let session_id_for_thread = session_id.clone();
    let request_id_for_thread = request_id.clone();

    std::thread::spawn(move || {
        let mut reader = reader;
        let mut buffer = vec![0_u8; 8192];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    emit_terminal_output(
                        &app_for_thread,
                        &session_id_for_thread,
                        &request_id_for_thread,
                        buffer[..read].to_vec(),
                    );
                }
                Err(error) => {
                    emit_terminal_output(
                        &app_for_thread,
                        &session_id_for_thread,
                        &request_id_for_thread,
                        format!("\r\n{}\r\n", error).into_bytes(),
                    );
                    break;
                }
            }
        }

        let exit_status = session.wait_exit_status();
        tauri::async_runtime::spawn(async move {
            remove_session_after_reader(&sessions, &session_id).await;
            let _ = app.emit(
                crate::events::TERMINAL_STATE_CHANGED,
                TerminalStateChangedEvent {
                    session_id,
                    request_id,
                    state: "closed".to_string(),
                    exit_status,
                },
            );
        });
    });
}

fn spawn_telnet_reader(
    app: AppHandle,
    session_id: String,
    request_id: Option<String>,
    mut reader: tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
    sessions: SessionStore,
) {
    tauri::async_runtime::spawn(async move {
        while let Some(data) = reader.recv().await {
            emit_terminal_output(&app, &session_id, &request_id, data);
        }

        remove_session_after_reader(&sessions, &session_id).await;
        let _ = app.emit(
            crate::events::TERMINAL_STATE_CHANGED,
            TerminalStateChangedEvent {
                session_id,
                request_id,
                state: "closed".to_string(),
                exit_status: None,
            },
        );
    });
}

fn spawn_serial_reader(
    app: AppHandle,
    session_id: String,
    request_id: Option<String>,
    mut reader: Box<dyn serialport::SerialPort>,
    close_signal: SerialCloseSignal,
    sessions: SessionStore,
) {
    let app_for_thread = app.clone();
    let session_id_for_thread = session_id.clone();
    let request_id_for_thread = request_id.clone();

    std::thread::spawn(move || {
        let mut buffer = vec![0_u8; 8192];
        while !close_signal.is_closed() {
            match reader.read(&mut buffer) {
                Ok(0) => {}
                Ok(read) => {
                    emit_terminal_output(
                        &app_for_thread,
                        &session_id_for_thread,
                        &request_id_for_thread,
                        buffer[..read].to_vec(),
                    );
                }
                Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {}
                Err(error) => {
                    emit_terminal_output(
                        &app_for_thread,
                        &session_id_for_thread,
                        &request_id_for_thread,
                        format!("\r\n{}\r\n", error).into_bytes(),
                    );
                    break;
                }
            }
        }

        tauri::async_runtime::spawn(async move {
            remove_session_after_reader(&sessions, &session_id).await;
            let _ = app.emit(
                crate::events::TERMINAL_STATE_CHANGED,
                TerminalStateChangedEvent {
                    session_id,
                    request_id,
                    state: "closed".to_string(),
                    exit_status: None,
                },
            );
        });
    });
}

pub(super) fn capture_and_batch_ssh_output(
    logs: &super::session_log_runtime::SessionLogs,
    session_id: &str,
    output_batcher: &mut TerminalOutputBatcher,
    decoded: &[u8],
) -> Vec<Vec<u8>> {
    // Start/Stop synchronize with the capture enqueue, independent of display batching.
    logs.output(session_id, decoded);
    output_batcher.push(decoded)
}

fn emit_terminal_output(
    app: &AppHandle,
    session_id: &str,
    request_id: &Option<String>,
    data: Vec<u8>,
) {
    let _ = app.emit(
        crate::events::TERMINAL_OUTPUT,
        TerminalOutputEvent {
            session_id: session_id.to_string(),
            request_id: request_id.clone(),
            data,
        },
    );
}

fn emit_terminal_error(
    app: &AppHandle,
    session_id: &str,
    request_id: &Option<String>,
    error: &AppError,
) {
    emit_terminal_output(
        app,
        session_id,
        request_id,
        format!("\r\n{}\r\n", error.message).into_bytes(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn log_start_rejects_missing_live_instance() {
        let manager = TerminalManager::default();
        let logs = super::super::session_log_runtime::SessionLogs::default();
        let result = manager.start_log(&logs, "missing", std::env::temp_dir().join("unused-session-log")).await;
        assert!(result.is_err());
        assert!(logs.status("missing").is_none());
    }


    fn valid_request() -> TerminalConnectRequest {
        TerminalConnectRequest {
            request_id: None,
            connection_id: None,
            host: "127.0.0.1".to_string(),
            port: 22,
            username: "root".to_string(),
            auth_kind: None,
            password: Some("secret".to_string()),
            private_key_path: None,
            private_key_passphrase: None,
            runtime_credentials: Default::default(),
            cols: 80,
            rows: 24,
            runtime_config: None,
        }
    }

    #[test]
    fn connect_rejects_blank_host() {
        let request = TerminalConnectRequest {
            host: "  ".to_string(),
            ..valid_request()
        };

        let error = validate_connect_request(&request).unwrap_err();

        assert_eq!(error.code, "terminal_host_missing");
    }

    #[test]
    fn connect_rejects_missing_auth() {
        let request = TerminalConnectRequest {
            password: None,
            private_key_path: None,
            private_key_passphrase: None,
            ..valid_request()
        };

        let error = validate_connect_request(&request).unwrap_err();

        assert_eq!(error.code, "terminal_auth_missing");
    }

    #[tokio::test]
    async fn failed_close_keeps_the_session_for_a_later_retry() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let sessions: SessionMap<()> = Arc::new(Mutex::new(HashMap::new()));
        sessions
            .lock()
            .await
            .insert("session-1".to_string(), SessionEntry::new(()));
        let calls = Arc::new(AtomicUsize::new(0));

        let first_calls = Arc::clone(&calls);
        let first = close_session_entry(&sessions, "session-1", move |_| async move {
            first_calls.fetch_add(1, Ordering::SeqCst);
            Err(AppError::new(
                "test_close_failed",
                "Test close failed.",
                "first attempt",
                true,
            ))
        })
        .await;

        assert_eq!(first.unwrap_err().code, "test_close_failed");
        assert!(sessions.lock().await.contains_key("session-1"));

        let retry_calls = Arc::clone(&calls);
        close_session_entry(&sessions, "session-1", move |_| async move {
            retry_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
        .await
        .unwrap();

        assert!(!sessions.lock().await.contains_key("session-1"));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_close_requests_share_one_cleanup_attempt() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::oneshot;

        let sessions: SessionMap<()> = Arc::new(Mutex::new(HashMap::new()));
        sessions
            .lock()
            .await
            .insert("session-1".to_string(), SessionEntry::new(()));
        let calls = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();

        let first_sessions = Arc::clone(&sessions);
        let first_calls = Arc::clone(&calls);
        let first = tokio::spawn(async move {
            close_session_entry(&first_sessions, "session-1", move |_| async move {
                first_calls.fetch_add(1, Ordering::SeqCst);
                started_tx.send(()).expect("signal first close start");
                release_rx.await.expect("release first close");
                Ok(())
            })
            .await
        });

        started_rx.await.expect("first close started");

        let second_sessions = Arc::clone(&sessions);
        let second_calls = Arc::clone(&calls);
        let second = tokio::spawn(async move {
            close_session_entry(&second_sessions, "session-1", move |_| async move {
                second_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .await
        });

        release_tx.send(()).expect("release first close");
        first.await.expect("first task").unwrap();
        second.await.expect("second task").unwrap();

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(!sessions.lock().await.contains_key("session-1"));
    }

    #[tokio::test]
    async fn failed_ssh_reader_cleanup_remains_available_for_explicit_close() {
        let sessions: SessionMap<()> = Arc::new(Mutex::new(HashMap::new()));
        sessions
            .lock()
            .await
            .insert("session-1".to_string(), SessionEntry::new(()));

        finish_session_reader(&sessions, "session-1", |_| async {
            Err(AppError::new(
                "test_reader_cleanup_failed",
                "Test reader cleanup failed.",
                "reader exit",
                true,
            ))
        })
        .await;

        assert!(sessions.lock().await.contains_key("session-1"));

        close_session_entry(&sessions, "session-1", |_| async { Ok(()) })
            .await
            .unwrap();

        assert!(!sessions.lock().await.contains_key("session-1"));
    }
}
