//! Transport-independent managed MCP policy and explicit, separately owned
//! bound numeric-loopback adapter. The pure policy path opens no socket or
//! workspace data; only bound::BoundService::start can create a listener.
//! No caller can activate transport by setting a policy boolean.
use crate::mcp_protocol::{self, GrantOwner, Session, SnapshotGrant, SnapshotReview};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hyper::{HeaderMap, Method, Request, StatusCode, Version, header::HeaderValue};
use rand::{TryRng, rngs::SysRng};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    num::NonZeroU16,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

pub mod bound;
pub mod client_config;
mod deferred_monitor;
// Private synthetic state-machine experiment, not a live tool adapter.
#[cfg(test)]
mod monitor_broker;
pub mod worker;

pub const MAX_HEADER_BYTES: usize = 8192;
pub const MAX_HEADERS: usize = 32;
pub const BODY_DEADLINE: Duration = Duration::from_secs(3);
pub const MAX_REQUESTS_PER_WINDOW: u32 = 120;
const RATE_WINDOW: Duration = Duration::from_secs(60);
const AUTH_FAILURE_LIMIT: u32 = 5;
const AUTH_BACKOFF: Duration = Duration::from_secs(5);
const AUTH_BACKOFF_MAX: Duration = Duration::from_secs(60);
const TOKEN_LEN: usize = 43;
const SESSION_ID_LEN: usize = 56; // epoch16 + '-' + sequence16 + '-' + nonce22

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PolicyError {
    InvalidReview,
    Declined,
    Unavailable,
    Retired,
    Entropy,
    WrongOwner,
    WrongPeer,
    HeaderLimit,
    Unauthorized,
    Forbidden,
    InvalidHead,
    UnsupportedMedia,
    NotAcceptable,
    NotFound,
    MethodNotAllowed,
    RateLimited,
    Busy,
    SessionUnavailable,
    BodyLimit,
    InvalidBody,
    TimedOut,
    Exhausted,
}
impl PolicyError {
    /// Static transport status only. No caller-provided input or token.
    pub fn status(self) -> StatusCode {
        match self {
            Self::Unauthorized => StatusCode::UNAUTHORIZED,
            Self::WrongPeer | Self::Forbidden => StatusCode::FORBIDDEN,
            Self::HeaderLimit => StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE,
            Self::UnsupportedMedia => StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Self::NotAcceptable => StatusCode::NOT_ACCEPTABLE,
            Self::NotFound | Self::SessionUnavailable => StatusCode::NOT_FOUND,
            Self::MethodNotAllowed => StatusCode::METHOD_NOT_ALLOWED,
            Self::RateLimited => StatusCode::TOO_MANY_REQUESTS,
            Self::BodyLimit => StatusCode::PAYLOAD_TOO_LARGE,
            Self::TimedOut => StatusCode::REQUEST_TIMEOUT,
            Self::Retired | Self::WrongOwner => StatusCode::GONE,
            Self::Busy | Self::Unavailable | Self::Entropy | Self::Exhausted => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            Self::InvalidReview | Self::Declined | Self::InvalidHead | Self::InvalidBody => {
                StatusCode::BAD_REQUEST
            }
        }
    }
}
/// Only this module can authorize an enriched managed snapshot after
/// the actual own transport bind. Policy-only grants cannot mint it.
pub(crate) struct BoundGrantAdmission {
    _private: (),
}

/// Exact reviewed target: numeric IPv4 loopback only, intended recipient
/// label for human review (not proof of OS process identity), and the complete
/// immutable projection already shown by SnapshotReview. No general address
/// argument or path, no automatic listener creation.
pub struct ManagedReview {
    endpoint: SocketAddrV4,
    client: String,
    snapshot: SnapshotReview,
}
impl ManagedReview {
    pub fn new(
        port: NonZeroU16,
        client: String,
        snapshot: SnapshotReview,
    ) -> Result<Self, PolicyError> {
        if client.trim().is_empty()||client.trim()!=client||client.len()>128||client.chars().any(|c|
            c.is_control()||matches!(c,'\u{061c}'|'\u{200e}'|'\u{200f}'|'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')){
            return Err(PolicyError::InvalidReview);
        }
        Ok(Self {
            endpoint: SocketAddrV4::new(Ipv4Addr::LOCALHOST, port.get()),
            client,
            snapshot,
        })
    }
    pub fn endpoint(&self) -> SocketAddrV4 {
        self.endpoint
    }
    pub fn intended_client(&self) -> &str {
        &self.client
    }
    pub fn snapshot_preview(&self) -> &str {
        self.snapshot.preview()
    }
    /// Authorizes policy only, NOT listener readiness. A production wrapper
    /// must match exact bound endpoint and owner before disclosing the token.
    pub fn approve(
        self,
        explicitly_approved: bool,
    ) -> Result<(ServiceOwner, Gateway, BearerPresentation), PolicyError> {
        self.approve_inner(explicitly_approved, None, None)
    }

