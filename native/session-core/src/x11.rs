//! Isolated X11 SSH forwarding admission/authentication core.
//!
//! This core does not itself open SSH sessions, invoke xauth, launch X servers or
//! configure environments. Linux provider is separately scoped under a review.
//! The authenticated transport owns one ForwardOwner per exact SSH
//! session generation and supplies a narrowly vetted local provider. X11 access
//! to a local display is sensitive: never enable it for an untrusted server.
use rand::{TryRng, rngs::SysRng};
use std::{
    path::PathBuf,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, copy_bidirectional},
    sync::{OwnedSemaphorePermit, Semaphore},
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

#[cfg(target_os = "linux")]
pub(crate) mod linux_provider;
#[cfg(target_os = "linux")]
pub use linux_provider::{LinuxReview, LinuxReviewError};

const AUTH_PROTOCOL: &[u8] = b"MIT-MAGIC-COOKIE-1";
const COOKIE_BYTES: usize = 16;
const HEADER_BYTES: usize = 12;
const PADDED_PROTOCOL_BYTES: usize = (AUTH_PROTOCOL.len() + 3) & !3;
const COOKIE_START: usize = HEADER_BYTES + PADDED_PROTOCOL_BYTES;
const SETUP_BYTES: usize = COOKIE_START + COOKIE_BYTES;
const MAX_CHANNELS: usize = 4;
const SETUP_TIMEOUT: Duration = Duration::from_secs(3);
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(3);
const LOCAL_SETUP_TIMEOUT: Duration = Duration::from_secs(3);
const CLOSE_TIMEOUT: Duration = Duration::from_millis(200);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Capability {
    /// Strict Linux local Unix provider and transport compiled. This is not
    /// a live display/authority check or real-device/GUI acceptance.
    LinuxLocalUnixCore,
    DeferredPlatform,
}
pub const fn capability() -> Capability {
    if cfg!(target_os = "linux") {
        Capability::LinuxLocalUnixCore
    } else {
        Capability::DeferredPlatform
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11Error {
    UnsupportedPlatform,
    InvalidDisplay,
    RandomUnavailable,
    InvalidCookie,
    RequestNotAccepted,
    OwnerGone,
    NotActivated,
    Revoked,
    TooManyChannels,
    SetupTimedOut,
    InvalidSetup,
    CookieMismatch,
    LocalAcquireTimedOut,
    LocalAcquireFailed,
    LocalDisplayMismatch,
    LocalCookieConflict,
    LocalSetupTimedOut,
    LocalSetupFailed,
    RelayFailed,
}
impl std::fmt::Display for X11Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never include setup bytes, cookie, arbitrary provider error, host
        // or auth files in user-visible/loggable errors.
        write!(f, "{self:?}")
    }
}
impl std::error::Error for X11Error {}

/// Only Linux's well-defined local Unix display syntax; never parse an
/// arbitrary host, TCP target, path, DISPLAY environment or fallback.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LocalDisplay {
    display: u16,
    screen: u32,
}
impl LocalDisplay {
    pub fn parse(input: &str) -> Result<Self, X11Error> {
        let value = input
            .strip_prefix("unix:")
            .or_else(|| input.strip_prefix(':'))
            .ok_or(X11Error::InvalidDisplay)?;
        let (display, screen) = value.split_once('.').unwrap_or((value, "0"));
        fn decimal(value: &str) -> bool {
            !value.is_empty()
                && value.len() <= 10
                && value.bytes().all(|b| b.is_ascii_digit())
                && (value.len() == 1 || !value.starts_with('0'))
        }
        if !decimal(display) || !decimal(screen) {
            return Err(X11Error::InvalidDisplay);
        }
        let display = display
            .parse::<u16>()
            .map_err(|_| X11Error::InvalidDisplay)?;
        let screen = screen
            .parse::<u32>()
            .map_err(|_| X11Error::InvalidDisplay)?;
        Ok(Self { display, screen })
    }
    pub fn display(self) -> u16 {
        self.display
    }
    pub fn screen(self) -> u32 {
        self.screen
    }
    pub fn canonical(self) -> String {
        format!(":{}.{}", self.display, self.screen)
    }
    pub fn socket_path(self) -> PathBuf {
        PathBuf::from(format!("/tmp/.X11-unix/X{}", self.display))
    }
}

