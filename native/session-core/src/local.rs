//! Local-only PTY worker. It never creates an SSH client or a Files queue.
use std::{
    io::{self, Read, Write},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, SyncSender, TryRecvError, TrySendError, sync_channel},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use terminal_runtime::{Frame, Terminal, Viewport};
use tokio::sync::{mpsc, oneshot, watch};

use crate::{
    Connection, Input, PasteError, Status, terminal_local::Request as LocalTerminalRequest,
};

const TICK: Duration = Duration::from_millis(10);
const EXIT_DRAIN: Duration = Duration::from_millis(180);
const MAX_WRITE_BACKLOG: usize = 512 * 1024;
const MAX_LOCAL_INPUT: usize = 64 * 1024;
const IO_CLOSED: &str = "本地终端 I/O 已关闭。";

type SizeReceiver = watch::Receiver<Viewport>;
type FrameSender = watch::Sender<Option<Arc<Frame>>>;

#[derive(Clone, Default)]
pub(crate) enum LocalProgram {
    #[default]
    Default,
    // Test-only explicit shell; never resolves the user's default shell or startup files.
    #[cfg(all(test, unix))]
    Fixture(CommandBuilder),
    #[cfg(windows)]
    Wsl(crate::wsl::WslLaunch),
}

impl LocalProgram {
    fn command(&self) -> Result<CommandBuilder, String> {
        match self {
            Self::Default => default_command(),
            #[cfg(all(test, unix))]
            Self::Fixture(command) => Ok(command.clone()),
            #[cfg(windows)]
            Self::Wsl(launch) => {
                let mut command = launch.command().map_err(|error| error.to_string())?;
                if let Some(home) = std::env::home_dir().filter(|path| path.is_dir()) {
                    command.cwd(home);
                }
                Ok(command)
            }
        }
    }
}

// Existing default/WSL paths are deliberately still reusable; a selected
// reviewed profile never enters that Clone-able lane or generic reconnect.
enum LocalLaunch {
    Reusable(LocalProgram),
    Reviewed(Box<crate::local_profiles::ReviewedShell>),
}

enum PreparedLaunch {
    Command(CommandBuilder),
    Reviewed(Box<crate::local_profiles::ReviewedShell>),
}

impl LocalLaunch {
    fn prepare(self) -> Result<PreparedLaunch, String> {
        match self {
            Self::Reusable(program) => program.command().map(PreparedLaunch::Command),
            Self::Reviewed(review) => Ok(PreparedLaunch::Reviewed(review)),
        }
    }
}

struct Worker {
    input: mpsc::Receiver<Input>,
    history: mpsc::Receiver<LocalTerminalRequest>,
    display: mpsc::Receiver<crate::live_display::Request>,
    sizes: SizeReceiver,
    frames: FrameSender,
    status: watch::Sender<Status>,
    notices: watch::Sender<Option<PasteError>>,
    cancel: oneshot::Receiver<()>,
    output_log: crate::session_log::router::Router,
}

impl Connection {
    pub(crate) fn start_local(viewport: Viewport, program: LocalProgram) -> io::Result<Self> {
        Self::start_local_launch(viewport, LocalLaunch::Reusable(program))
    }

    pub(crate) fn start_reviewed_local(
        viewport: Viewport,
        review: crate::local_profiles::ReviewedShell,
    ) -> io::Result<Self> {
        Self::start_local_launch(viewport, LocalLaunch::Reviewed(Box::new(review)))
    }

    fn start_local_launch(viewport: Viewport, program: LocalLaunch) -> io::Result<Self> {
        let (input, keys) = mpsc::channel(64);
        let (history, history_requests) = mpsc::channel(1);
        let (display_requests, display_worker) = mpsc::channel(1);
        let (sizes, size) = watch::channel(viewport);
        let (frames_tx, frames) = watch::channel(None);
        let (status_tx, status) = watch::channel(Status::Connecting);
        let (notices_tx, notices) = watch::channel(None);
        let (_, cwd) = watch::channel(crate::RemoteDirectories::default());
        let (cancel, cancelled) = oneshot::channel();
        let output_log = crate::session_log::router::Router::default();
        let worker_output = output_log.clone();
        thread::Builder::new()
            .name("nexaterm-local-pty".into())
            .spawn(move || {
                let capture_scope = crate::session_log::router::ReceiveScope(worker_output.clone());
                let mut worker = Worker {
                    input: keys,
                    history: history_requests,
                    display: display_worker,
                    sizes: size,
                    frames: frames_tx,
                    status: status_tx,
                    notices: notices_tx,
                    cancel: cancelled,
                    output_log: worker_output,
                };
                let result = worker.run(program);
                drop(capture_scope);
                worker.status.send_replace(match result {
                    Ok(code) => Status::Closed(code),
                    Err(error) => Status::Failed(error),
                });
            })?;
        Ok(Self {
            history,
            input,
            files: None,
            exec: None,
            reviewed_input: None,
            display_requests: Some(display_requests),
            geometry_barrier: Default::default(),
            sizes,
            frames,
            status,
            shell_ready: None,
            notices,
            cwd,
            cancel: Some(cancel),
            require_connected_input: false,
            x11_revocation: None,
            output_log,
        })
    }
}

