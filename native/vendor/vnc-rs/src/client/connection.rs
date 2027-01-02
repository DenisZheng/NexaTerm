use futures::TryStreamExt;
use tokio_stream::wrappers::ReceiverStream;

use std::{
    future::Future,
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc,
    },
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{
        mpsc::{channel, error::TryRecvError, Receiver, Sender},
        oneshot, Mutex,
    },
};
use tokio_util::compat::*;
use tracing::*;

use crate::event_memory::{LeasedVncEvent, PixelBudget};
use crate::{codec, PixelFormat, Rect, VncEncoding, VncError, VncEvent, VncLimits, X11Event};
const NETWORK_CHUNK_SIZE: usize = 64 * 1024;

mod output;

#[cfg(not(target_arch = "wasm32"))]
use tokio::spawn;
#[cfg(target_arch = "wasm32")]
use wasm_bindgen_futures::spawn_local as spawn;

use super::messages::{ClientMsg, ServerMsg};
use super::resize::DesktopState;

struct ImageRect {
    rect: Rect,
    encoding: VncEncoding,
}

impl TryFrom<[u8; 12]> for ImageRect {
    type Error = VncError;

    fn try_from(buf: [u8; 12]) -> Result<Self, Self::Error> {
        Ok(Self {
            rect: Rect {
                x: u16::from_be_bytes([buf[0], buf[1]]),
                y: u16::from_be_bytes([buf[2], buf[3]]),
                width: u16::from_be_bytes([buf[4], buf[5]]),
                height: u16::from_be_bytes([buf[6], buf[7]]),
            },
            encoding: VncEncoding::try_from(u32::from_be_bytes([
                buf[8], buf[9], buf[10], buf[11],
            ]))?,
        })
    }
}

impl ImageRect {
    async fn read<S>(reader: &mut S) -> Result<Self, VncError>
    where
        S: AsyncRead + Unpin,
    {
        let mut rect_buf = [0_u8; 12];
        reader.read_exact(&mut rect_buf).await?;
        rect_buf.try_into()
    }
}

/// One-shot, bounded, printable ASCII text explicitly reviewed by the caller.
/// RFB ClientCutText specifies Latin-1; ASCII is identical on this UTF-8
/// encoding path. No local clipboard access or implicit keyboard paste.
/// This type cannot be cloned or printed in diagnostics.
#[cfg(not(target_arch = "wasm32"))]
pub struct ReviewedAsciiText(String);

#[cfg(not(target_arch = "wasm32"))]
impl ReviewedAsciiText {
    pub const MAX_BYTES: usize = 1024;

    /// The caller must present the exact text for review and obtain explicit
    /// consent before constructing this value. It provides data validation,
    /// not a UI consent or session authorization proof.
    pub fn from_reviewed_text(text: String) -> Result<Self, VncError> {
        ensure_limit("strict client text", text.len(), Self::MAX_BYTES)?;
        if text.is_empty() || !text.bytes().all(|b| (b' '..=b'~').contains(&b)) {
            return Err(VncError::General("Invalid strict client text".into()));
        }
        Ok(Self(text))
    }
}

// Distinguish the bounded, explicitly reviewed outbound text from
// generic CopyText. Strict Raw's clipboard byte limit is intentionally zero
// for incoming ServerCutText, and remains zero for ordinary input_message.
#[cfg(not(target_arch = "wasm32"))]
enum StrictRawEvent {
    Ordinary(X11Event),
    ReviewedText(ReviewedAsciiText),
}

/// The framebuffer size is shared between the decoder, which learns of resizes,
/// and the input path, which sizes refresh requests; pack it into one atomic.
fn pack_screen((width, height): (u16, u16)) -> u32 {
    (u32::from(width) << 16) | u32::from(height)
}

fn unpack_screen(packed: u32) -> (u16, u16) {
    ((packed >> 16) as u16, packed as u16)
}

#[derive(Default)]
struct ContinuousUpdates {
    supported: AtomicBool,
    enabled: AtomicBool,
}

// NexaTerm experimental post-auth handoff: keep the legacy connector unchanged.
#[cfg(not(target_arch = "wasm32"))]
const STRICT_RAW_MAX_WIDTH: u16 = 2048;
#[cfg(not(target_arch = "wasm32"))]
const STRICT_RAW_MAX_HEIGHT: u16 = 1200;
#[cfg(not(target_arch = "wasm32"))]
const STRICT_RAW_MAX_PIXELS: usize = 2048 * 1200;
#[cfg(not(target_arch = "wasm32"))]
const STRICT_RAW_MAX_BYTES: usize = STRICT_RAW_MAX_PIXELS * 4;

