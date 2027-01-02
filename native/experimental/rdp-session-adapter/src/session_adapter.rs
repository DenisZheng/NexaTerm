//! Explicit direct, numeric-loopback-only RDP adapter. The caller owns the
//! connected socket and must run/join the attempt future; no detached task,
//! DNS, fallback, retry, clipboard or GUI. Feature-gated reviewed-direct-dial
//! is a distinct experimental entry and never silently promotes a fixture token. A positive
//! review token is not itself proof of human interaction: UI integration must
//! consume it only from the actual confirmation action.
use anyhow::{Result, bail, ensure};
use ironrdp_connector::{self as connector, ConnectorErrorExt as _};
use ironrdp_core::WriteBuf;
use ironrdp_pdu::{
    gcc::{ConnectionType, KeyboardType, RdpVersion},
    geometry::InclusiveRectangle,
    nego::SecurityProtocol,
    rdp::{
        capability_sets::{InputFlags, MajorPlatformType, MinorPlatformType, RailSupportLevel},
        client_info::{PerformanceFlags, TimezoneInfo},
    },
};
use ironrdp_session::{ActiveStageBuilder, ActiveStageOutput, image::DecodedImage};
use ironrdp_tokio::{FramedWrite, NetworkClient, TokioFramed};
use rustls::{
    ClientConfig, RootCertStore,
    pki_types::{CertificateDer, ServerName},
};
use sha2::{Digest, Sha256};
use std::{
    future::Future,
    net::{IpAddr, SocketAddr},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU8, Ordering},
    },
    time::Duration,
};
use tokio::{
    net::TcpStream,
    sync::{Notify, oneshot, watch},
    time::{Instant, timeout_at},
};
use tokio_rustls::TlsConnector;
use x509_cert::der::Decode as _;
use zeroize::{Zeroize, Zeroizing};

const INPUT_DEADLINE: Duration = Duration::from_millis(250);
const CONNECT_DEADLINE: Duration = Duration::from_secs(10);
const MAX_SESSION: Duration = Duration::from_secs(3600);
const MAX_ROOTS: usize = 32;
const MAX_ROOT_BYTES: usize = 64 * 1024;
const MAX_ROOT_TOTAL: usize = 256 * 1024;
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Access {
    ViewOnly,
    Interactive,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mode {
    NlaOnly,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Route {
    SuppliedLoopbackFixture,
    ReviewedDirect,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionError {
    InvalidReview,
    Busy,
    Stale,
    WrongEndpoint,
    RemoteAdmissionDisabled,
    DialFailed,
    UnsafeLogging,
    Authentication,
    Protocol,
    Deadline,
    Cancelled,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionEnd {
    Stopped,
    Failed(SessionError),
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InputReceipt {
    WrittenLocal(u64),
    NotWritten(u64),
}
#[derive(Clone)]
pub struct Summary {
    endpoint: SocketAddr,
    identity: ServerName<'static>,
    identity_text: String,
    root_hashes: Vec<[u8; 32]>,
    leaf_hash: [u8; 32],
    width: u16,
    height: u16,
    access: Access,
    mode: Mode,
    route: Route,
    lease: Duration,
}
impl Summary {
    pub fn endpoint(&self) -> SocketAddr {
        self.endpoint
    }
    pub fn identity(&self) -> &str {
        &self.identity_text
    }
    pub fn root_fingerprints(&self) -> &[[u8; 32]] {
        &self.root_hashes
    }
    pub fn leaf_fingerprint(&self) -> [u8; 32] {
        self.leaf_hash
    }
    pub fn dimensions(&self) -> (u16, u16) {
        (self.width, self.height)
    }
    pub fn access(&self) -> Access {
        self.access
    }
    pub fn mode(&self) -> Mode {
        self.mode
    }
    pub fn route(&self) -> Route {
        self.route
    }
    pub fn lease(&self) -> Duration {
        self.lease
    }
}
pub struct EndpointReview {
    summary: Summary,
    roots: RootCertStore,
}
pub struct ReviewedEndpoint(EndpointReview);
impl EndpointReview {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        endpoint: SocketAddr,
        identity: String,
        certificates: Vec<CertificateDer<'static>>,
        leaf_hash: [u8; 32],
        dimensions: (u16, u16),
        access: Access,
        mode: Mode,
        lease: Duration,
    ) -> std::result::Result<Self, SessionError> {
        let (width, height) = dimensions;
        if endpoint.port() == 0
            || endpoint.ip().is_unspecified()
            || endpoint.ip().is_multicast()
            || matches!(endpoint.ip(),IpAddr::V4(x) if x.is_broadcast())
            || width == 0
            || height == 0
            || width > 1920
            || height > 1080
            || lease.is_zero()
            || lease > MAX_SESSION
            || identity.is_empty()
            || identity.len() > 253
            || certificates.is_empty()
            || certificates.len() > MAX_ROOTS
            || leaf_hash == [0; 32]
        {
            return Err(SessionError::InvalidReview);
        }
        let identity = ServerName::try_from(identity).map_err(|_| SessionError::InvalidReview)?;
        if matches!(&identity,ServerName::IpAddress(x) if IpAddr::from(*x)!=endpoint.ip()) {
            return Err(SessionError::InvalidReview);
        }
        let identity_text = identity.to_str().into_owned();
        let mut roots = RootCertStore::empty();
        let mut root_hashes = Vec::new();
        let mut total = 0usize;
        for cert in certificates {
            let b = cert.as_ref();
            total = total
                .checked_add(b.len())
                .ok_or(SessionError::InvalidReview)?;
            let hash: [u8; 32] = Sha256::digest(b).into();
            if b.is_empty()
                || b.len() > MAX_ROOT_BYTES
                || total > MAX_ROOT_TOTAL
                || root_hashes.contains(&hash)
            {
                return Err(SessionError::InvalidReview);
            }
            roots.add(cert).map_err(|_| SessionError::InvalidReview)?;
            root_hashes.push(hash);
        }
        Ok(Self {
            summary: Summary {
                endpoint,
                identity,
                identity_text,
                root_hashes,
                leaf_hash,
                width,
                height,
                access,
                mode,
                route: Route::SuppliedLoopbackFixture,
                lease,
            },
            roots,
        })
    }
    pub fn summary(&self) -> &Summary {
        &self.summary
    }
    pub fn confirm(self) -> ReviewedEndpoint {
        ReviewedEndpoint(self)
    }
}
/// Explicit connection review for one exact numeric endpoint. This feature is
/// off by default; no DNS resolution, aliases, scoped addresses, auto-retry or
/// host fallback. Display `summary()` including the route before confirmation.
#[cfg(feature = "reviewed-direct-dial")]
pub struct DirectEndpointReview(EndpointReview);
#[cfg(feature = "reviewed-direct-dial")]
pub struct ReviewedDirectEndpoint(EndpointReview);
#[cfg(feature = "reviewed-direct-dial")]
impl DirectEndpointReview {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        endpoint: SocketAddr,
        identity: String,
        certificates: Vec<CertificateDer<'static>>,
        leaf_hash: [u8; 32],
        dimensions: (u16, u16),
        access: Access,
        mode: Mode,
        lease: Duration,
    ) -> std::result::Result<Self, SessionError> {
        // SocketAddr equality is the oracle for the peer recheck. Disallow
        // IPv6 scope/flow and mapped IPv4 forms: their peer_addr representation
        // can vary by OS and should not be silently canonicalized.
        if matches!(endpoint, SocketAddr::V6(v6) if v6.scope_id()!=0 || v6.flowinfo()!=0 || v6.ip().to_ipv4_mapped().is_some() || v6.ip().is_unicast_link_local())
        {
            return Err(SessionError::InvalidReview);
        }
        let mut review = EndpointReview::new(
            endpoint,
            identity,
            certificates,
            leaf_hash,
            dimensions,
            access,
            mode,
            lease,
        )?;
        review.summary.route = Route::ReviewedDirect;
        Ok(Self(review))
    }
    pub fn summary(&self) -> &Summary {
        self.0.summary()
    }
    pub fn confirm(self) -> ReviewedDirectEndpoint {
        ReviewedDirectEndpoint(self.0)
    }
}

/// Given only after TLS, verified CA+SAN+exact reviewed leaf fingerprint.
pub struct CredentialReview {
    summary: Summary,
    protocol: SecurityProtocol,
}
impl CredentialReview {
    pub fn summary(&self) -> &Summary {
        &self.summary
    }
    pub fn selected_protocol(&self) -> SecurityProtocol {
        self.protocol
    }
}
/// Move-only inputs. No Debug, Clone, persistence or automatic supplier.
pub struct RdpCredential {
    username: Zeroizing<String>,
    password: Zeroizing<String>,
    domain: Option<Zeroizing<String>>,
}
impl RdpCredential {
    pub fn new(
        username: Zeroizing<String>,
        password: Zeroizing<String>,
    ) -> std::result::Result<Self, SessionError> {
        Self::new_with_domain(username, password, None)
    }

    /// Explicit per-attempt NetBIOS/domain qualifier. Blank means the legacy
    /// username parsing path (including qualified usernames and UPNs).
    pub fn new_with_domain(
        username: Zeroizing<String>,
        password: Zeroizing<String>,
        domain: Option<Zeroizing<String>>,
    ) -> std::result::Result<Self, SessionError> {
        let domain = domain.filter(|value| !value.is_empty());
        if username.is_empty()
            || username.len() > 256
            || password.is_empty()
            || password.len() > 512
            || username.chars().any(|c| matches!(c, '\0' | '\r' | '\n'))
            || password.contains('\0')
            || domain.as_ref().is_some_and(|value| {
                value.len() > 256
                    || value.chars().any(|c| c.is_control() || c.is_whitespace() || matches!(c, '\\' | '@' | '/'))
                    // Never let a separate domain override an already
                    // down-level-qualified username (including "." special case).
                    || username.contains('\\')
            })
        {
            return Err(SessionError::InvalidReview);
        }
        Ok(Self {
            username,
            password,
            domain,
        })
    }
}
/// Only one bounded vertical detent; no generic wheel quantity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerticalWheelDirection {
    Up,
    Down,
}

/// Only one bounded horizontal detent; no generic wheel quantity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HorizontalWheelDirection {
    Left,
    Right,
}

/// Explicit semantic navigation/function keys only; no arbitrary extended
/// scancode, physical keypad, E1 sequence, modifier, system key or chord.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NavigationKey {
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
    Insert,
    Delete,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
}
impl NavigationKey {
    fn scancode(self) -> (u8, bool) {
        match self {
            Self::Left => (0x4b, true),
            Self::Right => (0x4d, true),
            Self::Up => (0x48, true),
            Self::Down => (0x50, true),
            Self::Home => (0x47, true),
            Self::End => (0x4f, true),
            Self::PageUp => (0x49, true),
            Self::PageDown => (0x51, true),
            Self::Insert => (0x52, true),
            Self::Delete => (0x53, true),
            Self::F1 => (0x3b, false),
            Self::F2 => (0x3c, false),
            Self::F3 => (0x3d, false),
            Self::F4 => (0x3e, false),
            Self::F5 => (0x3f, false),
            Self::F6 => (0x40, false),
            Self::F7 => (0x41, false),
            Self::F8 => (0x42, false),
            Self::F9 => (0x43, false),
            Self::F10 => (0x44, false),
            Self::F11 => (0x57, false),
            Self::F12 => (0x58, false),
        }
    }
}

#[derive(Clone, Copy)]
pub enum ManualInput {
    Key {
        code: u8,
        release: bool,
    },
    NavigationKey {
        key: NavigationKey,
        release: bool,
    },
    Move {
        x: u16,
        y: u16,
    },
    Left {
        x: u16,
        y: u16,
        down: bool,
    },
    Right {
        x: u16,
        y: u16,
        down: bool,
    },
    Middle {
        x: u16,
        y: u16,
        down: bool,
    },
    VerticalWheel {
        x: u16,
        y: u16,
        direction: VerticalWheelDirection,
    },
    HorizontalWheel {
        x: u16,
        y: u16,
        direction: HorizontalWheelDirection,
    },
}
impl ManualInput {
    fn supported_by(self, state: &State) -> bool {
        state.supported
            && (!matches!(self, Self::HorizontalWheel { .. }) || state.horizontal_wheel_supported)
    }

