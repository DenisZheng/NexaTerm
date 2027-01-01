//! Experimental direct plaintext Telnet transport. It has no SSH identity,
//! authentication material, SFTP/exec lanes, saved profile or automatic retry.
//! The owner must review this exact endpoint/modes and a real viewport first.
use crate::{
    Connection, Input, PasteError, RemoteDirectories, Status,
    proxy::ProxyEndpoint,
    telnet_protocol::{BackspaceMode, EnterMode, Parser, encode_user_input, escape_terminal_reply},
    terminal_local::Request as LocalTerminalRequest,
};
use std::{
    io,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};
use terminal_runtime::{Frame, Terminal, Viewport};
use tokio::{
    io::{AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpStream, lookup_host},
    sync::{mpsc, oneshot, watch},
    time::{MissedTickBehavior, interval, timeout},
};

const CONNECT_LIMIT: Duration = Duration::from_secs(10);
const WRITE_LIMIT: Duration = Duration::from_secs(5);
const FRAME_TICK: Duration = Duration::from_millis(16);
const MAX_REPLY_WIRE: usize = 512 * 1024;
const WRITE_UNKNOWN: &str = "Telnet 写入失败/超时/取消；本次可能已部分发送，会话已停止，不重试。";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReviewError {
    InvalidEndpoint,
    PlaintextNotAcknowledged,
}
#[derive(Clone, Eq, PartialEq)]
pub struct Config {
    host: String,
    port: u16,
    enter: EnterMode,
    backspace: BackspaceMode,
}
impl Config {
    pub fn new(
        host: &str,
        port: u16,
        enter: EnterMode,
        backspace: BackspaceMode,
    ) -> Result<Self, ReviewError> {
        // Reuse the strict locked proxy endpoint grammar, not permissive URI
        // parsing, ad-hoc whitespace trimming, shell or address concatenation.
        ProxyEndpoint::new(host, port).map_err(|_| ReviewError::InvalidEndpoint)?;
        let unbracketed = host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(host);
        let canonical = unbracketed
            .parse::<IpAddr>()
            .map_or_else(|_| host.to_owned(), |ip| ip.to_string());
        Ok(Self {
            host: canonical,
            port,
            enter,
            backspace,
        })
    }
    pub fn host(&self) -> &str {
        &self.host
    }
    pub fn port(&self) -> u16 {
        self.port
    }
    pub fn enter(&self) -> EnterMode {
        self.enter
    }
    pub fn backspace(&self) -> BackspaceMode {
        self.backspace
    }
    pub fn authority(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
    /// Only the caller (future GUI owner) can establish that this viewport is
    /// actually measured and the plaintext/no-identity review was explicit.
    /// No default viewport or implicit transport selection is performed here.
    pub fn review(
        self,
        viewport: Viewport,
        plaintext_acknowledged: bool,
    ) -> Result<Reviewed, ReviewError> {
        if !plaintext_acknowledged {
            return Err(ReviewError::PlaintextNotAcknowledged);
        }
        Ok(Reviewed {
            config: self,
            viewport,
        })
    }
}
/// Move-only reviewed exact configuration and initial measured viewport.
pub struct Reviewed {
    config: Config,
    viewport: Viewport,
}
impl Reviewed {
    pub fn config(&self) -> &Config {
        &self.config
    }
    pub fn viewport(&self) -> Viewport {
        self.viewport
    }
}
struct Worker {
    input: mpsc::Receiver<Input>,
    history: mpsc::Receiver<LocalTerminalRequest>,
    display: mpsc::Receiver<crate::live_display::Request>,
    sizes: watch::Receiver<Viewport>,
    frames: watch::Sender<Option<Arc<Frame>>>,
    status: watch::Sender<Status>,
    notices: watch::Sender<Option<PasteError>>,
    cancelled: oneshot::Receiver<()>,
    output_log: crate::session_log::router::Router,
}
impl Connection {
    /// Consume one explicitly reviewed plaintext Telnet ticket. No credentials,
    /// SSH fingerprint, jump/proxy, SFTP, exec, automatic fallback or reconnect.
    pub fn start_telnet(reviewed: Reviewed) -> io::Result<Self> {
        let (input, keys) = mpsc::channel(64);
        let (history, history_requests) = mpsc::channel(1);
        let (display_requests, display_worker) = mpsc::channel(1);
        let (sizes, size) = watch::channel(reviewed.viewport);
        let (frames_tx, frames) = watch::channel(None);
        let (status_tx, status) = watch::channel(Status::Connecting);
        let (notices_tx, notices) = watch::channel(None);
        let (_, cwd) = watch::channel(RemoteDirectories::default());
        let (cancel, cancelled) = oneshot::channel();
        let output_log = crate::session_log::router::Router::default();
        let worker_output = output_log.clone();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        thread::Builder::new()
            .name("nexaterm-telnet".into())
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
                    cancelled,
                    output_log: worker_output,
                };
                let outcome = runtime.block_on(worker.run(reviewed));
                // DNS resolution can use OS blocking work. Await teardown on this
                // isolated thread; the GUI does not block or reuse this transport.
                drop(runtime);
                drop(capture_scope);
                worker.status.send_replace(outcome);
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
            require_connected_input: true,
            x11_revocation: None,
            output_log,
        })
    }
}