// Only the opt-in native strict Raw path owns join handles. Ordinary
// connectors and wasm keep their original detached task behavior.
#[cfg(not(target_arch = "wasm32"))]
struct StrictRawTasks {
    decoder: tokio::task::JoinHandle<()>,
    network: tokio::task::JoinHandle<()>,
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for StrictRawTasks {
    fn drop(&mut self) {
        // Cancelled/expired join must not silently detach active workers.
        // Abort alone does NOT establish that both workers have joined.
        self.decoder.abort();
        self.network.abort();
    }
}

// Timed Raw adds a decoder-side first-byte marker only to that explicit
// opt-in constructor. Existing normal and prior strict adapters are unchanged.
#[derive(Clone, Copy)]
struct RawMode {
    strict: bool,
    update_start: bool,
}

impl RawMode {
    const LEGACY: Self = Self {
        strict: false,
        update_start: false,
    };
}

struct VncInner {
    name: String,
    screen: Arc<AtomicU32>,
    desktop: Arc<DesktopState>,
    continuous: Arc<ContinuousUpdates>,
    input_ch: Sender<ClientMsg>,
    output_ch: Arc<Mutex<Receiver<LeasedVncEvent>>>,
    decoding_stop: Option<oneshot::Sender<()>>,
    net_conn_stop: Option<oneshot::Sender<()>>,
    closed: bool,
    #[cfg(not(target_arch = "wasm32"))]
    strict_raw_tasks: Option<StrictRawTasks>,
    limits: VncLimits,
}

/// The instance of a connected vnc client
///
impl VncInner {
    async fn new<S>(
        mut stream: S,
        shared: bool,
        mut pixel_format: Option<PixelFormat>,
        encodings: Vec<VncEncoding>,
        limits: VncLimits,
        mode: RawMode,
    ) -> Result<Self, VncError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (conn_ch_tx, conn_ch_rx) = channel(limits.channel_capacity);
        let (input_ch_tx, input_ch_rx) = channel(limits.channel_capacity);
        let (output_ch_tx, output_ch_rx) = channel(limits.channel_capacity);
        let (decoding_stop_tx, mut decoding_stop_rx) = oneshot::channel();
        let (net_conn_stop_tx, net_conn_stop_rx) = oneshot::channel();

        trace!("client init msg");
        send_client_init(&mut stream, shared).await?;

        trace!("server init msg");
        let (name, (width, height)) =
            read_server_init(&mut stream, &mut pixel_format, &limits, &|e| async {
                output_ch_tx.send(e.into()).await?;
                Ok(())
            })
            .await?;

        let screen = Arc::new(AtomicU32::new(pack_screen((width, height))));
        let decoder_screen = Arc::clone(&screen);
        let desktop = Arc::new(DesktopState::default());
        let decoder_desktop = Arc::clone(&desktop);
        let network_desktop = Arc::clone(&desktop);
        let continuous = Arc::new(ContinuousUpdates::default());
        let decoder_continuous = Arc::clone(&continuous);
        trace!("client encodings: {:?}", encodings);
        send_client_encoding(&mut stream, encodings.clone()).await?;

        trace!("Require the first frame");
        input_ch_tx
            .send(ClientMsg::FramebufferUpdateRequest(
                Rect {
                    x: 0,
                    y: 0,
                    width,
                    height,
                },
                0,
            ))
            .await?;

        // start the decoding thread
        let _decoding_task = spawn(async move {
            trace!("Decoding thread starts");
            let mut conn_ch_rx = {
                let conn_ch_rx = ReceiverStream::new(conn_ch_rx).into_async_read();
                FuturesAsyncReadCompatExt::compat(conn_ch_rx)
            };

            let output_func = |e| async {
                output_ch_tx.send(e).await?;
                Ok(())
            };

            let Some(pf) = pixel_format.as_ref() else {
                decoder_desktop.close();
                output::report_error(
                    VncError::WrongPixelFormat,
                    &output_ch_tx,
                    &mut decoding_stop_rx,
                )
                .await;
                return;
            };
            let result = async_vnc_read_loop_leased(
                &mut conn_ch_rx,
                pf,
                &limits,
                &output_func,
                &mut decoding_stop_rx,
                &encodings,
                &decoder_screen,
                &decoder_desktop,
                &decoder_continuous,
                mode,
            )
            .await;
            // Release the network worker and fail any pending resize before waiting
            // for output capacity.
            drop(conn_ch_rx);
            decoder_desktop.close();
            if let Err(error) = result {
                output::report_error(error, &output_ch_tx, &mut decoding_stop_rx).await;
            }
            trace!("Decoding thread stops");
        });

        // start the traffic process thread
        let _network_task = spawn(async move {
            trace!("Net Connection thread starts");
            let _ =
                async_connection_process_loop(stream, input_ch_rx, conn_ch_tx, net_conn_stop_rx)
                    .await;
            network_desktop.close();
            trace!("Net Connection thread stops");
        });

        info!("VNC client starts");
        Ok(Self {
            name,
            screen,
            desktop,
            continuous,
            input_ch: input_ch_tx,
            output_ch: Arc::new(Mutex::new(output_ch_rx)),
            decoding_stop: Some(decoding_stop_tx),
            net_conn_stop: Some(net_conn_stop_tx),
            closed: false,
            #[cfg(not(target_arch = "wasm32"))]
            strict_raw_tasks: if mode.strict {
                Some(StrictRawTasks {
                    decoder: _decoding_task,
                    network: _network_task,
                })
            } else {
                // Drop the ordinary JoinHandles without aborting: legacy.
                None
            },
            limits,
        })
    }

    fn input_message(&self, event: X11Event) -> Result<ClientMsg, VncError> {
        if self.closed {
            Err(VncError::ClientNotRunning)
        } else {
            let (width, height) = unpack_screen(self.screen.load(Ordering::Acquire));
            let msg = match event {
                X11Event::Refresh => ClientMsg::FramebufferUpdateRequest(
                    Rect {
                        x: 0,
                        y: 0,
                        width,
                        height,
                    },
                    1,
                ),
                X11Event::FullRefresh => ClientMsg::FramebufferUpdateRequest(
                    Rect {
                        x: 0,
                        y: 0,
                        width,
                        height,
                    },
                    0, // non-incremental: server sends entire framebuffer
                ),
                X11Event::KeyEvent(key) => ClientMsg::KeyEvent(key.keycode, key.down),
                X11Event::PointerEvent(mouse) => {
                    ClientMsg::PointerEvent(mouse.position_x, mouse.position_y, mouse.bottons)
                }
                X11Event::CopyText(text) => {
                    ensure_limit(
                        "client clipboard",
                        text.len(),
                        self.limits.max_clipboard_bytes,
                    )?;
                    ClientMsg::ClientCutText(text)
                }
            };
            Ok(msg)
        }
    }

