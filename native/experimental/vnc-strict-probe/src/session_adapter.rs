//! Standalone native session adapter. GPUI integration is intentionally absent.
//! An explicit endpoint/trust/access review and a one-shot post-verification
//! credential review are required. Supplied sockets remain numeric loopback
//! only. Feature `reviewed-direct-dial` adds a separate reviewed numeric dial;
//! disabled by default and no GUI launch route is installed.
use crate::{
    AuthProof, FixtureCredentialError, FixtureVncSecret, PreAuthProof,
    raw_handoff::{FixtureAttempt, FixtureOwner, FixtureSession, FixtureSessionFrame},
};
use rustls::{
    RootCertStore,
    pki_types::{CertificateDer, ServerName},
};
use sha2::{Digest, Sha256};
use std::{
    future::Future,
    net::{IpAddr, SocketAddr},
    sync::Arc,
};
use tokio::{net::TcpStream, sync::oneshot};
use zeroize::Zeroizing;

pub use crate::raw_handoff::{
    FixtureInput as ManualInput, FrameError as SessionError, SessionCleanup, SessionEnd,
    SessionReceipt, WheelDirection,
};

#[cfg(feature = "reviewed-direct-dial")]
use tokio::time::{Duration, Instant};

#[cfg(feature = "reviewed-direct-dial")]
const DIRECT_START_WINDOW: Duration = Duration::from_secs(15);