pub(crate) fn allows_input(input: &Input) -> bool {
    !matches!(input, Input::Bytes(bytes) if bytes.len() > MAX_LOCAL_INPUT)
}

fn pty_size(size: Viewport) -> PtySize {
    PtySize {
        rows: size.rows().min(i16::MAX as u16),
        cols: size.columns().min(i16::MAX as u16),
        pixel_width: 0,
        pixel_height: 0,
    }
}

fn default_command() -> Result<CommandBuilder, String> {
    #[cfg(windows)]
    let program = {
        let path = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .ok_or("无法定位系统 PowerShell。")?
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe");
        if !path.is_file() {
            return Err("未找到系统 PowerShell。".into());
        }
        path
    };
    #[cfg(unix)]
    let program = std::env::var_os("SHELL")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute() && path.is_file())
        .unwrap_or_else(|| PathBuf::from("/bin/sh"));
    #[cfg(not(any(windows, unix)))]
    let program = return Err("当前系统不支持本地终端。".into());

    let mut command = CommandBuilder::new(program);
    #[cfg(windows)]
    command.args(["-NoLogo", "-NoProfile"]);
    #[cfg(unix)]
    command.env("TERM", "xterm-256color");
    if let Some(home) = std::env::home_dir().filter(|path| path.is_dir()) {
        command.cwd(home);
    }
    Ok(command)
}

#[cfg(unix)]
fn configure_io(pty: &dyn MasterPty) -> Result<(), String> {
    use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
    use std::os::fd::BorrowedFd;

    let fd = pty.as_raw_fd().ok_or("本地 PTY 不支持非阻塞 I/O。")?;
    // The master owns this descriptor and is not moved or dropped here.
    // Reader/writer clones share the same open-file status flags.
    let fd = unsafe { BorrowedFd::borrow_raw(fd) };
    let flags = fcntl_getfl(fd).map_err(|_| "无法读取本地 PTY 状态。")?;
    fcntl_setfl(fd, flags | OFlags::NONBLOCK).map_err(|_| "无法开启非阻塞本地 PTY。".into())
}

#[cfg(not(unix))]
fn configure_io(_pty: &dyn MasterPty) -> Result<(), String> {
    Ok(())
}

#[cfg(unix)]
fn writer_for(pty: &dyn MasterPty) -> Result<Box<dyn Write + Send>, String> {
    use std::os::fd::BorrowedFd;
    let fd = pty.as_raw_fd().ok_or(IO_CLOSED)?;
    // The master remains alive. A plain duplicate File drops without writing.
    // portable-pty 0.9.0's UnixMasterWriter::Drop sends newline + VEOF, which
    // could submit partially typed text during a manual disconnect.
    let fd = unsafe { BorrowedFd::borrow_raw(fd) };
    let fd = rustix::io::fcntl_dupfd_cloexec(fd, 0).map_err(|_| IO_CLOSED)?;
    Ok(Box::new(std::fs::File::from(fd)))
}

#[cfg(not(unix))]
fn writer_for(pty: &dyn MasterPty) -> Result<Box<dyn Write + Send>, String> {
    pty.take_writer().map_err(|_| IO_CLOSED.into())
}

fn read_thread(
    mut stream: Box<dyn Read + Send>,
    tx: SyncSender<Vec<u8>>,
    stop: Arc<AtomicBool>,
    output_log: crate::session_log::router::Router,
) -> io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("nexaterm-local-read".into())
        .spawn(move || {
            let mut buffer = [0u8; 8192];
            loop {
                // Windows ConPTY sends final frames synchronously when closed. Keep
                // draining (but discard) until the owner has finished closing it.
                if cfg!(unix) && stop.load(Ordering::Acquire) {
                    break;
                }
                match stream.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(n) => {
                        if stop.load(Ordering::Acquire) {
                            continue;
                        }
                        output_log.emit(&buffer[..n]);
                        let mut chunk = buffer[..n].to_vec();
                        loop {
                            if stop.load(Ordering::Acquire) {
                                break;
                            }
                            match tx.try_send(chunk) {
                                Ok(()) => break,
                                Err(TrySendError::Full(bytes)) => {
                                    chunk = bytes;
                                    thread::sleep(TICK);
                                }
                                Err(TrySendError::Disconnected(_)) => return,
                            }
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => thread::sleep(TICK),
                    Err(_) => break,
                }
            }
        })
}