    fn wire(self, w: u16, h: u16) -> Option<ironrdp_pdu::input::fast_path::FastPathInputEvent> {
        use ironrdp_pdu::input::{
            fast_path::{FastPathInputEvent as Event, KeyboardFlags},
            mouse::{MousePdu, PointerFlags},
        };
        match self {
            Self::Key { code, release } if matches!(code, 0x01..=0x0b | 0x0e..=0x19 | 0x1c | 0x1e..=0x26 | 0x2c..=0x32 | 0x39) => {
                Some(Event::KeyboardEvent(
                    if release {
                        KeyboardFlags::RELEASE
                    } else {
                        KeyboardFlags::empty()
                    },
                    code,
                ))
            }
            Self::NavigationKey { key, release } => {
                let (code, extended) = key.scancode();
                let mut flags = KeyboardFlags::empty();
                flags.set(KeyboardFlags::RELEASE, release);
                flags.set(KeyboardFlags::EXTENDED, extended);
                Some(Event::KeyboardEvent(flags, code))
            }
            Self::Move { x, y } if x < w && y < h => Some(Event::MouseEvent(MousePdu {
                flags: PointerFlags::MOVE,
                number_of_wheel_rotation_units: 0,
                x_position: x,
                y_position: y,
            })),
            input @ (Self::Left { x, y, down }
            | Self::Right { x, y, down }
            | Self::Middle { x, y, down })
                if x < w && y < h =>
            {
                let button = match input {
                    Self::Left { .. } => PointerFlags::LEFT_BUTTON,
                    Self::Right { .. } => PointerFlags::RIGHT_BUTTON,
                    Self::Middle { .. } => PointerFlags::MIDDLE_BUTTON_OR_WHEEL,
                    _ => return None,
                };
                Some(Event::MouseEvent(MousePdu {
                    flags: button
                        | if down {
                            PointerFlags::DOWN
                        } else {
                            PointerFlags::empty()
                        },
                    number_of_wheel_rotation_units: 0,
                    x_position: x,
                    y_position: y,
                }))
            }
            Self::VerticalWheel { x, y, direction } if x < w && y < h => {
                // A conventional single detent; inside the mature signed
                // nine-bit MousePdu wheel range. Magnitude is not delegated
                // to the GUI or a caller-controlled raw wire field.
                Some(Event::MouseEvent(MousePdu {
                    flags: PointerFlags::VERTICAL_WHEEL,
                    number_of_wheel_rotation_units: match direction {
                        VerticalWheelDirection::Up => 120,
                        VerticalWheelDirection::Down => -120,
                    },
                    x_position: x,
                    y_position: y,
                }))
            }
            Self::HorizontalWheel { x, y, direction } if x < w && y < h => {
                Some(Event::MouseEvent(MousePdu {
                    flags: PointerFlags::HORIZONTAL_WHEEL,
                    number_of_wheel_rotation_units: match direction {
                        HorizontalWheelDirection::Left => -120,
                        HorizontalWheelDirection::Right => 120,
                    },
                    x_position: x,
                    y_position: y,
                }))
            }
            _ => None,
        }
    }
}
#[derive(Clone)]
struct Stamp {
    owner: Arc<()>,
    generation: u64,
    nonce: Arc<()>,
}
impl Stamp {
    fn same(&self, x: &Self) -> bool {
        Arc::ptr_eq(&self.owner, &x.owner)
            && self.generation == x.generation
            && Arc::ptr_eq(&self.nonce, &x.nonce)
    }
}
pub struct Frame {
    stamp: Stamp,
    sequence: u64,
    width: u16,
    height: u16,
    rgba: Vec<u8>,
}
impl Frame {
    pub fn dimensions(&self) -> (u16, u16) {
        (self.width, self.height)
    }
    pub fn rgba(&self) -> &[u8] {
        &self.rgba
    }
    pub fn sequence(&self) -> u64 {
        self.sequence
    }
}
/// Sealed owner generation/attempt nonce/frame token, separate from the
/// pixels. No Clone or public constructor; moving the allocation into GPUI
/// does not destroy its identity. A numeric sequence alone never grants input.
pub struct FrameWitness {
    stamp: Stamp,
    sequence: u64,
    width: u16,
    height: u16,
}
impl FrameWitness {
    pub fn generation(&self) -> u64 {
        self.stamp.generation
    }
    pub fn sequence(&self) -> u64 {
        self.sequence
    }
    pub fn dimensions(&self) -> (u16, u16) {
        (self.width, self.height)
    }
}
impl Frame {
    pub fn into_render_parts(self) -> (FrameWitness, Vec<u8>) {
        (
            FrameWitness {
                stamp: self.stamp,
                sequence: self.sequence,
                width: self.width,
                height: self.height,
            },
            self.rgba,
        )
    }
}

// Typed, adapter-private input route. No generic ManualInput can construct
// a modifier event, and no general scan-code allowlist is expanded.
#[derive(Clone, Copy)]
enum LogicalModifier {
    Shift,
    Ctrl,
    Alt,
}
impl LogicalModifier {
    const ORDER: [Self; 3] = [Self::Shift, Self::Ctrl, Self::Alt];
    fn bit(self) -> u8 {
        match self {
            Self::Shift => 1,
            Self::Ctrl => 2,
            Self::Alt => 4,
        }
    }
    fn code(self) -> u8 {
        match self {
            Self::Shift => 0x2a,
            Self::Ctrl => 0x1d,
            Self::Alt => 0x38,
        }
    }
}

/// Explicit logical state, never inferred from physical side, AltGr, Meta,
/// IME, or raw character text. Caller must review source provenance.
#[derive(Clone, Copy, Default)]
pub struct ReviewedLogicalModifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
}
impl ReviewedLogicalModifiers {
    fn bits(self) -> u8 {
        u8::from(self.shift) | u8::from(self.ctrl) << 1 | u8::from(self.alt) << 2
    }
}

#[derive(Clone, Copy)]
enum PendingEvent {
    Ordinary(ManualInput),
    Modifier { key: LogicalModifier, release: bool },
}
impl PendingEvent {
    fn supported_by(self, state: &State) -> bool {
        match self {
            Self::Ordinary(event) => state.modifier_scope.is_none() && event.supported_by(state),
            Self::Modifier { .. } => {
                state.supported
                    && state
                        .modifier_scope
                        .as_ref()
                        .is_some_and(|scope| scope.active())
            }
        }
    }
    fn wire(self, w: u16, h: u16) -> Option<ironrdp_pdu::input::fast_path::FastPathInputEvent> {
        use ironrdp_pdu::input::fast_path::{FastPathInputEvent as Event, KeyboardFlags};
        match self {
            Self::Ordinary(event) => event.wire(w, h),
            Self::Modifier { key, release } => Some(Event::KeyboardEvent(
                if release {
                    KeyboardFlags::RELEASE
                } else {
                    KeyboardFlags::empty()
                },
                key.code(),
            )),
        }
    }
    // Called only after the exact bounded local write completed and the
    // worker revalidated owner/frame/grant. This never claims remote delivery.
    fn written(self, state: &mut State) -> Result<()> {
        fn update(bits: &mut u128, code: u8, release: bool) -> Result<()> {
            // Only the checked ManualInput wire allowlist (<= 0x39),
            // typed navigation enum (<= 0x58), and button indices 0..=2
            // reach this update after a successful write.
            let bit = 1u128
                .checked_shl(u32::from(code))
                .ok_or_else(|| anyhow::anyhow!("invalid input index"))?;
            if release {
                *bits &= !bit;
            } else {
                *bits |= bit;
            }
            Ok(())
        }
        match self {
            Self::Ordinary(ManualInput::Key { code, release }) => {
                update(&mut state.ordinary_keys, code, release)
            }
            Self::Ordinary(ManualInput::NavigationKey { key, release }) => {
                let (code, extended) = key.scancode();
                update(
                    if extended {
                        &mut state.extended_keys
                    } else {
                        &mut state.ordinary_keys
                    },
                    code,
                    release,
                )
            }
            Self::Ordinary(ManualInput::Left { down, .. }) => update(&mut state.buttons, 0, !down),
            Self::Ordinary(ManualInput::Right { down, .. }) => update(&mut state.buttons, 1, !down),
            Self::Ordinary(ManualInput::Middle { down, .. }) => {
                update(&mut state.buttons, 2, !down)
            }
            Self::Ordinary(_) => Ok(()),
            Self::Modifier { key, release } => {
                if release {
                    state.modifier_bits &= !key.bit();
                } else {
                    state.modifier_bits |= key.bit();
                }
                Ok(())
            }
        }
    }
}