const MAX_ROOTS: usize = 32;
const MAX_ROOT_BYTES: usize = 64 * 1024;
const MAX_ROOT_TOTAL: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Access {
    ViewOnly,
    Interactive,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReviewError {
    InvalidEndpoint,
    InvalidIdentity,
    EmptyOrOversizedRoots,
    InvalidRoot,
    DuplicateRoot,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StartError {
    EndpointMismatch,
    RemoteAdmissionDisabled,
    Session(SessionError),
}

/// Display these exact fields in the review UI before consuming `confirm`.
/// Constructing this value does not itself establish human consent. CA
/// fingerprints are SHA-256 of the exact supplied DER; no OS trust import,
/// certificate override or automatically accepted trust-on-first-use.
pub struct EndpointReview {
    summary: EndpointSummary,
    roots: RootCertStore,
}

struct EndpointSummary {
    endpoint: SocketAddr,
    identity: ServerName<'static>,
    identity_text: String,
    fingerprints: Vec<[u8; 32]>,
    access: Access,
}

impl EndpointReview {
    pub fn new(
        endpoint: SocketAddr,
        identity: String,
        certificates: Vec<CertificateDer<'static>>,
        access: Access,
    ) -> Result<Self, ReviewError> {
        let ip = endpoint.ip();
        if endpoint.port() == 0
            || ip.is_unspecified()
            || ip.is_multicast()
            || matches!(ip, IpAddr::V4(v4) if v4.is_broadcast())
            // Reject addresses with a second spelling or hidden flow info.
            || matches!(endpoint, SocketAddr::V6(v6)
                if v6.ip().to_ipv4_mapped().is_some() || v6.flowinfo() != 0)
        {
            return Err(ReviewError::InvalidEndpoint);
        }
        if identity.is_empty() || identity.len() > 253 {
            return Err(ReviewError::InvalidIdentity);
        }
        let identity = ServerName::try_from(identity).map_err(|_| ReviewError::InvalidIdentity)?;
        // An explicit DNS identity may be verified against a separately
        // reviewed numeric endpoint (no DNS lookup here). An IP identity
        // must denote that exact reviewed address, not another IP.
        if matches!(&identity, ServerName::IpAddress(addr) if IpAddr::from(*addr) != ip) {
            return Err(ReviewError::InvalidIdentity);
        }
        if certificates.is_empty() || certificates.len() > MAX_ROOTS {
            return Err(ReviewError::EmptyOrOversizedRoots);
        }
        let mut total = 0_usize;
        let mut fingerprints = Vec::with_capacity(certificates.len());
        let mut roots = RootCertStore::empty();
        for certificate in certificates {
            let bytes = certificate.as_ref();
            total = total
                .checked_add(bytes.len())
                .ok_or(ReviewError::EmptyOrOversizedRoots)?;
            if bytes.is_empty() || bytes.len() > MAX_ROOT_BYTES || total > MAX_ROOT_TOTAL {
                return Err(ReviewError::EmptyOrOversizedRoots);
            }
            let fingerprint: [u8; 32] = Sha256::digest(bytes).into();
            if fingerprints.contains(&fingerprint) {
                return Err(ReviewError::DuplicateRoot);
            }
            roots
                .add(certificate)
                .map_err(|_| ReviewError::InvalidRoot)?;
            fingerprints.push(fingerprint);
        }
        let identity_text = identity.to_str().into_owned();
        Ok(Self {
            summary: EndpointSummary {
                endpoint,
                identity,
                identity_text,
                fingerprints,
                access,
            },
            roots,
        })
    }

    pub fn endpoint(&self) -> SocketAddr {
        self.summary.endpoint
    }
    pub fn identity(&self) -> &str {
        &self.summary.identity_text
    }
    pub fn root_fingerprints(&self) -> &[[u8; 32]] {
        &self.summary.fingerprints
    }
    pub fn access(&self) -> Access {
        self.summary.access
    }

    /// Call only from the actual positive, current review action. The
    /// returned object is move-only and cannot be rebound to another intent.
    pub fn confirm(self) -> ReviewedEndpoint {
        ReviewedEndpoint(self)
    }
}

pub struct ReviewedEndpoint(EndpointReview);

/// This callback is invoked exactly once, ONLY after verified TLS for the
/// reviewed endpoint and SAN identity. Do not retrieve a stored password
/// or derive credentials in advance. The adapter does not expose TLS.
pub struct CredentialReview {
    summary: EndpointSummary,
    proof: PreAuthProof,
}

impl CredentialReview {
    pub fn endpoint(&self) -> SocketAddr {
        self.summary.endpoint
    }
    pub fn identity(&self) -> &str {
        &self.summary.identity_text
    }
    pub fn root_fingerprints(&self) -> &[[u8; 32]] {
        &self.summary.fingerprints
    }
    pub fn access(&self) -> Access {
        self.summary.access
    }
    pub fn proof(&self) -> PreAuthProof {
        self.proof
    }
}

/// Move-only, zeroized secret; no Debug/Clone/Display or storage interface.
pub struct VncPassword(FixtureVncSecret);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CredentialDecision {
    InvalidBytes,
    Cancelled,
}

impl VncPassword {
    pub fn from_ascii_bytes(bytes: Zeroizing<Vec<u8>>) -> Result<Self, CredentialDecision> {
        FixtureVncSecret::from_ascii_bytes(bytes)
            .map(Self)
            .map_err(|_| CredentialDecision::InvalidBytes)
    }
}

/// Unique wrapper authority in addition to the original watch-channel
/// generation/attempt ticket. An old task finishing cannot clear a newer
/// reservation, even if the numeric generation was deliberately reused.
struct AttemptStamp {
    identity: Arc<()>,
    generation: u64,
}

pub struct SessionOwner {
    inner: FixtureOwner,
    current: Option<Arc<()>>,
}

impl SessionOwner {
    pub fn new(generation: u64) -> Self {
        Self {
            inner: FixtureOwner::new(generation),
            current: None,
        }
    }

    pub fn generation(&self) -> u64 {
        self.inner.generation()
    }

    pub fn advance_generation(&mut self) -> Result<u64, SessionError> {
        let next = self.inner.advance_generation()?;
        self.current = None;
        Ok(next)
    }

    pub fn cancel_current(&mut self) {
        self.inner.cancel();
        self.current = None;
    }

    fn is_current(&self, stamp: &AttemptStamp) -> bool {
        stamp.generation == self.generation()
            && self
                .current
                .as_ref()
                .is_some_and(|now| Arc::ptr_eq(now, &stamp.identity))
    }

    pub fn begin_attempt(
        &mut self,
        expected_generation: u64,
        reviewed: ReviewedEndpoint,
    ) -> Result<SessionAttempt, SessionError> {
        let inner = self.inner.begin_attempt(expected_generation)?;
        let identity = Arc::new(());
        self.current = Some(Arc::clone(&identity));
        Ok(SessionAttempt {
            inner,
            reviewed,
            #[cfg(feature = "reviewed-direct-dial")]
            direct_deadline: Instant::now() + DIRECT_START_WINDOW,
            stamp: AttemptStamp {
                identity,
                generation: expected_generation,
            },
        })
    }

    /// Clear only a failed exact attempt. A stale async task cannot cancel a
    /// newer session. A dropped start future without this object needs the
    /// explicit current owner's cancel/generation change.
    pub fn release_failed(&mut self, failed: StartFailure) -> bool {
        if !self.is_current(&failed.stamp) {
            return false;
        }
        self.cancel_current();
        true
    }

    /// A requested stop alone is NOT join evidence. Unconfirmed fork cleanup
    /// leaves the attempt reserved for explicit owner intervention; a stale
    /// joined session cannot clear the currently reserved, newer attempt.
    pub fn release_joined(&mut self, session: &NativeSession) -> bool {
        if !session.joined_and_clean || !self.is_current(&session.stamp) {
            return false;
        }
        self.cancel_current();
        true
    }
}

/// One reviewed attempt. No DNS, no outbound fallback and no
/// public authenticated token that a caller could retain beyond handoff.
pub struct SessionAttempt {
    inner: FixtureAttempt,
    reviewed: ReviewedEndpoint,
    #[cfg(feature = "reviewed-direct-dial")]
    direct_deadline: Instant,
    stamp: AttemptStamp,
}

pub struct StartFailure {
    error: StartError,
    stamp: AttemptStamp,
}

impl StartFailure {
    pub fn error(&self) -> StartError {
        self.error
    }
}

impl SessionAttempt {
    /// Consumes the caller's exact connected TCP stream; the standalone build
    /// intentionally rejects remote admission before reading RFB or requesting
    /// a password. Opt-in direct admission uses a separate method below.
    pub async fn start<F, Fut>(
        self,
        stream: TcpStream,
        supply_password: F,
    ) -> Result<NativeSession, StartFailure>
    where
        F: FnOnce(CredentialReview) -> Fut,
        Fut: Future<Output = Result<VncPassword, CredentialDecision>>,
    {
        let Self {
            inner,
            reviewed: ReviewedEndpoint(EndpointReview { summary, roots }),
            stamp,
            ..
        } = self;
        let result = async move {
            if stream.peer_addr().ok() != Some(summary.endpoint) {
                return Err(StartError::EndpointMismatch);
            }
            if !summary.endpoint.ip().is_loopback()
                || !stream
                    .local_addr()
                    .is_ok_and(|addr| addr.ip().is_loopback())
            {
                return Err(StartError::RemoteAdmissionDisabled);
            }
            let access = summary.access;
            let identity = summary.identity.clone();
            let authenticated = inner
                .authenticate(stream, identity, roots, move |proof| async move {
                    supply_password(CredentialReview { summary, proof })
                        .await
                        .map(|secret| secret.0)
                        .map_err(|decision| match decision {
                            CredentialDecision::InvalidBytes => {
                                FixtureCredentialError::InvalidBytes
                            }
                            CredentialDecision::Cancelled => FixtureCredentialError::Cancelled,
                        })
                })
                .await
                .map_err(StartError::Session)?;
            // Immediately consume the private token on the same verified
            // stream; callers cannot delay/rebind it or restart auth.
            let session = authenticated
                .start_adapter_session(access == Access::Interactive)
                .map_err(StartError::Session)?;
            Ok::<_, StartError>((session, access))
        }
        .await;
        match result {
            Ok((inner, access)) => Ok(NativeSession {
                inner,
                stamp,
                access,
                joined_and_clean: false,
            }),
            Err(error) => Err(StartFailure { error, stamp }),
        }
    }
    /// Start the separate reviewed numeric direct route. Takes no stream,
    /// address override, resolver, connector or retry policy. Call from the
    /// explicit reviewed Connect action; all stages including cooperative
    /// manual password entry share the 15s deadline from begin_attempt.
    #[cfg(feature = "reviewed-direct-dial")]
    pub async fn start_reviewed_direct<F, Fut>(
        self,
        supply_password: F,
    ) -> Result<NativeSession, StartFailure>
    where
        F: FnOnce(CredentialReview) -> Fut,
        Fut: Future<Output = Result<VncPassword, CredentialDecision>>,
    {
        let Self {
            inner,
            reviewed: ReviewedEndpoint(EndpointReview { summary, roots }),
            stamp,
            direct_deadline,
        } = self;
        let result = async move {
            let access = summary.access;
            let endpoint = summary.endpoint;
            let identity = summary.identity.clone();
            let authenticated = inner
                .dial_reviewed_direct(
                    endpoint,
                    identity,
                    roots,
                    move |proof| async move {
                        supply_password(CredentialReview { summary, proof })
                            .await
                            .map(|secret| secret.0)
                            .map_err(|decision| match decision {
                                CredentialDecision::InvalidBytes => {
                                    FixtureCredentialError::InvalidBytes
                                }
                                CredentialDecision::Cancelled => FixtureCredentialError::Cancelled,
                            })
                    },
                    direct_deadline,
                )
                .await
                .map_err(StartError::Session)?;
            let session = authenticated
                .start_adapter_session(access == Access::Interactive)
                .map_err(StartError::Session)?;
            Ok::<_, StartError>((session, access))
        }
        .await;
        match result {
            Ok((inner, access)) => Ok(NativeSession {
                inner,
                stamp,
                access,
                joined_and_clean: false,
            }),
            Err(error) => Err(StartFailure { error, stamp }),
        }
    }

    #[cfg(all(test, feature = "reviewed-direct-dial"))]
    pub(crate) fn shorten_direct_deadline(&mut self, window: Duration) {
        self.direct_deadline = self.direct_deadline.min(Instant::now() + window);
    }
}

/// Owned RGBA snapshot, alpha=255. Keep at most one in the presentation
/// layer. Do not persist or log pixels; always revalidate at actual paint.
pub struct RgbaFrame(FixtureSessionFrame);

impl RgbaFrame {
    pub fn proof(&self) -> AuthProof {
        self.0.proof()
    }
    pub fn sequence(&self) -> u64 {
        self.0.sequence()
    }
    pub fn generation(&self) -> u64 {
        self.0.generation()
    }
    pub fn attempt(&self) -> u64 {
        self.0.attempt()
    }
    pub fn dimensions(&self) -> (u16, u16) {
        self.0.dimensions()
    }
    pub fn rgba(&self) -> &[u8] {
        self.0.pixels()
    }

    /// Transfer the owned RGBA bytes into a renderer without cloning the
    /// framebuffer. Keep the opaque witness alongside that renderer image;
    /// only this exact witness can authorize paint or subsequent input.
    pub fn into_render_parts(self) -> (FrameWitness, Vec<u8>) {
        let (identity, rgba) = self.0.into_pixel_parts();
        (FrameWitness(identity), rgba)
    }
}

/// Move-only identity for projected pixels. It no longer owns a framebuffer;
/// no public constructor, Clone or replacement of generation/sequence.
pub struct FrameWitness(FixtureSessionFrame);

impl FrameWitness {
    pub fn sequence(&self) -> u64 {
        self.0.sequence()
    }
    pub fn generation(&self) -> u64 {
        self.0.generation()
    }
    pub fn attempt(&self) -> u64 {
        self.0.attempt()
    }
    pub fn dimensions(&self) -> (u16, u16) {
        self.0.dimensions()
    }
}

/// Empty means no new completed snapshot or transient mailbox contention,
/// never permission to present a retained old frame without revalidation.
pub enum FramePoll {
    Frame(RgbaFrame),
    Empty,
    Retired,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InputPoll {
    Pending,
    WrittenLocally,
    /// After admission: local delivery was not confirmed; reason if known.
    /// Even owner retirement or a timeout cannot recall a partial wire write.
    Unconfirmed(Option<SessionError>),
    Consumed,
}

/// One explicit manual action receipt, never replays on polling.
pub struct ManualReceipt(Option<oneshot::Receiver<Result<(), SessionError>>>);

impl ManualReceipt {
    pub fn poll(&mut self) -> InputPoll {
        let Some(rx) = &mut self.0 else {
            return InputPoll::Consumed;
        };
        let result = match rx.try_recv() {
            Ok(Ok(())) => InputPoll::WrittenLocally,
            Ok(Err(error)) => InputPoll::Unconfirmed(Some(error)),
            Err(oneshot::error::TryRecvError::Empty) => return InputPoll::Pending,
            Err(oneshot::error::TryRecvError::Closed) => InputPoll::Unconfirmed(None),
        };
        self.0 = None;
        result
    }
}

/// Terminal disposition for separately reviewed ASCII ClientCutText.
#[cfg(feature = "reviewed-text-transport")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReviewedTextOutcome {
    WrittenLocally,
    RejectedBeforeWire,
    Unconfirmed(Option<SessionError>),
}

#[cfg(feature = "reviewed-text-transport")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReviewedTextPoll {
    Pending,
    Finished(ReviewedTextOutcome),
    Consumed,
}

/// One owned, revocable receipt. Dropping it revokes the worker lease; no
/// retry or replay API. A terminal success certifies local write/flush only.
#[cfg(feature = "reviewed-text-transport")]
pub struct ReviewedTextReceipt {
    review: crate::raw_handoff::ScopedTextReview,
    receipt: Option<oneshot::Receiver<Result<(), SessionError>>>,
}

#[cfg(feature = "reviewed-text-transport")]
impl ReviewedTextReceipt {
    pub fn revoke(&self) {
        self.review.revoke();
    }

    /// The owning pane consumes exactly one terminal outcome, retaining
    /// it for the original tab. Polling again is distinctly Consumed.
    pub fn poll(&mut self) -> ReviewedTextPoll {
        let Some(rx) = self.receipt.as_mut() else {
            return ReviewedTextPoll::Consumed;
        };
        let outcome = match rx.try_recv() {
            Ok(Ok(())) => ReviewedTextOutcome::WrittenLocally,
            Ok(Err(SessionError::InputRejected)) => ReviewedTextOutcome::RejectedBeforeWire,
            Ok(Err(error)) => ReviewedTextOutcome::Unconfirmed(Some(error)),
            Err(oneshot::error::TryRecvError::Empty) => return ReviewedTextPoll::Pending,
            Err(oneshot::error::TryRecvError::Closed) => ReviewedTextOutcome::Unconfirmed(None),
        };
        self.receipt = None;
        ReviewedTextPoll::Finished(outcome)
    }
}

#[must_use = "send stop and join the owned worker; Drop is not join proof"]
pub struct NativeSession {
    inner: FixtureSession,
    stamp: AttemptStamp,
    access: Access,
    joined_and_clean: bool,
}

impl NativeSession {
    pub fn access(&self) -> Access {
        self.access
    }

    pub fn is_live_owner(&self, owner: &SessionOwner) -> bool {
        owner.is_current(&self.stamp)
            && self.inner.same_live_owner(&owner.inner)
            && !self.inner.worker_finished()
    }

    /// No I/O, await or blocking mailbox acquisition. Worker converts BGRA
    /// to RGBA before publication; moving out the frame performs no image copy.
    pub fn poll_frame(&self, owner: &SessionOwner) -> FramePoll {
        if !owner.is_current(&self.stamp)
            || !self.inner.same_live_owner(&owner.inner)
            || self.inner.worker_finished()
        {
            return FramePoll::Retired;
        }
        match self.inner.take_latest(&owner.inner) {
            Some(frame) if self.inner.frame_is_current(&owner.inner, &frame) => {
                FramePoll::Frame(RgbaFrame(frame))
            }
            _ => FramePoll::Empty,
        }
    }

    /// Always check this on the actual owner/UI thread immediately before
    /// displaying the frame or using it for pointer coordinates. Fail closed
    /// on contention, retired ownership, newer sequence or expired lease.
    pub fn frame_is_current(&self, owner: &SessionOwner, frame: &RgbaFrame) -> bool {
        owner.is_current(&self.stamp)
            && !self.inner.worker_finished()
            && self.inner.frame_is_current(&owner.inner, &frame.0)
    }

    pub fn frame_witness_is_current(&self, owner: &SessionOwner, witness: &FrameWitness) -> bool {
        self.is_live_owner(owner) && self.inner.frame_is_current(&owner.inner, &witness.0)
    }

    pub fn submit_manual_witness(
        &self,
        owner: &SessionOwner,
        witness: &FrameWitness,
        event: ManualInput,
    ) -> Result<ManualReceipt, SessionError> {
        if self.access != Access::Interactive || !self.frame_witness_is_current(owner, witness) {
            return Err(SessionError::InputRejected);
        }
        self.inner
            .submit_input(&owner.inner, &witness.0, event)
            .map(|rx| ManualReceipt(Some(rx)))
    }

    pub fn submit_manual(
        &self,
        owner: &SessionOwner,
        frame: &RgbaFrame,
        event: ManualInput,
    ) -> Result<ManualReceipt, SessionError> {
        if self.access != Access::Interactive || !self.frame_is_current(owner, frame) {
            return Err(SessionError::InputRejected);
        }
        self.inner
            .submit_input(&owner.inner, &frame.0, event)
            .map(|rx| ManualReceipt(Some(rx)))
    }

    /// Explicit opt-in reviewed host route, deliberately not in ManualInput.
    /// The GPUI bridge must supply its fresh opaque interaction-epoch check
    /// and synchronously revoke on pane/paint/active-tab retirement. This
    /// adapter verifies the actual owner, interactive access and exact frame;
    /// it cannot infer user consent or authorize a caller's arbitrary bool.
    #[cfg(feature = "reviewed-text-transport")]
    pub fn submit_reviewed_ascii_text(
        &self,
        owner: &SessionOwner,
        witness: &FrameWitness,
        reviewed_text: String,
        scope_current: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<ReviewedTextReceipt, SessionError> {
        if self.access != Access::Interactive || !self.frame_witness_is_current(owner, witness) {
            return Err(SessionError::InputRejected);
        }
        let mut review = self.inner.review_text_with_scope(
            &owner.inner,
            &witness.0,
            reviewed_text,
            scope_current,
        )?;
        let receipt = self
            .inner
            .submit_text_review(&owner.inner, &witness.0, &mut review)?;
        Ok(ReviewedTextReceipt {
            review,
            receipt: Some(receipt),
        })
    }

    pub fn request_stop(&self) {
        self.inner.request_stop();
    }
    pub fn worker_finished(&self) -> bool {
        self.inner.worker_finished()
    }

    /// Await outside the UI event loop. Only a returned worker receipt makes
    /// release_joined eligible only if decoder/network cleanup also proved
    /// complete (or never started); Unconfirmed awaits explicit owner action.
    pub async fn join(&mut self) -> Result<SessionReceipt, SessionError> {
        let result = self.inner.join().await;
        if result
            .as_ref()
            .is_ok_and(|receipt| receipt.cleanup != SessionCleanup::Unconfirmed)
        {
            self.joined_and_clean = true;
        }
        result
    }

    pub async fn shutdown(&mut self) -> Result<SessionReceipt, SessionError> {
        let result = self.inner.shutdown().await;
        if result
            .as_ref()
            .is_ok_and(|receipt| receipt.cleanup != SessionCleanup::Unconfirmed)
        {
            self.joined_and_clean = true;
        }
        result
    }
}