    fn approve_inner(
        self,
        explicitly_approved: bool,
        transport: Option<Arc<bound::TransportLife>>,
        monitor: Option<Arc<deferred_monitor::MonitorGrant>>,
    ) -> Result<(ServiceOwner, Gateway, BearerPresentation), PolicyError> {
        if !explicitly_approved {
            return Err(PolicyError::Declined);
        }
        if transport
            .as_ref()
            .is_some_and(|t| !t.matches_endpoint(self.endpoint))
        {
            return Err(PolicyError::WrongOwner);
        }
        let (grant, grant_owner) = if transport.is_some() {
            self.snapshot
                .approve_bound(BoundGrantAdmission { _private: () })
        } else {
            self.snapshot.approve(true)
        }
        .map_err(|_| PolicyError::InvalidReview)?;
        if monitor
            .as_ref()
            .is_some_and(|m| transport.is_none() || !grant.contains_connection(m.selected()))
        {
            return Err(PolicyError::InvalidReview);
        }
        let (token, digest) = fresh_bearer()?;
        let state = LeaseState {
            generation: 1,
            token_digest: Some(digest),
            rate: Rate::new(Instant::now()),
            cancellation: CancellationToken::new(),
            session: None,
            next_session: 0,
            pending: None,
            next_permit: 0,
        };
        let control = Arc::new(Control {
            active: AtomicBool::new(true),
            endpoint: self.endpoint,
            host: self.endpoint.to_string(),
            client: self.client,
            grant: Arc::new(grant),
            state: Mutex::new(state),
            transport,
            monitor,
        });
        Ok((
            ServiceOwner {
                control: control.clone(),
                grant_owner,
            },
            Gateway {
                control: control.clone(),
            },
            BearerPresentation {
                generation: 1,
                control,
                token,
            },
        ))
    }
}
fn random<const N: usize>() -> Result<Zeroizing<[u8; N]>, PolicyError> {
    let mut bytes = Zeroizing::new([0u8; N]);
    SysRng
        .try_fill_bytes(&mut *bytes)
        .map_err(|_| PolicyError::Entropy)?;
    Ok(bytes)
}
fn hash(bytes: &[u8]) -> Zeroizing<[u8; 32]> {
    Zeroizing::new(Sha256::digest(bytes).into())
}
type BearerDigest = Zeroizing<[u8; 32]>;
fn fresh_bearer() -> Result<(Zeroizing<String>, BearerDigest), PolicyError> {
    let bytes = random::<32>()?;
    let token = Zeroizing::new(URL_SAFE_NO_PAD.encode(bytes.as_slice()));
    let digest = hash(token.as_bytes());
    Ok((token, digest))
}
fn token_shape(bytes: &[u8], len: usize) -> bool {
    bytes.len() == len
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}
/// Move-only zeroizing bearer presentation, no Debug/Clone/Display/Serialize.
/// Consuming it requires exact owner, generation and active grant; an older
/// presentation is destroyed without revealing it after rotate/stop.
pub struct BearerPresentation {
    generation: u64,
    control: Arc<Control>,
    token: Zeroizing<String>,
}
impl BearerPresentation {
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn reveal(self, owner: &ServiceOwner) -> Result<BearerSecret, PolicyError> {
        if !Arc::ptr_eq(&self.control, &owner.control) {
            return Err(PolicyError::WrongOwner);
        }
        let state = self.control.lock()?;
        if !self.control.live_at(Instant::now()) || state.generation != self.generation {
            return Err(PolicyError::Retired);
        }
        drop(state);
        Ok(BearerSecret {
            token: self.token,
            control: self.control,
            generation: self.generation,
        })
    }
}
/// No ordinary formatting, cloning or serialization. The caller deliberately
/// hands the bearer to the reviewed external recipient in one consuming
/// closure; any explicit copy outside this type is the caller's responsibility.
pub struct BearerSecret {
    token: Zeroizing<String>,
    control: Arc<Control>,
    generation: u64,
}
impl BearerSecret {
    pub fn disclose<R>(self, f: impl FnOnce(&str) -> R) -> Result<R, PolicyError> {
        let state = self.control.lock()?;
        if !self.control.live_at(Instant::now()) || state.generation != self.generation {
            return Err(PolicyError::Retired);
        }
        drop(state);
        // No application callback under the policy lock. If rotation starts
        // after this admission the old capability is invalidated anyway.
        Ok(f(&self.token))
    }
}
struct Rate {
    started: Instant,
    count: u32,
    failures: u32,
    blocked_until: Option<Instant>,
}
impl Rate {
    fn new(now: Instant) -> Self {
        Self {
            started: now,
            count: 0,
            failures: 0,
            blocked_until: None,
        }
    }
    fn check(&mut self, now: Instant) -> Result<(), PolicyError> {
        if now.saturating_duration_since(self.started) >= RATE_WINDOW {
            self.started = now;
            self.count = 0;
        }
        if self.count >= MAX_REQUESTS_PER_WINDOW {
            return Err(PolicyError::RateLimited);
        }
        self.count += 1;
        if self.blocked_until.is_some_and(|until| now < until) {
            return Err(PolicyError::RateLimited);
        }
        self.blocked_until = None;
        Ok(())
    }
    fn rejected(&mut self, now: Instant) {
        self.failures = self.failures.saturating_add(1);
        if self.failures >= AUTH_FAILURE_LIMIT {
            let steps = (self.failures - AUTH_FAILURE_LIMIT).min(8);
            let delay = AUTH_BACKOFF
                .saturating_mul(1u32 << steps)
                .min(AUTH_BACKOFF_MAX);
            self.blocked_until = Some(now + delay);
        }
    }
    fn accepted(&mut self) {
        self.failures = 0;
        self.blocked_until = None;
    }
}
struct BoundSession {
    id: String,
    protocol: Session,
}
struct LeaseState {
    generation: u64,
    token_digest: Option<BearerDigest>,
    rate: Rate,
    cancellation: CancellationToken,
    session: Option<BoundSession>,
    next_session: u64,
    pending: Option<u64>,
    next_permit: u64,
}
impl LeaseState {
    fn retire(&mut self) {
        self.cancellation.cancel();
        self.token_digest = None;
        self.session = None;
        self.pending = None;
    }
}
struct Control {
    active: AtomicBool,
    endpoint: SocketAddrV4,
    host: String,
    client: String,
    grant: Arc<SnapshotGrant>,
    state: Mutex<LeaseState>,
    transport: Option<Arc<bound::TransportLife>>,
    monitor: Option<Arc<deferred_monitor::MonitorGrant>>,
}
impl Control {
    fn lock(&self) -> Result<MutexGuard<'_, LeaseState>, PolicyError> {
        self.state.lock().map_err(|_| PolicyError::Unavailable)
    }
    fn live_at(&self, now: Instant) -> bool {
        self.active.load(Ordering::Acquire)
            && self.grant.active_at(now)
            && self.transport.as_ref().is_none_or(|t| t.is_ready())
    }
}
/// Unique trusted local lifecycle owner. Drop does not leave a usable
/// gateway. Authorization capability is unrelated to a same-user process id.
pub struct ServiceOwner {
    control: Arc<Control>,
    grant_owner: GrantOwner,
}
impl ServiceOwner {
    pub fn endpoint(&self) -> SocketAddrV4 {
        self.control.endpoint
    }
    pub fn intended_client(&self) -> &str {
        &self.control.client
    }
    /// Rotate only the same reviewed immutable grant/client/port. Does not
    /// extend its deadline. All old session/permits/cancellation are retired.
    pub fn rotate(
        &self,
        expected_generation: u64,
        explicitly_approved: bool,
    ) -> Result<BearerPresentation, PolicyError> {
        if !explicitly_approved {
            return Err(PolicyError::Declined);
        }
        if !self.control.live_at(Instant::now()) {
            return Err(PolicyError::Retired);
        }
        let (token, digest) = fresh_bearer()?;
        let mut state = self.control.lock()?;
        if !self.control.live_at(Instant::now()) || state.generation != expected_generation {
            return Err(PolicyError::Retired);
        }
        let generation = state
            .generation
            .checked_add(1)
            .ok_or(PolicyError::Exhausted)?;
        state.cancellation.cancel();
        state.generation = generation;
        state.token_digest = Some(digest);
        state.rate = Rate::new(Instant::now());
        state.cancellation = CancellationToken::new();
        state.session = None;
        state.pending = None;
        Ok(BearerPresentation {
            generation,
            control: self.control.clone(),
            token,
        })
    }
    pub fn stop(&self) {
        // This atomic and grant revocation are immediate even if an HTTP
        // parser task is holding the state mutex / a previous task poisoned it.
        self.control.active.store(false, Ordering::Release);
        if let Some(transport) = &self.control.transport {
            transport.retire();
        }
        self.grant_owner.revoke();
        let mut state = self.control.state.lock().unwrap_or_else(|e| e.into_inner());
        // Poisoned state may only be discarded; admission never recovers it.
        state.retire();
    }
}
impl Drop for ServiceOwner {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PolicyStatus {
    pub generation: u64,
    pub authorized: bool,
    pub session_present: bool,
    pub busy: bool,
    /// True only while the private actor owns a ready bound listener.
    /// Policy-only approval is always false.
    pub transport_bound: bool,
}
pub struct Gateway {
    control: Arc<Control>,
}
enum Route {
    Health,
    Initialize,
    Rpc(String),
    Delete(String),
}
/// Exact accepted-connection generation captured *before* HTTP headers.
/// Real server calls this only on its owned accepted socket. No listener is
/// created by the policy. Drop/cancel retires the connection; one proof is
/// consumed for one request (future HTTP keep-alive disabled).
pub struct ConnectionEpoch {
    control: Arc<Control>,
    generation: u64,
    peer: SocketAddr,
    cancel: CancellationToken,
    bound: Option<Arc<bound::TransportLife>>,
}
impl ConnectionEpoch {
    pub fn peer(&self) -> SocketAddr {
        self.peer
    }
    pub fn cancellation(&self) -> CancellationToken {
        self.cancel.clone()
    }
}
impl Drop for ConnectionEpoch {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}
/// Opaque exact body-read permission. No unauthenticated method or body
/// reaches the RPC codec. Drop releases only its original owner/gen/nonce.
pub struct RequestPermit {
    control: Arc<Control>,
    generation: u64,
    nonce: u64,
    route: Route,
    body_len: usize,
    deadline: Instant,
    response_deadline: Option<Instant>,
    cancel: CancellationToken,
    _connection: ConnectionEpoch,
    terminal: Option<Arc<AtomicBool>>,
    monitor_scope: Option<Arc<crate::remote_exec::OperationScope>>,
    _monitor_catalog_guard: Option<crate::profiles::WriterGuard>,
}
impl RequestPermit {
    pub fn expected_body_len(&self) -> usize {
        self.body_len
    }
    pub fn deadline(&self) -> Instant {
        self.deadline
    }
    pub fn cancellation(&self) -> CancellationToken {
        self.cancel.clone()
    }
}
/// Frame-scoped evidence of a real ready owned socket. Only this module
/// can construct the witness, after exact permit admission and identity
/// comparison. No caller / JSON flag / policy-only gateway may mint it.
pub(crate) struct BoundFrame<'a> {
    life: &'a bound::TransportLife,
}
impl BoundFrame<'_> {
    pub(crate) fn ready(&self) -> bool {
        self.life.is_ready()
    }
}
/// Only internal current matched bound grant can offer this one selected
/// metadata row. No JSON value or public caller can construct this type.
pub(crate) struct MonitorOffer<'a> {
    selected: &'a str,
}
impl MonitorOffer<'_> {
    pub(crate) fn selected(&self) -> &str {
        self.selected
    }
}