    /// Stop the VNC engine and release resources
    ///
    fn close(&mut self) -> Result<(), VncError> {
        self.desktop.close();
        if let Some(net_conn_stop) = self.net_conn_stop.take() {
            let _ = net_conn_stop.send(());
        }
        if let Some(decoding_stop) = self.decoding_stop.take() {
            let _ = decoding_stop.send(());
        }
        self.closed = true;
        Ok(())
    }
}

impl Drop for VncInner {
    fn drop(&mut self) {
        info!("VNC client stops");
        let _ = self.close();
    }
}

pub struct VncClient {
    server_name: Arc<str>,
    limits: VncLimits,
    inner: Arc<Mutex<VncInner>>,
    output_ch: Arc<Mutex<Receiver<LeasedVncEvent>>>,
    desktop: Arc<DesktopState>,
    continuous: Arc<ContinuousUpdates>,
    input_ch: Sender<ClientMsg>,
}

impl VncClient {
    pub(super) async fn new<S>(
        stream: S,
        shared: bool,
        pixel_format: Option<PixelFormat>,
        encodings: Vec<VncEncoding>,
        limits: VncLimits,
    ) -> Result<Self, VncError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        Self::new_with_mode(
            stream,
            shared,
            pixel_format,
            encodings,
            limits,
            RawMode::LEGACY,
        )
        .await
    }

    /// Native-only post-authentication entry. The caller owns the stream and
    /// MUST have completed/verified TLS, VncAuth, and RFB SecurityResult=0
    /// exactly once. This does not negotiate security or authenticate a peer.
    /// Call only from a sealed, authenticated attempt, never from a dialer.
    /// Fixed shared, Raw-only, BGRA, resource-limited initialization.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn from_authenticated_raw_stream<S>(stream: S) -> Result<Self, VncError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        Self::from_authenticated_raw_mode(stream, false).await
    }

    /// Same strict post-authentication contract, plus an ordered first-byte
    /// marker before reading the rest of each Raw update. The caller must
    /// enforce a bounded reviewed lease, an absolute deadline from this
    /// stamp, and cancellation/join. No reconnect or authentication occurs.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn from_authenticated_raw_stream_with_update_start<S>(
        stream: S,
    ) -> Result<Self, VncError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        Self::from_authenticated_raw_mode(stream, true).await
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn from_authenticated_raw_mode<S>(stream: S, update_start: bool) -> Result<Self, VncError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let limits = VncLimits {
            max_server_name_bytes: 4096,
            max_failure_reason_bytes: 4096,
            max_clipboard_bytes: 0,
            max_framebuffer_width: STRICT_RAW_MAX_WIDTH,
            max_framebuffer_height: STRICT_RAW_MAX_HEIGHT,
            max_framebuffer_pixels: STRICT_RAW_MAX_PIXELS,
            max_rectangles_per_update: 256,
            max_encoded_payload_bytes: STRICT_RAW_MAX_BYTES,
            max_decoded_payload_bytes: STRICT_RAW_MAX_BYTES,
            channel_capacity: 2,
            ..VncLimits::default()
        };
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            Self::new_with_mode(
                stream,
                true,
                Some(PixelFormat::bgra()),
                vec![VncEncoding::Raw],
                limits,
                RawMode {
                    strict: true,
                    update_start,
                },
            ),
        )
        .await
        .map_err(|_| VncError::ConnectError)?
    }

    async fn new_with_mode<S>(
        stream: S,
        shared: bool,
        pixel_format: Option<PixelFormat>,
        encodings: Vec<VncEncoding>,
        limits: VncLimits,
        mode: RawMode,
    ) -> Result<Self, VncError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let inner = VncInner::new(stream, shared, pixel_format, encodings, limits, mode).await?;
        Ok(Self {
            server_name: Arc::from(inner.name.as_str()),
            output_ch: Arc::clone(&inner.output_ch),
            limits,
            desktop: Arc::clone(&inner.desktop),
            continuous: Arc::clone(&inner.continuous),
            input_ch: inner.input_ch.clone(),
            inner: Arc::new(Mutex::new(inner)),
        })
    }

    /// Desktop name advertised during the initial server handshake.
    /// This is a server-supplied label, not an authenticated machine identity.
    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    /// Last validated ExtendedDesktopSize layout; None means support is unconfirmed.
    pub fn desktop_layout(&self) -> Option<crate::DesktopLayout> {
        self.desktop.layout()
    }

    /// Request a negotiated single-screen resize and wait for the server result.
    /// Available on native targets with a Tokio time driver; wasm supports observation only.
    /// Continue draining events concurrently. Each queue/confirmation wait is bounded
    /// to five seconds. Cancellation after dispatch makes later requests uncertain;
    /// reconnect and observe before retrying. Dispatch includes one incremental one-pixel
    /// update request so servers can deliver the confirmation.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn resize_desktop(
        &self,
        width: u16,
        height: u16,
    ) -> Result<crate::DesktopLayout, crate::ResizeError> {
        validate_framebuffer(width, height, &self.limits)
            .map_err(|_| crate::ResizeError::InvalidDimensions)?;
        self.desktop.request(&self.input_ch, width, height).await
    }

    /// Whether the server confirmed the advertised ContinuousUpdates extension.
    pub fn supports_continuous_updates(&self) -> bool {
        self.continuous.supported.load(Ordering::Acquire)
    }

    pub fn continuous_updates_enabled(&self) -> bool {
        self.continuous.enabled.load(Ordering::Acquire)
    }

    /// Enable/disable the confirmed extension over the current full framebuffer.
    /// Call again after a resize to update its region. FullRefresh remains valid.
    pub async fn set_continuous_updates(&self, enabled: bool) -> Result<(), VncError> {
        if !self.supports_continuous_updates() {
            return Err(VncError::ContinuousUpdatesUnavailable);
        }
        let permit = self.input_ch.reserve().await?;
        let inner = self.inner.lock().await;
        if inner.closed {
            return Err(VncError::ClientNotRunning);
        }
        let (width, height) = unpack_screen(inner.screen.load(Ordering::Acquire));
        permit.send(ClientMsg::EnableContinuousUpdates(
            Rect {
                x: 0,
                y: 0,
                width,
                height,
            },
            enabled,
        ));
        self.continuous.enabled.store(enabled, Ordering::Release);
        Ok(())
    }

    /// Input a `X11Event` from the frontend
    ///
    pub async fn input(&self, event: X11Event) -> Result<(), VncError> {
        let sender = {
            let inner = self.inner.lock().await;
            if inner.closed {
                return Err(VncError::ClientNotRunning);
            }
            #[cfg(not(target_arch = "wasm32"))]
            if inner.strict_raw_tasks.is_some() {
                // Generic input lacks a current-owner/frame/input-lease guard.
                return Err(VncError::ClientNotRunning);
            }
            inner.input_ch.clone()
        };
        // Do not hold the client mutex while backpressure waits: close needs it.
        let permit = sender.reserve().await?;
        let inner = self.inner.lock().await;
        permit.send(inner.input_message(event)?);
        Ok(())
    }

    /// Opt-in strict native Raw input. Only one reviewed key/pointer event.
    /// Completion means the exact message was written/flushed locally, not
    /// remote execution. If cancelled or expired, never replay on any stream.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn input_strict_raw(
        &self,
        event: X11Event,
        deadline: tokio::time::Instant,
        live: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<(), VncError> {
        if !matches!(&event, X11Event::KeyEvent(_) | X11Event::PointerEvent(_)) {
            return Err(VncError::ClientNotRunning);
        }
        self.write_strict_raw_event(StrictRawEvent::Ordinary(event), deadline, live)
            .await
    }

    /// Explicit one-shot ClientCutText on the opt-in strict Raw connection.
    /// The caller must bind live() to the exact interactive owner, generation,
    /// current reviewed frame and active input lease. Do not call from a generic
    /// clipboard event or on a view-only session. Completion certifies only the
    /// local write/flush; any error is unconfirmed, never authorization to replay.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn send_reviewed_ascii_text_strict_raw(
        &self,
        text: ReviewedAsciiText,
        deadline: tokio::time::Instant,
        live: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<(), VncError> {
        self.write_strict_raw_event(StrictRawEvent::ReviewedText(text), deadline, live)
            .await
    }

    /// Incremental refresh admitted only while the exact live lease remains
    /// valid. Same pre-write/flush guard as reviewed input; no retransmit.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn refresh_strict_raw(
        &self,
        deadline: tokio::time::Instant,
        live: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<(), VncError> {
        self.write_strict_raw_event(StrictRawEvent::Ordinary(X11Event::Refresh), deadline, live)
            .await
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn write_strict_raw_event(
        &self,
        event: StrictRawEvent,
        deadline: tokio::time::Instant,
        live: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<(), VncError> {
        if !live() || tokio::time::Instant::now() >= deadline {
            return Err(VncError::ClientNotRunning);
        }
        let (sender, message) = {
            let inner = self.inner.lock().await;
            if inner.closed || inner.strict_raw_tasks.is_none() {
                return Err(VncError::ClientNotRunning);
            }
            let message = match event {
                StrictRawEvent::Ordinary(event) => {
                    let (width, height) = unpack_screen(inner.screen.load(Ordering::Acquire));
                    if let X11Event::PointerEvent(pointer) = &event {
                        if pointer.position_x >= width || pointer.position_y >= height {
                            return Err(VncError::InvalidDimensions);
                        }
                    }
                    inner.input_message(event)?
                }
                // The opaque reviewed type was already checked against its
                // own ASCII-only 1024-byte bound. Do not widen the strict
                // inbound limit or allow generic CopyText in this path.
                StrictRawEvent::ReviewedText(text) => ClientMsg::ClientCutText(text.0),
            };
            (inner.input_ch.clone(), message)
        };
        // Dropping this future also invalidates an admitted, still-queued
        // message. A partially written message may not be recalled.
        struct Active(Arc<AtomicBool>);
        impl Drop for Active {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let active = Active(Arc::new(AtomicBool::new(true)));
        let flag = Arc::clone(&active.0);
        let (written, done) = oneshot::channel();
        let message = ClientMsg::StrictInput(super::messages::StrictInput {
            message: Box::new(message),
            live: Box::new(move || flag.load(Ordering::Acquire) && live()),
            deadline,
            written,
        });
        tokio::time::timeout_at(deadline, sender.send(message))
            .await
            .map_err(|_| VncError::ClientNotRunning)??;
        tokio::time::timeout_at(deadline, done)
            .await
            .map_err(|_| VncError::ClientNotRunning)?
            .map_err(|_| VncError::ClientNotRunning)?;
        Ok(())
    }

    /// Receive a `VncEvent` from the engine
    /// This function will block until a `VncEvent` is received
    ///
    pub async fn recv_event(&self) -> Result<VncEvent, VncError> {
        self.recv_event_with_lease()
            .await
            .map(LeasedVncEvent::into_event)
    }

    /// Receive an event while retaining its pre-decode pixel credit. Consumers
    /// that forward pixels must keep the lease until the final write completes.
    pub async fn recv_event_with_lease(&self) -> Result<LeasedVncEvent, VncError> {
        self.output_ch
            .lock()
            .await
            .recv()
            .await
            .ok_or(VncError::ClientNotRunning)
    }

    pub async fn poll_event(&self) -> Result<Option<VncEvent>, VncError> {
        match self.output_ch.lock().await.try_recv() {
            Ok(event) => Ok(Some(event.into_event())),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(VncError::ClientNotRunning),
        }
    }

    /// Stop the VNC engine and release resources
    ///
    pub async fn close(&self) -> Result<(), VncError> {
        self.inner.lock().await.close()
    }

    /// Native strict Raw only: signal stop, join both actual spawned tasks,
    /// and drop every queued leased event. Use with the sole owner; do not
    /// concurrently read/input or clone the client. Returns success only
    /// after both tasks complete normally and the output producer is gone.
    /// A cancelled/timed-out call aborts the taken handles on Drop; it is
    /// NOT positive join evidence. Neither this nor close proves TLS
    /// close_notify. Legacy/wasm are deliberately unchanged.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn close_and_join_raw_workers(&self) -> Result<(), VncError> {
        let mut tasks = {
            let mut inner = self.inner.lock().await;
            let tasks = inner
                .strict_raw_tasks
                .take()
                .ok_or(VncError::ClientNotRunning)?;
            inner.close()?;
            tasks
        };
        let (decoder, network) = tokio::join!(&mut tasks.decoder, &mut tasks.network);
        // Both producers have terminated. Release any queued leases,
        // including a partial update abandoned by the consumer.
        let mut output = self.output_ch.lock().await;
        while output.try_recv().is_ok() {}
        if !output.is_closed() || decoder.is_err() || network.is_err() {
            return Err(VncError::ClientNotRunning);
        }
        Ok(())
    }
}

impl Clone for VncClient {
    fn clone(&self) -> Self {
        Self {
            server_name: Arc::clone(&self.server_name),
            limits: self.limits,
            inner: self.inner.clone(),
            output_ch: Arc::clone(&self.output_ch),
            desktop: Arc::clone(&self.desktop),
            continuous: Arc::clone(&self.continuous),
            input_ch: self.input_ch.clone(),
        }
    }
}

fn ensure_limit(field: &'static str, actual: usize, limit: usize) -> Result<(), VncError> {
    if actual > limit {
        return Err(VncError::LimitExceeded {
            field,
            actual: actual as u64,
            limit: limit as u64,
        });
    }
    Ok(())
}

fn validate_framebuffer(width: u16, height: u16, limits: &VncLimits) -> Result<(), VncError> {
    if width == 0
        || height == 0
        || width > limits.max_framebuffer_width
        || height > limits.max_framebuffer_height
    {
        return Err(VncError::InvalidDimensions);
    }
    let pixels = usize::from(width)
        .checked_mul(usize::from(height))
        .ok_or(VncError::IntegerOverflow("framebuffer pixels"))?;
    ensure_limit("framebuffer pixels", pixels, limits.max_framebuffer_pixels)
}

fn validate_rect(rect: &Rect, limits: &VncLimits) -> Result<(), VncError> {
    if rect.width == 0 || rect.height == 0 {
        return Err(VncError::InvalidDimensions);
    }
    rect.x
        .checked_add(rect.width)
        .ok_or(VncError::InvalidDimensions)?;
    rect.y
        .checked_add(rect.height)
        .ok_or(VncError::InvalidDimensions)?;
    let pixels = usize::from(rect.width)
        .checked_mul(usize::from(rect.height))
        .ok_or(VncError::IntegerOverflow("rectangle pixels"))?;
    ensure_limit("rectangle pixels", pixels, limits.max_framebuffer_pixels)
}

async fn send_client_init<S>(stream: &mut S, shared: bool) -> Result<(), VncError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    trace!("Send shared flag: {}", shared);
    stream.write_u8(shared as u8).await?;
    Ok(())
}

