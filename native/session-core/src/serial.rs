//! Local serial byte transport. A port is opened only for an explicit pane.
use std::{
    io::{self, Read, Write},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

pub use serialport::{DataBits, FlowControl, Parity, StopBits};
use terminal_runtime::{Frame, Terminal, Viewport};
use tokio::sync::{mpsc, oneshot, watch};

use crate::{
    Connection, Input, PasteError, RemoteDirectories, Status,
    terminal_local::Request as LocalTerminalRequest,
};

const IO_TIMEOUT: Duration = Duration::from_millis(25);
const WRITE_CHUNK: usize = 1024;
const INPUT_LIMIT: usize = 64 * 1024;
const READ_FAILED: &str = "串口读取失败，连接已关闭。";
const WRITE_FAILED: &str = "串口发送中断；部分字节可能已发送，不会自动重发。";

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SerialBackspace {
    #[default]
    Delete,
    Backspace,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SerialConfig {
    pub port: String,
    pub baud_rate: u32,
    pub data_bits: DataBits,
    pub parity: Parity,
    pub stop_bits: StopBits,
    pub flow_control: FlowControl,
    pub backspace: SerialBackspace,
}

impl Default for SerialConfig {
    fn default() -> Self {
        Self {
            port: String::new(),
            baud_rate: 9600,
            data_bits: DataBits::Eight,
            parity: Parity::None,
            stop_bits: StopBits::One,
            flow_control: FlowControl::None,
            backspace: SerialBackspace::Delete,
        }
    }
}

impl SerialConfig {
    pub fn validate(&self) -> Result<(), String> {
        if !valid_port_name(&self.port) {
            return Err("请选择有效的本机串口。".into());
        }
        if self.baud_rate == 0 {
            return Err("波特率必须大于 0。".into());
        }
        Ok(())
    }
}

#[cfg(windows)]
fn valid_port_name(port: &str) -> bool {
    let Some((prefix, number)) = port.split_at_checked(3) else {
        return false;
    };
    prefix.eq_ignore_ascii_case("COM")
        && !number.starts_with('0')
        && number.bytes().all(|b| b.is_ascii_digit())
        && number.parse::<u16>().is_ok_and(|value| value != 0)
}

#[cfg(unix)]
fn valid_port_name(port: &str) -> bool {
    use std::path::{Component, Path};
    if port.len() > 512 || port.chars().any(char::is_control) {
        return false;
    }
    let Some(tail) = port.strip_prefix("/dev/") else {
        return false;
    };
    // Exact ordinary components only: do not re-interpret empty or dot pieces.
    !tail.is_empty()
        && tail.split('/').all(|part| !matches!(part, "" | "." | ".."))
        && Path::new(tail)
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

#[cfg(not(any(windows, unix)))]
fn valid_port_name(_port: &str) -> bool {
    false
}

/// Enumerate device names only; never open a serial device here.
pub fn list_ports() -> Result<Vec<String>, String> {
    let mut ports: Vec<_> = serialport::available_ports()
        .map_err(|_| "无法枚举本机串口。")?
        .into_iter()
        .map(|info| info.port_name)
        .filter(|name| valid_port_name(name))
        .collect();
    #[cfg(windows)]
    for name in &mut ports {
        name.make_ascii_uppercase();
    }
    ports.sort_unstable();
    ports.dedup();
    Ok(ports)
}

struct Worker {
    input: mpsc::Receiver<Input>,
    history: mpsc::Receiver<LocalTerminalRequest>,
    display: mpsc::Receiver<crate::live_display::Request>,
    sizes: watch::Receiver<Viewport>,
    frames: watch::Sender<Option<Arc<Frame>>>,
    status: watch::Sender<Status>,
    notices: watch::Sender<Option<PasteError>>,
    cancel: oneshot::Receiver<()>,
    output_log: crate::session_log::router::Router,
}

impl Connection {
    pub(crate) fn start_serial(viewport: Viewport, config: SerialConfig) -> io::Result<Self> {
        config
            .validate()
            .map_err(|reason| io::Error::new(io::ErrorKind::InvalidInput, reason))?;
        Self::spawn_serial(viewport, move |worker| worker.run(config))
    }

    /// Test-only real worker/pump using an in-memory byte source and sink.
    /// It invokes neither OS enumeration nor serialport::open.
    #[cfg(test)]
    pub(crate) fn start_serial_synthetic_fixture(
        viewport: Viewport,
        config: SerialConfig,
        wire: std::sync::mpsc::Sender<Vec<u8>>,
    ) -> io::Result<Self> {
        struct Fixture {
            first: bool,
            wire: std::sync::mpsc::Sender<Vec<u8>>,
        }
        impl Read for Fixture {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.first {
                    self.first = false;
                    let marker = b"\x1b[6nserial-reviewed";
                    buf[..marker.len()].copy_from_slice(marker);
                    return Ok(marker.len());
                }
                thread::sleep(Duration::from_millis(5));
                Err(io::ErrorKind::TimedOut.into())
            }
        }
        impl Write for Fixture {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.wire
                    .send(buf.to_vec())
                    .map_err(|_| io::ErrorKind::BrokenPipe)?;
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                panic!("serial fixture must not flush")
            }
        }
        config
            .validate()
            .map_err(|reason| io::Error::new(io::ErrorKind::InvalidInput, reason))?;
        Self::spawn_serial(viewport, move |worker| {
            if worker.cancelled() {
                return Ok(());
            }
            let mut port = Fixture { first: true, wire };
            let mut terminal = Terminal::new(*worker.sizes.borrow_and_update());
            worker.status.send_replace(Status::Connected);
            let result = worker.pump(&mut port, &mut terminal, config.backspace);
            drop(port);
            worker.publish_frame(&terminal);
            result
        })
    }

    fn spawn_serial(
        viewport: Viewport,
        run: impl FnOnce(&mut Worker) -> Result<(), String> + Send + 'static,
    ) -> io::Result<Self> {
        let (input, keys) = mpsc::channel(64);
        let (history, history_requests) = mpsc::channel(1);
        let (display_requests, display_worker) = mpsc::channel(1);
        let (sizes, size) = watch::channel(viewport);
        let (frames_tx, frames) = watch::channel(None);
        let (status_tx, status) = watch::channel(Status::Connecting);
        let (notices_tx, notices) = watch::channel(None);
        let (_, cwd) = watch::channel(RemoteDirectories::default());
        let (cancel, cancelled) = oneshot::channel();
        let output_log = crate::session_log::router::Router::default();
        let worker_output = output_log.clone();
        thread::Builder::new()
            .name("nexaterm-local-serial".into())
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
                let result = run(&mut worker);
                drop(capture_scope);
                worker.status.send_replace(match result {
                    Ok(()) => Status::Closed(None),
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

impl Worker {
    fn cancelled(&mut self) -> bool {
        !matches!(
            self.cancel.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        )
    }

    fn run(&mut self, config: SerialConfig) -> Result<(), String> {
        if self.cancelled() {
            return Ok(());
        }
        // Only accept a current system-enumerated device ID. No arbitrary
        // pathname, process startup, reconfiguration outside this port, or replay.
        let current = list_ports()?;
        let listed = current.iter().any(|name| {
            if cfg!(windows) {
                name.eq_ignore_ascii_case(&config.port)
            } else {
                name == &config.port
            }
        });
        if !listed {
            return Err("所选串口已不可用，请刷新串口列表。".into());
        }
        if self.cancelled() {
            return Ok(());
        }
        self.open_and_pump(config)
    }

    fn open_and_pump(&mut self, config: SerialConfig) -> Result<(), String> {
        let mut port = serialport::new(config.port, config.baud_rate)
            .data_bits(config.data_bits)
            .parity(config.parity)
            .stop_bits(config.stop_bits)
            .flow_control(config.flow_control)
            .preserve_dtr_on_open()
            .timeout(IO_TIMEOUT)
            .open()
            .map_err(|_| "无法打开串口，请检查设备、权限或占用情况。")?;
        if self.cancelled() {
            return Ok(());
        }

        let viewport = *self.sizes.borrow_and_update();
        let mut terminal = Terminal::new(viewport);
        self.status.send_replace(Status::Connected);
        let result = self.pump(port.as_mut(), &mut terminal, config.backspace);
        // Publish terminal status only after the handle has been released.
        drop(port);
        self.publish_frame(&terminal);
        result
    }

    fn publish_frame(&self, terminal: &Terminal) {
        let mut frame = terminal.frame();
        frame.remote_mouse = false;
        self.frames.send_replace(Some(Arc::new(frame)));
    }

    fn pump(
        &mut self,
        port: &mut (impl Read + Write + ?Sized),
        terminal: &mut Terminal,
        backspace: SerialBackspace,
    ) -> Result<(), String> {
        let mut pending = Vec::new();
        let mut sent = 0usize;
        let mut rx = [0u8; 8192];
        let mut dirty = true;
        loop {
            if self.cancelled() {
                return Ok(());
            }
            if self.sizes.has_changed().unwrap_or(false) {
                let viewport = *self.sizes.borrow_and_update();
                if viewport != terminal.viewport() {
                    terminal.resize(viewport);
                    dirty = true;
                }
            }
            if sent == pending.len() {
                pending.clear();
                sent = 0;
                match self.input.try_recv() {
                    Ok(input) => {
                        let viewport = crate::input_viewport(terminal, &self.sizes);
                        match serial_input(input, terminal, viewport, backspace) {
                            Ok((bytes, redraw)) => {
                                pending = bytes;
                                dirty |= redraw;
                            }
                            Err(error) => {
                                self.notices.send_replace(Some(error));
                            }
                        }
                    }
                    Err(mpsc::error::TryRecvError::Empty) => {}
                    Err(mpsc::error::TryRecvError::Disconnected) => return Ok(()),
                }
            }

            if sent < pending.len() {
                if self.cancelled() {
                    return Ok(());
                }
                let end = (sent + WRITE_CHUNK).min(pending.len());
                match port.write(&pending[sent..end]) {
                    Ok(n) if n != 0 && n <= end - sent => sent += n,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    _ => return Err(WRITE_FAILED.into()),
                }
            }
            match port.read(&mut rx) {
                Ok(0) => thread::sleep(Duration::from_millis(2)),
                Ok(n) => {
                    // Serial output is display-only. In particular, a DSR/DA
                    // request from a connected device cannot write to the wire.
                    self.output_log.emit(&rx[..n]);
                    let _ = terminal.feed(&rx[..n]);
                    dirty = true;
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::TimedOut
                            | io::ErrorKind::WouldBlock
                            | io::ErrorKind::Interrupted
                    ) => {}
                Err(_) => return Err(READ_FAILED.into()),
            }
            let _ = terminal.finish_expired_sync(Instant::now());
            if dirty && !terminal.synchronizing() {
                self.publish_frame(terminal);
                dirty = false;
            }
            if !terminal.synchronizing()
                && let Ok(request) = self.history.try_recv()
                && request.apply(terminal, &self.sizes, &self.frames, true)
            {
                dirty = false;
            }
            if !terminal.synchronizing()
                && let Ok(request) = self.display.try_recv()
            {
                match request {
                    request @ crate::live_display::Request::Visual(_) => {
                        if request.apply_serial(terminal, &self.frames) {
                            dirty = false;
                        }
                    }
                    crate::live_display::Request::Geometry(job) => {
                        if self.cancelled() {
                            return Ok(());
                        }
                        if !self.input.is_empty() || sent != pending.len() {
                            job.reject(crate::live_display::Error::Busy);
                        } else if let Some(admitted) = job.admit(terminal, &self.sizes) {
                            // Physical serial has no viewport negotiation.
                            // Only its exact local grid changes; no bytes.
                            if self.cancelled()
                                || !admitted.publish_after_resize(&self.frames, true)
                            {
                                return Ok(());
                            }
                            dirty = false;
                        }
                    }
                }
            }
        }
    }
}

fn serial_input(
    mut input: Input,
    terminal: &mut Terminal,
    viewport: Viewport,
    backspace: SerialBackspace,
) -> Result<(Vec<u8>, bool), PasteError> {
    match &mut input {
        Input::Bytes(bytes) if bytes.len() > INPUT_LIMIT => return Err(PasteError::TooLarge),
        Input::Bytes(bytes)
            if bytes.as_slice() == [0x7f] && backspace == SerialBackspace::Backspace =>
        {
            bytes[0] = 0x08;
        }
        // Mouse events are never sent to the serial peer; scroll remains local.
        Input::Mouse(mouse) => mouse.local = true,
        _ => {}
    }
    input.apply(terminal, viewport)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakePort {
        written: Vec<u8>,
        cancel: Option<oneshot::Sender<()>>,
        reads: usize,
    }

    impl Read for FakePort {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.reads += 1;
            if self.reads == 1 {
                buf[..4].copy_from_slice(b"\x1b[6n");
                return Ok(4);
            }
            self.cancel.take().unwrap().send(()).unwrap();
            Err(io::ErrorKind::TimedOut.into())
        }
    }

    impl Write for FakePort {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.written.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            panic!("serial worker must not flush")
        }
    }

    #[test]
    fn received_dsr_is_display_only_and_backspace_is_explicit() {
        for (input_byte, expected) in [(None, Vec::new()), (Some(0x7f), vec![0x08])] {
            let size = Viewport::new(20, 10);
            let (input_tx, input) = mpsc::channel(64);
            let (_, history) = mpsc::channel(1);
            let (_, display) = mpsc::channel(1);
            let (_, sizes) = watch::channel(size);
            let (frames, _) = watch::channel(None);
            let (status, _) = watch::channel(Status::Connecting);
            let (notices, _) = watch::channel(None);
            let (cancel_tx, cancel) = oneshot::channel();
            let mut worker = Worker {
                input,
                history,
                display,
                sizes,
                frames,
                status,
                notices,
                cancel,
                output_log: Default::default(),
            };
            let mut port = FakePort {
                written: Vec::new(),
                cancel: Some(cancel_tx),
                reads: 0,
            };
            if let Some(byte) = input_byte {
                input_tx.try_send(Input::Bytes(vec![byte])).unwrap();
            }
            let mut terminal = Terminal::new(size);
            worker
                .pump(&mut port, &mut terminal, SerialBackspace::Backspace)
                .unwrap();
            assert_eq!(port.written, expected);
            assert_eq!(port.reads, 2);
        }
    }

    #[test]
    fn serial_fake_port_receive_only_output_log_and_worker_close_receipt() {
        use crate::session_log::{
            CaptureSlot, DEFAULT_LOG_BYTES, Owner, PreparedDestination, State,
            router::{ReceiveScope, Router},
        };
        use std::sync::mpsc as std_mpsc;
        // Actual serial pump reads this controlled fake port; no physical device.
        struct LogPort {
            receive: std_mpsc::Receiver<Vec<u8>>,
            written: std_mpsc::Sender<Vec<u8>>,
        }
        impl Read for LogPort {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                match self.receive.recv_timeout(Duration::from_millis(5)) {
                    Ok(bytes) => {
                        assert!(bytes.len() <= buf.len());
                        buf[..bytes.len()].copy_from_slice(&bytes);
                        Ok(bytes.len())
                    }
                    Err(std_mpsc::RecvTimeoutError::Timeout) => Err(io::ErrorKind::TimedOut.into()),
                    Err(std_mpsc::RecvTimeoutError::Disconnected) => {
                        Err(io::ErrorKind::BrokenPipe.into())
                    }
                }
            }
        }
        impl Write for LogPort {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.written
                    .send(buf.to_vec())
                    .map_err(|_| io::ErrorKind::BrokenPipe)?;
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                panic!("serial pump must not flush")
            }
        }
        let size = Viewport::new(80, 24);
        let (input_tx, input) = mpsc::channel(64);
        let (_hist_tx, history) = mpsc::channel(1);
        let (_display_tx, display) = mpsc::channel(1);
        let (_size_tx, sizes) = watch::channel(size);
        let (frames, shown) = watch::channel(None);
        let (status, _) = watch::channel(Status::Connecting);
        let (notices, _) = watch::channel(None);
        let (cancel_tx, cancel) = oneshot::channel();
        let (incoming, receive) = std_mpsc::channel();
        let (written, wire) = std_mpsc::channel();
        let router = Router::default();
        let worker_router = router.clone();
        let thread = std::thread::spawn(move || {
            let _capture = ReceiveScope(worker_router.clone());
            let mut worker = Worker {
                input,
                history,
                display,
                sizes,
                frames,
                status,
                notices,
                cancel,
                output_log: worker_router,
            };
            let mut port = LogPort { receive, written };
            let mut terminal = Terminal::new(size);
            worker.pump(&mut port, &mut terminal, SerialBackspace::Backspace)
        });
        let wait = |check: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !check() {
                assert!(Instant::now() < deadline, "serial log fixture timed out");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let has = |marker: &str| {
            shown.borrow().as_ref().is_some_and(|frame| {
                frame.rows.iter().any(|r| {
                    r.iter()
                        .map(|run| run.text.as_str())
                        .collect::<String>()
                        .contains(marker)
                })
            })
        };
        let tmp = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let root = tmp.path().canonicalize().unwrap();
        #[cfg(not(unix))]
        let root = tmp.path().to_path_buf();
        let owner = Owner {
            pane: 1012,
            generation: 1,
        };
        let mut slot = CaptureSlot::new(owner);
        incoming.send(b"BEFORE_SERIAL\r\n".to_vec()).unwrap();
        wait(&|| has("BEFORE_SERIAL"));
        let first = root.join("serial-first.log");
        let review = PreparedDestination::prepare(first.clone())
            .unwrap()
            .review(owner, true, DEFAULT_LOG_BYTES)
            .unwrap();
        let ticket = router.start(&mut slot, owner, review).unwrap();
        wait(&|| {
            slot.status(ticket)
                .is_some_and(|s| s.state == State::Recording)
        });
        input_tx
            .try_send(Input::Bytes(b"OUTBOUND_SERIAL".to_vec()))
            .unwrap();
        assert_eq!(
            wire.recv_timeout(Duration::from_secs(2)).unwrap(),
            b"OUTBOUND_SERIAL"
        );
        let during = b"DURING_SERIAL\r\n\x1b[6n";
        incoming.send(during.to_vec()).unwrap();
        wait(&|| has("DURING_SERIAL"));
        assert!(matches!(
            wire.recv_timeout(Duration::from_millis(100)),
            Err(std_mpsc::RecvTimeoutError::Timeout)
        ));
        router.retire(ticket);
        wait(&|| slot.status(ticket).is_some_and(|s| !s.state.active()));
        let stopped = slot.status(ticket).unwrap();
        assert_eq!(
            (stopped.state, stopped.bytes_written),
            (State::Stopped, during.len() as u64)
        );
        incoming.send(b"AFTER_SERIAL\r\n".to_vec()).unwrap();
        wait(&|| has("AFTER_SERIAL"));
        assert_eq!(std::fs::read(&first).unwrap(), during);
        slot.clear(ticket).unwrap();
        let second = root.join("serial-close.log");
        let review = PreparedDestination::prepare(second.clone())
            .unwrap()
            .review(owner, true, DEFAULT_LOG_BYTES)
            .unwrap();
        let ticket = router.start(&mut slot, owner, review).unwrap();
        wait(&|| {
            slot.status(ticket)
                .is_some_and(|s| s.state == State::Recording)
        });
        incoming.send(b"CLOSE_SERIAL\r\n".to_vec()).unwrap();
        wait(&|| has("CLOSE_SERIAL"));
        cancel_tx.send(()).unwrap();
        thread.join().unwrap().unwrap();
        wait(&|| slot.status(ticket).is_some_and(|s| !s.state.active()));
        assert_eq!(slot.status(ticket).unwrap().state, State::Stopped);
        assert_eq!(std::fs::read(second).unwrap(), b"CLOSE_SERIAL\r\n");
        slot.clear(ticket).unwrap();
    }

    #[test]
    fn default_configuration_never_selects_a_device() {
        assert!(SerialConfig::default().validate().is_err());
    }

    #[test]
    fn device_path_is_platform_specific_and_baud_is_positive() {
        #[cfg(windows)]
        let (good, bad) = ("COM12", [r"\\.\PhysicalDrive1", "COM0", "COM12:"]);
        #[cfg(unix)]
        let (good, bad) = (
            "/dev/ttyUSB0",
            ["/dev/../tmp/x", "/dev//ttyUSB0", "/dev/ttyUSB0\u{7f}"],
        );
        assert!(valid_port_name(good));
        assert!(bad.into_iter().all(|name| !valid_port_name(name)));
        let mut settings = SerialConfig {
            port: good.into(),
            ..SerialConfig::default()
        };
        assert!(settings.validate().is_ok());
        settings.baud_rate = 0;
        assert!(settings.validate().is_err());
    }

    // PTYs are not enumerated serial hardware. Use the same product open/transport
    // worker, injecting only the unique path supplied by this isolated fixture.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_loopback_releases_handle_and_reports_hangup() {
        use serialport::{SerialPort, TTYPort};
        fn wait(mut condition: impl FnMut() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(4);
            while !condition() {
                assert!(Instant::now() < deadline, "serial fixture timed out");
                thread::sleep(Duration::from_millis(5));
            }
        }
        let (mut peer, slave) = TTYPort::pair().unwrap();
        let name = slave.name().unwrap();
        drop(slave);
        peer.set_timeout(Duration::from_millis(300)).unwrap();
        let settings = SerialConfig {
            port: name,
            backspace: SerialBackspace::Backspace,
            ..SerialConfig::default()
        };
        let size = Viewport::new(24, 10);
        let spawn = |config| {
            Connection::spawn_serial(size, move |worker| worker.open_and_pump(config)).unwrap()
        };

        let mut connection = spawn(settings.clone());
        wait(|| *connection.status.borrow() == Status::Connected);
        assert!(connection.files.is_none());
        // DSR is received and displayed/parsed without generating a serial write.
        peer.write_all(b"\x1b[6n\x1b[?1000hserial-fixture").unwrap();
        wait(|| {
            connection.frames.borrow().as_ref().is_some_and(|frame| {
                frame.rows.iter().any(|row| {
                    row.iter()
                        .map(|run| run.text.as_str())
                        .collect::<String>()
                        .contains("serial-fixture")
                })
            })
        });
        let stamp = connection
            .frames
            .borrow()
            .as_ref()
            .unwrap()
            .grid_stamp()
            .unwrap();
        let mut search = connection
            .request_search(
                1,
                stamp,
                terminal_runtime::search::SearchQuery::new("serial-fixture", true).unwrap(),
            )
            .unwrap();
        let mut plan = None;
        wait(|| {
            if let Some(result) = search.poll() {
                plan = Some(result.unwrap());
            }
            plan.is_some()
        });
        let plan = plan.unwrap();
        assert_eq!(plan.count(), 1);
        let before = connection.frames.borrow().as_ref().unwrap().clone();
        let visual = crate::live_display::fixture_visual(&before);
        let mut display = crate::live_display::request(
            connection.display_requests.as_ref().unwrap(),
            1,
            before.display_revision,
            visual,
        )
        .unwrap();
        let mut receipt = None;
        wait(|| {
            if let Some(result) = display.poll() {
                receipt = Some(result.unwrap());
            }
            receipt.is_some()
        });
        let receipt = receipt.unwrap();
        assert_eq!(receipt.generation, 1);
        assert_eq!(receipt.revision, before.display_revision + 1);
        assert_eq!(receipt.visual, visual);
        let after = connection.frames.borrow().as_ref().unwrap().clone();
        crate::live_display::assert_fixture_visual(&before, &after, visual);
        assert!(!after.remote_mouse);
        let mut navigation = connection.request_search_navigation(1, plan, 0).unwrap();
        let mut navigated = false;
        wait(|| {
            if let Some(result) = navigation.poll() {
                result.unwrap();
                navigated = true;
            }
            navigated
        });
        assert!(!connection.frames.borrow().as_ref().unwrap().remote_mouse);
        let mut byte = [0; 1];
        assert_eq!(
            peer.read(&mut byte).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert_eq!(*connection.status.borrow(), Status::Connected);
        connection.input(Input::Bytes(vec![0x7f])).unwrap();
        peer.read_exact(&mut byte).unwrap();
        assert_eq!(byte, [0x08]);
        connection.cancel();
        wait(|| *connection.status.borrow() == Status::Closed(None));

        let connection = spawn(settings);
        wait(|| *connection.status.borrow() == Status::Connected);
        drop(peer);
        wait(|| matches!(&*connection.status.borrow(), Status::Failed(_)));
    }

    // The measured process default is a OnceLock. Run this fixture in an
    // isolated test process instead of changing unrelated unit-test defaults.
    #[cfg(target_os = "linux")]
    const GEOMETRY_CHILD_ARGS: [&str; 4] = [
        "--exact",
        "serial::tests::measured_virtual_serial_geometry_child",
        "--ignored",
        "--nocapture",
    ];
    #[cfg(target_os = "linux")]
    #[test]
    fn measured_virtual_serial_geometry_worker() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(GEOMETRY_CHILD_ARGS)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "geometry child failed: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("test result: ok. 1 passed"));
    }
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "isolated measured child; Linux virtual serial PTY and controlled in-memory worker only"]
    fn measured_virtual_serial_geometry_child() {
        use crate::live_display::Error;
        use serialport::{SerialPort, TTYPort};
        use std::sync::mpsc as sync_mpsc;
        use terminal_runtime::{
            GeometryRequest,
            display::{CellGeometry, CursorMode, DisplayConfig, Scheme, install_process_display},
        };
        if !std::env::args_os()
            .skip(1)
            .eq(GEOMETRY_CHILD_ARGS.iter().map(std::ffi::OsStr::new))
        {
            return;
        }
        install_process_display(
            DisplayConfig::new(12, CursorMode::Block, Scheme::Native)
                .unwrap()
                .with_measured_geometry(CellGeometry::new(7.5, 18.25).unwrap()),
        )
        .unwrap();
        let old = Viewport::new(12, 4);
        let new = Viewport::new(9, 3);
        let geometry = CellGeometry::new(9.5, 24.25).unwrap();
        let request = |frame: &Frame| {
            GeometryRequest::new(frame.display_revision, old, 16, geometry, 90.0, 73.0).unwrap()
        };
        let wait = |condition: &mut dyn FnMut() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !condition() {
                assert!(
                    Instant::now() < deadline,
                    "serial measured fixture timed out"
                );
                thread::sleep(Duration::from_millis(5));
            }
        };

        // Same production open + worker pump as the existing virtual serial
        // fixture. Enumeration only is bypassed for the uniquely created PTY.
        let (mut peer, slave) = TTYPort::pair().unwrap();
        let name = slave.name().unwrap();
        drop(slave);
        peer.set_timeout(Duration::from_millis(200)).unwrap();
        let config = SerialConfig {
            port: name,
            ..SerialConfig::default()
        };
        let mut connection =
            Connection::spawn_serial(old, move |worker| worker.open_and_pump(config)).unwrap();
        wait(&mut || *connection.status.borrow() == Status::Connected);
        peer.write_all("\x1b[6n\r\nold\r\nA甲e\u{301}ZWXYZ\r\nlast\x1b[?1000h".as_bytes())
            .unwrap();
        wait(&mut || {
            connection.frames.borrow().as_ref().is_some_and(|frame| {
                frame
                    .rows
                    .iter()
                    .flatten()
                    .any(|run| run.text.contains("last"))
            })
        });
        let before = connection.frames.borrow().as_ref().unwrap().clone();
        assert_eq!(before.display.font_size(), 12);
        assert!(!before.remote_mouse);
        let req = request(&before);
        assert_eq!(req.viewport(), new);
        let mut task = connection.request_geometry(7, req).unwrap();
        let mut receipt = None;
        let mut visible = None;
        wait(&mut || {
            if visible.is_none() {
                connection.resize(old);
            }
            if let Some(frame) = connection.take_update().1
                && frame.display_revision == before.display_revision + 1
                && frame.grid_dimensions() == (9, 3)
            {
                visible = Some(frame);
            }
            if receipt.is_none() {
                receipt = task.poll().map(Result::unwrap);
            }
            receipt.is_some() && visible.is_some()
        });
        let receipt = receipt.unwrap();
        let after = visible.unwrap();
        assert_eq!(receipt.generation, 7);
        assert_eq!(receipt.revision, before.display_revision + 1);
        assert_eq!(receipt.viewport, new);
        assert_eq!(receipt.geometry, geometry);
        assert_eq!(receipt.font_size, 16);
        assert_eq!(after.display_revision, receipt.revision);
        assert_eq!(after.display.measured_geometry(), Some(geometry));
        assert_eq!(after.display.font_size(), 16);
        assert_ne!(after.grid_stamp(), before.grid_stamp());
        assert!(!after.remote_mouse);
        let clusters = after
            .rows
            .iter()
            .enumerate()
            .flat_map(|(row, runs)| after.render_clusters(row, runs).unwrap())
            .collect::<Vec<_>>();
        assert!(clusters.iter().any(|c| c.text == "甲" && c.columns == 2));
        assert!(
            clusters
                .iter()
                .any(|c| c.text == "e\u{301}" && c.columns == 1)
        );
        assert!(matches!(
            connection.request_geometry(7, req),
            Err(Error::Stale)
        ));
        let mut byte = [0u8; 1];
        assert_eq!(
            peer.read(&mut byte).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        connection.resize(old);
        wait(&mut || {
            let _ = connection.take_update();
            connection
                .frames
                .borrow()
                .as_ref()
                .is_some_and(|f| f.grid_dimensions() == (12, 4))
        });
        assert_eq!(
            connection
                .frames
                .borrow()
                .as_ref()
                .unwrap()
                .display
                .font_size(),
            16
        );
        assert_eq!(
            connection
                .frames
                .borrow()
                .as_ref()
                .unwrap()
                .display_revision,
            receipt.revision
        );
        assert_eq!(
            peer.read(&mut byte).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        connection.cancel();
        wait(&mut || *connection.status.borrow() == Status::Closed(None));
        assert!(matches!(
            connection.request_geometry(7, req),
            Err(Error::Closed)
        ));

        // Deterministic cancellation and stop at a real serial pump's
        // pre-admission read boundary. No fake wire, frame or receipt success.
        struct GatedPort {
            reached: sync_mpsc::Sender<()>,
            resume: sync_mpsc::Receiver<()>,
            bytes: sync_mpsc::Sender<Vec<u8>>,
        }
        impl Read for GatedPort {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                self.reached
                    .send(())
                    .map_err(|_| io::ErrorKind::BrokenPipe)?;
                self.resume
                    .recv_timeout(Duration::from_secs(5))
                    .map_err(|_| io::ErrorKind::BrokenPipe)?;
                Err(io::ErrorKind::TimedOut.into())
            }
        }
        impl Write for GatedPort {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.bytes
                    .send(bytes.to_vec())
                    .map_err(|_| io::ErrorKind::BrokenPipe)?;
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                panic!("no serial flush")
            }
        }
        let (reached, entered) = sync_mpsc::channel();
        let (release, resume) = sync_mpsc::channel();
        let (wire, bytes) = sync_mpsc::channel();
        let mut gated = Connection::spawn_serial(old, move |worker| {
            let mut terminal = Terminal::new(*worker.sizes.borrow_and_update());
            worker.status.send_replace(Status::Connected);
            worker.publish_frame(&terminal);
            let mut port = GatedPort {
                reached,
                resume,
                bytes: wire,
            };
            let result = worker.pump(&mut port, &mut terminal, SerialBackspace::Delete);
            worker.publish_frame(&terminal);
            result
        })
        .unwrap();
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        let original = gated.frames.borrow().as_ref().unwrap().clone();
        let req = request(&original);
        let task = gated.request_geometry(9, req).unwrap();
        // Worker cannot claim until the controlled read resumes.
        drop(task);
        release.send(()).unwrap();
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        let _ = gated.take_update();
        let same = gated.frames.borrow().as_ref().unwrap().clone();
        assert_eq!(same.display_revision, original.display_revision);
        assert_eq!(same.grid_dimensions(), original.grid_dimensions());
        assert_eq!(same.grid_stamp(), original.grid_stamp());
        assert!(bytes.try_recv().is_err());
        let mut task = gated.request_geometry(9, req).unwrap();
        gated.cancel();
        release.send(()).unwrap();
        let mut outcome = None;
        wait(&mut || {
            if outcome.is_none() {
                outcome = task.poll();
            }
            outcome.is_some() && *gated.status.borrow() == Status::Closed(None)
        });
        assert!(matches!(outcome, Some(Err(Error::Closed))));
        let final_frame = gated.frames.borrow().as_ref().unwrap().clone();
        assert_eq!(final_frame.display_revision, original.display_revision);
        assert_eq!(final_frame.grid_dimensions(), original.grid_dimensions());
        assert_eq!(final_frame.grid_stamp(), original.grid_stamp());
        assert!(bytes.try_recv().is_err());
    }
}