/// Move-only 128-bit MIT-MAGIC-COOKIE-1 secret. Deliberately no Clone/Debug,
/// Display/serialization/ordinary String output. Only local provider may
/// create its real cookie, and packet rewrite immediately consumes it.
pub struct Cookie(Zeroizing<[u8; COOKIE_BYTES]>);
impl Cookie {
    pub fn from_bytes(bytes: Zeroizing<[u8; COOKIE_BYTES]>) -> Self {
        Self(bytes)
    }
    /// Future local provider should pass a zeroizing, exact 32-character
    /// hexadecimal field from a separately scoped xauth result. No whitespace,
    /// automatic trimming, other lengths, fallback/default all-zero cookie.
    pub fn from_hex(value: Zeroizing<String>) -> Result<Self, X11Error> {
        if value.len() != COOKIE_BYTES * 2 {
            return Err(X11Error::InvalidCookie);
        }
        let mut out = Zeroizing::new([0u8; COOKIE_BYTES]);
        fn nibble(b: u8) -> Option<u8> {
            match b {
                b'0'..=b'9' => Some(b - b'0'),
                b'a'..=b'f' => Some(b - b'a' + 10),
                b'A'..=b'F' => Some(b - b'A' + 10),
                _ => None,
            }
        }
        for (i, pair) in value.as_bytes().as_chunks::<2>().0.iter().enumerate() {
            let high = nibble(pair[0]).ok_or(X11Error::InvalidCookie)?;
            let low = nibble(pair[1]).ok_or(X11Error::InvalidCookie)?;
            out[i] = (high << 4) | low;
        }
        if out.as_ref().ct_eq(&[0u8; COOKIE_BYTES]).into() {
            return Err(X11Error::InvalidCookie);
        }
        Ok(Self(out))
    }
    fn generate() -> Result<Self, X11Error> {
        let mut out = Zeroizing::new([0u8; COOKIE_BYTES]);
        SysRng
            .try_fill_bytes(out.as_mut())
            .map_err(|_| X11Error::RandomUnavailable)?;
        if out.as_ref().ct_eq(&[0u8; COOKIE_BYTES]).into() {
            return Err(X11Error::RandomUnavailable);
        }
        Ok(Self(out))
    }
    fn is_zero(&self) -> bool {
        bool::from(self.0.as_ref().ct_eq(&[0u8; COOKIE_BYTES]))
    }
    fn matches(&self, bytes: &[u8]) -> bool {
        bool::from(self.0.as_ref().ct_eq(bytes))
    }
}

/// The SSH request needs the fake cookie in hex, never the real cookie.
/// This wrapper is deliberately non-Debug; transport may borrow the value for
/// its explicit russh request. Passing to a dependency's owned String is a
/// separate secret lifetime boundary to audit at transport integration.
pub struct RequestCookie(Zeroizing<String>);
impl RequestCookie {
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

#[derive(Clone, Copy)]
struct Limits {
    setup: Duration,
    acquire: Duration,
    local_setup: Duration,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            setup: SETUP_TIMEOUT,
            acquire: ACQUIRE_TIMEOUT,
            local_setup: LOCAL_SETUP_TIMEOUT,
        }
    }
}
struct State {
    display: LocalDisplay,
    fake: Cookie,
    active: AtomicBool,
    stop: CancellationToken,
    permits: Arc<Semaphore>,
    limits: Limits,
}
impl State {
    fn revoke(&self) {
        self.active.store(false, Ordering::Release);
        self.stop.cancel();
        self.permits.close();
    }
    fn ensure_active(&self) -> Result<(), X11Error> {
        if self.stop.is_cancelled() {
            Err(X11Error::Revoked)
        } else if !self.active.load(Ordering::Acquire) {
            Err(X11Error::NotActivated)
        } else {
            Ok(())
        }
    }
}

/// Internal revoke-only token shared with the exact Connection owner. It can
/// stop preparation, pending channels and active relays immediately from Drop
/// without granting another owner access to the forwarding state or cookie.
#[derive(Clone)]
pub(crate) struct Revocation(CancellationToken);
impl Revocation {
    pub(crate) fn revoke(&self) {
        self.0.cancel();
    }
    pub(crate) fn is_revoked(&self) -> bool {
        self.0.is_cancelled()
    }
    pub(crate) async fn cancelled(&self) {
        self.0.cancelled().await;
    }
}

/// Prepared registration, not an active forwarding grant. A weak dispatch can
/// be installed before asking the server for X11; inbound channels before the
/// actual positive request reply must be rejected without touching local X11.
pub struct PreparedX11 {
    state: Option<Arc<State>>,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestOutcome {
    Accepted,
    Rejected,
    NotObserved,
}
impl PreparedX11 {
    /// Strict Linux local Unix core only; caller must first obtain an explicit
    /// user action tied to the exact trusted SSH-host fingerprint/generation.
    pub fn prepare(display: LocalDisplay) -> Result<Self, X11Error> {
        if capability() != Capability::LinuxLocalUnixCore {
            return Err(X11Error::UnsupportedPlatform);
        }
        let fake = Cookie::generate()?;
        Ok(Self::new(display, fake, Limits::default()))
    }
    fn new(display: LocalDisplay, fake: Cookie, limits: Limits) -> Self {
        Self {
            state: Some(Arc::new(State {
                display,
                fake,
                active: AtomicBool::new(false),
                stop: CancellationToken::new(),
                permits: Arc::new(Semaphore::new(MAX_CHANNELS)),
                limits,
            })),
        }
    }
    fn state(&self) -> &Arc<State> {
        self.state.as_ref().expect("unconsumed X11 preparation")
    }
    pub fn screen(&self) -> u32 {
        self.state().display.screen()
    }
    pub fn auth_protocol(&self) -> &'static str {
        "MIT-MAGIC-COOKIE-1"
    }
    pub fn request_cookie(&self) -> RequestCookie {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut text = Zeroizing::new(String::with_capacity(COOKIE_BYTES * 2));
        for &b in self.state().fake.0.iter() {
            text.push(HEX[usize::from(b >> 4)] as char);
            text.push(HEX[usize::from(b & 15)] as char);
        }
        RequestCookie(text)
    }
    pub fn dispatch(&self) -> Dispatch {
        Dispatch {
            state: Arc::downgrade(self.state()),
        }
    }
    pub(crate) fn revocation(&self) -> Revocation {
        Revocation(self.state().stop.clone())
    }
    /// Must reflect the matching SSH channel's observed positive response; a
    /// returned send future alone does not imply acceptance. Consumes prepared
    /// token. No activation on rejection/timeout/unknown.
    pub fn activate_after_ack(mut self, ack: RequestOutcome) -> Result<ForwardOwner, X11Error> {
        if ack != RequestOutcome::Accepted {
            return Err(X11Error::RequestNotAccepted);
        }
        let state = self.state.take().ok_or(X11Error::OwnerGone)?;
        if state.stop.is_cancelled() {
            state.revoke();
            return Err(X11Error::Revoked);
        }
        state.active.store(true, Ordering::Release);
        if state.stop.is_cancelled() {
            state.revoke();
            return Err(X11Error::Revoked);
        }
        Ok(ForwardOwner { state })
    }
}
impl Drop for PreparedX11 {
    fn drop(&mut self) {
        if let Some(state) = &self.state {
            state.revoke();
        }
    }
}