// Atomic retirement interlock prevents old lease Drop/cancel racing a
// successful neutral invalidation followed by a new lease in the same run.
const SCOPE_ACTIVE: u8 = 0;
const SCOPE_RETIRING: u8 = 1;
const SCOPE_INVALID: u8 = 2;
struct ModifierScope {
    status: AtomicU8,
    sequence: u64,
}
impl ModifierScope {
    fn active(&self) -> bool {
        self.status.load(Ordering::Acquire) == SCOPE_ACTIVE
    }
    fn begin_retire(&self) -> bool {
        self.status
            .compare_exchange(
                SCOPE_ACTIVE,
                SCOPE_RETIRING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }
    fn invalidate_neutral(&self) -> bool {
        self.status
            .compare_exchange(
                SCOPE_ACTIVE,
                SCOPE_INVALID,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }
}

/// A sealed, non-cloneable, one-frame lease. No automatic target replay.
/// Loss of the lease revokes its exact grant; held/uncertain input stops the
/// owning run even if the state lock is contended.
pub struct LogicalModifierLease {
    stamp: Stamp,
    sequence: u64,
    scope: Arc<ModifierScope>,
    shared: Weak<Shared>,
}
impl LogicalModifierLease {
    fn owning_run(&self) -> Option<Arc<Shared>> {
        let shared = self.shared.upgrade()?;
        (shared.stamp.same(&self.stamp) && self.sequence == self.scope.sequence).then_some(shared)
    }
    fn retire(&self) {
        let Some(shared) = self.owning_run() else {
            return;
        };
        if !self.scope.begin_retire() {
            return;
        }
        let Ok(mut state) = shared.state.try_lock() else {
            // A racing neutral-invalidation must see RETIRING and cannot
            // clear/rearm. Signal only this exact run, without blocking.
            shared.cancel.send_replace(true);
            return;
        };
        if !state
            .modifier_scope
            .as_ref()
            .is_some_and(|scope| Arc::ptr_eq(scope, &self.scope))
        {
            return;
        }
        state.enabled = false;
        state.granted_sequence = None;
        if state.busy() || state.modifier_bits != 0 {
            shared.finish_locked(&mut state, SessionEnd::Stopped);
        } else {
            self.scope.status.store(SCOPE_INVALID, Ordering::Release);
            state.modifier_scope = None;
        }
    }
}
impl Drop for LogicalModifierLease {
    fn drop(&mut self) {
        self.retire();
    }
}
/// Exact step ticket, scoped to that lease; polling reports local write only.
pub struct LogicalModifierTicket {
    scope: Arc<ModifierScope>,
    id: u64,
}

struct Pending {
    id: u64,
    sequence: u64,
    until: Instant,
    event: PendingEvent,
}
struct State {
    end: Option<SessionEnd>,
    sequence: u64,
    frame: Option<Frame>,
    supported: bool,
    horizontal_wheel_supported: bool,
    enabled: bool,
    granted_sequence: Option<u64>,
    next: u64,
    pending: Option<Pending>,
    inflight: Option<u64>,
    receipt: Option<InputReceipt>,
    ordinary_keys: u128,
    extended_keys: u128,
    buttons: u128,
    modifier_scope: Option<Arc<ModifierScope>>,
    modifier_bits: u8,
}
impl State {
    fn busy(&self) -> bool {
        self.pending.is_some() || self.inflight.is_some() || self.receipt.is_some()
    }
    fn ordinary_held(&self) -> bool {
        self.ordinary_keys != 0 || self.extended_keys != 0 || self.buttons != 0
    }
}
struct Shared {
    stamp: Stamp,
    summary: Summary,
    deadline: Instant,
    connect_deadline: Instant,
    state: Mutex<State>,
    cancel: watch::Sender<bool>,
    input: Notify,
}
impl Shared {
    fn finish(&self, end: SessionEnd) -> SessionEnd {
        let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
        self.finish_locked(&mut s, end)
    }
    fn finish_locked(&self, s: &mut State, end: SessionEnd) -> SessionEnd {
        let end = *s.end.get_or_insert(end);
        s.frame = None;
        s.pending = None;
        s.inflight = None;
        s.receipt = None;
        s.enabled = false;
        s.granted_sequence = None;
        if let Some(scope) = s.modifier_scope.take() {
            scope.status.store(SCOPE_INVALID, Ordering::Release);
        }
        // Last locally written modifier bits are historical only.
        self.cancel.send_replace(true);
        end
    }
    fn publish(&self, rgba: &[u8]) -> Result<()> {
        let mut s = self.state.lock().map_err(|_| anyhow::anyhow!("state"))?;
        ensure!(s.end.is_none() && Instant::now() < self.deadline);
        let seq = s
            .sequence
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("sequence"))?;
        ensure!(
            rgba.len() == usize::from(self.summary.width) * usize::from(self.summary.height) * 4
        );
        // A fixed-frame modifier lease must not cross a frame replacement.
        // With an outstanding write or locally held modifier its disposition
        // is unknown to the remote, so fail the run rather than infer releases.
        if let Some(scope) = s.modifier_scope.as_ref() {
            if s.busy() || s.modifier_bits != 0 || !scope.invalidate_neutral() {
                self.finish_locked(&mut s, SessionEnd::Failed(SessionError::Protocol));
                bail!("modifier scope changed before neutral local receipt");
            }
            s.modifier_scope = None;
        }
        s.sequence = seq;
        // New pixels need a new actual paint receipt; do not rearm.
        s.enabled = false;
        s.granted_sequence = None;
        s.frame = Some(Frame {
            stamp: self.stamp.clone(),
            sequence: seq,
            width: self.summary.width,
            height: self.summary.height,
            rgba: rgba.to_vec(),
        });
        Ok(())
    }
    fn current(&self, s: &State, f: &Frame) -> bool {
        self.stamp.same(&f.stamp)
            && s.end.is_none()
            && s.sequence == f.sequence
            && Instant::now() < self.deadline
    }
    async fn service<W: FramedWrite>(&self, writer: &mut W) -> Result<()> {
        let cmd = {
            let mut s = self.state.lock().map_err(|_| anyhow::anyhow!("state"))?;
            let Some(cmd) = s.pending.take() else {
                return Ok(());
            };
            if s.end.is_some()
                || !s.enabled
                || !cmd.event.supported_by(&s)
                || s.sequence != cmd.sequence
                || s.granted_sequence != Some(cmd.sequence)
                || Instant::now() >= cmd.until
            {
                s.receipt = Some(InputReceipt::NotWritten(cmd.id));
                return Ok(());
            }
            s.inflight = Some(cmd.id);
            cmd
        };
        let event = cmd
            .event
            .wire(self.summary.width, self.summary.height)
            .ok_or_else(|| anyhow::anyhow!("input"))?;
        let mut frames = ironrdp_session::encode_fastpath_input(&[event])?;
        ensure!(frames.len() == 1 && frames[0].len() <= 32);
        let bytes = frames.pop().unwrap();
        {
            let s = self.state.lock().map_err(|_| anyhow::anyhow!("state"))?;
            ensure!(
                s.end.is_none()
                    && s.inflight == Some(cmd.id)
                    && cmd.event.supported_by(&s)
                    && s.granted_sequence == Some(cmd.sequence)
                    && s.sequence == cmd.sequence
                    && Instant::now() < cmd.until
            );
        }
        let written = timeout_at(cmd.until, writer.write_all(&bytes)).await;
        if !matches!(&written, Ok(Ok(()))) && matches!(cmd.event, PendingEvent::Modifier { .. }) {
            // A partial local write cannot be retried or interpreted as an
            // acknowledged remote key. Close this one session.
            self.finish(SessionEnd::Failed(SessionError::Protocol));
        }
        written??;
        let mut s = self.state.lock().map_err(|_| anyhow::anyhow!("state"))?;
        ensure!(
            s.end.is_none()
                && s.inflight == Some(cmd.id)
                && cmd.event.supported_by(&s)
                && s.granted_sequence == Some(cmd.sequence)
                && s.sequence == cmd.sequence
                && Instant::now() < cmd.until
        );
        cmd.event.written(&mut s)?;
        s.inflight = None;
        s.receipt = Some(InputReceipt::WrittenLocal(cmd.id));
        Ok(())
    }
}
/// Sole owner, one reserved attempt until explicit terminal run receipt.
pub struct SessionOwner {
    identity: Arc<()>,
    generation: u64,
    current: Option<Arc<Shared>>,
}
impl Default for SessionOwner {
    fn default() -> Self {
        Self {
            identity: Arc::new(()),
            generation: 0,
            current: None,
        }
    }
}
impl SessionOwner {
    pub fn reserve(
        &mut self,
        reviewed: ReviewedEndpoint,
    ) -> std::result::Result<SessionAttempt, SessionError> {
        if self.current.is_some() {
            return Err(SessionError::Busy);
        }
        let generation = self.generation.checked_add(1).ok_or(SessionError::Stale)?;
        self.generation = generation;
        let stamp = Stamp {
            owner: self.identity.clone(),
            generation,
            nonce: Arc::new(()),
        };
        let summary = reviewed.0.summary.clone();
        let now = Instant::now();
        let deadline = now + summary.lease;
        let shared = Arc::new(Shared {
            stamp,
            deadline,
            connect_deadline: (now + CONNECT_DEADLINE).min(deadline),
            summary,
            state: Mutex::new(State {
                end: None,
                sequence: 0,
                frame: None,
                supported: false,
                horizontal_wheel_supported: false,
                enabled: false,
                granted_sequence: None,
                next: 0,
                pending: None,
                inflight: None,
                receipt: None,
                ordinary_keys: 0,
                extended_keys: 0,
                buttons: 0,
                modifier_scope: None,
                modifier_bits: 0,
            }),
            cancel: watch::channel(false).0,
            input: Notify::new(),
        });
        self.current = Some(shared.clone());
        Ok(SessionAttempt {
            shared,
            reviewed: Some(reviewed),
        })
    }
    #[cfg(feature = "reviewed-direct-dial")]
    pub fn reserve_direct(
        &mut self,
        reviewed: ReviewedDirectEndpoint,
    ) -> std::result::Result<DirectSessionAttempt, SessionError> {
        // A separately typed token and opaque attempt prevent a caller with a
        // fixture stream from accidentally reaching direct admission.
        self.reserve(ReviewedEndpoint(reviewed.0))
            .map(DirectSessionAttempt)
    }
    pub fn take_latest(&self) -> Option<Frame> {
        let shared = self.current.as_ref()?;
        let mut s = shared.state.try_lock().ok()?;
        if s.end.is_some() || Instant::now() >= shared.deadline {
            return None;
        }
        s.frame.take()
    }
    pub fn frame_is_current(&self, f: &Frame) -> bool {
        self.current
            .as_ref()
            .is_some_and(|shared| shared.state.try_lock().is_ok_and(|s| shared.current(&s, f)))
    }
    pub fn enable_reviewed_input(&self, f: &Frame) -> bool {
        let Some(shared) = self.current.as_ref() else {
            return false;
        };
        let Ok(mut s) = shared.state.try_lock() else {
            return false;
        };
        if !shared.current(&s, f)
            || shared.summary.access != Access::Interactive
            || !s.supported
            || s.modifier_scope.is_some()
        {
            return false;
        }
        s.enabled = true;
        s.granted_sequence = Some(f.sequence);
        true
    }
    pub fn submit(&self, f: &Frame, event: ManualInput) -> Option<u64> {
        let shared = self.current.as_ref()?;
        event.wire(shared.summary.width, shared.summary.height)?;
        let mut s = shared.state.try_lock().ok()?;
        if !shared.current(&s, f)
            || !event.supported_by(&s)
            || s.modifier_scope.is_some()
            || !s.enabled
            || s.granted_sequence != Some(f.sequence)
            || s.pending.is_some()
            || s.inflight.is_some()
            || s.receipt.is_some()
        {
            return None;
        }
        let id = s.next.checked_add(1)?;
        s.next = id;
        s.pending = Some(Pending {
            id,
            sequence: f.sequence,
            until: (Instant::now() + INPUT_DEADLINE).min(shared.deadline),
            event: PendingEvent::Ordinary(event),
        });
        shared.input.notify_one();
        Some(id)
    }
    pub fn take_input_receipt(&self) -> Option<InputReceipt> {
        let mut s = self.current.as_ref()?.state.try_lock().ok()?;
        if s.modifier_scope.is_some() {
            return None;
        }
        s.receipt.take()
    }
    pub fn cancel_current(&self) {
        if let Some(s) = &self.current {
            s.finish(SessionEnd::Stopped);
        }
    }
    pub fn release_joined(&mut self, receipt: TerminalReceipt) -> bool {
        if !self
            .current
            .as_ref()
            .is_some_and(|s| s.stamp.same(&receipt.stamp))
        {
            return false;
        }
        self.current = None;
        true
    }
}
impl Drop for SessionOwner {
    fn drop(&mut self) {
        self.cancel_current();
    }
}
pub struct TerminalReceipt {
    stamp: Stamp,
    end: SessionEnd,
}
impl TerminalReceipt {
    pub fn end(&self) -> SessionEnd {
        self.end
    }
}
pub struct SessionAttempt {
    shared: Arc<Shared>,
    reviewed: Option<ReviewedEndpoint>,
}
impl Drop for SessionAttempt {
    fn drop(&mut self) {
        self.shared
            .finish(SessionEnd::Failed(SessionError::Cancelled));
    }
}
impl SessionAttempt {
    /// Run on the caller's owned task. The returned terminal receipt proves the
    /// sole connected stream/future is dropped; task cancellation without a
    /// receipt deliberately leaves the owner reserved (no false join claim).
    pub async fn run<F, Fut>(mut self, stream: TcpStream, supply: F) -> TerminalReceipt
    where
        F: FnOnce(CredentialReview) -> Fut,
        Fut: Future<Output = std::result::Result<RdpCredential, SessionError>>,
    {
        let ReviewedEndpoint(review) = self.reviewed.take().unwrap();
        let mut stop = self.shared.cancel.subscribe();
        let end = if *stop.borrow() {
            SessionEnd::Stopped
        } else {
            tokio::select! {biased;_ = stop.changed()=>SessionEnd::Stopped, result=timeout_at(self.shared.deadline,run_stream(&self.shared,review,stream,supply))=>match result{Err(_)=>SessionEnd::Failed(SessionError::Deadline),Ok(Err(e))=>SessionEnd::Failed(e),Ok(Ok(()))=>SessionEnd::Failed(SessionError::Protocol)}}
        };
        let end = self.shared.finish(end);
        TerminalReceipt {
            stamp: self.shared.stamp.clone(),
            end,
        }
    }
}
/// Move-only reserved direct connection. Only `run` can consume it, with
/// precisely one socket connect to the reviewed SocketAddr. No socket override
/// is public, nor any password before verified TLS on that same socket.
#[cfg(feature = "reviewed-direct-dial")]
pub struct DirectSessionAttempt(SessionAttempt);
#[cfg(feature = "reviewed-direct-dial")]
impl DirectSessionAttempt {
    pub async fn run<F, Fut>(self, supply: F) -> TerminalReceipt
    where
        F: FnOnce(CredentialReview) -> Fut,
        Fut: Future<Output = std::result::Result<RdpCredential, SessionError>>,
    {
        // SocketAddr's Tokio ToSocketAddrs implementation yields the single
        // numeric address, never a DNS-derived sequence of candidates.
        self.run_with_dial(TcpStream::connect, supply).await
    }
    async fn run_with_dial<D, Dial, F, Fut>(mut self, dial: D, supply: F) -> TerminalReceipt
    where
        D: FnOnce(SocketAddr) -> Dial,
        Dial: Future<Output = std::io::Result<TcpStream>>,
        F: FnOnce(CredentialReview) -> Fut,
        Fut: Future<Output = std::result::Result<RdpCredential, SessionError>>,
    {
        let ReviewedEndpoint(review) = self.0.reviewed.take().unwrap();
        let shared = &self.0.shared;
        let mut stop = shared.cancel.subscribe();
        let task = async {
            if review.summary.route != Route::ReviewedDirect {
                return Err(SessionError::InvalidReview);
            }
            // SSPI write_ts_credentials has a trace `ret` instrumentation of
            // plaintext bytes; IronRDP bridges tracing into log. Refuse direct
            // admission if either effective compile-time ceiling is verbose.
            if tracing::level_filters::STATIC_MAX_LEVEL > tracing::level_filters::LevelFilter::INFO
                || log::STATIC_MAX_LEVEL > log::LevelFilter::Info
            {
                return Err(SessionError::UnsafeLogging);
            }
            if *shared.cancel.borrow() {
                return Err(SessionError::Cancelled);
            }
            let deadline = shared.connect_deadline;
            if Instant::now() >= deadline {
                return Err(SessionError::Deadline);
            }
            // Exactly one attempted dial; cancellation drops this future. A
            // kernel connect already started may transiently reach the network,
            // but its completion cannot be reused after cancellation.
            let stream = timeout_at(deadline, dial(review.summary.endpoint))
                .await
                .map_err(|_| SessionError::Deadline)?
                .map_err(|_| SessionError::DialFailed)?;
            run_verified_stream(shared, review, stream, supply, deadline).await
        };
        let end = if *stop.borrow() {
            SessionEnd::Stopped
        } else {
            tokio::select! {biased;_ = stop.changed()=>SessionEnd::Stopped,result=timeout_at(shared.deadline,task)=>match result{Err(_)=>SessionEnd::Failed(SessionError::Deadline),Ok(Err(e))=>SessionEnd::Failed(e),Ok(Ok(()))=>SessionEnd::Failed(SessionError::Protocol)}}
        };
        let end = shared.finish(end);
        TerminalReceipt {
            stamp: shared.stamp.clone(),
            end,
        }
    }
}

/// Nonblocking GUI handoff. The worker remains the *caller-owned* scoped
/// runner future, not an invented Tokio JoinHandle. A oneshot receipt is sent
/// only after the attempt returned and its socket was dropped. If the caller
/// drops the runner/task, the receiver closes and cleanup is unconfirmed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GuiSessionError {
    OwnerRetired,
    InputBusy,
    InputRejected,
    ScopeUnconfirmed,
}
pub enum FramePoll {
    Empty,
    Frame(Frame),
    Retired,
}
pub enum InputPoll {
    Pending,
    WrittenLocally,
    Unconfirmed,
}
pub struct NativeSession {
    shared: Arc<Shared>,
    receipt: Option<oneshot::Receiver<TerminalReceipt>>,
    joined: Option<TerminalReceipt>,
}
pub struct FixtureRunner {
    attempt: SessionAttempt,
    sender: oneshot::Sender<TerminalReceipt>,
}
#[cfg(feature = "reviewed-direct-dial")]
pub struct DirectRunner {
    attempt: DirectSessionAttempt,
    sender: oneshot::Sender<TerminalReceipt>,
}
fn gui_pair(shared: Arc<Shared>) -> (NativeSession, oneshot::Sender<TerminalReceipt>) {
    let (tx, rx) = oneshot::channel();
    (
        NativeSession {
            shared,
            receipt: Some(rx),
            joined: None,
        },
        tx,
    )
}
impl SessionAttempt {
    pub fn into_gui_runner(self) -> (NativeSession, FixtureRunner) {
        let (handle, sender) = gui_pair(self.shared.clone());
        (
            handle,
            FixtureRunner {
                attempt: self,
                sender,
            },
        )
    }
}
impl FixtureRunner {
    pub async fn run<F, Fut>(self, stream: TcpStream, supply: F)
    where
        F: FnOnce(CredentialReview) -> Fut,
        Fut: Future<Output = std::result::Result<RdpCredential, SessionError>>,
    {
        let receipt = self.attempt.run(stream, supply).await;
        let _ = self.sender.send(receipt);
    }
}
#[cfg(feature = "reviewed-direct-dial")]
impl DirectSessionAttempt {
    pub fn into_gui_runner(self) -> (NativeSession, DirectRunner) {
        let (handle, sender) = gui_pair(self.0.shared.clone());
        (
            handle,
            DirectRunner {
                attempt: self,
                sender,
            },
        )
    }
}
#[cfg(feature = "reviewed-direct-dial")]
impl DirectRunner {
    pub async fn run<F, Fut>(self, supply: F)
    where
        F: FnOnce(CredentialReview) -> Fut,
        Fut: Future<Output = std::result::Result<RdpCredential, SessionError>>,
    {
        let receipt = self.attempt.run(supply).await;
        let _ = self.sender.send(receipt);
    }
}
impl NativeSession {
    fn same_owner(&self, owner: &SessionOwner) -> bool {
        owner
            .current
            .as_ref()
            .is_some_and(|s| Arc::ptr_eq(s, &self.shared) && s.stamp.same(&self.shared.stamp))
    }
    pub fn access(&self) -> Access {
        self.shared.summary.access
    }
    pub fn is_live_owner(&self, owner: &SessionOwner) -> bool {
        self.same_owner(owner)
            && !*self.shared.cancel.borrow()
            && Instant::now() < self.shared.deadline
    }
    /// A terminal scope signal, not join evidence. GUI then waits for the
    /// exact receipt; a dropped runner is reported as unconfirmed.
    pub fn worker_finished(&self) -> bool {
        *self.shared.cancel.borrow()
    }