fn write_thread(
    mut stream: Box<dyn Write + Send>,
    rx: Receiver<Vec<u8>>,
    stop: Arc<AtomicBool>,
) -> io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("nexaterm-local-write".into())
        .spawn(move || {
            while !stop.load(Ordering::Acquire) {
                let bytes = match rx.recv_timeout(TICK) {
                    Ok(bytes) => bytes,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                };
                let mut left = bytes.as_slice();
                while !left.is_empty() && !stop.load(Ordering::Acquire) {
                    match stream.write(left) {
                        Ok(0) => return,
                        Ok(n) => left = &left[n..],
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(TICK)
                        }
                        Err(_) => return,
                    }
                }
            }
        })
}

struct PumpIo<'a> {
    master: &'a dyn MasterPty,
    child: &'a mut dyn Child,
    output: &'a Receiver<Vec<u8>>,
    write: &'a SyncSender<Vec<u8>>,
}

impl Worker {
    fn cancelled(&mut self) -> bool {
        !matches!(
            self.cancel.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        )
    }

    fn run(&mut self, program: LocalLaunch) -> Result<Option<u32>, String> {
        if self.cancelled() {
            return Ok(None);
        }
        let prepared = program.prepare()?;
        let size = *self.sizes.borrow_and_update();
        let pair = native_pty_system()
            .openpty(pty_size(size))
            .map_err(|_| "无法创建本地 PTY。")?;
        configure_io(pair.master.as_ref())?;
        let read = pair.master.try_clone_reader().map_err(|_| IO_CLOSED)?;
        let write = writer_for(pair.master.as_ref())?;
        let stopped = Arc::new(AtomicBool::new(false));
        let (output_tx, output) = sync_channel(16);
        let (write_tx, write_rx) = sync_channel(8);
        let reader = read_thread(read, output_tx, stopped.clone(), self.output_log.clone())
            .map_err(|_| IO_CLOSED)?;
        let writer = match write_thread(write, write_rx, stopped.clone()) {
            Ok(writer) => writer,
            Err(_) => {
                stopped.store(true, Ordering::Release);
                drop(pair);
                let _ = reader.join();
                return Err(IO_CLOSED.into());
            }
        };
        let child = if self.cancelled() {
            Ok(None)
        } else {
            let mut spawn = |command| {
                // Cancellation can arrive while reviewed path metadata is
                // being checked. A post-admission race is handled by the
                // ordinary worker's exact-child cancellation/teardown.
                if self.cancelled() {
                    return Ok(None);
                }
                pair.slave
                    .spawn_command(command)
                    .map(Some)
                    .map_err(|_| "无法启动本地 Shell。".to_owned())
            };
            match prepared {
                PreparedLaunch::Command(command) => spawn(command),
                PreparedLaunch::Reviewed(review) => {
                    // Do not use '?' here: the existing child-error branch
                    // below must stop and join both I/O threads.
                    review
                        .with_command(spawn)
                        .unwrap_or_else(|error| Err(error.to_string()))
                }
            }
        };
        drop(pair.slave);

        let mut terminal = Terminal::new(size);
        let (result, child) = match child {
            Ok(Some(mut child)) => {
                self.status.send_replace(Status::Connected);
                let result = self.pump(
                    &mut terminal,
                    PumpIo {
                        master: pair.master.as_ref(),
                        child: child.as_mut(),
                        output: &output,
                        write: &write_tx,
                    },
                );
                (result, Some(child))
            }
            Ok(None) => (Ok(None), None),
            Err(error) => (Err(error), None),
        };

        stopped.store(true, Ordering::Release);
        let mut child = child;
        if let Some(child) = child.as_mut()
            && !matches!(child.try_wait(), Ok(Some(_)))
        {
            let _ = child.kill();
        }
        // Reader remains alive on Windows to drain ClosePseudoConsole.
        // Do not report closure or reuse this generation until teardown returns.
        drop(pair.master);
        let _ = writer.join();
        let _ = reader.join();
        if let Some(mut child) = child {
            child.wait().map_err(|_| "无法确认本地 Shell 已退出。")?;
        }
        self.frames.send_replace(Some(Arc::new(terminal.frame())));
        result
    }