enum BoundFinish {
    Immediate(PreparedReply),
    Deferred(deferred_monitor::DeferredReply),
}
impl Drop for RequestPermit {
    fn drop(&mut self) {
        drop(self._monitor_catalog_guard.take());
        if let Ok(mut state) = self.control.lock()
            && state.generation == self.generation
            && state.pending == Some(self.nonce)
        {
            state.pending = None;
        }
        if let Some(terminal) = &self.terminal {
            terminal.store(true, Ordering::Release);
        }
    }
}
struct ResponseData {
    status: StatusCode,
    body: Vec<u8>,
    session_id: Option<String>,
}
impl ResponseData {
    fn rpc(body: Option<Vec<u8>>, session_id: Option<String>) -> Self {
        match body {
            Some(body) => Self {
                status: StatusCode::OK,
                body,
                session_id,
            },
            None => Self {
                status: StatusCode::ACCEPTED,
                body: Vec::new(),
                session_id,
            },
        }
    }
}
/// Computed reply is still not authorized for writing. Rotation/revocation
/// before authorize_write suppresses even fully serialized private data.
pub struct PreparedReply {
    permit: RequestPermit,
    data: ResponseData,
}
/// Keep this owner alive through actual connection write completion / drop.
/// A future Hyper adapter must retain the permit across response framing and
/// cancellation; already admitted bytes cannot be retracted.
pub struct AuthorizedReply {
    permit: RequestPermit,
    data: ResponseData,
}
impl AuthorizedReply {
    pub fn status(&self) -> StatusCode {
        self.data.status
    }
    fn monitor_scope_current(&self) -> bool {
        self.permit
            .monitor_scope
            .as_ref()
            .is_none_or(|scope| scope.current())
    }
    async fn wait_monitor_scope_revoked(&self) {
        crate::remote_exec::watch_scope(self.permit.monitor_scope.as_deref()).await;
    }
    fn still_current(&self) -> Result<(), PolicyError> {
        if !self.monitor_scope_current() {
            return Err(PolicyError::Retired);
        }
        let state = self.permit.control.lock()?;
        if !self.permit.control.live_at(Instant::now())
            || self.permit.cancel.is_cancelled()
            || self
                .permit
                .response_deadline
                .is_some_and(|at| Instant::now() >= at)
            || state.generation != self.permit.generation
            || state.pending != Some(self.permit.nonce)
        {
            return Err(PolicyError::Retired);
        }
        Ok(())
    }
    pub fn body(&self) -> Result<&[u8], PolicyError> {
        self.still_current()?;
        Ok(&self.data.body)
    }
    pub fn session_id(&self) -> Result<Option<&str>, PolicyError> {
        self.still_current()?;
        Ok(self.data.session_id.as_deref())
    }
    pub fn cancellation(&self) -> CancellationToken {
        self.permit.cancellation()
    }
    fn response_deadline(&self) -> Option<Instant> {
        self.permit.response_deadline
    }
    pub fn read_only_cache_control(&self) -> &'static str {
        "no-store"
    }
    pub fn content_type(&self) -> Option<&'static str> {
        (!self.data.body.is_empty()).then_some("application/json")
    }
}
impl PreparedReply {
    pub fn authorize_write(self, gateway: &Gateway) -> Result<AuthorizedReply, PolicyError> {
        if !Arc::ptr_eq(&self.permit.control, &gateway.control) {
            return Err(PolicyError::WrongOwner);
        }
        if self
            .permit
            .monitor_scope
            .as_ref()
            .is_some_and(|scope| !scope.current())
        {
            return Err(PolicyError::Retired);
        }
        let state = gateway.control.lock()?;
        gateway.current(&state, &self.permit, Instant::now(), false)?;
        drop(state);
        Ok(AuthorizedReply {
            permit: self.permit,
            data: self.data,
        })
    }
}