async fn connect_once(
    config: &Config,
    cancelled: &mut oneshot::Receiver<()>,
) -> Result<Option<TcpStream>, &'static str> {
    let connect = async {
        let address = match config.host.parse::<IpAddr>() {
            Ok(ip) => SocketAddr::new(ip, config.port),
            Err(_) => lookup_host((config.host.as_str(), config.port))
                .await
                .map_err(|_| "Telnet 主机解析失败。")?
                .next()
                .ok_or("Telnet 主机解析没有可用地址。")?,
        };
        // One approved host lookup, one selected address, one TCP attempt.
        // Do not use the tuple connect fallback across resolved addresses.
        TcpStream::connect(address)
            .await
            .map_err(|_| "Telnet 连接失败。")
    };
    tokio::select! {
        biased;
        _ = cancelled => Ok(None),
        result = timeout(CONNECT_LIMIT,connect) => result.map_err(|_| "Telnet 连接超时。")?.map(Some),
    }
}
async fn write_wire<W: AsyncWrite + Unpin>(
    socket: &mut W,
    bytes: &[u8],
    cancelled: &mut oneshot::Receiver<()>,
    limit: Duration,
) -> Result<(), &'static str> {
    if bytes.is_empty() {
        return Ok(());
    }
    // Cancellation/error/timeout can interrupt write_all after a prefix. Never
    // replay bytes, do not claim they were all or none received by a peer.
    tokio::select! {
        biased;
        _ = cancelled => Err(WRITE_UNKNOWN),
        result = timeout(limit,socket.write_all(bytes)) => match result {
            Ok(Ok(()))=>Ok(()),
            _=>Err(WRITE_UNKNOWN),
        }
    }
}
fn append_replies(wire: &mut Vec<u8>, replies: Vec<String>) -> Result<(), &'static str> {
    for reply in replies {
        let escaped =
            escape_terminal_reply(reply.as_bytes()).map_err(|_| "Telnet 终端回复超过上限。")?;
        if escaped.len() > MAX_REPLY_WIRE.saturating_sub(wire.len()) {
            return Err("Telnet 终端回复超过上限。");
        }
        wire.extend(escaped);
    }
    Ok(())
}
impl Worker {
    async fn run(&mut self, reviewed: Reviewed) -> Status {
        let config = reviewed.config;
        let mut socket = match connect_once(&config, &mut self.cancelled).await {
            Ok(Some(s)) => s,
            Ok(None) => return Status::Closed(None),
            Err(e) => return Status::Failed(e.into()),
        };
        // Cancel may have reached the channel at the same instant as connect.
        if !matches!(
            self.cancelled.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ) {
            return Status::Closed(None);
        }
        let size = *self.sizes.borrow_and_update();
        let mut terminal = Terminal::new(size);
        let mut parser = Parser::new(size);
        self.frames.send_replace(Some(Arc::new(terminal.frame())));
        self.status.send_replace(Status::Connected);
        let result = self
            .pump(&mut socket, &config, &mut parser, &mut terminal)
            .await;
        // Retire admission before publishing final frame/status: even if the
        // UI has not yet observed closure, no new input may enter this lane.
        self.input.close();
        self.history.close();
        parser.retire();
        drop(socket);
        // VTE 0.15.0 sync timeout is 150 ms. A closed generation has no
        // more updates to wait for; flush pending final text, discarding any
        // protocol replies now that the socket is retired.
        let _ = terminal.finish_expired_sync(Instant::now() + Duration::from_secs(1));
        self.frames.send_replace(Some(Arc::new(terminal.frame())));
        match result {
            Ok(()) => Status::Closed(None), // Telnet has no remote exit code.
            Err(e) => Status::Failed(e.into()),
        }
    }
    async fn pump(
        &mut self,
        socket: &mut TcpStream,
        config: &Config,
        parser: &mut Parser,
        terminal: &mut Terminal,
    ) -> Result<(), &'static str> {
        enum Event {
            Read(io::Result<usize>),
            Input(Option<Input>),
            Resize(Result<(), watch::error::RecvError>),
            History(Option<LocalTerminalRequest>),
            Display(Option<crate::live_display::Request>),
            Tick,
        }
        let mut buffer = [0u8; 8192];
        let mut tick = interval(FRAME_TICK);
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut dirty = false;
        loop {
            // Cancel wins over other ready work; the other lanes are selected
            // fairly so continuous remote output cannot starve local controls.
            let event = tokio::select! {
                biased;
                _ = &mut self.cancelled => return Ok(()),
                event = async {
                    tokio::select! {
                        read=socket.read(&mut buffer) => Event::Read(read),
                        input=self.input.recv()=>Event::Input(input),
                        size=self.sizes.changed()=>Event::Resize(size),
                        history=self.history.recv(), if !terminal.synchronizing()=>Event::History(history),
                        display=self.display.recv(), if !terminal.synchronizing()=>Event::Display(display),
                        _=tick.tick()=>Event::Tick,
                    }
                }=>event,
            };
            let mut wire = Vec::new();
            match event {
                Event::Read(Ok(0)) => return Ok(()),
                Event::Read(Err(_)) => return Err("Telnet 读取失败，会话已停止。"),
                Event::Read(Ok(n)) => {
                    if self.sizes.has_changed().unwrap_or(false) {
                        let size = *self.sizes.borrow_and_update();
                        if size != terminal.viewport() {
                            terminal.resize(size);
                            if let Some(naws) = parser.resize(size) {
                                wire = naws;
                            }
                            dirty = true;
                        }
                    }
                    let data = parser
                        .feed(&buffer[..n])
                        .map_err(|_| "Telnet 协商超过协议上限，会话已停止。")?;
                    wire.extend(data.replies);
                    if !data.terminal.is_empty() {
                        self.output_log.emit(&data.terminal);
                        append_replies(&mut wire, terminal.feed(&data.terminal))?;
                        dirty = true;
                    }
                }
                Event::Input(None)
                | Event::Resize(Err(_))
                | Event::History(None)
                | Event::Display(None) => return Ok(()),
                Event::Input(Some(input)) => {
                    if *self.status.borrow() != Status::Connected
                        || !matches!(
                            self.cancelled.try_recv(),
                            Err(oneshot::error::TryRecvError::Empty)
                        )
                    {
                        return Ok(());
                    }
                    let user_data =
                        matches!(&input, Input::Bytes(_) | Input::Text(_) | Input::Paste(_));
                    let viewport = crate::input_viewport(terminal, &self.sizes);
                    match input.apply(terminal, viewport) {
                        Ok((bytes, redraw)) => {
                            dirty |= redraw;
                            let encoded = if user_data {
                                encode_user_input(&bytes, config.enter, config.backspace)
                            } else {
                                escape_terminal_reply(&bytes)
                            };
                            match encoded {
                                Ok(bytes) => wire = bytes,
                                Err(_) => {
                                    self.notices.send_replace(Some(PasteError::TooLarge));
                                }
                            }
                        }
                        Err(error) => {
                            self.notices.send_replace(Some(error));
                        }
                    }
                }
                Event::Resize(Ok(())) => {
                    let size = *self.sizes.borrow_and_update();
                    if size != terminal.viewport() {
                        terminal.resize(size);
                        if let Some(naws) = parser.resize(size) {
                            wire = naws;
                        }
                        dirty = true;
                    }
                }
                Event::History(Some(request)) => {
                    if request.apply(terminal, &self.sizes, &self.frames, false) {
                        dirty = false;
                    }
                }
                Event::Display(Some(request @ crate::live_display::Request::Visual(_))) => {
                    if request.apply(terminal, &self.frames) {
                        dirty = false;
                    }
                }
                Event::Display(Some(crate::live_display::Request::Geometry(job))) => {
                    if !matches!(
                        self.cancelled.try_recv(),
                        Err(oneshot::error::TryRecvError::Empty)
                    ) {
                        return Ok(());
                    }
                    if !self.input.is_empty() {
                        job.reject(crate::live_display::Error::Busy);
                    } else if let Some(admitted) = job.admit(terminal, &self.sizes) {
                        if admitted.dimensions_changed()
                            && let Some(naws) = parser.resize(admitted.viewport())
                        {
                            // NAWS only when negotiated. A partial/failed wire
                            // write retires the session, never publishes success.
                            write_wire(socket, &naws, &mut self.cancelled, WRITE_LIMIT).await?;
                        }
                        if !matches!(
                            self.cancelled.try_recv(),
                            Err(oneshot::error::TryRecvError::Empty)
                        ) || !admitted.publish_after_resize(&self.frames, false)
                        {
                            return Ok(());
                        }
                        dirty = false;
                    }
                }
                Event::Tick => {
                    append_replies(&mut wire, terminal.finish_expired_sync(Instant::now()))?;
                    if dirty && !terminal.synchronizing() {
                        self.frames.send_replace(Some(Arc::new(terminal.frame())));
                        dirty = false;
                    }
                }
            }
            write_wire(socket, &wire, &mut self.cancelled, WRITE_LIMIT).await?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SendError;
    use tokio::{io::duplex, net::TcpListener, time::sleep};

    fn config(port: u16) -> Config {
        Config::new("127.0.0.1", port, EnterMode::CrLf, BackspaceMode::CtrlH).unwrap()
    }
    async fn wait_until(mut check: impl FnMut() -> bool) {
        timeout(Duration::from_secs(3), async {
            while !check() {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("bounded fixture");
    }
    fn contains_frame(c: &Connection, text: &str) -> bool {
        c.frames.borrow().as_ref().is_some_and(|f| {
            f.rows.iter().any(|r| {
                r.iter()
                    .map(|run| run.text.as_str())
                    .collect::<String>()
                    .contains(text)
            })
        })
    }

    #[test]
    fn explicit_review_and_strict_endpoint() {
        for invalid in [
            "",
            " localhost",
            "host\r\n",
            "http://host",
            "user@host",
            "host:23",
            "127.1",
            "a..b",
            "[::1",
            "::1%eth0",
        ] {
            assert!(Config::new(invalid, 23, EnterMode::Lf, BackspaceMode::Del).is_err());
        }
        assert!(Config::new("127.0.0.1", 0, EnterMode::Lf, BackspaceMode::Del).is_err());
        let v = Viewport::new(255, 999);
        assert!(matches!(
            config(23).review(v, false),
            Err(ReviewError::PlaintextNotAcknowledged)
        ));
        let ipv6 = Config::new("[::1]", 23, EnterMode::Lf, BackspaceMode::Del).unwrap();
        assert_eq!(ipv6.host(), "::1");
        assert_eq!(ipv6.authority(), "[::1]:23");
        let r = config(23).review(v, true).unwrap();
        assert_eq!(r.viewport(), Viewport::new(255, 150));
        assert_eq!(r.config().backspace(), BackspaceMode::CtrlH);
    }

    #[tokio::test]
    async fn reviewed_loopback_negotiation_io_resize_history_and_final_frame() {
        timeout(Duration::from_secs(10), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut c = Connection::start_telnet(
                config(listener.local_addr().unwrap().port())
                    .review(Viewport::new(80, 24), true)
                    .unwrap(),
            )
            .unwrap();
            let (mut peer, _) = listener.accept().await.unwrap();
            wait_until(|| *c.status.borrow() == Status::Connected).await;
            assert!(c.files.is_none() && c.exec.is_none() && c.shell_ready.is_none());
            assert!(c.reported_directories().initial.is_none());
            c.resize(Viewport::new(255, 200));
            wait_until(|| {
                c.frames
                    .borrow()
                    .as_ref()
                    .is_some_and(|f| f.rows.len() == 150)
            })
            .await;
            let mut one = [0u8; 1];
            assert!(
                timeout(Duration::from_millis(60), peer.read(&mut one))
                    .await
                    .is_err()
            );
            for b in [255, 253, 31] {
                peer.write_all(&[b]).await.unwrap();
            }
            let mut initial = [0u8; 13];
            peer.read_exact(&mut initial).await.unwrap();
            assert_eq!(
                initial,
                [255, 251, 31, 255, 250, 31, 0, 255, 255, 0, 150, 255, 240]
            );
            peer.write_all(&[255, 251, 1, 255, 251, 39]).await.unwrap();
            let mut negotiated = [0u8; 6];
            peer.read_exact(&mut negotiated).await.unwrap();
            assert_eq!(negotiated, [255, 253, 1, 255, 254, 39]);
            // Search scans recent rows first with a wall-clock budget. Keep the
            // fixture match in the newest rows; the preceding large NAWS
            // negotiation is still exercised without relying on scan speed.
            peer.write_all(b"\x1b[149;1HREADY\r\n\x1b[H\x1b[6n")
                .await
                .unwrap();
            let mut reply = [0u8; 6];
            peer.read_exact(&mut reply).await.unwrap();
            assert_eq!(&reply, b"\x1b[1;1R");
            wait_until(|| contains_frame(&c, "READY")).await;
            let history = timeout(Duration::from_secs(2), c.request_history().unwrap())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(history.as_str().contains("READY"));
            // The peer is now idle. Wait until the final frame stamp is
            // stable, then demand a complete plan on that same exact grid.
            // Under parallel test load the cooperative time budget can
            // expire even on this fixed grid; retry only that typed outcome,
            // within the original two-second search deadline.
            use terminal_runtime::search::{Completeness, PartialReason, SearchQuery};
            let plan = timeout(Duration::from_secs(2), async {
                let mut stamp = c.frames.borrow().as_ref().unwrap().grid_stamp().unwrap();
                loop {
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    let current = c.frames.borrow().as_ref().unwrap().grid_stamp().unwrap();
                    if current == stamp {
                        break;
                    }
                    stamp = current;
                }
                let query = SearchQuery::new("READY", true).unwrap();
                loop {
                    assert_eq!(
                        c.frames.borrow().as_ref().unwrap().grid_stamp(),
                        Some(stamp)
                    );
                    let mut search = c.request_search(1, stamp, query.clone()).unwrap();
                    let result = loop {
                        if let Some(result) = search.poll() {
                            break result.unwrap();
                        }
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    };
                    match result.completeness() {
                        Completeness::Complete => break result,
                        Completeness::Partial(PartialReason::Time) => {}
                        other => panic!("fixed Telnet search unexpectedly incomplete: {other:?}"),
                    }
                }
            })
            .await
            .expect("complete same-grid Telnet search timed out");
            assert_eq!(
                plan.count(),
                1,
                "search completeness: {:?}",
                plan.completeness()
            );
            let before = c.frames.borrow().as_ref().unwrap().clone();
            let visual = crate::live_display::fixture_visual(&before);
            let mut display = crate::live_display::request(
                c.display_requests.as_ref().unwrap(),
                1,
                before.display_revision,
                visual,
            )
            .unwrap();
            let receipt = timeout(Duration::from_secs(2), async {
                loop {
                    if let Some(result) = display.poll() {
                        break result.unwrap();
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(receipt.generation, 1);
            assert_eq!(receipt.revision, before.display_revision + 1);
            assert_eq!(receipt.visual, visual);
            let after = c.frames.borrow().as_ref().unwrap().clone();
            crate::live_display::assert_fixture_visual(&before, &after, visual);
            let mut navigation = c.request_search_navigation(1, plan, 0).unwrap();
            timeout(Duration::from_secs(2), async {
                loop {
                    if let Some(result) = navigation.poll() {
                        break result.unwrap();
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            assert!(
                timeout(Duration::from_millis(60), peer.read(&mut one))
                    .await
                    .is_err()
            );
            c.input(Input::Bytes(vec![b'x', b'\r', b'\n', 0x7f, 255]))
                .unwrap();
            let mut key = [0u8; 6];
            peer.read_exact(&mut key).await.unwrap();
            assert_eq!(key, [b'x', b'\r', b'\n', 8, 255, 255]);
            c.input(Input::Cursor(b'A')).unwrap();
            let mut esc = [0u8; 3];
            peer.read_exact(&mut esc).await.unwrap();
            assert_eq!(&esc, b"\x1b[A");
            c.resize(Viewport::new(100, 50));
            let mut resized = [0u8; 9];
            peer.read_exact(&mut resized).await.unwrap();
            assert_eq!(resized, [255, 250, 31, 0, 100, 0, 50, 255, 240]);
            peer.write_all(&[255, 254, 31]).await.unwrap();
            let mut disabled = [0u8; 3];
            peer.read_exact(&mut disabled).await.unwrap();
            assert_eq!(disabled, [255, 252, 31]);
            c.resize(Viewport::new(101, 51));
            wait_until(|| {
                c.frames
                    .borrow()
                    .as_ref()
                    .is_some_and(|f| f.rows.len() == 51)
            })
            .await;
            assert!(
                timeout(Duration::from_millis(60), peer.read(&mut one))
                    .await
                    .is_err()
            );
            peer.write_all(b"\x1b[H\x1b[?2026hFINAL").await.unwrap();
            peer.shutdown().await.unwrap();
            wait_until(|| *c.status.borrow() == Status::Closed(None)).await;
            let (status, frame) = c.take_update();
            assert_eq!(status, Some(Status::Closed(None)));
            assert!(frame.unwrap().rows.iter().any(|r| {
                r.iter()
                    .map(|run| run.text.as_str())
                    .collect::<String>()
                    .contains("FINAL")
            }));
            assert_eq!(
                c.input(Input::Bytes(b"no replay".to_vec())),
                Err(SendError::Closed)
            );
            assert!(
                timeout(Duration::from_millis(60), listener.accept())
                    .await
                    .is_err()
            );
        })
        .await
        .expect("bounded loopback");
    }

    #[tokio::test]
    async fn pre_cancel_zero_socket_and_connected_cancel_retires_only_this_socket() {
        timeout(Duration::from_secs(6), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let cfg = config(listener.local_addr().unwrap().port());
            let (cancel, mut cancelled) = oneshot::channel();
            cancel.send(()).unwrap();
            assert!(connect_once(&cfg, &mut cancelled).await.unwrap().is_none());
            assert!(
                timeout(Duration::from_millis(60), listener.accept())
                    .await
                    .is_err()
            );
            let mut c =
                Connection::start_telnet(cfg.review(Viewport::new(80, 24), true).unwrap()).unwrap();
            let (mut peer, _) = listener.accept().await.unwrap();
            wait_until(|| *c.status.borrow() == Status::Connected).await;
            c.cancel();
            assert_eq!(
                c.input(Input::Bytes(b"cancelled".to_vec())),
                Err(SendError::Closed)
            );
            let mut byte = [0u8; 1];
            assert_eq!(peer.read(&mut byte).await.unwrap(), 0);
            wait_until(|| *c.status.borrow() == Status::Closed(None)).await;
            assert!(
                timeout(Duration::from_millis(60), listener.accept())
                    .await
                    .is_err()
            );
        })
        .await
        .expect("bounded cancellation fixture");
    }

    #[tokio::test]
    async fn telnet_loopback_log_decoded_receive_only_and_eof_receipt() {
        use crate::{
            PaneSession, PaneStatus,
            session_log::{DEFAULT_LOG_BYTES, PreparedDestination, State},
        };
        timeout(Duration::from_secs(12), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut pane =
                PaneSession::new_parked_telnet(config(listener.local_addr().unwrap().port()));
            assert!(pane.bind_output_log_pane(1013));
            let size = Viewport::new(80, 24);
            assert!(pane.admit_telnet(
                pane.generation(),
                pane.pending_telnet_review().unwrap(),
                Some(size),
                true
            ));
            let (mut peer, _) = listener.accept().await.unwrap();
            async fn wait_pane(
                p: &mut PaneSession,
                size: Viewport,
                check: impl Fn(&PaneSession) -> bool,
            ) {
                timeout(Duration::from_secs(4), async {
                    while !check(p) {
                        p.poll(Some(size));
                        sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .expect("bounded Telnet log fixture");
            }
            fn has(p: &PaneSession, marker: &str) -> bool {
                p.frame().rows.iter().any(|r| {
                    r.iter()
                        .map(|run| run.text.as_str())
                        .collect::<String>()
                        .contains(marker)
                })
            }
            wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Connected).await;
            peer.write_all(b"BEFORE_TELNET\r\n").await.unwrap();
            wait_pane(&mut pane, size, |p| has(p, "BEFORE_TELNET")).await;
            let tmp = tempfile::tempdir().unwrap();
            #[cfg(unix)]
            let root = tmp.path().canonicalize().unwrap();
            #[cfg(not(unix))]
            let root = tmp.path().to_path_buf();
            let owner = pane.output_log_owner().unwrap();
            let first = root.join("telnet-first.log");
            let review = PreparedDestination::prepare(first.clone())
                .unwrap()
                .review(owner, true, DEFAULT_LOG_BYTES)
                .unwrap();
            let ticket = pane.start_output_log(review).unwrap();
            wait_pane(&mut pane, size, |p| {
                p.output_log_status()
                    .is_some_and(|s| s.state == State::Recording)
            })
            .await;
            assert!(pane.input(Input::Bytes(b"OUTBOUND_TELNET".to_vec())));
            let mut user = [0u8; 15];
            peer.read_exact(&mut user).await.unwrap();
            assert_eq!(&user, b"OUTBOUND_TELNET");
            // The explicit plaintext Telnet fixture negotiates options and
            // subnegotiation; none of that protocol syntax is terminal data.
            for byte in [
                255, 251, 1, 255, 251, 39, 255, 250, 39, b'N', b'O', b'T', 255, 240,
            ] {
                peer.write_all(&[byte]).await.unwrap();
            }
            let mut negotiation = [0u8; 6];
            peer.read_exact(&mut negotiation).await.unwrap();
            assert_eq!(negotiation, [255, 253, 1, 255, 254, 39]);
            let during = b"DURING_TELNET\r\n\x1b[H\x1b[6n";
            peer.write_all(during).await.unwrap();
            let mut response = [0u8; 6];
            peer.read_exact(&mut response).await.unwrap();
            assert_eq!(&response, b"\x1b[1;1R");
            wait_pane(&mut pane, size, |p| has(p, "DURING_TELNET")).await;
            pane.stop_output_log(ticket).unwrap();
            wait_pane(&mut pane, size, |p| {
                p.output_log_status().is_some_and(|s| !s.state.active())
            })
            .await;
            let status = pane.output_log_status().unwrap();
            assert_eq!(
                (status.ticket, status.state, status.bytes_written),
                (ticket, State::Stopped, during.len() as u64)
            );
            peer.write_all(b"\x1b[10;1HAFTER_TELNET").await.unwrap();
            wait_pane(&mut pane, size, |p| has(p, "AFTER_TELNET")).await;
            assert_eq!(std::fs::read(&first).unwrap(), during);
            pane.clear_output_log(ticket).unwrap();
            let second = root.join("telnet-eof.log");
            let review = PreparedDestination::prepare(second.clone())
                .unwrap()
                .review(owner, true, DEFAULT_LOG_BYTES)
                .unwrap();
            let ticket = pane.start_output_log(review).unwrap();
            wait_pane(&mut pane, size, |p| {
                p.output_log_status()
                    .is_some_and(|s| s.state == State::Recording)
            })
            .await;
            let closing = b"\x1b[12;1HCLOSE_TELNET";
            peer.write_all(closing).await.unwrap();
            wait_pane(&mut pane, size, |p| has(p, "CLOSE_TELNET")).await;
            peer.shutdown().await.unwrap();
            wait_pane(&mut pane, size, |p| {
                p.status() == &PaneStatus::Closed(None)
                    && p.output_log_status().is_some_and(|s| !s.state.active())
            })
            .await;
            let status = pane.output_log_status().unwrap();
            assert_eq!(
                (status.ticket, status.state, status.bytes_written),
                (ticket, State::Stopped, closing.len() as u64)
            );
            assert_eq!(std::fs::read(second).unwrap(), closing);
            pane.clear_output_log(ticket).unwrap();
        })
        .await
        .expect("bounded Telnet output log fixture");
    }

    #[tokio::test]
    async fn partial_write_timeout_and_cancel_are_unknown_and_never_replayed() {
        timeout(Duration::from_secs(3), async {
            let (mut writer, mut reader) = duplex(1);
            let (_cancel, mut cancelled) = oneshot::channel();
            assert_eq!(
                write_wire(
                    &mut writer,
                    b"abc",
                    &mut cancelled,
                    Duration::from_millis(40)
                )
                .await,
                Err(WRITE_UNKNOWN)
            );
            drop(writer);
            let mut got = Vec::new();
            reader.read_to_end(&mut got).await.unwrap();
            assert_eq!(got, b"a");
            let (mut writer, mut reader) = duplex(1);
            let (cancel, mut cancelled) = oneshot::channel();
            let write = tokio::spawn(async move {
                let outcome =
                    write_wire(&mut writer, b"abc", &mut cancelled, Duration::from_secs(1)).await;
                drop(writer);
                outcome
            });
            let mut first = [0u8; 1];
            reader.read_exact(&mut first).await.unwrap();
            cancel.send(()).unwrap();
            assert_eq!(write.await.unwrap(), Err(WRITE_UNKNOWN));
            let mut rest = Vec::new();
            reader.read_to_end(&mut rest).await.unwrap();
            assert_eq!(&first, b"a");
            // One additional byte may fit after the first read before the
            // cancellation poll. Never claim the exact delivered prefix.
            assert!(rest.len() <= 1);
        })
        .await
        .expect("bounded write fixture");
    }
    #[test]
    fn admission_rejects_connecting_and_retired_without_queueing() {
        let (input, mut keys) = mpsc::channel(64);
        let (history, _) = mpsc::channel(1);
        let (sizes, _) = watch::channel(Viewport::new(80, 24));
        let (_frames, frames) = watch::channel(None);
        let (status_tx, status) = watch::channel(Status::Connecting);
        let (_notices, notices) = watch::channel(None);
        let (_cwd, cwd) = watch::channel(RemoteDirectories::default());
        let (cancel, _cancelled) = oneshot::channel();
        let mut c = Connection {
            history,
            input,
            files: None,
            exec: None,
            reviewed_input: None,
            display_requests: None,
            geometry_barrier: Default::default(),
            sizes,
            frames,
            status,
            shell_ready: None,
            notices,
            cwd,
            cancel: Some(cancel),
            require_connected_input: true,
            x11_revocation: None,
            output_log: Default::default(),
        };
        assert_eq!(
            c.input(Input::Bytes(b"not connected".to_vec())),
            Err(SendError::Closed)
        );
        assert!(matches!(
            keys.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        status_tx.send_replace(Status::Connected);
        c.input(Input::Bytes(b"current".to_vec())).unwrap();
        assert_eq!(keys.try_recv().unwrap(), Input::Bytes(b"current".to_vec()));
        c.cancel();
        assert_eq!(
            c.input(Input::Bytes(b"retired".to_vec())),
            Err(SendError::Closed)
        );
        assert!(matches!(
            keys.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }
}