/// Unique owner for one connection generation. Drop or explicit revoke
/// invalidates every weak dispatch and cooperatively cancels all active relays.
/// Never clone this owner, reuse it on reconnect or bind it to another pane.
pub struct ForwardOwner {
    state: Arc<State>,
}
impl ForwardOwner {
    pub fn dispatch(&self) -> Dispatch {
        Dispatch {
            state: Arc::downgrade(&self.state),
        }
    }
    pub fn revoke(&self) {
        self.state.revoke();
    }
    pub fn active_channels(&self) -> usize {
        MAX_CHANNELS - self.state.permits.available_permits()
    }
}
impl Drop for ForwardOwner {
    fn drop(&mut self) {
        self.revoke();
    }
}

/// Weak channel-dispatch ticket. Holding a clone cannot extend the life or
/// authorization of the forwarding owner.
#[derive(Clone)]
pub struct Dispatch {
    state: Weak<State>,
}

/// Trusted local provider result. Must represent the exact reviewed display and
/// its real cookie. No default/missing cookie or untrusted fallback. A provider
/// MUST be cancellation-safe (no detached xauth/connection after future drop),
/// derive the actual local socket from LocalDisplay and check its identity.
/// This generic core does NOT itself open/verify a real Unix socket or xauth;
/// the transport exposes only the separately reviewed Linux production provider.
pub struct LocalPeer<S> {
    display: LocalDisplay,
    stream: S,
    cookie: Cookie,
}
impl<S> LocalPeer<S> {
    pub fn new(display: LocalDisplay, stream: S, cookie: Cookie) -> Self {
        Self {
            display,
            stream,
            cookie,
        }
    }
    #[cfg(target_os = "linux")]
    pub(crate) fn map_stream<T>(self, map: impl FnOnce(S) -> T) -> LocalPeer<T> {
        LocalPeer {
            display: self.display,
            stream: map(self.stream),
            cookie: self.cookie,
        }
    }
}

impl Dispatch {
    /// Synchronous bounded admission *before* a transport starts a task or
    /// performs any local operation. An inactive/revoked/unowned/over-limit
    /// channel must be explicitly closed by the transport, not queued.
    pub fn try_channel(&self) -> Result<ChannelLease, X11Error> {
        let state = self.state.upgrade().ok_or(X11Error::OwnerGone)?;
        state.ensure_active()?;
        let permit = state.permits.clone().try_acquire_owned().map_err(|_| {
            if state.stop.is_cancelled() {
                X11Error::Revoked
            } else {
                X11Error::TooManyChannels
            }
        })?;
        state.ensure_active()?;
        Ok(ChannelLease {
            state,
            _permit: permit,
        })
    }

    #[cfg(test)]
    async fn relay<R, L, F, Fut>(&self, mut remote: R, acquire: F) -> Result<(), X11Error>
    where
        R: AsyncRead + AsyncWrite + Unpin,
        L: AsyncRead + AsyncWrite + Unpin,
        F: FnOnce(LocalDisplay) -> Fut,
        Fut: std::future::Future<Output = Result<LocalPeer<L>, X11Error>>,
    {
        match self.try_channel() {
            Ok(lease) => lease.relay(remote, acquire).await,
            Err(error) => {
                let _ = timeout(CLOSE_TIMEOUT, remote.shutdown()).await;
                Err(error)
            }
        }
    }
}

/// Move-only incoming channel lease. Dropping before execution frees its slot;
/// it cannot be reused for another channel, pane or connection generation.
pub struct ChannelLease {
    state: Arc<State>,
    _permit: OwnedSemaphorePermit,
}
impl ChannelLease {
    /// Recheck the owner immediately before admitting the SSH channel.
    /// The relay still rechecks after admission, before local resource access.
    pub(crate) fn ensure_current(&self) -> Result<(), X11Error> {
        self.state.ensure_active()
    }