fn one<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a HeaderValue>, PolicyError> {
    let mut values = headers.get_all(name).iter();
    let first = values.next();
    if values.next().is_some() {
        return Err(PolicyError::InvalidHead);
    }
    Ok(first)
}
fn exact_header(headers: &HeaderMap, name: &str, expected: &[u8]) -> Result<bool, PolicyError> {
    Ok(one(headers, name)?.is_some_and(|v| v.as_bytes() == expected))
}
fn check_header_budget<B>(request: &Request<B>) -> Result<(), PolicyError> {
    let uri = request.uri();
    let uri_len = uri
        .path_and_query()
        .map_or(0, |p| p.as_str().len())
        .saturating_add(uri.authority().map_or(0, |a| a.as_str().len()))
        .saturating_add(uri.scheme_str().map_or(0, str::len));
    if request.headers().len() > MAX_HEADERS || uri_len > 128 {
        return Err(PolicyError::HeaderLimit);
    }
    // HeaderMap is already parsed by the pinned HTTP types. The actual
    // network parser must independently cap wire header bytes/line length.
    let sum = request
        .headers()
        .iter()
        .try_fold(0usize, |n, (name, value)| {
            n.checked_add(name.as_str().len() + value.as_bytes().len() + 4)
        });
    if sum.is_none_or(|n| n > MAX_HEADER_BYTES) {
        return Err(PolicyError::HeaderLimit);
    }
    Ok(())
}
fn bearer_matches(headers: &HeaderMap, digest: &[u8; 32]) -> bool {
    let Some(raw) = one(headers, "authorization")
        .ok()
        .flatten()
        .map(HeaderValue::as_bytes)
    else {
        return false;
    };
    let Some(token) = raw.strip_prefix(b"Bearer ") else {
        return false;
    };
    if !token_shape(token, TOKEN_LEN) {
        return false;
    }
    let actual = hash(token);
    bool::from(actual.as_ref().ct_eq(digest))
}
fn length(headers: &HeaderMap) -> Result<Option<usize>, PolicyError> {
    let Some(raw) = one(headers, "content-length")? else {
        return Ok(None);
    };
    let raw = raw.to_str().map_err(|_| PolicyError::InvalidHead)?;
    if raw.is_empty() || raw.len() > 10 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(PolicyError::InvalidHead);
    }
    let size = raw.parse::<usize>().map_err(|_| PolicyError::BodyLimit)?;
    if size > mcp_protocol::MAX_FRAME {
        return Err(PolicyError::BodyLimit);
    }
    Ok(Some(size))
}
fn no_body(headers: &HeaderMap) -> Result<(), PolicyError> {
    if length(headers)?.unwrap_or(0) != 0 {
        return Err(PolicyError::InvalidHead);
    }
    if headers.contains_key("content-type") {
        return Err(PolicyError::InvalidHead);
    }
    Ok(())
}
fn session_header(headers: &HeaderMap) -> Result<Option<&str>, PolicyError> {
    one(headers, "mcp-session-id")?
        .map(|v| {
            if !token_shape(v.as_bytes(), SESSION_ID_LEN) {
                return Err(PolicyError::SessionUnavailable);
            }
            v.to_str().map_err(|_| PolicyError::SessionUnavailable)
        })
        .transpose()
}
fn head_route<B>(
    request: &Request<B>,
    control: &Control,
    state: &LeaseState,
) -> Result<(Route, usize), PolicyError> {
    let headers = request.headers();
    if request.version() != Version::HTTP_11
        || request.uri().scheme().is_some()
        || request.uri().authority().is_some()
        || request.uri().query().is_some()
    {
        return Err(PolicyError::InvalidHead);
    }
    if !exact_header(headers, "host", control.host.as_bytes())? {
        return Err(PolicyError::Forbidden);
    }
    // Numeric Host is required; credentials cannot arrive through browser
    // CORS, proxy rewriting, upgrade, cookies or alternate token header.
    if headers.keys().any(|key| {
        let key = key.as_str();
        matches!(
            key,
            "origin"
                | "referer"
                | "cookie"
                | "forwarded"
                | "expect"
                | "upgrade"
                | "transfer-encoding"
                | "content-encoding"
                | "trailer"
                | "x-nexaterm-mcp-token"
                | "x-mxterm-mcp-token"
        ) || key.starts_with("x-forwarded-")
            || key.starts_with("sec-fetch-")
    }) {
        return Err(PolicyError::Forbidden);
    }
    if one(headers, "connection")?.is_some_and(|v| {
        !v.as_bytes().eq_ignore_ascii_case(b"close")
            && !v.as_bytes().eq_ignore_ascii_case(b"keep-alive")
    }) {
        return Err(PolicyError::Forbidden);
    }
    if one(headers, "mcp-protocol-version")?
        .is_some_and(|v| v.as_bytes() != mcp_protocol::PROTOCOL_VERSION.as_bytes())
    {
        return Err(PolicyError::InvalidHead);
    }
    let session = session_header(headers)?;
    match (request.uri().path(), request.method()) {
        ("/health", &Method::GET) => {
            no_body(headers)?;
            if session.is_some() {
                return Err(PolicyError::InvalidHead);
            }
            Ok((Route::Health, 0))
        }
        ("/mcp", &Method::POST) => {
            let len = length(headers)?
                .filter(|n| *n > 0)
                .ok_or(PolicyError::InvalidHead)?;
            let ct = one(headers, "content-type")?
                .ok_or(PolicyError::UnsupportedMedia)?
                .as_bytes();
            if !ct.eq_ignore_ascii_case(b"application/json")
                && !ct.eq_ignore_ascii_case(b"application/json; charset=utf-8")
            {
                return Err(PolicyError::UnsupportedMedia);
            }
            if let Some(accept) = one(headers, "accept")? {
                let text = accept.to_str().map_err(|_| PolicyError::NotAcceptable)?;
                if !text
                    .split(',')
                    .map(str::trim)
                    .any(|v| v.eq_ignore_ascii_case("application/json") || v == "*/*")
                {
                    return Err(PolicyError::NotAcceptable);
                }
            }
            if let Some(id) = session {
                if !state.session.as_ref().is_some_and(|s| s.id == id) {
                    return Err(PolicyError::SessionUnavailable);
                }
                Ok((Route::Rpc(id.to_owned()), len))
            } else {
                if state.session.is_some() {
                    return Err(PolicyError::SessionUnavailable);
                }
                Ok((Route::Initialize, len))
            }
        }
        ("/mcp", &Method::DELETE) => {
            no_body(headers)?;
            let id = session.ok_or(PolicyError::SessionUnavailable)?;
            if !state.session.as_ref().is_some_and(|s| s.id == id) {
                return Err(PolicyError::SessionUnavailable);
            }
            Ok((Route::Delete(id.to_owned()), 0))
        }
        ("/mcp" | "/health", _) => Err(PolicyError::MethodNotAllowed),
        _ => Err(PolicyError::NotFound),
    }
}
impl Gateway {
    pub fn deadline(&self) -> Instant {
        self.control.grant.deadline()
    }
    pub fn status(&self) -> Result<PolicyStatus, PolicyError> {
        let mut state = self.control.lock()?;
        let authorized = self.control.live_at(Instant::now());
        if !authorized {
            self.control.active.store(false, Ordering::Release);
            if let Some(transport) = &self.control.transport {
                transport.retire();
            }
            state.retire();
        }
        Ok(PolicyStatus {
            generation: state.generation,
            authorized,
            session_present: authorized && state.session.is_some(),
            busy: authorized && state.pending.is_some(),
            transport_bound: authorized
                && self
                    .control
                    .transport
                    .as_ref()
                    .is_some_and(|t| t.is_ready()),
        })
    }
    /// Capture the actual socket peer/generation before header parsing. The
    /// future transport uses cancellation during header read and keeps this
    /// proof until the single request is admitted or closed.
    pub fn capture_peer(&self, peer: SocketAddr) -> Result<ConnectionEpoch, PolicyError> {
        if self.control.transport.is_some() {
            return Err(PolicyError::WrongOwner);
        }
        self.capture_peer_inner(peer, None)
    }