    /// Complete initial framebuffer, not a paint or remote execution receipt.
    pub fn has_first_frame(&self, owner: &SessionOwner) -> bool {
        self.is_live_owner(owner)
            && self
                .shared
                .state
                .try_lock()
                .ok()
                .is_some_and(|s| s.end.is_none() && s.sequence > 0 && s.frame.is_some())
    }

    pub fn poll_frame(&self, owner: &SessionOwner) -> FramePoll {
        if !self.same_owner(owner) {
            return FramePoll::Retired;
        }
        let Ok(mut s) = self.shared.state.try_lock() else {
            return FramePoll::Empty;
        };
        if s.end.is_some() || Instant::now() >= self.shared.deadline {
            return FramePoll::Retired;
        }
        s.frame.take().map_or(FramePoll::Empty, FramePoll::Frame)
    }
    fn witness_current(&self, s: &State, witness: &FrameWitness) -> bool {
        self.shared.stamp.same(&witness.stamp)
            && s.end.is_none()
            && s.sequence == witness.sequence
            && witness.dimensions() == self.shared.summary.dimensions()
            && Instant::now() < self.shared.deadline
    }
    pub fn frame_witness_is_current(&self, owner: &SessionOwner, witness: &FrameWitness) -> bool {
        self.same_owner(owner)
            && self
                .shared
                .state
                .try_lock()
                .is_ok_and(|s| self.witness_current(&s, witness))
    }
    /// Caller must prove the exact current frame was actually painted in the
    /// current host scope, then call from a reviewed physical input action.
    /// Never infer this grant from rendering or a numeric sequence alone.
    pub fn grant_manual_witness(&self, owner: &SessionOwner, witness: &FrameWitness) -> bool {
        if !self.same_owner(owner) {
            return false;
        }
        let Ok(mut s) = self.shared.state.try_lock() else {
            return false;
        };
        if !self.witness_current(&s, witness)
            || self.access() != Access::Interactive
            || !s.supported
            || s.modifier_scope.is_some()
        {
            return false;
        }
        s.enabled = true;
        s.granted_sequence = Some(witness.sequence);
        true
    }
    pub fn submit_manual_witness(
        &self,
        owner: &SessionOwner,
        witness: &FrameWitness,
        event: ManualInput,
    ) -> std::result::Result<u64, GuiSessionError> {
        if !self.same_owner(owner) {
            return Err(GuiSessionError::OwnerRetired);
        }
        if event
            .wire(self.shared.summary.width, self.shared.summary.height)
            .is_none()
        {
            return Err(GuiSessionError::InputRejected);
        }
        let mut s = self
            .shared
            .state
            .try_lock()
            .map_err(|_| GuiSessionError::InputBusy)?;
        if !self.witness_current(&s, witness)
            || !event.supported_by(&s)
            || s.modifier_scope.is_some()
            || !s.enabled
            || s.granted_sequence != Some(witness.sequence)
        {
            return Err(GuiSessionError::InputRejected);
        }
        if s.pending.is_some() || s.inflight.is_some() || s.receipt.is_some() {
            return Err(GuiSessionError::InputBusy);
        }
        let id = s.next.checked_add(1).ok_or(GuiSessionError::OwnerRetired)?;
        s.next = id;
        s.pending = Some(Pending {
            id,
            sequence: witness.sequence,
            until: (Instant::now() + INPUT_DEADLINE).min(self.shared.deadline),
            event: PendingEvent::Ordinary(event),
        });
        self.shared.input.notify_one();
        Ok(id)
    }
    pub fn poll_input(&self, owner: &SessionOwner, id: u64) -> InputPoll {
        if !self.same_owner(owner) {
            return InputPoll::Unconfirmed;
        }
        let Ok(mut s) = self.shared.state.try_lock() else {
            return InputPoll::Pending;
        };
        if s.end.is_some() || s.modifier_scope.is_some() {
            return InputPoll::Unconfirmed;
        }
        match s.receipt.take() {
            Some(InputReceipt::WrittenLocal(actual)) if actual == id => InputPoll::WrittenLocally,
            Some(_) => InputPoll::Unconfirmed,
            None if s.pending.as_ref().is_some_and(|p| p.id == id) || s.inflight == Some(id) => {
                InputPoll::Pending
            }
            None => InputPoll::Unconfirmed,
        }
    }
    /// Begin a separately reviewed logical-only modifier lease after the
    /// host proves current actual paint and fresh manual scope. This path is
    /// deliberately not usable through generic input and cannot carry chords.
    pub fn begin_logical_modifier_lease(
        &self,
        owner: &SessionOwner,
        witness: &FrameWitness,
    ) -> std::result::Result<LogicalModifierLease, GuiSessionError> {
        if !self.same_owner(owner) {
            return Err(GuiSessionError::OwnerRetired);
        }
        let mut s = self
            .shared
            .state
            .try_lock()
            .map_err(|_| GuiSessionError::InputBusy)?;
        if !self.witness_current(&s, witness)
            || self.access() != Access::Interactive
            || !s.supported
            || !s.enabled
            || s.granted_sequence != Some(witness.sequence)
            || s.modifier_scope.is_some()
            || s.modifier_bits != 0
            || s.ordinary_held()
            || s.busy()
        {
            return Err(GuiSessionError::InputRejected);
        }
        let scope = Arc::new(ModifierScope {
            status: AtomicU8::new(SCOPE_ACTIVE),
            sequence: witness.sequence,
        });
        s.modifier_scope = Some(scope.clone());
        Ok(LogicalModifierLease {
            stamp: witness.stamp.clone(),
            sequence: witness.sequence,
            scope,
            shared: Arc::downgrade(&self.shared),
        })
    }

    /// One canonical release (reverse order) or press (forward order) per
    /// independently reviewed fresh observation. No stored target, queued
    /// follow-ups, guessed physical identities, or delayed replay.
    pub fn submit_logical_modifier(
        &self,
        owner: &SessionOwner,
        witness: &FrameWitness,
        lease: &LogicalModifierLease,
        desired: ReviewedLogicalModifiers,
    ) -> std::result::Result<Option<LogicalModifierTicket>, GuiSessionError> {
        if !self.same_owner(owner) || !self.shared.stamp.same(&lease.stamp) {
            return Err(GuiSessionError::OwnerRetired);
        }
        let mut s = match self.shared.state.try_lock() {
            Ok(s) => s,
            Err(_) => {
                // Never cancel a newer lease through a stale old token.
                lease.retire();
                return Err(GuiSessionError::ScopeUnconfirmed);
            }
        };
        if !lease.scope.active()
            || !s
                .modifier_scope
                .as_ref()
                .is_some_and(|scope| Arc::ptr_eq(scope, &lease.scope))
        {
            return Err(GuiSessionError::InputRejected);
        }
        if !self.witness_current(&s, witness)
            || lease.sequence != witness.sequence
            || !s.enabled
            || s.granted_sequence != Some(witness.sequence)
            || s.ordinary_held()
            || s.busy()
        {
            drop(s);
            lease.retire();
            return Err(GuiSessionError::ScopeUnconfirmed);
        }
        let desired = desired.bits();
        if desired == s.modifier_bits {
            return Ok(None);
        }
        let held = s.modifier_bits;
        let choice = LogicalModifier::ORDER
            .into_iter()
            .rev()
            .find(|key| held & !desired & key.bit() != 0)
            .map(|key| (key, true))
            .or_else(|| {
                LogicalModifier::ORDER
                    .into_iter()
                    .find(|key| desired & !held & key.bit() != 0)
                    .map(|key| (key, false))
            });
        let Some((key, release)) = choice else {
            drop(s);
            lease.retire();
            return Err(GuiSessionError::ScopeUnconfirmed);
        };
        let Some(id) = s.next.checked_add(1) else {
            drop(s);
            lease.retire();
            return Err(GuiSessionError::ScopeUnconfirmed);
        };
        s.next = id;
        s.pending = Some(Pending {
            id,
            sequence: witness.sequence,
            until: (Instant::now() + INPUT_DEADLINE).min(self.shared.deadline),
            event: PendingEvent::Modifier { key, release },
        });
        self.shared.input.notify_one();
        Ok(Some(LogicalModifierTicket {
            scope: lease.scope.clone(),
            id,
        }))
    }

    /// Only the exact ticket may consume the single local-write receipt.
    /// Wrong, expired, not-written or already-consumed receipts cannot rearm.
    pub fn poll_logical_modifier(
        &self,
        owner: &SessionOwner,
        lease: &LogicalModifierLease,
        ticket: &LogicalModifierTicket,
    ) -> InputPoll {
        if !self.same_owner(owner) || !self.shared.stamp.same(&lease.stamp) {
            return InputPoll::Unconfirmed;
        }
        let Ok(mut s) = self.shared.state.try_lock() else {
            return InputPoll::Pending;
        };
        if s.end.is_some()
            || !lease.scope.active()
            || !s
                .modifier_scope
                .as_ref()
                .is_some_and(|scope| Arc::ptr_eq(scope, &lease.scope))
        {
            return InputPoll::Unconfirmed;
        }
        if Arc::ptr_eq(&ticket.scope, &lease.scope)
            && s.sequence == lease.sequence
            && s.granted_sequence == Some(lease.sequence)
            && Instant::now() < self.shared.deadline
        {
            match s.receipt {
                Some(InputReceipt::WrittenLocal(id)) if id == ticket.id => {
                    s.receipt = None;
                    return InputPoll::WrittenLocally;
                }
                None if s.pending.as_ref().is_some_and(|p| p.id == ticket.id)
                    || s.inflight == Some(ticket.id) =>
                {
                    return InputPoll::Pending;
                }
                _ => {}
            }
        }
        drop(s);
        lease.retire();
        InputPoll::Unconfirmed
    }

    /// Loss of visibility/focus/layout revokes the exact paint grant. If a
    /// write/receipt is outstanding, its effect may be unknown, so stop rather
    /// than synthesize a release or resume a stale event.
    pub fn revoke_manual(&self, owner: &SessionOwner) -> bool {
        if !self.same_owner(owner) {
            return false;
        }
        let busy = if let Ok(mut s) = self.shared.state.try_lock() {
            s.enabled = false;
            s.granted_sequence = None;
            let busy = s.busy()
                || s.modifier_bits != 0
                || s.modifier_scope
                    .as_ref()
                    .is_some_and(|scope| !scope.invalidate_neutral());
            if !busy {
                s.modifier_scope = None;
            }
            busy
        } else {
            true
        };
        if busy {
            self.request_stop();
            false
        } else {
            true
        }
    }
    pub fn request_stop(&self) {
        self.shared.finish(SessionEnd::Stopped);
    }
    pub async fn join(&mut self) -> std::result::Result<SessionEnd, GuiSessionError> {
        self.join_bounded(std::future::pending()).await
    }
    /// The GUI supplies its own executor timer future (not a Tokio timer on
    /// an unrelated runtime). Expiration never fabricates a terminal receipt.
    pub async fn join_bounded(
        &mut self,
        deadline: impl Future<Output = ()>,
    ) -> std::result::Result<SessionEnd, GuiSessionError> {
        let Some(rx) = self.receipt.take() else {
            return self
                .joined
                .as_ref()
                .map(|r| r.end())
                .ok_or(GuiSessionError::ScopeUnconfirmed);
        };
        let receipt = tokio::select! {biased;result=rx=>result.map_err(|_|GuiSessionError::ScopeUnconfirmed)?,_ = deadline=>return Err(GuiSessionError::ScopeUnconfirmed)};
        if !self.shared.stamp.same(&receipt.stamp) {
            return Err(GuiSessionError::ScopeUnconfirmed);
        }
        let end = receipt.end();
        self.joined = Some(receipt);
        Ok(end)
    }
    pub fn release_joined(&mut self, owner: &mut SessionOwner) -> bool {
        if !self.same_owner(owner) {
            return false;
        }
        let Some(receipt) = self.joined.take() else {
            return false;
        };
        owner.release_joined(receipt)
    }
}
impl Drop for NativeSession {
    fn drop(&mut self) {
        self.request_stop();
    }
}

#[expect(
    deprecated,
    reason = "pinned connector Config literal includes deprecated audio flag"
)]
fn config(width: u16, height: u16) -> connector::Config {
    connector::Config {
        credentials: connector::Credentials::UsernamePassword {
            username: String::new(),
            password: String::new(),
        },
        domain: None,
        enable_tls: false,
        enable_credssp: true,
        enable_standard_rdp_security: false,
        keyboard_type: KeyboardType::IBM_ENHANCED,
        keyboard_subtype: 0,
        // Match the bridge's reviewed US semantic Set-1 mapping. This is a
        // client layout request, not evidence of the remote active layout.
        keyboard_layout: 0x0409,
        keyboard_functional_keys_count: 12,
        connection_type: ConnectionType::Lan,
        ime_file_name: String::new(),
        dig_product_id: String::new(),
        desktop_size: connector::DesktopSize { width, height },
        monitor_layout: None,
        bitmap: None,
        client_build: 0,
        client_name: "nexaterm".into(),
        client_dir: String::new(),
        platform: MajorPlatformType::UNIX,
        minor_platform: MinorPlatformType::UNSPECIFIED,
        enable_server_pointer: false,
        request_data: Some(ironrdp_pdu::nego::NegoRequestData::cookie(
            "nexaterm".to_owned(),
        )),
        autologon: false,
        enable_audio_playback: false,
        enable_audio_capture: false,
        redirect_multiple_audio_devices: false,
        audio_playback_mode: None,
        compression_type: None,
        pointer_software_rendering: false,
        multitransport_flags: None,
        support_dyn_vc_gfx_protocol: false,
        rdp_version: RdpVersion::V5_PLUS,
        performance_flags: PerformanceFlags::default(),
        desktop_scale_factor: 0,
        desktop_physical_size: None,
        desktop_orientation: None,
        device_scale_factor: None,
        monitor_extended_layout: None,
        relative_mouse_input: false,
        hardware_id: None,
        license_cache: None,
        timezone_info: TimezoneInfo::default(),
        dynamic_time_zone: None,
        alternate_shell: String::new(),
        work_dir: String::new(),
        remote_application_mode: false,
        rail_support_level: RailSupportLevel::empty(),
    }
}