    /// Auth first, then acquire local resource, then rewrite, then relay.
    /// `remote` is the one incoming SSH X11 channel stream. Transport must
    /// also explicitly close the matching SSH channel on return (stream
    /// shutdown/drop alone is not proof of SSH channel teardown).
    pub async fn relay<R, L, F, Fut>(self, mut remote: R, acquire: F) -> Result<(), X11Error>
    where
        R: AsyncRead + AsyncWrite + Unpin,
        L: AsyncRead + AsyncWrite + Unpin,
        F: FnOnce(LocalDisplay) -> Fut,
        Fut: std::future::Future<Output = Result<LocalPeer<L>, X11Error>>,
    {
        let outcome = self.relay_inner(&mut remote, acquire).await;
        // A hostile peer may not cooperate; bounded best-effort stream close.
        let _ = timeout(CLOSE_TIMEOUT, remote.shutdown()).await;
        outcome
    }
    async fn relay_inner<R, L, F, Fut>(&self, remote: &mut R, acquire: F) -> Result<(), X11Error>
    where
        R: AsyncRead + AsyncWrite + Unpin,
        L: AsyncRead + AsyncWrite + Unpin,
        F: FnOnce(LocalDisplay) -> Fut,
        Fut: std::future::Future<Output = Result<LocalPeer<L>, X11Error>>,
    {
        let state = &self.state;
        state.ensure_active()?;
        let packet = tokio::select! {biased;
            _=state.stop.cancelled()=>return Err(X11Error::Revoked),
            result=timeout(state.limits.setup,read_verified_setup(remote,&state.fake))=>result.map_err(|_|X11Error::SetupTimedOut)??,
        };
        state.ensure_active()?;
        // Crucially defer invoking the provider until its branch is polled,
        // after fake-cookie validation and a cancellation-first select.
        let mut peer = tokio::select! {biased;
            _=state.stop.cancelled()=>return Err(X11Error::Revoked),
            result=timeout(state.limits.acquire,async{acquire(state.display).await})=>result.map_err(|_|X11Error::LocalAcquireTimedOut)?.map_err(|_|X11Error::LocalAcquireFailed)?,
        };
        state.ensure_active()?;
        if peer.display != state.display {
            return Err(X11Error::LocalDisplayMismatch);
        }
        if peer.cookie.is_zero() {
            return Err(X11Error::InvalidCookie);
        }
        if state.fake.matches(peer.cookie.0.as_ref()) {
            return Err(X11Error::LocalCookieConflict);
        }
        let mut packet = packet;
        packet[COOKIE_START..].copy_from_slice(peer.cookie.0.as_ref());
        // Reserved bytes/padding are not auth data and may be unspecified;
        // canonicalize rather than retransmitting peer's arbitrary padding.
        packet[1] = 0;
        packet[10..12].fill(0);
        packet[HEADER_BYTES + AUTH_PROTOCOL.len()..COOKIE_START].fill(0);
        drop(peer.cookie);
        tokio::select! {biased;
            _=state.stop.cancelled()=>return Err(X11Error::Revoked),
            result=timeout(state.limits.local_setup,async{peer.stream.write_all(packet.as_ref()).await?;peer.stream.flush().await})=>result.map_err(|_|X11Error::LocalSetupTimedOut)?.map_err(|_|X11Error::LocalSetupFailed)?,
        }
        drop(packet); // zeroize fake/real setup before forwarding any payload
        // `read_exact` consumed exactly the setup; bytes coalesced behind it
        // remain on remote and are relayed in order. No payload logging or
        // unbounded application buffer. Drop both streams on revoke/error.
        tokio::select! {biased;
            _=state.stop.cancelled()=>Err(X11Error::Revoked),
            result=copy_bidirectional(remote,&mut peer.stream)=>result.map(|_|()).map_err(|_|X11Error::RelayFailed),
        }
    }
}