async fn read_server_init<S, F, Fut>(
    stream: &mut S,
    pf: &mut Option<PixelFormat>,
    limits: &VncLimits,
    output_func: &F,
) -> Result<(String, (u16, u16)), VncError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    F: Fn(VncEvent) -> Fut,
    Fut: Future<Output = Result<(), VncError>>,
{
    // +--------------+--------------+------------------------------+
    // | No. of bytes | Type [Value] | Description                  |
    // +--------------+--------------+------------------------------+
    // | 2            | U16          | framebuffer-width in pixels  |
    // | 2            | U16          | framebuffer-height in pixels |
    // | 16           | PIXEL_FORMAT | server-pixel-format          |
    // | 4            | U32          | name-length                  |
    // | name-length  | U8 array     | name-string                  |
    // +--------------+--------------+------------------------------+

    let screen_width = stream.read_u16().await?;
    let screen_height = stream.read_u16().await?;
    validate_framebuffer(screen_width, screen_height, limits)?;
    let mut send_our_pf = false;

    output_func(VncEvent::SetResolution(
        (screen_width, screen_height).into(),
    ))
    .await?;

    let pixel_format = PixelFormat::read(stream).await?;
    if pf.is_none() {
        output_func(VncEvent::SetPixelFormat(pixel_format)).await?;
        let _ = pf.insert(pixel_format);
    } else {
        send_our_pf = true;
    }

    let name_len = stream.read_u32().await? as usize;
    ensure_limit("server name", name_len, limits.max_server_name_bytes)?;
    let mut name_buf = vec![0_u8; name_len];
    stream.read_exact(&mut name_buf).await?;
    let name = String::from_utf8_lossy(&name_buf).into_owned();

    if send_our_pf {
        trace!("Send customized pixel format {:#?}", pf);
        let selected = pf.as_ref().copied().ok_or(VncError::WrongPixelFormat)?;
        ClientMsg::SetPixelFormat(selected).write(stream).await?;
    }
    Ok((name, (screen_width, screen_height)))
}