struct NoNetwork;
impl NetworkClient for NoNetwork {
    async fn send(
        &mut self,
        _: &connector::sspi::generator::NetworkRequest,
    ) -> connector::ConnectorResult<Vec<u8>> {
        Err(connector::ConnectorError::reason(
            "adapter",
            "external auth network denied",
        ))
    }
}
struct ScopedConnector(connector::ClientConnector);
impl ScopedConnector {
    // Only called after the same TLS peer, CA/SAN and exact leaf pin are
    // verified and the one-shot supplier has returned within its deadline.
    fn use_credential(&mut self, credential: RdpCredential) {
        self.0.config.credentials = connector::Credentials::UsernamePassword {
            username: credential.username.to_string(),
            password: credential.password.to_string(),
        };
        self.0.config.domain = credential.domain.as_ref().map(|value| value.to_string());
    }
    fn scrub_password(&mut self) {
        if let connector::Credentials::UsernamePassword { password, .. } =
            &mut self.0.config.credentials
        {
            password.zeroize();
        }
    }
    fn scrub_credentials(&mut self) {
        self.scrub_password();
        if let connector::Credentials::UsernamePassword { username, .. } =
            &mut self.0.config.credentials
        {
            username.zeroize();
        }
        if let Some(mut domain) = self.0.config.domain.take() {
            domain.zeroize();
        }
    }
}
impl Drop for ScopedConnector {
    fn drop(&mut self) {
        self.scrub_credentials();
    }
}
struct ScopedBuf(WriteBuf);
impl Drop for ScopedBuf {
    fn drop(&mut self) {
        std::mem::replace(&mut self.0, WriteBuf::new())
            .into_inner()
            .zeroize();
    }
}

// Exact initialized-pixel coverage; do not use the old merged damage bounding
// box. The companion strict IronRDP patch reports individual applied tiles and
// disables widening. Linear bitset, maximum 1920*1080/8 rounded up. No full-frame
// snapshot is published before all pixels are initialized.
struct Coverage {
    width: u16,
    height: u16,
    words: Vec<u64>,
    remaining: usize,
}
impl Coverage {
    fn new(width: u16, height: u16) -> Self {
        let n = usize::from(width) * usize::from(height);
        Self {
            width,
            height,
            words: vec![0; n.div_ceil(64)],
            remaining: n,
        }
    }
    fn mark(&mut self, r: &InclusiveRectangle) -> Result<()> {
        ensure!(
            r.left <= r.right
                && r.top <= r.bottom
                && r.right < self.width
                && r.bottom < self.height,
            "invalid damage"
        );
        if self.remaining == 0 {
            return Ok(());
        }
        for y in r.top..=r.bottom {
            let row = usize::from(y) * usize::from(self.width);
            let mut pos = row + usize::from(r.left);
            let end = row + usize::from(r.right) + 1;
            while pos < end {
                let offset = pos % 64;
                let n = (end - pos).min(64 - offset);
                let mask = (u64::MAX >> (64 - n)) << offset;
                let word = &mut self.words[pos / 64];
                self.remaining -= ((!*word) & mask).count_ones() as usize;
                *word |= mask;
                pos += n;
            }
        }
        Ok(())
    }
}