async fn read_verified_setup<R: AsyncRead + Unpin>(
    reader: &mut R,
    fake: &Cookie,
) -> Result<Zeroizing<[u8; SETUP_BYTES]>, X11Error> {
    let mut packet = Zeroizing::new([0u8; SETUP_BYTES]);
    reader
        .read_exact(&mut packet[..HEADER_BYTES])
        .await
        .map_err(|_| X11Error::InvalidSetup)?;
    let little = match packet[0] {
        b'l' => true,
        b'B' => false,
        _ => return Err(X11Error::InvalidSetup),
    };
    let number = |i: usize| {
        let bytes = [packet[i], packet[i + 1]];
        if little {
            u16::from_le_bytes(bytes)
        } else {
            u16::from_be_bytes(bytes)
        }
    };
    // Strict X11 setup request v11.0 with exactly this auth protocol and
    // exact 16-byte data. Reject malformed/oversized lengths before reading
    // or allocating the body, no generic protocol or insecure no-cookie mode.
    if number(2) != 11
        || number(4) != 0
        || usize::from(number(6)) != AUTH_PROTOCOL.len()
        || usize::from(number(8)) != COOKIE_BYTES
    {
        return Err(X11Error::InvalidSetup);
    }
    reader
        .read_exact(&mut packet[HEADER_BYTES..])
        .await
        .map_err(|_| X11Error::InvalidSetup)?;
    if &packet[HEADER_BYTES..HEADER_BYTES + AUTH_PROTOCOL.len()] != AUTH_PROTOCOL {
        return Err(X11Error::InvalidSetup);
    }
    if !fake.matches(&packet[COOKIE_START..]) {
        return Err(X11Error::CookieMismatch);
    }
    Ok(packet)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{DuplexStream, duplex};

    const FAKE: [u8; COOKIE_BYTES] = [0x21; COOKIE_BYTES];
    const REAL: [u8; COOKIE_BYTES] = [0x63; COOKIE_BYTES];
    const OTHER: [u8; COOKIE_BYTES] = [0x42; COOKIE_BYTES];
    fn cookie(bytes: [u8; COOKIE_BYTES]) -> Cookie {
        Cookie::from_bytes(Zeroizing::new(bytes))
    }
    fn display() -> LocalDisplay {
        LocalDisplay::parse(":11.2").unwrap()
    }
    fn prepared(fake: [u8; COOKIE_BYTES]) -> PreparedX11 {
        PreparedX11::new(display(), cookie(fake), Limits::default())
    }
    fn owner(fake: [u8; COOKIE_BYTES]) -> ForwardOwner {
        prepared(fake)
            .activate_after_ack(RequestOutcome::Accepted)
            .unwrap()
    }
    fn packet(little: bool, token: [u8; COOKIE_BYTES]) -> Vec<u8> {
        let mut data = vec![0u8; SETUP_BYTES];
        data[0] = if little { b'l' } else { b'B' };
        let put = |data: &mut [u8], i: usize, n: u16| {
            data[i..i + 2].copy_from_slice(&if little {
                n.to_le_bytes()
            } else {
                n.to_be_bytes()
            });
        };
        put(&mut data, 2, 11);
        put(&mut data, 4, 0);
        put(&mut data, 6, AUTH_PROTOCOL.len() as u16);
        put(&mut data, 8, COOKIE_BYTES as u16);
        data[HEADER_BYTES..HEADER_BYTES + AUTH_PROTOCOL.len()].copy_from_slice(AUTH_PROTOCOL);
        data[COOKIE_START..].copy_from_slice(&token);
        data
    }
    fn should_not_acquire(
        counter: Arc<AtomicUsize>,
    ) -> impl FnOnce(LocalDisplay) -> std::future::Ready<Result<LocalPeer<DuplexStream>, X11Error>>
    {
        move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
            std::future::ready(Err(X11Error::LocalAcquireFailed))
        }
    }
    async fn reject(dispatch: Dispatch, data: Vec<u8>, expected: X11Error) {
        let calls = Arc::new(AtomicUsize::new(0));
        let (mut client, server) = duplex(1024);
        client.write_all(&data).await.unwrap();
        client.shutdown().await.unwrap();
        assert_eq!(
            dispatch
                .relay(server, should_not_acquire(calls.clone()))
                .await,
            Err(expected)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let mut byte = [0];
        assert_eq!(client.read(&mut byte).await.unwrap(), 0);
    }

    #[test]
    fn local_display_is_exact_unix_syntax_and_never_tcp_or_path() {
        let d = LocalDisplay::parse("unix:11.2").unwrap();
        assert_eq!(d, display());
        assert_eq!(d.display(), 11);
        assert_eq!(d.screen(), 2);
        assert_eq!(d.canonical(), ":11.2");
        assert_eq!(d.socket_path(), PathBuf::from("/tmp/.X11-unix/X11"));
        assert_eq!(LocalDisplay::parse(":0").unwrap().screen(), 0);
        for invalid in [
            "",
            "localhost:0",
            "127.0.0.1:0",
            "[::1]:0",
            "other.invalid:1",
            "/tmp/.X11-unix/X0",
            "/private/tmp/com.apple.launchd.xyz/org.xquartz:0",
            "unix/:0",
            "unix:01",
            ":01",
            ":0.00",
            ":-1",
            ":+1",
            ":65536",
            ":0.4294967296",
            ":0.1.2",
            ":0.",
            ":",
            " :0",
            ":0\n",
            "unix::0",
            ":0/path",
        ] {
            assert_eq!(
                LocalDisplay::parse(invalid),
                Err(X11Error::InvalidDisplay),
                "{invalid:?}"
            );
        }
    }
    #[test]
    fn cookie_hex_exact_and_only_fake_cookie_for_request() {
        let bytes = Cookie::from_hex(Zeroizing::new("21".repeat(16))).unwrap();
        assert!(bytes.matches(&FAKE));
        for invalid in [
            "",
            "21",
            "00".repeat(16).as_str(),
            "zz".repeat(16).as_str(),
            " 2121212121212121212121212121212",
        ] {
            assert!(matches!(
                Cookie::from_hex(Zeroizing::new(invalid.into())),
                Err(X11Error::InvalidCookie)
            ));
        }
        let prepared = prepared(FAKE);
        assert_eq!(prepared.screen(), 2);
        assert_eq!(prepared.auth_protocol(), "MIT-MAGIC-COOKIE-1");
        assert_eq!(prepared.request_cookie().as_str(), "21".repeat(16));
        // Real platform constructor uses actual system RNG only when platform
        // eligible; no server, xauth, local user credentials or network use.
        if capability() == Capability::LinuxLocalUnixCore {
            let a = PreparedX11::prepare(display()).unwrap();
            let b = PreparedX11::prepare(display()).unwrap();
            assert!(a.request_cookie().as_str() != b.request_cookie().as_str());
        } else {
            assert!(matches!(
                PreparedX11::prepare(display()),
                Err(X11Error::UnsupportedPlatform)
            ));
        }
    }

    #[test]
    fn prepared_revocation_handle_prevents_late_positive_ack_activation() {
        let prepared = prepared(FAKE);
        let dispatch = prepared.dispatch();
        let revoke = prepared.revocation();
        revoke.revoke();
        assert!(matches!(
            prepared.activate_after_ack(RequestOutcome::Accepted),
            Err(X11Error::Revoked)
        ));
        assert!(matches!(dispatch.try_channel(), Err(X11Error::OwnerGone)));
    }

    #[tokio::test]
    async fn synchronous_channel_leases_bound_tasks_and_revocation_blocks_parked_lease() {
        let owner = owner(FAKE);
        let dispatch = owner.dispatch();
        let mut leases = (0..MAX_CHANNELS)
            .map(|_| dispatch.try_channel().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(owner.active_channels(), MAX_CHANNELS);
        assert!(matches!(
            dispatch.try_channel(),
            Err(X11Error::TooManyChannels)
        ));
        drop(leases.pop());
        assert_eq!(owner.active_channels(), MAX_CHANNELS - 1);
        let parked = dispatch.try_channel().unwrap();
        assert_eq!(parked.ensure_current(), Ok(()));
        owner.revoke();
        assert_eq!(parked.ensure_current(), Err(X11Error::Revoked));
        let calls = Arc::new(AtomicUsize::new(0));
        let (_remote, server) = duplex(64);
        assert_eq!(
            parked
                .relay(server, should_not_acquire(calls.clone()))
                .await,
            Err(X11Error::Revoked)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        drop(leases);
        assert_eq!(owner.active_channels(), 0);
    }

    #[tokio::test]
    async fn pending_rejected_revoked_and_dropped_owner_never_acquire() {
        let prep = prepared(FAKE);
        let dispatch = prep.dispatch();
        reject(dispatch.clone(), packet(true, FAKE), X11Error::NotActivated).await;
        assert!(matches!(
            prep.activate_after_ack(RequestOutcome::Rejected),
            Err(X11Error::RequestNotAccepted)
        ));
        reject(dispatch, packet(true, FAKE), X11Error::OwnerGone).await;
        let prep = prepared(FAKE);
        let dispatch = prep.dispatch();
        assert!(matches!(
            prep.activate_after_ack(RequestOutcome::NotObserved),
            Err(X11Error::RequestNotAccepted)
        ));
        reject(dispatch, packet(true, FAKE), X11Error::OwnerGone).await;
        let owner = owner(FAKE);
        let dispatch = owner.dispatch();
        owner.revoke();
        reject(dispatch.clone(), packet(true, FAKE), X11Error::Revoked).await;
        drop(owner);
        reject(dispatch, packet(true, FAKE), X11Error::OwnerGone).await;
    }

    #[tokio::test]
    async fn invalid_setup_wrong_cookie_and_cross_owner_never_acquire() {
        let a = owner(FAKE);
        let b = owner(OTHER);
        reject(a.dispatch(), packet(true, OTHER), X11Error::CookieMismatch).await;
        reject(b.dispatch(), packet(false, FAKE), X11Error::CookieMismatch).await;
        let mut bad = packet(true, FAKE);
        bad[0] = b'X';
        reject(a.dispatch(), bad, X11Error::InvalidSetup).await;
        let mut bad = packet(true, FAKE);
        bad[2] = 12;
        reject(a.dispatch(), bad, X11Error::InvalidSetup).await;
        let mut bad = packet(false, FAKE);
        bad[5] = 1;
        reject(a.dispatch(), bad, X11Error::InvalidSetup).await;
        let mut bad = packet(true, FAKE);
        bad[6] = 0xff;
        bad[7] = 0xff;
        bad.truncate(HEADER_BYTES);
        reject(a.dispatch(), bad, X11Error::InvalidSetup).await;
        let mut bad = packet(true, FAKE);
        bad[8] = 0;
        bad[9] = 0;
        bad.truncate(HEADER_BYTES);
        reject(a.dispatch(), bad, X11Error::InvalidSetup).await;
        let mut bad = packet(false, FAKE);
        bad[HEADER_BYTES] = b'N';
        reject(a.dispatch(), bad, X11Error::InvalidSetup).await;
        let mut short = packet(true, FAKE);
        short.truncate(SETUP_BYTES - 1);
        reject(a.dispatch(), short, X11Error::InvalidSetup).await;
        assert_eq!(a.active_channels(), 0);
        assert_eq!(b.active_channels(), 0);
    }

    #[tokio::test]
    async fn authenticates_before_provider_then_rewrites_both_byte_orders_and_preserves_tail() {
        for little in [true, false] {
            let owner = owner(FAKE);
            let dispatch = owner.dispatch();
            let calls = Arc::new(AtomicUsize::new(0));
            let counted = calls.clone();
            let (mut remote, upstream) = duplex(1024);
            let (local, mut display_peer) = duplex(1024);
            let task = tokio::spawn(async move {
                dispatch
                    .relay(upstream, move |target| {
                        counted.fetch_add(1, Ordering::SeqCst);
                        assert_eq!(target, display());
                        std::future::ready(Ok(LocalPeer::new(target, local, cookie(REAL))))
                    })
                    .await
            });
            let mut setup = packet(little, FAKE);
            setup[1] = 0xff;
            setup[10] = 0xff;
            setup[HEADER_BYTES + AUTH_PROTOCOL.len()] = 0xff;
            remote.write_all(&setup[..HEADER_BYTES - 1]).await.unwrap();
            tokio::task::yield_now().await;
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            remote
                .write_all(&setup[HEADER_BYTES - 1..SETUP_BYTES - 1])
                .await
                .unwrap();
            tokio::task::yield_now().await;
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            let suffix = [setup[SETUP_BYTES - 1], b'T', b'A', b'I', b'L'];
            remote.write_all(&suffix).await.unwrap();
            let mut received = vec![0u8; SETUP_BYTES + 4];
            timeout(
                Duration::from_secs(1),
                display_peer.read_exact(&mut received),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert_eq!(&received[..SETUP_BYTES], packet(little, REAL));
            assert_eq!(&received[SETUP_BYTES..], b"TAIL");
            display_peer.write_all(b"reply").await.unwrap();
            let mut response = [0u8; 5];
            remote.read_exact(&mut response).await.unwrap();
            assert_eq!(&response, b"reply");
            remote.shutdown().await.unwrap();
            display_peer.shutdown().await.unwrap();
            assert_eq!(
                timeout(Duration::from_secs(1), task)
                    .await
                    .unwrap()
                    .unwrap(),
                Ok(())
            );
            assert_eq!(owner.active_channels(), 0);
        }
    }

    #[tokio::test]
    async fn stalled_setup_times_out_without_provider_and_stalled_acquire_is_bounded() {
        let limits = Limits {
            setup: Duration::from_millis(35),
            acquire: Duration::from_millis(35),
            local_setup: Duration::from_millis(35),
        };
        let owner = PreparedX11::new(display(), cookie(FAKE), limits)
            .activate_after_ack(RequestOutcome::Accepted)
            .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let (_remote, server) = duplex(64);
        assert_eq!(
            owner
                .dispatch()
                .relay(server, should_not_acquire(calls.clone()))
                .await,
            Err(X11Error::SetupTimedOut)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let (mut remote, server) = duplex(64);
        remote.write_all(&packet(true, FAKE)).await.unwrap();
        struct DropMarker(Arc<AtomicUsize>);
        impl Drop for DropMarker {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let dropped = Arc::new(AtomicUsize::new(0));
        let marker = dropped.clone();
        let provider = calls.clone();
        let result = owner
            .dispatch()
            .relay(server, move |_| async move {
                provider.fetch_add(1, Ordering::SeqCst);
                let _marker = DropMarker(marker);
                std::future::pending::<Result<LocalPeer<DuplexStream>, X11Error>>().await
            })
            .await;
        assert_eq!(result, Err(X11Error::LocalAcquireTimedOut));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        assert_eq!(owner.active_channels(), 0);
    }

    #[tokio::test]
    async fn blocked_local_setup_times_out_and_releases_exact_lease() {
        let limits = Limits {
            setup: Duration::from_secs(1),
            acquire: Duration::from_secs(1),
            local_setup: Duration::from_millis(35),
        };
        let owner = PreparedX11::new(display(), cookie(FAKE), limits)
            .activate_after_ack(RequestOutcome::Accepted)
            .unwrap();
        let (mut remote, server) = duplex(64);
        remote.write_all(&packet(true, FAKE)).await.unwrap();
        let (local, mut local_peer) = duplex(1); // cannot accept a whole setup
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let result = owner
            .dispatch()
            .relay(server, move |target| {
                counted.fetch_add(1, Ordering::SeqCst);
                std::future::ready(Ok(LocalPeer::new(target, local, cookie(REAL))))
            })
            .await;
        assert_eq!(result, Err(X11Error::LocalSetupTimedOut));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(owner.active_channels(), 0);
        // A legitimately authorized local peer may have received a partial
        // setup; the worker does not retry or send its bytes back to remote.
        let mut partial = Vec::new();
        local_peer.read_to_end(&mut partial).await.unwrap();
        assert_eq!(partial.len(), 1);
        let mut byte = [0];
        assert_eq!(remote.read(&mut byte).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn revoked_during_partial_setup_never_acquires_and_bound_is_exact() {
        let owner = owner(FAKE);
        let calls = Arc::new(AtomicUsize::new(0));
        let mut tasks = Vec::new();
        let mut clients = Vec::new();
        for _ in 0..MAX_CHANNELS {
            let dispatch = owner.dispatch();
            let (client, server) = duplex(64);
            clients.push(client);
            let counted = calls.clone();
            tasks.push(tokio::spawn(async move {
                dispatch.relay(server, should_not_acquire(counted)).await
            }));
        }
        timeout(Duration::from_secs(1), async {
            while owner.active_channels() != MAX_CHANNELS {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        reject(
            owner.dispatch(),
            packet(true, FAKE),
            X11Error::TooManyChannels,
        )
        .await;
        clients[0]
            .write_all(&packet(true, FAKE)[..10])
            .await
            .unwrap();
        owner.revoke();
        for task in tasks {
            assert_eq!(
                timeout(Duration::from_secs(1), task)
                    .await
                    .unwrap()
                    .unwrap(),
                Err(X11Error::Revoked)
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(owner.active_channels(), 0);
    }

    #[tokio::test]
    async fn revoke_during_acquire_drops_provider_future() {
        let owner = owner(FAKE);
        let (mut remote, server) = duplex(64);
        let dispatch = owner.dispatch();
        remote.write_all(&packet(true, FAKE)).await.unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let dropped = Arc::new(AtomicBool::new(false));
        let marker = dropped.clone();
        struct DropMarker(Arc<AtomicBool>);
        impl Drop for DropMarker {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let task = tokio::spawn(async move {
            dispatch
                .relay(server, move |_| async move {
                    let _marker = DropMarker(marker);
                    let _ = tx.send(());
                    std::future::pending::<Result<LocalPeer<DuplexStream>, X11Error>>().await
                })
                .await
        });
        timeout(Duration::from_secs(1), rx).await.unwrap().unwrap();
        owner.revoke();
        assert_eq!(
            timeout(Duration::from_secs(1), task)
                .await
                .unwrap()
                .unwrap(),
            Err(X11Error::Revoked)
        );
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn wrong_display_zero_or_fake_as_real_cannot_be_forwarded() {
        let owner = owner(FAKE);
        for (target, local_cookie, expected) in [
            (
                LocalDisplay::parse(":12.2").unwrap(),
                REAL,
                X11Error::LocalDisplayMismatch,
            ),
            (display(), [0u8; COOKIE_BYTES], X11Error::InvalidCookie),
            (display(), FAKE, X11Error::LocalCookieConflict),
        ] {
            let (mut remote, server) = duplex(64);
            let (local, mut local_peer) = duplex(64);
            remote.write_all(&packet(true, FAKE)).await.unwrap();
            assert_eq!(
                owner
                    .dispatch()
                    .relay(server, move |_| std::future::ready(Ok(LocalPeer::new(
                        target,
                        local,
                        cookie(local_cookie)
                    ))))
                    .await,
                Err(expected)
            );
            let mut byte = [0];
            assert_eq!(local_peer.read(&mut byte).await.unwrap(), 0);
            assert_eq!(remote.read(&mut byte).await.unwrap(), 0);
        }
    }

    #[tokio::test]
    async fn drop_owner_cancels_live_relay_but_not_sibling_same_display() {
        let a = owner(FAKE);
        let b = owner(OTHER);
        async fn launch(
            owner: &ForwardOwner,
            fake: [u8; COOKIE_BYTES],
        ) -> (
            DuplexStream,
            DuplexStream,
            tokio::task::JoinHandle<Result<(), X11Error>>,
        ) {
            let (mut remote, server) = duplex(128);
            let (local, mut peer) = duplex(128);
            remote.write_all(&packet(true, fake)).await.unwrap();
            let dispatch = owner.dispatch();
            let task = tokio::spawn(async move {
                dispatch
                    .relay(server, move |target| {
                        std::future::ready(Ok(LocalPeer::new(target, local, cookie(REAL))))
                    })
                    .await
            });
            let mut received = [0u8; SETUP_BYTES];
            peer.read_exact(&mut received).await.unwrap();
            assert_eq!(received.as_slice(), packet(true, REAL));
            (remote, peer, task)
        }
        let (mut ra, mut la, ta) = launch(&a, FAKE).await;
        let (mut rb, mut lb, tb) = launch(&b, OTHER).await;
        drop(a);
        assert_eq!(
            timeout(Duration::from_secs(1), ta).await.unwrap().unwrap(),
            Err(X11Error::Revoked)
        );
        let mut byte = [0];
        assert_eq!(ra.read(&mut byte).await.unwrap(), 0);
        assert_eq!(la.read(&mut byte).await.unwrap(), 0);
        rb.write_all(b"B").await.unwrap();
        lb.read_exact(&mut byte).await.unwrap();
        assert_eq!(&byte, b"B");
        assert_eq!(b.active_channels(), 1);
        b.revoke();
        assert_eq!(
            timeout(Duration::from_secs(1), tb).await.unwrap().unwrap(),
            Err(X11Error::Revoked)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn synthetic_unix_socketpair_only_after_validated_cookie() {
        // Kernel-local socketpair fixture: no address bind/listen, no actual
        // X server, SSH, xauth or DISPLAY/environment lookup. The synthetic
        // provider creates the pair only after validating the fake cookie.
        let owner = owner(FAKE);
        let dispatch = owner.dispatch();
        let (mut remote, server) = duplex(128);
        let (tx, rx) = tokio::sync::oneshot::channel();
        remote.write_all(&packet(false, FAKE)).await.unwrap();
        let task = tokio::spawn(async move {
            dispatch
                .relay(server, move |target| async move {
                    let (stream, mock) =
                        tokio::net::UnixStream::pair().map_err(|_| X11Error::LocalAcquireFailed)?;
                    let _ = tx.send(mock);
                    Ok(LocalPeer::new(target, stream, cookie(REAL)))
                })
                .await
        });
        let mut mock = timeout(Duration::from_secs(1), rx).await.unwrap().unwrap();
        let mut setup = [0u8; SETUP_BYTES];
        mock.read_exact(&mut setup).await.unwrap();
        assert_eq!(setup.as_slice(), packet(false, REAL));
        mock.write_all(b"fixture-response").await.unwrap();
        let mut response = [0u8; 16];
        remote.read_exact(&mut response).await.unwrap();
        assert_eq!(&response, b"fixture-response");
        owner.revoke();
        assert_eq!(
            timeout(Duration::from_secs(1), task)
                .await
                .unwrap()
                .unwrap(),
            Err(X11Error::Revoked)
        );
        let mut byte = [0];
        assert_eq!(mock.read(&mut byte).await.unwrap(), 0);
    }
}