async fn send_client_encoding<S>(
    stream: &mut S,
    encodings: Vec<VncEncoding>,
) -> Result<(), VncError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    ClientMsg::SetEncodings(encodings).write(stream).await?;
    Ok(())
}

// Keep cancellation outside the decoder while sharing its connection state.
#[allow(clippy::too_many_arguments)]
async fn async_vnc_read_loop_leased<S, F, Fut>(
    stream: &mut S,
    pf: &PixelFormat,
    limits: &VncLimits,
    output_func: &F,
    stop_ch: &mut oneshot::Receiver<()>,
    encodings: &[VncEncoding],
    screen: &AtomicU32,
    desktop: &DesktopState,
    continuous: &ContinuousUpdates,
    mode: RawMode,
) -> Result<(), VncError>
where
    S: AsyncRead + Unpin,
    F: Fn(LeasedVncEvent) -> Fut,
    Fut: Future<Output = Result<(), VncError>>,
{
    tokio::select! {
        biased;
        _ = stop_ch => Ok(()),
        result = read_vnc_messages(stream, pf, limits, output_func, encodings, screen, desktop, continuous, mode) => result,
    }
}

#[allow(clippy::too_many_arguments)]
async fn read_vnc_messages<S, F, Fut>(
    stream: &mut S,
    pf: &PixelFormat,
    limits: &VncLimits,
    output_func: &F,
    encodings: &[VncEncoding],
    shared_screen: &AtomicU32,
    desktop: &DesktopState,
    continuous: &ContinuousUpdates,
    mode: RawMode,
) -> Result<(), VncError>
where
    S: AsyncRead + Unpin,
    F: Fn(LeasedVncEvent) -> Fut,
    Fut: Future<Output = Result<(), VncError>>,
{
    let pixel_budget = PixelBudget::new();
    let mut raw_decoder = codec::RawDecoder::new(*limits);
    let mut zrle_decoder = codec::ZrleDecoder::new(*limits);
    let mut tight_decoder = codec::TightDecoder::new(*limits);
    let mut trle_decoder = codec::TrleDecoder::new(*limits);
    let mut cursor = codec::CursorDecoder::new(*limits);
    let mut screen = unpack_screen(shared_screen.load(Ordering::Acquire));

    // main decoding loop
    loop {
        let server_msg = if mode.update_start {
            let kind = stream.read_u8().await?;
            let started = tokio::time::Instant::now();
            // Strict mode accepts only Raw framebuffer updates. Do not read
            // clipboard lengths/data or any unsupported server body.
            if kind != 0 {
                return Err(VncError::WrongServerMessage);
            }
            output_func(VncEvent::StrictRawUpdateStarted(started).into()).await?;
            ServerMsg::read_after_kind(stream, limits, kind).await?
        } else {
            ServerMsg::read(stream, limits).await?
        };
        trace!(
            "Server message kind: {:?}",
            std::mem::discriminant(&server_msg)
        );
        match server_msg {
            ServerMsg::EndOfContinuousUpdates => {
                if !encodings.contains(&VncEncoding::ContinuousUpdatesPseudo) {
                    return Err(VncError::WrongServerMessage);
                }
                continuous.supported.store(true, Ordering::Release);
                continuous.enabled.store(false, Ordering::Release);
                output_func(VncEvent::EndOfContinuousUpdates.into()).await?;
            }
            ServerMsg::FramebufferUpdate(rect_num) => {
                if rect_num != u16::MAX || !encodings.contains(&VncEncoding::LastRectPseudo) {
                    ensure_limit(
                        "rectangles per update",
                        usize::from(rect_num),
                        usize::from(limits.max_rectangles_per_update),
                    )?;
                }
                let mut updates = crate::desktop::UpdateBatch::default();
                let mut framebuffer_changed = false;
                let mut update_pixel_bytes = 0_usize;
                for index in 0..rect_num {
                    let rect = ImageRect::read(stream).await?;
                    if rect.encoding != VncEncoding::LastRectPseudo {
                        ensure_limit(
                            "rectangles per update",
                            usize::from(index) + 1,
                            usize::from(limits.max_rectangles_per_update),
                        )?;
                    }
                    if rect.encoding != VncEncoding::Raw && !encodings.contains(&rect.encoding) {
                        return Err(VncError::InvalidImageData);
                    }
                    if !matches!(
                        rect.encoding,
                        VncEncoding::DesktopSizePseudo
                            | VncEncoding::ExtendedDesktopSizePseudo
                            | VncEncoding::LastRectPseudo
                            | VncEncoding::CursorPseudo
                    ) {
                        validate_rect(&rect.rect, limits)?;
                        crate::limits::rectangle(&rect.rect, screen, limits)?;
                    }
                    if !matches!(
                        rect.encoding,
                        VncEncoding::CursorPseudo
                            | VncEncoding::ExtendedDesktopSizePseudo
                            | VncEncoding::LastRectPseudo
                    ) {
                        if !updates.is_empty() {
                            return Err(VncError::InvalidImageData);
                        }
                        framebuffer_changed = true;
                    }

                    let pixel_bytes = if matches!(
                        rect.encoding,
                        VncEncoding::Raw
                            | VncEncoding::Tight
                            | VncEncoding::Trle
                            | VncEncoding::Zrle
                            | VncEncoding::CursorPseudo
                    ) {
                        codec::checked_rgba_size(&rect.rect, limits)?
                    } else {
                        0
                    };
                    if mode.strict {
                        // Per-rectangle bounds alone allow repeated overlapping
                        // full-screen rectangles. Cap total work before decode.
                        update_pixel_bytes = update_pixel_bytes
                            .checked_add(pixel_bytes)
                            .ok_or(VncError::IntegerOverflow("raw update bytes"))?;
                        let update_limit = usize::from(screen.0)
                            .checked_mul(usize::from(screen.1))
                            .and_then(|pixels| pixels.checked_mul(8))
                            .ok_or(VncError::IntegerOverflow("raw update limit"))?;
                        ensure_limit("raw update bytes", update_pixel_bytes, update_limit)?;
                    }
                    let lease = pixel_budget.acquire(pixel_bytes).await?;
                    let rectangle_output =
                        |event| output_func(LeasedVncEvent::new(event, lease.clone()));
                    match rect.encoding {
                        VncEncoding::ContinuousUpdatesPseudo => {
                            return Err(VncError::InvalidImageData)
                        }
                        VncEncoding::Raw => {
                            raw_decoder
                                .decode(pf, &rect.rect, stream, &rectangle_output)
                                .await?;
                        }
                        VncEncoding::CopyRect => {
                            let source_x = stream.read_u16().await?;
                            let source_y = stream.read_u16().await?;
                            let mut src_rect = rect.rect;
                            src_rect.x = source_x;
                            src_rect.y = source_y;
                            crate::limits::rectangle(&src_rect, screen, limits)?;
                            output_func(VncEvent::Copy(rect.rect, src_rect).into()).await?;
                        }
                        VncEncoding::Tight => {
                            tight_decoder
                                .decode(pf, &rect.rect, stream, &rectangle_output)
                                .await?;
                        }
                        VncEncoding::Trle => {
                            trle_decoder
                                .decode(pf, &rect.rect, stream, &rectangle_output)
                                .await?;
                        }
                        VncEncoding::Zrle => {
                            zrle_decoder
                                .decode(pf, &rect.rect, stream, &rectangle_output)
                                .await?;
                        }
                        VncEncoding::CursorPseudo => {
                            cursor
                                .decode(pf, &rect.rect, stream, &rectangle_output)
                                .await?;
                        }
                        VncEncoding::ExtendedDesktopSizePseudo => {
                            let update =
                                crate::DesktopUpdate::read(stream, rect.rect, limits).await?;
                            if update.reason == crate::DesktopReason::ThisClient
                                || !updates.is_empty()
                            {
                                // Client resize acknowledgements remain atomic: a malformed
                                // or mixed batch must never confirm a pending mutation.
                                if framebuffer_changed {
                                    return Err(VncError::InvalidImageData);
                                }
                                updates.push(update)?;
                            } else {
                                // Servers such as wayvnc announce layout before pixels in
                                // the same message. Apply geometry before decoding them.
                                if let Some(layout) = &update.layout {
                                    screen = (layout.width, layout.height);
                                    shared_screen.store(pack_screen(screen), Ordering::Release);
                                }
                                desktop.observe(&update);
                                output_func(VncEvent::DesktopUpdate(update).into()).await?;
                            }
                        }
                        VncEncoding::DesktopSizePseudo => {
                            validate_framebuffer(rect.rect.width, rect.rect.height, limits)?;
                            if rect.rect.x != 0 || rect.rect.y != 0 {
                                return Err(VncError::InvalidImageData);
                            }
                            screen = (rect.rect.width, rect.rect.height);
                            shared_screen.store(pack_screen(screen), Ordering::Release);
                            desktop.legacy_resize();
                            output_func(
                                VncEvent::SetResolution((rect.rect.width, rect.rect.height).into())
                                    .into(),
                            )
                            .await?;
                        }
                        VncEncoding::LastRectPseudo => {
                            break;
                        }
                    }
                }
                for update in updates.into_updates() {
                    if let Some(layout) = &update.layout {
                        screen = (layout.width, layout.height);
                        shared_screen.store(pack_screen(screen), Ordering::Release);
                    }
                    desktop.observe(&update);
                    output_func(VncEvent::DesktopUpdate(update).into()).await?;
                }
                output_func(VncEvent::FramebufferUpdateComplete.into()).await?;
            }
            // SetColorMapEntries,
            ServerMsg::Bell => {
                output_func(VncEvent::Bell.into()).await?;
            }
            ServerMsg::ServerCutText(text) => {
                output_func(VncEvent::Text(text).into()).await?;
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn asycn_vnc_read_loop<S, F, Fut>(
    stream: &mut S,
    pf: &PixelFormat,
    limits: &VncLimits,
    output_func: &F,
    stop_ch: &mut oneshot::Receiver<()>,
    encodings: &[VncEncoding],
    screen: &AtomicU32,
    desktop: &DesktopState,
) -> Result<(), VncError>
where
    S: AsyncRead + Unpin,
    F: Fn(VncEvent) -> Fut,
    Fut: Future<Output = Result<(), VncError>>,
{
    async_vnc_read_loop_leased(
        stream,
        pf,
        limits,
        &|event| output_func(event.into_event()),
        stop_ch,
        encodings,
        screen,
        desktop,
        &ContinuousUpdates::default(),
        RawMode::LEGACY,
    )
    .await
}

// Check lease/deadline before each underlying write and flush poll, including
// resumed writes after backpressure. Already accepted bytes cannot be recalled.
#[cfg(not(target_arch = "wasm32"))]
struct GuardedStrictWriter<'a, S> {
    stream: &'a mut S,
    live: &'a (dyn Fn() -> bool + Send + Sync),
    deadline: tokio::time::Instant,
}

#[cfg(not(target_arch = "wasm32"))]
impl<S: AsyncWrite + Unpin> AsyncWrite for GuardedStrictWriter<'_, S> {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bytes: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        if !(this.live)() || tokio::time::Instant::now() >= this.deadline {
            return std::task::Poll::Ready(Err(std::io::ErrorKind::PermissionDenied.into()));
        }
        std::pin::Pin::new(&mut *this.stream).poll_write(cx, bytes)
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if !(this.live)() || tokio::time::Instant::now() >= this.deadline {
            return std::task::Poll::Ready(Err(std::io::ErrorKind::PermissionDenied.into()));
        }
        std::pin::Pin::new(&mut *this.stream).poll_flush(cx)
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        // Strict messages must never shut down the shared transport.
        std::task::Poll::Ready(Err(std::io::ErrorKind::PermissionDenied.into()))
    }
}