    fn pump(&mut self, terminal: &mut Terminal, io: PumpIo<'_>) -> Result<Option<u32>, String> {
        let mut pending = Vec::new();
        let mut dirty = true;
        let mut exited = None;
        loop {
            if self.cancelled() {
                return Ok(None);
            }
            if exited.is_none() {
                if let Some(status) = io
                    .child
                    .try_wait()
                    .map_err(|_| "无法查询本地 Shell 状态。")?
                {
                    exited = Some((status.exit_code(), Instant::now() + EXIT_DRAIN));
                } else if self.sizes.has_changed().unwrap_or(false) {
                    let size = *self.sizes.borrow_and_update();
                    if size != terminal.viewport() {
                        io.master
                            .resize(pty_size(size))
                            .map_err(|_| "无法调整本地 PTY。")?;
                        terminal.resize(size);
                        dirty = true;
                    }
                }
            }
            if exited.is_none() && !pending.is_empty() {
                let bytes = std::mem::take(&mut pending);
                match io.write.try_send(bytes) {
                    Ok(()) => {}
                    Err(TrySendError::Full(bytes)) => pending = bytes,
                    Err(TrySendError::Disconnected(_)) => return Err(IO_CLOSED.into()),
                }
            }
            if exited.is_none() && pending.is_empty() {
                match self.input.try_recv() {
                    Ok(input) => {
                        let viewport = crate::input_viewport(terminal, &self.sizes);
                        match input.apply(terminal, viewport) {
                            Ok((bytes, redraw)) => {
                                pending = bytes;
                                dirty |= redraw;
                            }
                            Err(error) => {
                                self.notices.send_replace(Some(error));
                            }
                        }
                    }
                    Err(mpsc::error::TryRecvError::Disconnected) => return Ok(None),
                    Err(mpsc::error::TryRecvError::Empty) => {}
                }
            }
            let mut output_closed = false;
            for _ in 0..16 {
                match io.output.try_recv() {
                    Ok(bytes) => {
                        let replies = terminal.feed(&bytes);
                        if exited.is_none() {
                            queue_replies(&mut pending, replies)?;
                        }
                        dirty = true;
                    }
                    Err(TryRecvError::Disconnected) => {
                        output_closed = true;
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                }
            }
            let replies = terminal.finish_expired_sync(Instant::now());
            if exited.is_none() {
                queue_replies(&mut pending, replies)?;
            }
            if dirty && !terminal.synchronizing() {
                self.frames.send_replace(Some(Arc::new(terminal.frame())));
                dirty = false;
            }
            if !terminal.synchronizing()
                && let Ok(request) = self.history.try_recv()
                && request.apply(terminal, &self.sizes, &self.frames, false)
            {
                dirty = false;
            }
            if exited.is_none()
                && !terminal.synchronizing()
                && let Ok(request) = self.display.try_recv()
            {
                match request {
                    request @ crate::live_display::Request::Visual(_) => {
                        if request.apply(terminal, &self.frames) {
                            dirty = false;
                        }
                    }
                    crate::live_display::Request::Geometry(job) => {
                        if self.cancelled() {
                            return Ok(None);
                        }
                        if !self.input.is_empty() || !pending.is_empty() {
                            job.reject(crate::live_display::Error::Busy);
                        } else if let Some(admitted) = job.admit(terminal, &self.sizes) {
                            if admitted.dimensions_changed() {
                                io.master
                                    .resize(pty_size(admitted.viewport()))
                                    .map_err(|_| "无法调整本地 PTY。")?;
                            }
                            if self.cancelled()
                                || !admitted.publish_after_resize(&self.frames, false)
                            {
                                return Ok(None);
                            }
                            dirty = false;
                        }
                    }
                }
            }
            if let Some((code, until)) = exited
                && (output_closed || Instant::now() >= until)
            {
                return Ok(Some(code));
            }
            thread::sleep(TICK);
        }
    }
}

fn queue_replies(pending: &mut Vec<u8>, replies: Vec<String>) -> Result<(), String> {
    for reply in replies {
        if pending
            .len()
            .checked_add(reply.len())
            .is_none_or(|len| len > MAX_WRITE_BACKLOG)
        {
            return Err("本地终端回复队列已满，已停止会话。".into());
        }
        pending.extend_from_slice(reply.as_bytes());
    }
    Ok(())
}