async fn run_stream<F, Fut>(
    shared: &Shared,
    review: EndpointReview,
    stream: TcpStream,
    supply: F,
) -> std::result::Result<(), SessionError>
where
    F: FnOnce(CredentialReview) -> Fut,
    Fut: Future<Output = std::result::Result<RdpCredential, SessionError>>,
{
    if review.summary.route != Route::SuppliedLoopbackFixture {
        return Err(SessionError::RemoteAdmissionDisabled);
    }
    if stream.peer_addr().ok() != Some(review.summary.endpoint) {
        return Err(SessionError::WrongEndpoint);
    }
    if !review.summary.endpoint.ip().is_loopback()
        || !stream.local_addr().is_ok_and(|x| x.ip().is_loopback())
    {
        return Err(SessionError::RemoteAdmissionDisabled);
    }
    let first_deadline = shared.connect_deadline;
    run_verified_stream(shared, review, stream, supply, first_deadline).await
}
async fn run_verified_stream<F, Fut>(
    shared: &Shared,
    review: EndpointReview,
    stream: TcpStream,
    supply: F,
    first_deadline: Instant,
) -> std::result::Result<(), SessionError>
where
    F: FnOnce(CredentialReview) -> Fut,
    Fut: Future<Output = std::result::Result<RdpCredential, SessionError>>,
{
    // Common exact peer and owner/deadline recheck before *any* protocol bytes.
    if stream.peer_addr().ok() != Some(review.summary.endpoint) {
        return Err(SessionError::WrongEndpoint);
    }
    if *shared.cancel.borrow() {
        return Err(SessionError::Cancelled);
    }
    if Instant::now() >= first_deadline {
        return Err(SessionError::Deadline);
    }
    let result = timeout_at(first_deadline, authenticate(shared, review, stream, supply))
        .await
        .map_err(|_| SessionError::Deadline)??;
    drive_active(shared, result.0, result.1, first_deadline)
        .await
        .map_err(|_| SessionError::Protocol)
}
type TlsFramed = TokioFramed<tokio_rustls::client::TlsStream<TcpStream>>;
async fn authenticate<F, Fut>(
    shared: &Shared,
    review: EndpointReview,
    stream: TcpStream,
    supply: F,
) -> std::result::Result<(TlsFramed, connector::ConnectionResult), SessionError>
where
    F: FnOnce(CredentialReview) -> Fut,
    Fut: Future<Output = std::result::Result<RdpCredential, SessionError>>,
{
    let protocol_err = |_| SessionError::Protocol;
    let EndpointReview { summary, roots } = review;
    stream
        .set_nodelay(true)
        .map_err(|_| SessionError::Protocol)?;
    let address = stream.local_addr().map_err(|_| SessionError::Protocol)?;
    let mut framed = TokioFramed::new(stream);
    framed
        .enable_strict_framing()
        .map_err(|_| SessionError::Protocol)?;
    let mut connector = ScopedConnector(connector::ClientConnector::new(
        config(summary.width, summary.height),
        address,
    ));
    connector
        .0
        .enable_strict_activation()
        .map_err(protocol_err)?;
    let upgrade = ironrdp_tokio::connect_begin(&mut framed, &mut connector.0)
        .await
        .map_err(protocol_err)?;
    let connector::ClientConnectorState::EnhancedSecurityUpgrade { selected_protocol } =
        &connector.0.state
    else {
        return Err(SessionError::Protocol);
    };
    let selected_protocol = *selected_protocol;
    if !matches!(
        selected_protocol,
        SecurityProtocol::HYBRID | SecurityProtocol::HYBRID_EX
    ) {
        return Err(SessionError::Authentication);
    }
    let (stream, leftover) = framed.into_inner();
    if !leftover.is_empty() {
        return Err(SessionError::Protocol);
    }
    #[allow(deprecated)]
    let provider: Arc<rustls::crypto::CryptoProvider> =
        rustls::crypto::ring::default_provider().into();
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| SessionError::Authentication)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let tls = TlsConnector::from(Arc::new(config))
        .connect(summary.identity.clone(), stream)
        .await
        .map_err(|_| SessionError::Authentication)?;
    if tls.get_ref().0.peer_addr().ok() != Some(summary.endpoint) {
        return Err(SessionError::WrongEndpoint);
    }
    let leaf = tls
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|x| x.first())
        .ok_or(SessionError::Authentication)?;
    let leaf_hash: [u8; 32] = Sha256::digest(leaf.as_ref()).into();
    if leaf_hash != summary.leaf_hash {
        return Err(SessionError::Authentication);
    }
    let parsed = x509_cert::Certificate::from_der(leaf.as_ref())
        .map_err(|_| SessionError::Authentication)?;
    let leaf_key = parsed
        .tbs_certificate()
        .subject_public_key_info()
        .subject_public_key
        .as_bytes()
        .ok_or(SessionError::Authentication)?
        .to_vec();
    let _upgraded = ironrdp_tokio::mark_as_upgraded(upgrade, &mut connector.0);
    if !connector.0.should_perform_credssp() {
        return Err(SessionError::Authentication);
    }
    let mut framed = TokioFramed::new(tls);
    framed
        .enable_strict_framing()
        .map_err(|_| SessionError::Protocol)?;
    // Credential supplier runs once, only after the verified CA/SAN AND exact
    // leaf pin on the same TLS stream. No retained or retried callback.
    if *shared.cancel.borrow() {
        return Err(SessionError::Cancelled);
    }
    if Instant::now() >= shared.connect_deadline {
        return Err(SessionError::Deadline);
    }
    let credential = supply(CredentialReview {
        summary: summary.clone(),
        protocol: selected_protocol,
    })
    .await?;
    if *shared.cancel.borrow() {
        return Err(SessionError::Cancelled);
    }
    if Instant::now() >= shared.connect_deadline {
        return Err(SessionError::Deadline);
    }
    connector.use_credential(credential);
    let mut buf = ScopedBuf(WriteBuf::new());
    let (sequence, request) = connector::credssp::CredsspSequence::init_for_connector(
        &connector.0,
        summary.identity_text.clone().into(),
        leaf_key,
        connector::credssp::CredsspAuth::Ntlm,
    )
    .map_err(|_| SessionError::Authentication)?;
    let sequence = ironrdp_tokio::perform_credssp_with_context(
        &mut framed,
        &mut NoNetwork,
        &mut buf.0,
        sequence,
        request,
    )
    .await
    .map_err(|_| SessionError::Authentication)?;
    connector
        .0
        .complete_credssp(sequence)
        .map_err(|_| SessionError::Authentication)?;
    // Never write the password again in ClientInfo; NLA delegated credentials.
    // ScopedConnector scrubs on error/cancel. Upstream SSPI/NTLM clones and
    // allocator pages are NOT established fully zeroized: production blocker.
    // Username and domain remain scoped for the post-CredSSP ClientInfo and
    // licensing protocol; these vendor clones are likewise not scrub-proven.
    connector.scrub_password();
    let connection = loop {
        if connector.0.should_perform_multitransport() {
            return Err(SessionError::Protocol);
        }
        ironrdp_tokio::single_sequence_step(&mut framed, &mut connector.0, &mut buf.0)
            .await
            .map_err(protocol_err)?;
        if let Some(outcome) = connector.0.state.take_outcome() {
            break outcome.into_connected().map_err(protocol_err)?;
        }
    };
    if !matches!(
        connection.selected_protocol,
        SecurityProtocol::HYBRID | SecurityProtocol::HYBRID_EX
    ) || connection.desktop_size.width != summary.width
        || connection.desktop_size.height != summary.height
    {
        return Err(SessionError::Protocol);
    }
    Ok((framed, connection))
}
async fn drive_active(
    shared: &Shared,
    mut framed: TlsFramed,
    connection: connector::ConnectionResult,
    first_deadline: Instant,
) -> Result<()> {
    let (w, h) = shared.summary.dimensions();
    {
        let mut state = shared.state.lock().map_err(|_| anyhow::anyhow!("state"))?;
        state.supported = connection
            .input_flags
            .intersects(InputFlags::FASTPATH_INPUT | InputFlags::FASTPATH_INPUT_2);
        state.horizontal_wheel_supported =
            connection.input_flags.contains(InputFlags::TS_MOUSE_HWHEEL);
    }
    let mut image = DecodedImage::new_bounded_rgba(w, h)?;
    let mut stage = ActiveStageBuilder {
        static_channels: connection.static_channels,
        user_channel_id: connection.user_channel_id,
        io_channel_id: connection.io_channel_id,
        message_channel_id: connection.message_channel_id,
        share_id: connection.share_id,
        compression_type: connection.compression_type,
        enable_server_pointer: connection.enable_server_pointer,
        pointer_software_rendering: connection.pointer_software_rendering,
    }
    .build();
    stage.enable_strict_bitmap(w, h)?;
    let mut coverage = Coverage::new(w, h);
    let mut count = 0usize;
    let mut first = false;
    loop {
        let (action, payload) = if !first {
            count += 1;
            ensure!(
                count <= 256 && Instant::now() < first_deadline,
                "no complete initial frame"
            );
            timeout_at(first_deadline, framed.read_pdu()).await??
        } else {
            tokio::select! {biased;_ = shared.input.notified()=>{shared.service(&mut framed).await?;continue;},p=framed.read_pdu()=>p?}
        };
        let outputs = stage.process(&mut image, action, &payload, framed.last_read_at())?;
        let mut graphics = false;
        for output in outputs {
            match output {
                ActiveStageOutput::GraphicsUpdate(rect) => {
                    coverage.mark(&rect)?;
                    graphics = true;
                }
                ActiveStageOutput::ResponseFrame(bytes) => {
                    if first {
                        framed.write_all(&bytes).await?;
                    } else {
                        timeout_at(first_deadline, framed.write_all(&bytes)).await??;
                    }
                }
                ActiveStageOutput::SaveSessionInfo { .. } | ActiveStageOutput::SessionId(_) => {}
                _ => bail!("unapproved active transition"),
            }
        }
        if graphics && coverage.remaining == 0 {
            ensure!(first || Instant::now() < first_deadline, "late first frame");
            first = true;
            shared.publish(image.data())?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actual_connector_requests_reviewed_us_keyboard_layout() {
        // authenticate() constructs this same connector configuration. No
        // endpoint dial or remote keyboard-layout assertion is involved.
        let connector =
            connector::ClientConnector::new(config(640, 480), "127.0.0.1:3389".parse().unwrap());
        assert_eq!(connector.config.keyboard_layout, 0x0409);
        assert_eq!(connector.config.keyboard_type, KeyboardType::IBM_ENHANCED);
        assert_eq!(connector.config.keyboard_subtype, 0);
        assert_eq!(connector.config.keyboard_functional_keys_count, 12);
        assert!(connector.config.ime_file_name.is_empty());
    }

    #[test]
    fn optional_domain_is_bounded_unambiguous_and_scoped() {
        let make = |user: &str, domain: Option<&str>| {
            RdpCredential::new_with_domain(
                Zeroizing::new(user.to_owned()),
                Zeroizing::new("synthetic".to_owned()),
                domain.map(|d| Zeroizing::new(d.to_owned())),
            )
        };
        assert!(
            RdpCredential::new(
                Zeroizing::new("legacy\\user".into()),
                Zeroizing::new("synthetic".into()),
            )
            .unwrap()
            .domain
            .is_none()
        );
        assert!(make("legacy\\user", Some("")).unwrap().domain.is_none());
        assert!(make("user@example.invalid", None).is_ok());
        for invalid in ["\0", "\r", "\n", "a b", "a\\b", "a@b", "a/b"] {
            assert!(make("user", Some(invalid)).is_err());
        }
        assert!(make("user", Some(&"x".repeat(257))).is_err());
        assert!(make("user", Some(&"x".repeat(256))).is_ok());
        assert!(make("legacy\\user", Some(".")).is_err());
        assert!(make("legacy\\user", Some("DOMAIN")).is_err());
        let mut scoped = ScopedConnector(connector::ClientConnector::new(
            config(3, 2),
            "127.0.0.1:3389".parse().unwrap(),
        ));
        assert!(scoped.0.config.domain.is_none());
        // This is a synthetic config projection only, never a network attempt.
        scoped.use_credential(make("user@example.invalid", Some("MicrosoftAccount")).unwrap());
        assert_eq!(scoped.0.config.domain.as_deref(), Some("MicrosoftAccount"));
        assert!(matches!(&scoped.0.config.credentials,
            connector::Credentials::UsernamePassword { username, password }
            if username == "user@example.invalid" && password == "synthetic"));
        scoped.scrub_password();
        assert_eq!(scoped.0.config.domain.as_deref(), Some("MicrosoftAccount"));
        assert!(matches!(&scoped.0.config.credentials,
            connector::Credentials::UsernamePassword { password, .. } if password.is_empty()));
        scoped.scrub_credentials();
        assert!(scoped.0.config.domain.is_none());
        assert!(matches!(&scoped.0.config.credentials,
            connector::Credentials::UsernamePassword { username, password }
            if username.is_empty() && password.is_empty()));
    }

    #[test]
    fn coverage_disjoint_holes_and_overlap_do_not_claim_complete() {
        let mut c = Coverage::new(130, 2);
        let rect = |left, right, top, bottom| InclusiveRectangle {
            left,
            right,
            top,
            bottom,
        };
        c.mark(&rect(0, 63, 0, 1)).unwrap();
        c.mark(&rect(65, 129, 0, 1)).unwrap();
        assert_eq!(c.remaining, 2);
        c.mark(&rect(0, 63, 0, 1)).unwrap();
        assert_eq!(c.remaining, 2);
        c.mark(&rect(64, 64, 0, 1)).unwrap();
        assert_eq!(c.remaining, 0);
        assert!(c.mark(&rect(130, 130, 0, 0)).is_err());
    }
    #[test]
    fn owner_identity_frame_and_dropped_attempt_fail_closed() {
        let ca = rcgen::generate_simple_self_signed(vec!["fixture.invalid".into()]).unwrap();
        let review = || {
            EndpointReview::new(
                "127.0.0.1:3389".parse().unwrap(),
                "fixture.invalid".into(),
                vec![ca.cert.der().clone()],
                [1; 32],
                (3, 2),
                Access::Interactive,
                Mode::NlaOnly,
                Duration::from_secs(5),
            )
            .unwrap()
            .confirm()
        };
        let mut owner = SessionOwner::default();
        let a = owner.reserve(review()).unwrap();
        assert!(owner.reserve(review()).is_err());
        a.shared.publish(&[0; 24]).unwrap();
        let f = owner.take_latest().unwrap();
        let mut other = SessionOwner::default();
        let b = other.reserve(review()).unwrap();
        assert!(!other.frame_is_current(&f));
        assert!(!owner.enable_reviewed_input(&f));
        drop(a);
        assert!(!owner.frame_is_current(&f));
        assert!(owner.reserve(review()).is_err());
        drop(b);
    }
}

#[cfg(all(test, feature = "reviewed-direct-dial"))]
mod direct_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    fn review(endpoint: SocketAddr, lease: Duration) -> DirectEndpointReview {
        let ca = rcgen::generate_simple_self_signed(vec!["fixture.invalid".into()]).unwrap();
        DirectEndpointReview::new(
            endpoint,
            "fixture.invalid".into(),
            vec![ca.cert.der().clone()],
            [1; 32],
            (3, 2),
            Access::ViewOnly,
            Mode::NlaOnly,
            lease,
        )
        .unwrap()
    }
    async fn no_credentials(
        _: CredentialReview,
    ) -> std::result::Result<RdpCredential, SessionError> {
        panic!("credential callback must not run")
    }
    #[test]
    fn direct_review_rejects_ambiguous_numeric_ip_and_wrong_ip_identity() {
        let ca = rcgen::generate_simple_self_signed(vec!["fixture.invalid".into()]).unwrap();
        let check = |endpoint, identity| {
            DirectEndpointReview::new(
                endpoint,
                identity,
                vec![ca.cert.der().clone()],
                [1; 32],
                (3, 2),
                Access::ViewOnly,
                Mode::NlaOnly,
                Duration::from_secs(1),
            )
        };
        let mapped = "[::ffff:127.0.0.1]:3389".parse().unwrap();
        let scoped = SocketAddr::V6(std::net::SocketAddrV6::new(
            "fe80::1".parse().unwrap(),
            3389,
            0,
            4,
        ));
        assert!(check(mapped, "fixture.invalid".into()).is_err());
        assert!(check(scoped, "fixture.invalid".into()).is_err());
        assert!(check("127.0.0.1:3389".parse().unwrap(), "127.0.0.2".into()).is_err());
        assert!(check("127.0.0.1:3389".parse().unwrap(), "fixture.invalid".into()).is_ok());
    }
    #[test]
    fn direct_review_preserves_fixed_preset_and_rejects_invalid_dimensions() {
        let ca = rcgen::generate_simple_self_signed(vec!["fixture.invalid".into()]).unwrap();
        let review = |dimensions| {
            DirectEndpointReview::new(
                "127.0.0.1:3389".parse().unwrap(),
                "fixture.invalid".into(),
                vec![ca.cert.der().clone()],
                [1; 32],
                dimensions,
                Access::ViewOnly,
                Mode::NlaOnly,
                Duration::from_secs(1800),
            )
        };
        for dimensions in [(1024, 768), (1280, 720), (1920, 1080)] {
            let approved = review(dimensions).unwrap();
            assert_eq!(approved.summary().dimensions(), dimensions);
            assert_eq!(approved.confirm().0.summary().dimensions(), dimensions);
        }
        for dimensions in [(0, 720), (1280, 0), (1921, 1080), (1920, 1081)] {
            assert!(matches!(
                review(dimensions),
                Err(SessionError::InvalidReview)
            ));
        }
    }
    #[tokio::test]
    async fn direct_exact_one_dial_failure_and_owner_receipt() {
        let endpoint = "127.0.0.1:3389".parse().unwrap();
        let mut owner = SessionOwner::default();
        let mut other = SessionOwner::default();
        let a = owner
            .reserve_direct(review(endpoint, Duration::from_secs(1)).confirm())
            .unwrap();
        let b = other
            .reserve_direct(review(endpoint, Duration::from_secs(1)).confirm())
            .unwrap();
        assert!(
            owner
                .reserve_direct(review(endpoint, Duration::from_secs(1)).confirm())
                .is_err()
        );
        // A failure cannot fall through to another address/protocol/attempt.
        let calls = AtomicUsize::new(0);
        let calls_ref = &calls;
        let receipt = a
            .run_with_dial(
                |addr| async move {
                    assert_eq!(addr, endpoint);
                    calls_ref.fetch_add(1, Ordering::SeqCst);
                    Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionRefused,
                        "fixture",
                    ))
                },
                no_credentials,
            )
            .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(receipt.end(), SessionEnd::Failed(SessionError::DialFailed));
        assert!(owner.release_joined(receipt));
        drop(b);
    }
    #[tokio::test]
    async fn direct_cancelled_or_expired_before_dial_zero_calls() {
        let endpoint = "127.0.0.1:3389".parse().unwrap();
        for expired in [false, true] {
            let mut owner = SessionOwner::default();
            let a = owner
                .reserve_direct(
                    review(
                        endpoint,
                        if expired {
                            Duration::from_millis(5)
                        } else {
                            Duration::from_secs(1)
                        },
                    )
                    .confirm(),
                )
                .unwrap();
            if expired {
                tokio::time::sleep(Duration::from_millis(15)).await;
            } else {
                owner.cancel_current();
            }
            let receipt = a
                .run_with_dial(
                    |_| async { panic!("must not dial after cancellation or expiration") },
                    no_credentials,
                )
                .await;
            assert_eq!(
                receipt.end(),
                if expired {
                    SessionEnd::Failed(SessionError::Deadline)
                } else {
                    SessionEnd::Stopped
                }
            );
            assert!(owner.release_joined(receipt));
        }
    }
    #[tokio::test]
    async fn direct_inflight_cancel_and_deadline_drops_exact_dial_future() {
        let endpoint = "127.0.0.1:3389".parse().unwrap();
        for expired in [false, true] {
            let mut owner = SessionOwner::default();
            let a = owner
                .reserve_direct(
                    review(
                        endpoint,
                        if expired {
                            Duration::from_millis(100)
                        } else {
                            Duration::from_secs(1)
                        },
                    )
                    .confirm(),
                )
                .unwrap();
            let calls = AtomicUsize::new(0);
            let dropped = AtomicUsize::new(0);
            struct Lease<'a>(&'a AtomicUsize);
            impl Drop for Lease<'_> {
                fn drop(&mut self) {
                    self.0.fetch_add(1, Ordering::SeqCst);
                }
            }
            let calls_ref = &calls;
            let dropped_ref = &dropped;
            let run = a.run_with_dial(
                |addr| async move {
                    assert_eq!(addr, endpoint);
                    let _lease = Lease(dropped_ref);
                    calls_ref.fetch_add(1, Ordering::SeqCst);
                    std::future::pending::<std::io::Result<TcpStream>>().await
                },
                no_credentials,
            );
            let cancel = async {
                if !expired {
                    let until = Instant::now() + Duration::from_millis(500);
                    while calls.load(Ordering::SeqCst) == 0 {
                        assert!(Instant::now() < until, "mock dial was never polled");
                        tokio::task::yield_now().await;
                    }
                    owner.cancel_current();
                }
            };
            let (receipt, ()) = tokio::join!(run, cancel);
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert_eq!(dropped.load(Ordering::SeqCst), 1);
            assert_eq!(
                receipt.end(),
                if expired {
                    SessionEnd::Failed(SessionError::Deadline)
                } else {
                    SessionEnd::Stopped
                }
            );
            assert!(owner.release_joined(receipt));
        }
    }
    #[tokio::test]
    #[ignore = "wrong-peer fixture uses numeric loopback only, no egress"]
    async fn direct_wrong_peer_rejects_before_any_rdp_or_credentials() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let actual = listener.local_addr().unwrap();
        let reviewed =
            SocketAddr::new(actual.ip(), if actual.port() == 3389 { 3390 } else { 3389 });
        let mut owner = SessionOwner::default();
        let a = owner
            .reserve_direct(review(reviewed, Duration::from_secs(2)).confirm())
            .unwrap();
        let (receipt, accepted) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(
                a.run_with_dial(
                    |addr| async move {
                        assert_eq!(addr, reviewed);
                        TcpStream::connect(actual).await
                    },
                    no_credentials
                ),
                listener.accept()
            )
        })
        .await
        .unwrap();
        assert_eq!(
            receipt.end(),
            SessionEnd::Failed(SessionError::WrongEndpoint)
        );
        assert!(owner.release_joined(receipt));
        let (mut tcp, _) = accepted.unwrap();
        use tokio::io::AsyncReadExt;
        let mut buf = [0; 1];
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), tcp.read(&mut buf))
                .await
                .unwrap()
                .unwrap(),
            0
        );
    }
}

#[cfg(test)]
mod gui_witness_tests {
    use super::*;
    fn review() -> ReviewedEndpoint {
        let ca = rcgen::generate_simple_self_signed(vec!["fixture.invalid".into()]).unwrap();
        EndpointReview::new(
            "127.0.0.1:3389".parse().unwrap(),
            "fixture.invalid".into(),
            vec![ca.cert.der().clone()],
            [1; 32],
            (3, 2),
            Access::Interactive,
            Mode::NlaOnly,
            Duration::from_secs(4),
        )
        .unwrap()
        .confirm()
    }
    #[derive(Default)]
    struct CaptureWriter {
        writes: Vec<Vec<u8>>,
        partial: bool,
    }
    impl FramedWrite for CaptureWriter {
        type WriteAllFut<'write> = std::future::Ready<std::io::Result<()>>;
        fn write_all<'a>(&'a mut self, bytes: &'a [u8]) -> Self::WriteAllFut<'a> {
            if self.partial {
                self.writes.push(bytes[..1].to_vec());
                std::future::ready(Err(std::io::Error::other("synthetic partial write")))
            } else {
                self.writes.push(bytes.to_vec());
                std::future::ready(Ok(()))
            }
        }
    }

    fn modifier_frame(handle: &NativeSession, owner: &SessionOwner) -> FrameWitness {
        handle.shared.state.lock().unwrap().supported = true;
        handle.shared.publish(&[1; 24]).unwrap();
        let FramePoll::Frame(frame) = handle.poll_frame(owner) else {
            panic!("no frame");
        };
        let (witness, _) = frame.into_render_parts();
        assert!(handle.grant_manual_witness(owner, &witness));
        witness
    }