async fn async_connection_process_loop<S>(
    mut stream: S,
    mut input_ch: Receiver<ClientMsg>,
    conn_ch: Sender<std::io::Result<Vec<u8>>>,
    mut stop_ch: oneshot::Receiver<()>,
) -> Result<(), VncError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut buffer = [0; NETWORK_CHUNK_SIZE];
    let mut pending = 0;

    loop {
        tokio::select! {
            _ = &mut stop_ch => break,
            _ = conn_ch.closed() => break,
            permit = conn_ch.reserve(), if pending > 0 => {
                match permit {
                    Ok(permit) => {
                        permit.send(Ok(buffer[..pending].to_vec()));
                        pending = 0;
                    }
                    Err(_) => break,
                }
            }
            result = stream.read(&mut buffer), if pending == 0 => {
                match result {
                    Ok(0) | Err(_) => break,
                    Ok(length) => pending = length,
                }
            }
            message = input_ch.recv() => {
                let Some(message) = message else { break; };
                #[cfg(not(target_arch = "wasm32"))]
                let message = match message {
                    ClientMsg::StrictInput(input) => {
                        if !(input.live)() || tokio::time::Instant::now() >= input.deadline {
                            break;
                        }
                        let result = tokio::select! {
                            biased;
                            _ = &mut stop_ch => break,
                            result = tokio::time::timeout_at(input.deadline, async {
                                let mut writer = GuardedStrictWriter {
                                    stream: &mut stream,
                                    live: &*input.live,
                                    deadline: input.deadline,
                                };
                                input.message.write(&mut writer).await?;
                                writer.flush().await?;
                                Ok::<(), VncError>(())
                            }) => result,
                        };
                        if !matches!(result, Ok(Ok(()))) || !(input.live)()
                            || tokio::time::Instant::now() >= input.deadline {
                            break;
                        }
                        let _ = input.written.send(());
                        continue;
                    }
                    other => other,
                };
                tokio::select! {
                    biased;
                    _ = &mut stop_ch => break,
                    result = message.write(&mut stream) => result?,
                }
            }
        }
    }
    // Dropping the bridge signals EOF without blocking shutdown on a full queue.
    Ok(())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod queue_tests;