    fn capture_peer_inner(
        &self,
        peer: SocketAddr,
        bound: Option<Arc<bound::TransportLife>>,
    ) -> Result<ConnectionEpoch, PolicyError> {
        match (&self.control.transport, &bound) {
            (None, None) => (),
            (Some(expected), Some(actual))
                if Arc::ptr_eq(expected, actual) && actual.is_ready() => {}
            _ => return Err(PolicyError::WrongOwner),
        }
        if !matches!(peer,SocketAddr::V4(v) if v.ip()==&Ipv4Addr::LOCALHOST) {
            return Err(PolicyError::WrongPeer);
        }
        let state = self.control.lock()?;
        if !self.control.live_at(Instant::now()) {
            return Err(PolicyError::Retired);
        }
        Ok(ConnectionEpoch {
            control: self.control.clone(),
            generation: state.generation,
            peer,
            cancel: state.cancellation.child_token(),
            bound,
        })
    }
    /// Consume exact accepted connection proof with parsed headers only; no
    /// body read. Auth before route, method, session, Origin or health.
    pub fn admit<B>(
        &self,
        connection: ConnectionEpoch,
        request: &Request<B>,
    ) -> Result<RequestPermit, PolicyError> {
        self.admit_at(connection, request, Instant::now())
    }
    fn admit_at<B>(
        &self,
        connection: ConnectionEpoch,
        request: &Request<B>,
        now: Instant,
    ) -> Result<RequestPermit, PolicyError> {
        if !Arc::ptr_eq(&connection.control, &self.control) {
            return Err(PolicyError::WrongOwner);
        }
        check_header_budget(request)?;
        let mut state = self.control.lock()?;
        if !self.control.live_at(now) {
            self.control.active.store(false, Ordering::Release);
            if let Some(transport) = &self.control.transport {
                transport.retire();
            }
            state.retire();
            return Err(PolicyError::Retired);
        }
        if connection.generation != state.generation || connection.cancel.is_cancelled() {
            return Err(PolicyError::Retired);
        }
        state.rate.check(now)?;
        let valid = state
            .token_digest
            .as_ref()
            .is_some_and(|digest| bearer_matches(request.headers(), digest));
        if !valid {
            state.rate.rejected(now);
            return Err(PolicyError::Unauthorized);
        }
        state.rate.accepted();
        let (route, body_len) = head_route(request, &self.control, &state)?;
        if state.pending.is_some() {
            return Err(PolicyError::Busy);
        }
        let nonce = state
            .next_permit
            .checked_add(1)
            .ok_or(PolicyError::Exhausted)?;
        state.next_permit = nonce;
        state.pending = Some(nonce);
        Ok(RequestPermit {
            control: self.control.clone(),
            generation: state.generation,
            nonce,
            route,
            body_len,
            deadline: now + BODY_DEADLINE,
            response_deadline: None,
            cancel: connection.cancel.child_token(),
            _connection: connection,
            terminal: None,
            monitor_scope: None,
            _monitor_catalog_guard: None,
        })
    }
    fn current(
        &self,
        state: &LeaseState,
        p: &RequestPermit,
        now: Instant,
        check_body_deadline: bool,
    ) -> Result<(), PolicyError> {
        if !Arc::ptr_eq(&self.control, &p.control) {
            return Err(PolicyError::WrongOwner);
        }
        if !self.control.live_at(now)
            || state.generation != p.generation
            || state.pending != Some(p.nonce)
            || p.cancel.is_cancelled()
        {
            return Err(PolicyError::Retired);
        }
        if p.response_deadline.is_some_and(|at| now >= at)
            || (check_body_deadline && now >= p.deadline)
        {
            return Err(PolicyError::TimedOut);
        }
        Ok(())
    }
    /// Consume exact one permitted bounded body. Caller owns bounded body
    /// collection and cancellation; this method never does network IO.
    pub fn finish(&self, permit: RequestPermit, body: &[u8]) -> Result<PreparedReply, PolicyError> {
        self.finish_at(permit, body, Instant::now())
    }
    fn finish_at(
        &self,
        permit: RequestPermit,
        body: &[u8],
        now: Instant,
    ) -> Result<PreparedReply, PolicyError> {
        match self.finish_dispatch(permit, body, now, false)? {
            BoundFinish::Immediate(reply) => Ok(reply),
            BoundFinish::Deferred(_) => Err(PolicyError::Unavailable),
        }
    }
    fn finish_bound(&self, permit: RequestPermit, body: &[u8]) -> Result<BoundFinish, PolicyError> {
        self.finish_dispatch(permit, body, Instant::now(), true)
    }
    fn finish_dispatch(
        &self,
        permit: RequestPermit,
        body: &[u8],
        now: Instant,
        allow_deferred: bool,
    ) -> Result<BoundFinish, PolicyError> {
        let mut state = self.control.lock()?;
        self.current(&state, &permit, now, true)?;
        if body.len() > mcp_protocol::MAX_FRAME {
            return Err(PolicyError::BodyLimit);
        }
        if body.len() != permit.body_len {
            return Err(PolicyError::InvalidBody);
        }
        let bound_frame = permit
            ._connection
            .bound
            .as_ref()
            .zip(self.control.transport.as_ref())
            .filter(|(actual, expected)| Arc::ptr_eq(actual, expected) && actual.is_ready())
            .map(|(actual, _)| BoundFrame { life: actual });
        let monitor = if allow_deferred && bound_frame.as_ref().is_some_and(BoundFrame::ready) {
            self.control.monitor.clone()
        } else {
            None
        };
        let offered = monitor.as_ref().and_then(|m| m.offer(permit.generation));
        let data = match &permit.route {
            Route::Health => {
                let transport_bound = bound_frame.as_ref().is_some_and(BoundFrame::ready);
                ResponseData { status: StatusCode::OK,
                    body: serde_json::to_vec(&json!({"policy_authorized": true, "generation": state.generation, "transport_bound": transport_bound})).map_err(|_|PolicyError::Unavailable)?,
                    session_id: None }
            }
            Route::Initialize => {
                if state.session.is_some() {
                    return Err(PolicyError::SessionUnavailable);
                }
                let mut protocol = Session::managed(self.control.grant.clone());
                let response = protocol.managed_frame(body, bound_frame.as_ref());
                if protocol.negotiated() {
                    let seq = state
                        .next_session
                        .checked_add(1)
                        .ok_or(PolicyError::Exhausted)?;
                    let nonce = random::<16>()?;
                    let id = format!(
                        "{:016x}-{seq:016x}-{}",
                        state.generation,
                        URL_SAFE_NO_PAD.encode(nonce.as_slice())
                    );
                    state.next_session = seq;
                    state.session = Some(BoundSession {
                        id: id.clone(),
                        protocol,
                    });
                    ResponseData::rpc(response, Some(id))
                } else {
                    if response.is_none() {
                        return Err(PolicyError::InvalidBody);
                    }
                    ResponseData::rpc(response, None)
                }
            }
            Route::Rpc(id) => {
                let session = state
                    .session
                    .as_mut()
                    .filter(|s| s.id == *id)
                    .ok_or(PolicyError::SessionUnavailable)?;
                match session.protocol.managed_dispatch(
                    body,
                    bound_frame.as_ref(),
                    offered.as_ref(),
                ) {
                    mcp_protocol::ManagedDispatch::Immediate(bytes) => {
                        ResponseData::rpc(bytes, None)
                    }
                    mcp_protocol::ManagedDispatch::Deferred(call) => {
                        self.current(&state, &permit, Instant::now(), false)?;
                        // In particular, moving/dropping RequestPermit is
                        // forbidden while its state mutex is held.
                        drop(state);
                        let grant = monitor.as_ref().ok_or(PolicyError::Unavailable)?;
                        return grant
                            .claim(self, permit, call, Instant::now())
                            .map(BoundFinish::Deferred);
                    }
                }
            }
            Route::Delete(id) => {
                if !state.session.as_ref().is_some_and(|s| s.id == *id) {
                    return Err(PolicyError::SessionUnavailable);
                }
                state.session = None;
                ResponseData {
                    status: StatusCode::NO_CONTENT,
                    body: Vec::new(),
                    session_id: None,
                }
            }
        };
        // Outer grant/generation can be revoked by owner while serialization
        // is in progress; no stale prepared bytes leave this interface.
        self.current(&state, &permit, Instant::now(), false)?;
        drop(state);
        Ok(BoundFinish::Immediate(PreparedReply { permit, data }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp_protocol::ConnectionProjection;
    use serde_json::Value;

    impl Gateway {
        fn admit_peer<B>(
            &self,
            peer: SocketAddr,
            head: &Request<B>,
        ) -> Result<RequestPermit, PolicyError> {
            self.admit(self.capture_peer(peer)?, head)
        }
        fn admit_peer_at<B>(
            &self,
            peer: SocketAddr,
            head: &Request<B>,
            now: Instant,
        ) -> Result<RequestPermit, PolicyError> {
            self.admit_at(self.capture_peer(peer)?, head, now)
        }
    }
    fn port() -> NonZeroU16 {
        NonZeroU16::new(8765).unwrap()
    }
    fn peer() -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], 41000))
    }
    fn review() -> ManagedReview {
        let row = ConnectionProjection::new(
            "synthetic-a".into(),
            "Synthetic A 雪".into(),
            "fixture.invalid".into(),
            22,
            "fixture-user".into(),
        )
        .unwrap();
        let snapshot = SnapshotReview::new(vec![row]).unwrap();
        ManagedReview::new(port(), "synthetic client A".into(), snapshot).unwrap()
    }
    fn token(p: BearerPresentation, owner: &ServiceOwner) -> Zeroizing<String> {
        // Explicit synthetic simulated client keeps its own test copy only.
        p.reveal(owner)
            .unwrap()
            .disclose(|s| Zeroizing::new(s.to_owned()))
            .unwrap()
    }
    fn setup() -> (ServiceOwner, Gateway, Zeroizing<String>) {
        let r = review();
        assert_eq!(r.endpoint(), SocketAddrV4::new(Ipv4Addr::LOCALHOST, 8765));
        assert!(r.snapshot_preview().contains("Synthetic A 雪"));
        assert_eq!(r.intended_client(), "synthetic client A");
        let (owner, gateway, p) = r.approve(true).unwrap();
        assert_eq!(owner.intended_client(), "synthetic client A");
        assert_eq!(p.generation(), 1);
        let t = token(p, &owner);
        assert_eq!(t.len(), TOKEN_LEN);
        (owner, gateway, t)
    }
    // Hyper Request is parsed HTTP metadata only. No socket/body reader.
    fn head(
        method: Method,
        path: &str,
        t: Option<&str>,
        session: Option<&str>,
        len: Option<usize>,
    ) -> Request<()> {
        let mut b = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "127.0.0.1:8765");
        if let Some(t) = t {
            b = b.header("authorization", format!("Bearer {t}"));
        }
        if let Some(s) = session {
            b = b.header("mcp-session-id", s);
        }
        if let Some(n) = len {
            b = b
                .header("content-type", "application/json")
                .header("content-length", n.to_string())
                .header("accept", "application/json, text/event-stream");
        }
        b.body(()).unwrap()
    }
    fn init() -> Vec<u8> {
        serde_json::to_vec(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":mcp_protocol::PROTOCOL_VERSION,"capabilities":{},"clientInfo":{"name":"synthetic","version":"1"}}})).unwrap()
    }
    fn notification() -> Vec<u8> {
        br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#.to_vec()
    }
    fn call(id: u64, name: &str, args: Value) -> Vec<u8> {
        serde_json::to_vec(&json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":args}})).unwrap()
    }
    fn post(g: &Gateway, t: &str, s: Option<&str>, body: &[u8]) -> AuthorizedReply {
        let p = g
            .admit_peer(
                peer(),
                &head(Method::POST, "/mcp", Some(t), s, Some(body.len())),
            )
            .unwrap();
        assert_eq!(p.expected_body_len(), body.len());
        g.finish(p, body).unwrap().authorize_write(g).unwrap()
    }
    fn start(g: &Gateway, t: &str) -> String {
        let r = post(g, t, None, &init());
        assert_eq!(r.status(), StatusCode::OK);
        let value: Value = serde_json::from_slice(r.body().unwrap()).unwrap();
        assert_eq!(
            value["result"]["protocolVersion"],
            mcp_protocol::PROTOCOL_VERSION
        );
        assert_eq!(
            value["result"]["serverInfo"]["name"],
            "nexaterm-native-mcp-fixture"
        );
        let id = r.session_id().unwrap().unwrap().to_owned();
        assert_eq!(id.len(), SESSION_ID_LEN);
        drop(r);
        let initialized = post(g, t, Some(&id), &notification());
        assert_eq!(initialized.status(), StatusCode::ACCEPTED);
        assert!(initialized.body().unwrap().is_empty());
        drop(initialized);
        id
    }
    fn result_body(r: &AuthorizedReply) -> Value {
        serde_json::from_slice(r.body().unwrap()).unwrap()
    }
    #[test]
    fn exact_review_token_one_shot_and_wrong_owner_no_disclosure() {
        assert!(matches!(
            review().approve(false),
            Err(PolicyError::Declined)
        ));
        let (owner, g, p) = review().approve(true).unwrap();
        let (other, _, _) = review().approve(true).unwrap();
        assert!(matches!(p.reveal(&other), Err(PolicyError::WrongOwner)));
        assert!(matches!(owner.rotate(1, false), Err(PolicyError::Declined)));
        let p = owner.rotate(1, true).unwrap();
        assert_eq!(p.generation(), 2);
        let secret = p.reveal(&owner).unwrap();
        // A delayed disclosure after another explicit rotation is refused.
        let new = owner.rotate(2, true).unwrap();
        assert!(matches!(
            secret.disclose(|_| panic!("retired bearer disclosed")),
            Err(PolicyError::Retired)
        ));
        let t = token(new, &owner);
        let r = g
            .finish(
                g.admit_peer(peer(), &head(Method::GET, "/health", Some(&t), None, None))
                    .unwrap(),
                b"",
            )
            .unwrap()
            .authorize_write(&g)
            .unwrap();
        assert_eq!(result_body(&r)["transport_bound"], false);
        assert_eq!(g.status().unwrap().generation, 3);
        assert!(g.status().unwrap().authorized);
        assert!(!g.status().unwrap().transport_bound);
        owner.stop();
        assert!(matches!(r.body(), Err(PolicyError::Retired)));
        assert!(matches!(
            g.admit_peer(peer(), &head(Method::GET, "/health", Some(&t), None, None)),
            Err(PolicyError::Retired)
        ));
    }
    #[test]
    fn all_methods_including_health_options_unknown_require_valid_bearer_first() {
        let (_owner, g, t) = setup();
        for (method, path) in [
            (Method::GET, "/health"),
            (Method::OPTIONS, "/mcp"),
            (Method::POST, "/bogus"),
        ] {
            let req = head(method, path, None, None, None);
            assert!(matches!(
                g.admit_peer(peer(), &req),
                Err(PolicyError::Unauthorized)
            ));
        }
        let req = head(Method::GET, "/health", Some(&t), None, None);
        let p = g.admit_peer(peer(), &req).unwrap();
        let r = g.finish(p, b"").unwrap().authorize_write(&g).unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(result_body(&r)["policy_authorized"], true);
        assert!(!String::from_utf8_lossy(r.body().unwrap()).contains(t.as_str()));
        drop(r);
        assert!(matches!(
            g.admit_peer(peer(), &head(Method::OPTIONS, "/mcp", Some(&t), None, None)),
            Err(PolicyError::MethodNotAllowed)
        ));
        assert!(matches!(
            g.admit_peer(peer(), &head(Method::GET, "/bogus", Some(&t), None, None)),
            Err(PolicyError::NotFound)
        ));
    }
    #[test]
    fn strict_peer_host_origin_framing_budget_and_no_body_permit_on_error() {
        let (_owner, g, t) = setup();
        let raw = init();
        for p in [
            SocketAddr::from(([127, 0, 0, 2], 1)),
            SocketAddr::from(([192, 0, 2, 1], 1)),
            SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], 1)),
        ] {
            assert!(matches!(
                g.admit_peer(
                    p,
                    &head(Method::POST, "/mcp", Some(&t), None, Some(raw.len()))
                ),
                Err(PolicyError::WrongPeer)
            ));
        }
        for (key, value) in [
            ("host", "localhost:8765"),
            ("origin", "http://127.0.0.1:8765"),
            ("origin", "null"),
            ("forwarded", "for=127.0.0.1"),
            ("x-forwarded-host", "127.0.0.1"),
            ("x-nexaterm-mcp-token", "ignored"),
            ("cookie", "a=b"),
            ("upgrade", "websocket"),
            ("expect", "100-continue"),
            ("transfer-encoding", "chunked"),
            ("content-encoding", "gzip"),
            ("connection", "upgrade"),
            ("trailer", "x-other"),
        ] {
            let mut req = head(Method::POST, "/mcp", Some(&t), None, Some(raw.len()));
            req.headers_mut()
                .insert(key, HeaderValue::from_static(value));
            assert!(matches!(
                g.admit_peer(peer(), &req),
                Err(PolicyError::Forbidden)
            ));
            assert!(!g.status().unwrap().busy);
        }
        for path in ["/mcp?token=synthetic", "http://127.0.0.1:8765/mcp"] {
            assert!(matches!(
                g.admit_peer(
                    peer(),
                    &head(Method::POST, path, Some(&t), None, Some(raw.len()))
                ),
                Err(PolicyError::InvalidHead)
            ));
        }
        let mut req = head(Method::POST, "/mcp", Some(&t), None, Some(raw.len()));
        req.headers_mut()
            .append("host", HeaderValue::from_static("127.0.0.1:8765"));
        assert!(matches!(
            g.admit_peer(peer(), &req),
            Err(PolicyError::InvalidHead)
        ));
        let mut req = head(Method::POST, "/mcp", Some(&t), None, Some(raw.len()));
        req.headers_mut().append(
            "authorization",
            HeaderValue::from_static("Bearer duplicate"),
        );
        assert!(matches!(
            g.admit_peer(peer(), &req),
            Err(PolicyError::Unauthorized)
        ));
        let mut req = head(Method::POST, "/mcp", Some(&t), None, Some(raw.len()));
        req.headers_mut()
            .append("content-length", HeaderValue::from_static("1"));
        assert!(matches!(
            g.admit_peer(peer(), &req),
            Err(PolicyError::InvalidHead)
        ));
        let mut req = head(Method::POST, "/mcp", Some(&t), None, Some(raw.len()));
        req.headers_mut()
            .insert("content-type", HeaderValue::from_static("text/plain"));
        assert!(matches!(
            g.admit_peer(peer(), &req),
            Err(PolicyError::UnsupportedMedia)
        ));
        let mut req = head(Method::POST, "/mcp", Some(&t), None, Some(raw.len()));
        req.headers_mut()
            .insert("accept", HeaderValue::from_static("text/event-stream"));
        assert!(matches!(
            g.admit_peer(peer(), &req),
            Err(PolicyError::NotAcceptable)
        ));
        let mut req = head(Method::POST, "/mcp", Some(&t), None, Some(raw.len()));
        req.headers_mut()
            .insert("content-length", HeaderValue::from_static("999999"));
        assert!(matches!(
            g.admit_peer(peer(), &req),
            Err(PolicyError::BodyLimit)
        ));
        let mut req = head(Method::POST, "/mcp", Some(&t), None, Some(raw.len()));
        req.headers_mut().insert(
            "x-padding",
            HeaderValue::from_str(&"x".repeat(MAX_HEADER_BYTES)).unwrap(),
        );
        assert!(matches!(
            g.admit_peer(peer(), &req),
            Err(PolicyError::HeaderLimit)
        ));
        assert!(!g.status().unwrap().busy);
        assert!(!g.status().unwrap().session_present);
    }
    #[test]
    fn policy_snapshot_never_attests_actual_transport_or_organizer_grant() {
        let (_owner, g, t) = setup();
        let id = start(&g, &t);
        let r = post(
            &g,
            &t,
            Some(&id),
            &call(2, "get_mxterm_mcp_status", json!({})),
        );
        let root = result_body(&r);
        let payload: Value =
            serde_json::from_str(root["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(payload["status"]["transport_bound"], false);
        assert_eq!(payload["status"]["listener_enabled"], false);
        assert_eq!(payload["status"]["fixture_scope"], true);
        assert_eq!(payload["status"]["ssh_operations_enabled"], false);
        let projection = ConnectionProjection::new(
            "test".into(),
            "Synthetic".into(),
            "fixture.invalid".into(),
            22,
            "fixture".into(),
        )
        .unwrap()
        .with_organizer("Synthetic Group".into(), true)
        .unwrap();
        let snapshot = SnapshotReview::new(vec![projection]).unwrap();
        let reviewed = ManagedReview::new(port(), "synthetic".into(), snapshot).unwrap();
        assert!(matches!(
            reviewed.approve(true),
            Err(PolicyError::InvalidReview)
        ));
    }
    #[test]
    fn strict_session_init_only_then_exact_id_and_actual_v1_codec() {
        let (_owner, g, t) = setup();
        let body = call(1, "list_connections", json!({}));
        let err = post(&g, &t, None, &body);
        assert_eq!(result_body(&err)["error"]["code"], -32600);
        assert!(err.session_id().unwrap().is_none());
        drop(err);
        assert!(!g.status().unwrap().session_present);
        let id = start(&g, &t);
        assert!(g.status().unwrap().session_present);
        assert!(matches!(
            g.admit_peer(
                peer(),
                &head(Method::POST, "/mcp", Some(&t), None, Some(body.len()))
            ),
            Err(PolicyError::SessionUnavailable)
        ));
        let wrong = "x".repeat(SESSION_ID_LEN);
        assert!(matches!(
            g.admit_peer(
                peer(),
                &head(
                    Method::POST,
                    "/mcp",
                    Some(&t),
                    Some(&wrong),
                    Some(body.len())
                )
            ),
            Err(PolicyError::SessionUnavailable)
        ));
        let body = call(2, "list_connections", json!({}));
        let r = post(&g, &t, Some(&id), &body);
        let response = result_body(&r);
        let contents: Value =
            serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(contents["connections"][0]["id"], "synthetic-a");
        assert_eq!(contents["connections"].as_array().unwrap().len(), 1);
        assert_eq!(r.content_type(), Some("application/json"));
        assert_eq!(r.read_only_cache_control(), "no-store");
        // Pending through actual writer's owner, no queue/pipeline.
        assert!(matches!(
            g.admit_peer(peer(), &head(Method::GET, "/health", Some(&t), None, None)),
            Err(PolicyError::Busy)
        ));
        drop(r);
        let duplicate = post(&g, &t, Some(&id), &body);
        assert_eq!(result_body(&duplicate)["error"]["code"], -32600);
        drop(duplicate);
        let forbidden = post(
            &g,
            &t,
            Some(&id),
            &call(
                3,
                "execute_command",
                json!({"command":"PRIVATE_SYNTHETIC_MARKER"}),
            ),
        );
        assert_eq!(result_body(&forbidden)["result"]["isError"], true);
        assert!(
            !String::from_utf8_lossy(forbidden.body().unwrap())
                .contains("PRIVATE_SYNTHETIC_MARKER")
        );
        drop(forbidden);
        let p = g
            .admit_peer(
                peer(),
                &head(Method::DELETE, "/mcp", Some(&t), Some(&id), None),
            )
            .unwrap();
        let r = g.finish(p, b"").unwrap().authorize_write(&g).unwrap();
        assert_eq!(r.status(), StatusCode::NO_CONTENT);
        drop(r);
        assert!(!g.status().unwrap().session_present);
        let next = start(&g, &t);
        assert_ne!(id, next);
        assert!(matches!(
            g.admit_peer(
                peer(),
                &head(Method::POST, "/mcp", Some(&t), Some(&id), Some(body.len()))
            ),
            Err(PolicyError::SessionUnavailable)
        ));
    }
    #[test]
    fn accepted_connection_before_rotation_cannot_use_new_token_even_if_headers_not_parsed() {
        let (owner, g, _old) = setup();
        let preheader = g.capture_peer(peer()).unwrap();
        let cancel = preheader.cancellation();
        assert_eq!(preheader.peer(), peer());
        let new = token(owner.rotate(1, true).unwrap(), &owner);
        assert!(cancel.is_cancelled());
        assert!(matches!(
            g.admit(
                preheader,
                &head(Method::GET, "/health", Some(&new), None, None)
            ),
            Err(PolicyError::Retired)
        ));
        let (_other, g2, other_token) = setup();
        let foreign = g.capture_peer(peer()).unwrap();
        assert!(matches!(
            g2.admit(
                foreign,
                &head(Method::GET, "/health", Some(&other_token), None, None)
            ),
            Err(PolicyError::WrongOwner)
        ));
        let current = g.capture_peer(peer()).unwrap();
        let cancel = current.cancellation();
        let permit = g
            .admit(
                current,
                &head(Method::GET, "/health", Some(&new), None, None),
            )
            .unwrap();
        drop(permit);
        assert!(cancel.is_cancelled());
        assert!(!g.status().unwrap().busy);
    }
    #[test]
    fn rotation_revokes_old_token_session_pending_and_prepared_reply_no_late_release() {
        let (owner, g, t) = setup();
        let id = start(&g, &t);
        let body = call(2, "list_connections", json!({}));
        let old = g
            .admit_peer(
                peer(),
                &head(Method::POST, "/mcp", Some(&t), Some(&id), Some(body.len())),
            )
            .unwrap();
        let cancel = old.cancellation();
        let new = owner.rotate(1, true).unwrap();
        assert!(cancel.is_cancelled());
        assert_eq!(new.generation(), 2);
        let t2 = token(new, &owner);
        assert!(matches!(owner.rotate(1, true), Err(PolicyError::Retired)));
        assert!(matches!(
            g.admit_peer(peer(), &head(Method::GET, "/health", Some(&t), None, None)),
            Err(PolicyError::Unauthorized)
        ));
        let new_pending = g
            .admit_peer(peer(), &head(Method::GET, "/health", Some(&t2), None, None))
            .unwrap();
        assert!(matches!(g.finish(old, &body), Err(PolicyError::Retired)));
        assert!(g.status().unwrap().busy); // old drop cannot release new
        drop(new_pending);
        let next = start(&g, &t2);
        assert_ne!(id, next);
        let p = g
            .admit_peer(
                peer(),
                &head(
                    Method::POST,
                    "/mcp",
                    Some(&t2),
                    Some(&next),
                    Some(body.len()),
                ),
            )
            .unwrap();
        let prepared = g.finish(p, &body).unwrap();
        let new = owner.rotate(2, true).unwrap();
        let t3 = token(new, &owner);
        let p3 = g
            .admit_peer(peer(), &head(Method::GET, "/health", Some(&t3), None, None))
            .unwrap();
        assert!(matches!(
            prepared.authorize_write(&g),
            Err(PolicyError::Retired)
        ));
        assert!(g.status().unwrap().busy);
        let reply = g.finish(p3, b"").unwrap().authorize_write(&g).unwrap();
        let cancel = reply.cancellation();
        owner.stop();
        assert!(cancel.is_cancelled());
        assert!(matches!(reply.body(), Err(PolicyError::Retired)));
        assert!(!g.status().unwrap().authorized);
    }
    #[test]
    fn exact_body_length_limit_timeout_cancel_and_wrong_gateway_no_effect() {
        let (_owner, g, t) = setup();
        let (_other, g2, _) = setup();
        let raw = init();
        let p = g
            .admit_peer(
                peer(),
                &head(Method::POST, "/mcp", Some(&t), None, Some(raw.len())),
            )
            .unwrap();
        assert!(matches!(g2.finish(p, &raw), Err(PolicyError::WrongOwner)));
        assert!(!g.status().unwrap().busy);
        assert!(!g2.status().unwrap().session_present);
        let p = g
            .admit_peer(
                peer(),
                &head(Method::POST, "/mcp", Some(&t), None, Some(raw.len())),
            )
            .unwrap();
        assert!(matches!(
            g.finish(p, &raw[..raw.len() - 1]),
            Err(PolicyError::InvalidBody)
        ));
        assert!(!g.status().unwrap().session_present);
        let p = g
            .admit_peer(
                peer(),
                &head(Method::POST, "/mcp", Some(&t), None, Some(raw.len())),
            )
            .unwrap();
        assert!(matches!(
            g.finish(p, &vec![b'a'; mcp_protocol::MAX_FRAME + 1]),
            Err(PolicyError::BodyLimit)
        ));
        let now = Instant::now();
        let p = g
            .admit_peer_at(
                peer(),
                &head(Method::POST, "/mcp", Some(&t), None, Some(raw.len())),
                now,
            )
            .unwrap();
        assert!(matches!(
            g.finish_at(p, &raw, now + BODY_DEADLINE),
            Err(PolicyError::TimedOut)
        ));
        let p = g
            .admit_peer(
                peer(),
                &head(Method::POST, "/mcp", Some(&t), None, Some(raw.len())),
            )
            .unwrap();
        p.cancellation().cancel();
        assert!(matches!(g.finish(p, &raw), Err(PolicyError::Retired)));
        assert!(!g.status().unwrap().session_present);
        // The per-request cancellation token is a child, not the generation.
        let p = g
            .admit_peer(peer(), &head(Method::GET, "/health", Some(&t), None, None))
            .unwrap();
        let prepared = g.finish(p, b"").unwrap();
        assert!(matches!(
            prepared.authorize_write(&g2),
            Err(PolicyError::WrongOwner)
        ));
        assert!(!g.status().unwrap().busy);
        assert!(!g2.status().unwrap().busy);
        let id = start(&g, &t);
        assert!(!id.is_empty());
    }
    #[test]
    fn deterministic_rate_limit_backoff_expiry_and_owner_drop() {
        let (owner, g, t) = setup();
        let now = Instant::now();
        for _ in 0..AUTH_FAILURE_LIMIT {
            assert!(matches!(
                g.admit_peer_at(
                    peer(),
                    &head(Method::GET, "/health", Some("wrong"), None, None),
                    now
                ),
                Err(PolicyError::Unauthorized)
            ));
        }
        assert!(matches!(
            g.admit_peer_at(
                peer(),
                &head(Method::GET, "/health", Some(&t), None, None),
                now
            ),
            Err(PolicyError::RateLimited)
        ));
        let after = now + AUTH_BACKOFF;
        let p = g
            .admit_peer_at(
                peer(),
                &head(Method::GET, "/health", Some(&t), None, None),
                after,
            )
            .unwrap();
        drop(p);
        let next = now + RATE_WINDOW;
        for _ in 0..MAX_REQUESTS_PER_WINDOW {
            let p = g
                .admit_peer_at(
                    peer(),
                    &head(Method::GET, "/health", Some(&t), None, None),
                    next,
                )
                .unwrap();
            drop(p);
        }
        assert!(matches!(
            g.admit_peer_at(
                peer(),
                &head(Method::GET, "/health", Some(&t), None, None),
                next
            ),
            Err(PolicyError::RateLimited)
        ));
        let p = g
            .admit_peer_at(
                peer(),
                &head(Method::GET, "/health", Some(&t), None, None),
                next + RATE_WINDOW,
            )
            .unwrap();
        let cancel = p.cancellation();
        assert!(matches!(
            g.admit_peer_at(
                peer(),
                &head(Method::GET, "/health", Some(&t), None, None),
                g.deadline()
            ),
            Err(PolicyError::Retired)
        ));
        assert!(cancel.is_cancelled());
        drop(p);
        drop(owner);
        assert!(!g.status().unwrap().authorized);
    }
}