    #[tokio::test]
    async fn logical_modifier_exact_local_writes_order_and_exclusive_scope() {
        use ironrdp_pdu::input::fast_path::{FastPathInputEvent as Event, KeyboardFlags};
        let mut owner = SessionOwner::default();
        let (handle, _runner) = owner.reserve(review()).unwrap().into_gui_runner();
        let witness = modifier_frame(&handle, &owner);
        let lease = handle
            .begin_logical_modifier_lease(&owner, &witness)
            .unwrap();
        let all = ReviewedLogicalModifiers {
            shift: true,
            ctrl: true,
            alt: true,
        };
        let none = ReviewedLogicalModifiers::default();
        let mut writer = CaptureWriter::default();
        for (desired, code, release) in [
            (all, 0x2a, false),
            (all, 0x1d, false),
            (all, 0x38, false),
            (none, 0x38, true),
            (none, 0x1d, true),
            (none, 0x2a, true),
        ] {
            let ticket = handle
                .submit_logical_modifier(&owner, &witness, &lease, desired)
                .unwrap()
                .unwrap();
            assert!(matches!(
                handle.poll_logical_modifier(&owner, &lease, &ticket),
                InputPoll::Pending
            ));
            assert!(
                handle
                    .submit_manual_witness(&owner, &witness, ManualInput::Move { x: 1, y: 1 })
                    .is_err()
            );
            handle.shared.service(&mut writer).await.unwrap();
            let flags = if release {
                KeyboardFlags::RELEASE
            } else {
                KeyboardFlags::empty()
            };
            let expected =
                ironrdp_session::encode_fastpath_input(&[Event::KeyboardEvent(flags, code)])
                    .unwrap();
            assert_eq!(writer.writes.last().unwrap(), &expected[0]);
            assert!(matches!(
                handle.poll_logical_modifier(&owner, &lease, &ticket),
                InputPoll::WrittenLocally
            ));
        }
        assert!(
            handle
                .submit_logical_modifier(&owner, &witness, &lease, none)
                .unwrap()
                .is_none()
        );
        assert_eq!(writer.writes.len(), 6);
        assert!(handle.revoke_manual(&owner));
        assert!(
            handle
                .submit_logical_modifier(&owner, &witness, &lease, all)
                .is_err()
        );
        assert!(handle.grant_manual_witness(&owner, &witness));
        let newer = handle
            .begin_logical_modifier_lease(&owner, &witness)
            .unwrap();
        assert!(
            handle
                .submit_logical_modifier(&owner, &witness, &lease, all)
                .is_err()
        );
        assert!(
            handle
                .submit_logical_modifier(&owner, &witness, &newer, none)
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn logical_modifier_partial_release_is_unknown_and_terminal() {
        let mut owner = SessionOwner::default();
        let (handle, _runner) = owner.reserve(review()).unwrap().into_gui_runner();
        let witness = modifier_frame(&handle, &owner);
        let lease = handle
            .begin_logical_modifier_lease(&owner, &witness)
            .unwrap();
        let shift = ReviewedLogicalModifiers {
            shift: true,
            ..Default::default()
        };
        let ticket = handle
            .submit_logical_modifier(&owner, &witness, &lease, shift)
            .unwrap()
            .unwrap();
        let mut writer = CaptureWriter::default();
        handle.shared.service(&mut writer).await.unwrap();
        assert!(matches!(
            handle.poll_logical_modifier(&owner, &lease, &ticket),
            InputPoll::WrittenLocally
        ));
        let ticket = handle
            .submit_logical_modifier(&owner, &witness, &lease, Default::default())
            .unwrap()
            .unwrap();
        writer.partial = true;
        assert!(handle.shared.service(&mut writer).await.is_err());
        assert!(matches!(
            handle.poll_logical_modifier(&owner, &lease, &ticket),
            InputPoll::Unconfirmed
        ));
        assert_eq!(handle.shared.state.lock().unwrap().modifier_bits, 1);
        assert!(
            handle
                .submit_logical_modifier(&owner, &witness, &lease, Default::default())
                .is_err()
        );
        assert_eq!(writer.writes.len(), 2);
        assert!(matches!(handle.poll_frame(&owner), FramePoll::Retired));
    }

    #[tokio::test]
    async fn logical_modifier_scope_revocation_owner_and_held_ordinary_input() {
        let mut owner = SessionOwner::default();
        let (handle, _runner) = owner.reserve(review()).unwrap().into_gui_runner();
        let witness = modifier_frame(&handle, &owner);
        let mut writer = CaptureWriter::default();
        for (down, up) in [
            (
                ManualInput::Key {
                    code: 0x1e,
                    release: false,
                },
                ManualInput::Key {
                    code: 0x1e,
                    release: true,
                },
            ),
            (
                ManualInput::Left {
                    x: 1,
                    y: 1,
                    down: true,
                },
                ManualInput::Left {
                    x: 1,
                    y: 1,
                    down: false,
                },
            ),
        ] {
            let id = handle
                .submit_manual_witness(&owner, &witness, down)
                .unwrap();
            handle.shared.service(&mut writer).await.unwrap();
            assert!(matches!(
                handle.poll_input(&owner, id),
                InputPoll::WrittenLocally
            ));
            assert!(
                handle
                    .begin_logical_modifier_lease(&owner, &witness)
                    .is_err()
            );
            let id = handle.submit_manual_witness(&owner, &witness, up).unwrap();
            handle.shared.service(&mut writer).await.unwrap();
            assert!(matches!(
                handle.poll_input(&owner, id),
                InputPoll::WrittenLocally
            ));
        }
        let lease = handle
            .begin_logical_modifier_lease(&owner, &witness)
            .unwrap();
        let other = SessionOwner::default();
        let shift = ReviewedLogicalModifiers {
            shift: true,
            ..Default::default()
        };
        assert!(
            handle
                .submit_logical_modifier(&other, &witness, &lease, shift)
                .is_err()
        );
        let ticket = handle
            .submit_logical_modifier(&owner, &witness, &lease, shift)
            .unwrap()
            .unwrap();
        assert!(!handle.revoke_manual(&owner));
        assert!(matches!(
            handle.poll_logical_modifier(&owner, &lease, &ticket),
            InputPoll::Unconfirmed
        ));
        handle.shared.service(&mut writer).await.unwrap();
        assert_eq!(writer.writes.len(), 4);
        assert!(matches!(handle.poll_frame(&owner), FramePoll::Retired));
    }

    #[tokio::test]
    async fn logical_modifier_frame_change_does_not_cross_scope() {
        let mut owner = SessionOwner::default();
        let (handle, _runner) = owner.reserve(review()).unwrap().into_gui_runner();
        let witness = modifier_frame(&handle, &owner);
        let lease = handle
            .begin_logical_modifier_lease(&owner, &witness)
            .unwrap();
        let newer = modifier_frame(&handle, &owner);
        assert!(
            handle
                .submit_logical_modifier(&owner, &newer, &lease, Default::default())
                .is_err()
        );
        let lease = handle.begin_logical_modifier_lease(&owner, &newer).unwrap();
        let ticket = handle
            .submit_logical_modifier(
                &owner,
                &newer,
                &lease,
                ReviewedLogicalModifiers {
                    shift: true,
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();
        assert!(handle.shared.publish(&[2; 24]).is_err());
        assert!(matches!(
            handle.poll_logical_modifier(&owner, &lease, &ticket),
            InputPoll::Unconfirmed
        ));
        let mut writer = CaptureWriter::default();
        handle.shared.service(&mut writer).await.unwrap();
        assert!(writer.writes.is_empty());
    }

    #[tokio::test]
    async fn logical_modifier_busy_wrong_ticket_and_wrong_generation_do_not_rearm() {
        for busy in [true, false] {
            let mut owner = SessionOwner::default();
            let (handle, _runner) = owner.reserve(review()).unwrap().into_gui_runner();
            let witness = modifier_frame(&handle, &owner);
            let lease = handle
                .begin_logical_modifier_lease(&owner, &witness)
                .unwrap();
            let mut old_stamp = lease.stamp.clone();
            old_stamp.generation += 1;
            let wrong_generation = LogicalModifierLease {
                stamp: old_stamp,
                sequence: lease.sequence,
                scope: lease.scope.clone(),
                shared: lease.shared.clone(),
            };
            let desired = ReviewedLogicalModifiers {
                shift: true,
                ..Default::default()
            };
            assert!(
                handle
                    .submit_logical_modifier(&owner, &witness, &wrong_generation, desired)
                    .is_err()
            );
            let ticket = handle
                .submit_logical_modifier(&owner, &witness, &lease, desired)
                .unwrap()
                .unwrap();
            let mut writer = CaptureWriter::default();
            if busy {
                assert!(
                    handle
                        .submit_logical_modifier(&owner, &witness, &lease, desired)
                        .is_err()
                );
            } else {
                handle.shared.service(&mut writer).await.unwrap();
                let wrong_ticket = LogicalModifierTicket {
                    id: ticket.id + 1,
                    scope: lease.scope.clone(),
                };
                assert!(matches!(
                    handle.poll_logical_modifier(&owner, &lease, &wrong_ticket),
                    InputPoll::Unconfirmed
                ));
            }
            assert!(matches!(
                handle.poll_logical_modifier(&owner, &lease, &ticket),
                InputPoll::Unconfirmed
            ));
            assert!(matches!(handle.poll_frame(&owner), FramePoll::Retired));
            handle.shared.service(&mut writer).await.unwrap();
            assert_eq!(writer.writes.len(), usize::from(!busy));
        }
    }

    #[tokio::test]
    async fn logical_modifier_drop_neutral_and_old_lease_cannot_cancel_new() {
        let mut owner = SessionOwner::default();
        let (handle, _runner) = owner.reserve(review()).unwrap().into_gui_runner();
        let witness = modifier_frame(&handle, &owner);
        let neutral = handle
            .begin_logical_modifier_lease(&owner, &witness)
            .unwrap();
        drop(neutral);
        {
            let state = handle.shared.state.lock().unwrap();
            assert!(state.modifier_scope.is_none());
            assert!(!state.enabled);
            assert!(state.granted_sequence.is_none());
            assert!(state.end.is_none());
        }
        assert!(handle.grant_manual_witness(&owner, &witness));
        let old = handle
            .begin_logical_modifier_lease(&owner, &witness)
            .unwrap();
        assert!(handle.revoke_manual(&owner));
        assert!(handle.grant_manual_witness(&owner, &witness));
        let newer = handle
            .begin_logical_modifier_lease(&owner, &witness)
            .unwrap();
        {
            // A stale token must not cancel a new same-run scope even when
            // the state lock is held and submit takes the contended path.
            let _locked = handle.shared.state.lock().unwrap();
            assert!(
                handle
                    .submit_logical_modifier(&owner, &witness, &old, Default::default())
                    .is_err()
            );
            assert!(!*handle.shared.cancel.borrow());
        }
        assert!(
            handle
                .submit_logical_modifier(&owner, &witness, &old, Default::default())
                .is_err()
        );
        drop(old);
        assert!(!*handle.shared.cancel.borrow());
        assert!(
            handle
                .submit_logical_modifier(&owner, &witness, &newer, Default::default())
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn logical_modifier_drop_held_or_queued_closes_exact_run() {
        for locally_written in [false, true] {
            let mut owner = SessionOwner::default();
            let (handle, _runner) = owner.reserve(review()).unwrap().into_gui_runner();
            let witness = modifier_frame(&handle, &owner);
            let lease = handle
                .begin_logical_modifier_lease(&owner, &witness)
                .unwrap();
            let desired = ReviewedLogicalModifiers {
                shift: true,
                ..Default::default()
            };
            let ticket = handle
                .submit_logical_modifier(&owner, &witness, &lease, desired)
                .unwrap()
                .unwrap();
            let mut writer = CaptureWriter::default();
            if locally_written {
                handle.shared.service(&mut writer).await.unwrap();
                assert!(matches!(
                    handle.poll_logical_modifier(&owner, &lease, &ticket),
                    InputPoll::WrittenLocally
                ));
            }
            drop(lease);
            assert!(*handle.shared.cancel.borrow());
            assert!(matches!(handle.poll_frame(&owner), FramePoll::Retired));
            handle.shared.service(&mut writer).await.unwrap();
            assert_eq!(writer.writes.len(), usize::from(locally_written));
        }
    }

    struct PausedWriter(bool);
    impl FramedWrite for PausedWriter {
        type WriteAllFut<'write> = std::future::Pending<std::io::Result<()>>;
        fn write_all<'a>(&'a mut self, _: &'a [u8]) -> Self::WriteAllFut<'a> {
            self.0 = true;
            std::future::pending()
        }
    }

    #[tokio::test]
    async fn logical_modifier_drop_inflight_unknown_never_replays() {
        let mut owner = SessionOwner::default();
        let (handle, _runner) = owner.reserve(review()).unwrap().into_gui_runner();
        let witness = modifier_frame(&handle, &owner);
        let lease = handle
            .begin_logical_modifier_lease(&owner, &witness)
            .unwrap();
        let desired = ReviewedLogicalModifiers {
            shift: true,
            ..Default::default()
        };
        let _ticket = handle
            .submit_logical_modifier(&owner, &witness, &lease, desired)
            .unwrap()
            .unwrap();
        let mut writer = PausedWriter(false);
        {
            let service = handle.shared.service(&mut writer);
            tokio::pin!(service);
            tokio::select! { biased;
                _ = &mut service => panic!("unexpected write completion"),
                _ = tokio::task::yield_now() => {}
            }
            assert!(handle.shared.state.lock().unwrap().inflight.is_some());
            drop(lease);
            assert!(*handle.shared.cancel.borrow());
            assert!(matches!(handle.poll_frame(&owner), FramePoll::Retired));
        }
        assert!(writer.0);
        let mut second = CaptureWriter::default();
        handle.shared.service(&mut second).await.unwrap();
        assert!(second.writes.is_empty());
    }

    #[tokio::test]
    async fn logical_modifier_drop_contended_signals_without_rearming() {
        let mut owner = SessionOwner::default();
        let (handle, _runner) = owner.reserve(review()).unwrap().into_gui_runner();
        let witness = modifier_frame(&handle, &owner);
        let lease = handle
            .begin_logical_modifier_lease(&owner, &witness)
            .unwrap();
        {
            let state = handle.shared.state.lock().unwrap();
            // Drop must never wait for its own contended mutex.
            drop(lease);
            assert!(*handle.shared.cancel.borrow());
            assert!(!state.modifier_scope.as_ref().unwrap().active());
        }
        assert!(!handle.grant_manual_witness(&owner, &witness));
        assert!(
            handle
                .begin_logical_modifier_lease(&owner, &witness)
                .is_err()
        );
        // Worker cancellation owns terminal cleanup. A racing frame publish
        // must not clear the retired scope and allow a newer grant.
        assert!(handle.shared.publish(&[2; 24]).is_err());
        assert!(matches!(handle.poll_frame(&owner), FramePoll::Retired));
    }

    #[tokio::test]
    async fn gui_witness_moves_pixels_exact_owner_and_no_rearm() {
        let mut owner = SessionOwner::default();
        let a = owner.reserve(review()).unwrap();
        let (mut handle, runner) = a.into_gui_runner();
        let mut other = SessionOwner::default();
        let other_attempt = other.reserve(review()).unwrap();
        handle.shared.state.lock().unwrap().supported = true;
        handle.shared.publish(&[1; 24]).unwrap();
        let FramePoll::Frame(frame) = handle.poll_frame(&owner) else {
            panic!("missing frame")
        };
        let (first, pixels) = frame.into_render_parts();
        assert_eq!(pixels, vec![1; 24]);
        assert!(handle.frame_witness_is_current(&owner, &first));
        assert!(!handle.frame_witness_is_current(&other, &first));
        assert!(
            handle
                .submit_manual_witness(
                    &other,
                    &first,
                    ManualInput::Right {
                        x: 1,
                        y: 1,
                        down: true
                    }
                )
                .is_err()
        );
        assert!(
            handle
                .submit_manual_witness(
                    &owner,
                    &first,
                    ManualInput::Middle {
                        x: 1,
                        y: 1,
                        down: true
                    }
                )
                .is_err()
        );
        assert!(
            handle
                .submit_manual_witness(
                    &owner,
                    &first,
                    ManualInput::VerticalWheel {
                        x: 1,
                        y: 1,
                        direction: VerticalWheelDirection::Up
                    }
                )
                .is_err()
        );
        assert!(
            handle
                .submit_manual_witness(&owner, &first, ManualInput::Move { x: 1, y: 1 })
                .is_err()
        );
        assert!(handle.grant_manual_witness(&owner, &first));
        assert!(handle.revoke_manual(&owner));
        assert!(
            handle
                .submit_manual_witness(&owner, &first, ManualInput::Move { x: 1, y: 1 })
                .is_err()
        );
        assert!(handle.grant_manual_witness(&owner, &first));
        handle.shared.publish(&[2; 24]).unwrap();
        let FramePoll::Frame(frame) = handle.poll_frame(&owner) else {
            panic!("missing newer frame")
        };
        let (second, pixels) = frame.into_render_parts();
        assert_eq!(pixels, vec![2; 24]);
        assert!(!handle.frame_witness_is_current(&owner, &first));
        assert!(handle.frame_witness_is_current(&owner, &second));
        assert!(
            handle
                .submit_manual_witness(
                    &owner,
                    &first,
                    ManualInput::Right {
                        x: 1,
                        y: 1,
                        down: false
                    }
                )
                .is_err()
        );
        assert!(
            handle
                .submit_manual_witness(
                    &owner,
                    &first,
                    ManualInput::VerticalWheel {
                        x: 1,
                        y: 1,
                        direction: VerticalWheelDirection::Down
                    }
                )
                .is_err()
        );
        assert!(
            handle
                .submit_manual_witness(&owner, &second, ManualInput::Move { x: 1, y: 1 })
                .is_err()
        );
        assert!(handle.grant_manual_witness(&owner, &second));
        let horizontal = ManualInput::HorizontalWheel {
            x: 1,
            y: 1,
            direction: HorizontalWheelDirection::Right,
        };
        // Fast-path input alone does not advertise horizontal wheel support.
        assert!(
            handle
                .submit_manual_witness(&owner, &second, horizontal)
                .is_err()
        );
        handle
            .shared
            .state
            .lock()
            .unwrap()
            .horizontal_wheel_supported = true;
        assert!(
            handle
                .submit_manual_witness(&other, &second, horizontal)
                .is_err()
        );
        assert!(
            handle
                .submit_manual_witness(&owner, &first, horizontal)
                .is_err()
        );
        let id = handle
            .submit_manual_witness(&owner, &second, horizontal)
            .unwrap();
        assert!(
            handle
                .submit_manual_witness(&owner, &second, horizontal)
                .is_err()
        );
        assert!(!handle.revoke_manual(&owner));
        assert!(matches!(
            handle.poll_input(&owner, id),
            InputPoll::Unconfirmed
        ));
        assert!(matches!(handle.poll_frame(&owner), FramePoll::Retired));
        drop(runner);
        assert_eq!(handle.join().await, Err(GuiSessionError::ScopeUnconfirmed));
        assert!(!handle.release_joined(&mut owner));
        assert!(owner.reserve(review()).is_err());
        drop(other_attempt);
    }
    #[tokio::test]
    async fn gui_navigation_exact_owner_frame_and_one_slot_no_replay() {
        let mut owner = SessionOwner::default();
        let (mut handle, runner) = owner.reserve(review()).unwrap().into_gui_runner();
        let mut other = SessionOwner::default();
        let other_attempt = other.reserve(review()).unwrap();
        handle.shared.state.lock().unwrap().supported = true;
        handle.shared.publish(&[1; 24]).unwrap();
        let FramePoll::Frame(frame) = handle.poll_frame(&owner) else {
            panic!("missing frame");
        };
        let (first, _) = frame.into_render_parts();
        let down = ManualInput::NavigationKey {
            key: NavigationKey::Left,
            release: false,
        };
        let up = ManualInput::NavigationKey {
            key: NavigationKey::Left,
            release: true,
        };
        assert!(handle.submit_manual_witness(&other, &first, down).is_err());
        assert!(handle.submit_manual_witness(&owner, &first, down).is_err());
        assert!(handle.grant_manual_witness(&owner, &first));
        handle.shared.publish(&[2; 24]).unwrap();
        let FramePoll::Frame(frame) = handle.poll_frame(&owner) else {
            panic!("missing newer frame");
        };
        let (second, _) = frame.into_render_parts();
        assert!(handle.submit_manual_witness(&owner, &first, down).is_err());
        assert!(handle.grant_manual_witness(&owner, &second));
        let id = handle.submit_manual_witness(&owner, &second, down).unwrap();
        assert!(handle.submit_manual_witness(&owner, &second, up).is_err());
        assert!(!handle.revoke_manual(&owner));
        assert!(matches!(
            handle.poll_input(&owner, id),
            InputPoll::Unconfirmed
        ));
        assert!(matches!(handle.poll_frame(&owner), FramePoll::Retired));
        drop(runner);
        drop(other_attempt);
        assert_eq!(handle.join().await, Err(GuiSessionError::ScopeUnconfirmed));
        assert!(!handle.release_joined(&mut owner));
    }

    #[tokio::test]
    async fn gui_join_timeout_retains_owner_no_false_receipt() {
        let mut owner = SessionOwner::default();
        let (mut handle, runner) = owner.reserve(review()).unwrap().into_gui_runner();
        handle.request_stop();
        assert_eq!(
            handle.join_bounded(std::future::ready(())).await,
            Err(GuiSessionError::ScopeUnconfirmed)
        );
        assert!(!handle.release_joined(&mut owner));
        assert!(owner.reserve(review()).is_err());
        drop(runner);
    }
}

#[cfg(test)]
mod pointer_input_tests {
    use super::*;
    use ironrdp_core::{decode, encode_vec};
    use ironrdp_pdu::input::{fast_path::FastPathInputEvent, mouse::PointerFlags};

    #[test]
    fn reviewed_pointer_buttons_and_vertical_wheel_wire_roundtrip() {
        for (input, flags, wheel) in [
            (
                ManualInput::Left {
                    x: 1,
                    y: 2,
                    down: true,
                },
                PointerFlags::LEFT_BUTTON | PointerFlags::DOWN,
                0,
            ),
            (
                ManualInput::Left {
                    x: 1,
                    y: 2,
                    down: false,
                },
                PointerFlags::LEFT_BUTTON,
                0,
            ),
            (
                ManualInput::Right {
                    x: 1,
                    y: 2,
                    down: true,
                },
                PointerFlags::RIGHT_BUTTON | PointerFlags::DOWN,
                0,
            ),
            (
                ManualInput::Right {
                    x: 1,
                    y: 2,
                    down: false,
                },
                PointerFlags::RIGHT_BUTTON,
                0,
            ),
            (
                ManualInput::Middle {
                    x: 1,
                    y: 2,
                    down: true,
                },
                PointerFlags::MIDDLE_BUTTON_OR_WHEEL | PointerFlags::DOWN,
                0,
            ),
            (
                ManualInput::Middle {
                    x: 1,
                    y: 2,
                    down: false,
                },
                PointerFlags::MIDDLE_BUTTON_OR_WHEEL,
                0,
            ),
            (
                ManualInput::VerticalWheel {
                    x: 1,
                    y: 2,
                    direction: VerticalWheelDirection::Up,
                },
                PointerFlags::VERTICAL_WHEEL,
                120,
            ),
            (
                ManualInput::VerticalWheel {
                    x: 1,
                    y: 2,
                    direction: VerticalWheelDirection::Down,
                },
                PointerFlags::VERTICAL_WHEEL,
                -120,
            ),
        ] {
            let event = input.wire(320, 200).unwrap();
            let bytes = encode_vec(&event).unwrap();
            let actual = decode::<FastPathInputEvent>(&bytes).unwrap();
            let FastPathInputEvent::MouseEvent(mouse) = actual else {
                panic!("not pointer");
            };
            // Mature decoder retains the wire sign bit for negative wheel.
            assert_eq!(mouse.flags.bits() & !0x01ff, flags.bits());
            assert_eq!(
                mouse.flags.contains(PointerFlags::WHEEL_NEGATIVE),
                wheel < 0
            );
            assert_eq!(mouse.number_of_wheel_rotation_units, wheel);
            assert_eq!((mouse.x_position, mouse.y_position), (1, 2));
            assert!(input.wire(1, 200).is_none());
            assert!(input.wire(320, 2).is_none());
        }
    }
    #[test]
    fn horizontal_wheel_exact_bytes_and_bounds() {
        for (direction, expected) in [
            (
                HorizontalWheelDirection::Left,
                [0x20, 0x88, 0x05, 1, 0, 2, 0],
            ),
            (
                HorizontalWheelDirection::Right,
                [0x20, 0x78, 0x04, 1, 0, 2, 0],
            ),
        ] {
            let input = ManualInput::HorizontalWheel {
                x: 1,
                y: 2,
                direction,
            };
            let wire = input.wire(320, 200).unwrap();
            assert_eq!(encode_vec(&wire).unwrap(), expected);
            assert!(input.wire(1, 200).is_none());
            assert!(input.wire(320, 2).is_none());
        }
    }
}

#[cfg(test)]
mod navigation_input_tests {
    use super::*;
    use ironrdp_core::{decode, encode_vec};
    use ironrdp_pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags};

    #[test]
    fn reviewed_navigation_function_keyboard_wire_roundtrip() {
        for (key, code, extended) in [
            (NavigationKey::Left, 0x4b, true),
            (NavigationKey::Right, 0x4d, true),
            (NavigationKey::Up, 0x48, true),
            (NavigationKey::Down, 0x50, true),
            (NavigationKey::Home, 0x47, true),
            (NavigationKey::End, 0x4f, true),
            (NavigationKey::PageUp, 0x49, true),
            (NavigationKey::PageDown, 0x51, true),
            (NavigationKey::Insert, 0x52, true),
            (NavigationKey::Delete, 0x53, true),
            (NavigationKey::F1, 0x3b, false),
            (NavigationKey::F2, 0x3c, false),
            (NavigationKey::F3, 0x3d, false),
            (NavigationKey::F4, 0x3e, false),
            (NavigationKey::F5, 0x3f, false),
            (NavigationKey::F6, 0x40, false),
            (NavigationKey::F7, 0x41, false),
            (NavigationKey::F8, 0x42, false),
            (NavigationKey::F9, 0x43, false),
            (NavigationKey::F10, 0x44, false),
            (NavigationKey::F11, 0x57, false),
            (NavigationKey::F12, 0x58, false),
        ] {
            for release in [false, true] {
                let input = ManualInput::NavigationKey { key, release };
                let bytes = encode_vec(&input.wire(320, 200).unwrap()).unwrap();
                let event = decode::<FastPathInputEvent>(&bytes).unwrap();
                let FastPathInputEvent::KeyboardEvent(flags, actual) = event else {
                    panic!("not keyboard");
                };
                let mut expected = KeyboardFlags::empty();
                expected.set(KeyboardFlags::EXTENDED, extended);
                expected.set(KeyboardFlags::RELEASE, release);
                assert_eq!(flags, expected);
                assert_eq!(actual, code);
            }
        }
        // The old unextended basic route cannot smuggle modifiers, keypad,
        // system keys, or arbitrary scan codes around the typed new route.
        for code in [
            0, 0x1d, 0x2a, 0x36, 0x38, 0x3a, 0x3b, 0x45, 0x46, 0x4b, 0x53, 0x57, 0x5b, 0x7f,
        ] {
            assert!(
                ManualInput::Key {
                    code,
                    release: false
                }
                .wire(320, 200)
                .is_none()
            );
            assert!(
                ManualInput::Key {
                    code,
                    release: true
                }
                .wire(320, 200)
                .is_none()
            );
        }
        for code in [
            0x01, 0x02, 0x0b, 0x0e, 0x0f, 0x10, 0x19, 0x1c, 0x1e, 0x26, 0x2c, 0x32, 0x39,
        ] {
            assert!(
                ManualInput::Key {
                    code,
                    release: false
                }
                .wire(320, 200)
                .is_some()
            );
        }
    }
}