#[cfg(test)]
mod resize_tests;

#[cfg(test)]
mod layout_order_tests;

#[cfg(test)]
mod fork_tests {
    use super::*;

    #[test]
    fn rejects_unknown_encoding_and_coordinate_overflow() {
        let mut wire = [0_u8; 12];
        wire[4..6].copy_from_slice(&1_u16.to_be_bytes());
        wire[6..8].copy_from_slice(&1_u16.to_be_bytes());
        wire[8..12].copy_from_slice(&99_i32.to_be_bytes());
        assert!(matches!(
            ImageRect::try_from(wire),
            Err(VncError::InvalidEncoding(99))
        ));

        let limits = VncLimits::default();
        let overflowing = Rect {
            x: u16::MAX,
            y: 0,
            width: 2,
            height: 1,
        };
        assert!(matches!(
            validate_rect(&overflowing, &limits),
            Err(VncError::InvalidDimensions)
        ));
    }

    #[test]
    fn rejects_oversized_framebuffer_and_pixel_product() {
        let limits = VncLimits {
            max_framebuffer_width: 100,
            max_framebuffer_height: 100,
            max_framebuffer_pixels: 50,
            ..VncLimits::default()
        };
        assert!(validate_framebuffer(101, 1, &limits).is_err());
        assert!(matches!(
            validate_framebuffer(10, 10, &limits),
            Err(VncError::LimitExceeded { .. })
        ));
    }
}

#[cfg(test)]
mod memory_tests;

#[cfg(test)]
mod continuous_tests;

#[cfg(all(test, not(target_arch = "wasm32")))]
mod strict_raw_tests;
