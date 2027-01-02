//! Standalone reviewed VNC session adapter; optional reviewed direct dial.
//! Private strict X509Vnc negotiation and exact authenticated Raw handoff.
//! Fixture-only proof APIs and generated TLS test keys are confined to tests.
//! Supplied streams remain direct-loopback-only. The separate opt-in
//! connector dials only a reviewed numeric address under one owner deadline.
use des::{
    Des,
    cipher::{Block, BlockCipherEncrypt, KeyInit},
};
use rustls::{ClientConfig, RootCertStore, pki_types::ServerName};
use std::{future::Future, io, sync::Arc, time::Duration};
#[cfg(test)]
use tokio::time::timeout;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::{Instant, timeout_at},
};
use tokio_rustls::{TlsConnector, client::TlsStream};
use zeroize::Zeroizing;

mod raw_handoff;
pub mod session_adapter;

const RFB38: &[u8; 12] = b"RFB 003.008\n";
const VENCRYPT: u8 = 19;
const X509_VNC: u32 = 261;
const MAX_SECURITY_TYPES: usize = 32;
const MAX_SUBTYPES: usize = 32;
const DEADLINE: Duration = Duration::from_secs(5);
const AUTH_WINDOW: Duration = Duration::from_secs(5);

/// No raw server failure descriptions, host names or certificate data.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProbeError {
    Io,
    NonLoopback,
    Deadline,
    RfbVersion,
    InvalidOffer,
    RequiredSecurityUnavailable,
    VeNCryptVersion,
    VeNCryptRejected,
    TlsConfiguration,
    TlsRejected,
    InvalidCredential,
    CredentialCancelled,
    AttemptRetired,
    AuthCipher,
    AuthRejected,
    InvalidAuthResult,
}

impl From<io::Error> for ProbeError {
    fn from(_: io::Error) -> Self {
        Self::Io
    }
}

/// Evidence for the completed verified TLS handshake only, not authority
/// to use a socket. The pre-auth-only API drops its stream; the separate
/// fixture auth provider receives this evidence before it supplies a secret.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PreAuthProof {
    pub rfb_major: u8,
    pub rfb_minor: u8,
    pub vencrypt_major: u8,
    pub vencrypt_minor: u8,
    pub subtype: u32,
}

/// Only a generated or explicitly supplied fixture password. No Clone or
/// Debug, no persistence. Input bytes are owned and zeroized on every exit.
/// Nonempty 1–8 printable ASCII bytes, no trim/truncation or Unicode split.
struct FixtureVncSecret(Zeroizing<[u8; 8]>);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FixtureCredentialError {
    InvalidBytes,
    Cancelled,
}

impl From<FixtureCredentialError> for ProbeError {
    fn from(error: FixtureCredentialError) -> Self {
        match error {
            FixtureCredentialError::InvalidBytes => Self::InvalidCredential,
            FixtureCredentialError::Cancelled => Self::CredentialCancelled,
        }
    }
}

impl FixtureVncSecret {
    pub fn from_ascii_bytes(input: Zeroizing<Vec<u8>>) -> Result<Self, FixtureCredentialError> {
        if !(1..=8).contains(&input.len()) || !input.iter().all(|byte| (0x20..=0x7e).contains(byte))
        {
            return Err(FixtureCredentialError::InvalidBytes);
        }
        let mut key = Zeroizing::new([0u8; 8]);
        // RFB VncAuth uses a zero-padded 8-byte password, with the bits of
        // each byte reversed. DES itself is the pinned RustCrypto primitive.
        for (dest, source) in key.iter_mut().zip(input.iter()) {
            *dest = source.reverse_bits();
        }
        Ok(Self(key))
    }

    fn respond(self, challenge_response: &mut [u8; 16]) -> Result<(), ProbeError> {
        let cipher = Des::new_from_slice(&self.0[..]).map_err(|_| ProbeError::AuthCipher)?;
        for chunk in challenge_response.as_chunks_mut::<8>().0 {
            let block: &mut Block<Des> = (&mut chunk[..])
                .try_into()
                .map_err(|_| ProbeError::AuthCipher)?;
            cipher.encrypt_block(block);
        }
        // The owned key and RustCrypto cipher schedule zeroize here, before
        // any asynchronous response write. No application-owned copies kept.
        Ok(())
    }
}

struct VerifiedX509Vnc {
    tls: TlsStream<TcpStream>,
    proof: PreAuthProof,
}

/// Move-only authority for the exact stream on which TLS and VncAuth both
/// succeeded. No public constructor, Clone, Debug, stream export or codec.
/// A future in-module adapter may consume this object, never reconnect it.
struct AuthenticatedVnc {
    _tls: TlsStream<TcpStream>,
    proof: AuthProof,
}

/// Evidence for the peer's VNC SecurityResult=0, not a framebuffer receipt
/// or proof that an arbitrary server actually checked its password.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AuthProof {
    pub pre_auth: PreAuthProof,
    pub security_result: u32,
}

impl AuthenticatedVnc {
    pub fn proof(&self) -> AuthProof {
        self.proof
    }
}

impl VerifiedX509Vnc {
    async fn authenticate(
        mut self,
        secret: FixtureVncSecret,
        deadline: Instant,
        live: &(impl Fn() -> bool + Sync),
    ) -> Result<AuthenticatedVnc, ProbeError> {
        check_attempt(deadline, live)?;
        let mut response = Zeroizing::new([0u8; 16]);
        self.tls.read_exact(&mut response[..]).await?;
        check_attempt(deadline, live)?;
        secret.respond(&mut response)?;
        check_attempt(deadline, live)?;
        self.tls.write_all(&response[..]).await?;
        drop(response);
        check_attempt(deadline, live)?;
        self.tls.flush().await?;
        check_attempt(deadline, live)?;
        let result = self.tls.read_u32().await?;
        check_attempt(deadline, live)?;
        match result {
            0 => Ok(AuthenticatedVnc {
                _tls: self.tls,
                proof: AuthProof {
                    pre_auth: self.proof,
                    security_result: 0,
                },
            }),
            // Do not read or return any server-provided reason, including
            // malformed, huge or missing reason payloads. No fallback/retry,
            // no ClientInit on failure or success in this isolated proof.
            1 => Err(ProbeError::AuthRejected),
            _ => Err(ProbeError::InvalidAuthResult),
        }
    }
}

fn check_deadline(deadline: Instant) -> Result<(), ProbeError> {
    if Instant::now() >= deadline {
        Err(ProbeError::Deadline)
    } else {
        Ok(())
    }
}

fn check_attempt(deadline: Instant, live: &impl Fn() -> bool) -> Result<(), ProbeError> {
    if !live() {
        return Err(ProbeError::AttemptRetired);
    }
    check_deadline(deadline)
}

/// Perform explicit fixture authentication only after strict TLS verification.
/// The one-shot provider is invoked after verification, never on its failure.
/// The verified stream stays privately owned by this future. Waiting for the
/// cooperative provider, challenge, response and result shares one deadline;
/// cancellation/drop releases the stream and owned secret. No future can
/// silently rebind this attempt to a new connection.
#[cfg(test)]
async fn prove_x509_vnc_auth<F, Fut>(
    stream: TcpStream,
    expected_identity: ServerName<'static>,
    roots: RootCertStore,
    supply_secret: F,
) -> Result<AuthenticatedVnc, ProbeError>
where
    F: FnOnce(PreAuthProof) -> Fut,
    Fut: Future<Output = Result<FixtureVncSecret, FixtureCredentialError>>,
{
    authenticate_with_window(stream, expected_identity, roots, supply_secret, AUTH_WINDOW).await
}

// Private shorter windows only permit deterministic timeout fixtures; the
// public API always uses the fixed authentication deadline.
#[cfg(test)]
async fn authenticate_with_window<F, Fut>(
    stream: TcpStream,
    expected_identity: ServerName<'static>,
    roots: RootCertStore,
    supply_secret: F,
    window: Duration,
) -> Result<AuthenticatedVnc, ProbeError>
where
    F: FnOnce(PreAuthProof) -> Fut,
    Fut: Future<Output = Result<FixtureVncSecret, FixtureCredentialError>>,
{
    authenticate_with_gate(
        stream,
        expected_identity,
        roots,
        supply_secret,
        window,
        || true,
    )
    .await
}

/// The sealed owner attempt uses this extra guard in addition to its
/// cancellation select. A provider can return ready in the same poll that
/// it synchronously retires the owner; check immediately after that callback,
/// again before challenge/response writes and after transport operations.
async fn authenticate_with_gate<F, Fut, Live>(
    stream: TcpStream,
    expected_identity: ServerName<'static>,
    roots: RootCertStore,
    supply_secret: F,
    window: Duration,
    live: Live,
) -> Result<AuthenticatedVnc, ProbeError>
where
    F: FnOnce(PreAuthProof) -> Fut,
    Fut: Future<Output = Result<FixtureVncSecret, FixtureCredentialError>>,
    Live: Fn() -> bool + Sync,
{
    if !live() {
        return Err(ProbeError::AttemptRetired);
    }
    let verified = verify_x509_vnc_tls(stream, expected_identity, roots).await?;
    let deadline = Instant::now() + window;
    timeout_at(deadline, async move {
        check_attempt(deadline, &live)?;
        let supplied = supply_secret(verified.proof).await;
        check_attempt(deadline, &live)?;
        verified.authenticate(supplied?, deadline, &live).await
    })
    .await
    .map_err(|_| ProbeError::Deadline)?
}

/// Proof requires explicit trust roots, exact DNS/IP identity, and an already
/// connected TCP stream. There is no outbound dial or DNS resolution here.
/// A deadline spans the whole pre-auth handshake, including TLS. Strict rustls
/// verifies the chain, validity and SAN; no callback or custom verifier.
/// On success the TLS stream is discarded rather than exposed to an attacker
/// controlled VNC parser or authentication path.
#[cfg(test)]
async fn prove_x509_vnc_pre_auth(
    stream: TcpStream,
    expected_identity: ServerName<'static>,
    roots: RootCertStore,
) -> Result<PreAuthProof, ProbeError> {
    let verified = verify_x509_vnc_tls(stream, expected_identity, roots).await?;
    // Preserve the original proof: return evidence and drop the TLS stream
    // before reading a challenge or writing any application bytes.
    Ok(verified.proof)
}

async fn verify_x509_vnc_tls(
    stream: TcpStream,
    expected_identity: ServerName<'static>,
    roots: RootCertStore,
) -> Result<VerifiedX509Vnc, ProbeError> {
    if !stream.peer_addr()?.ip().is_loopback() || !stream.local_addr()?.ip().is_loopback() {
        return Err(ProbeError::NonLoopback);
    }
    verify_x509_vnc_tls_at(
        stream,
        expected_identity,
        roots,
        Instant::now() + DEADLINE,
        &|| true,
    )
    .await
}

/// Private verifier shared by supplied-loopback and owner-admitted reviewed
/// direct starts. Callers establish the peer binding before this function.
/// This does not provide another public way to pass an arbitrary socket.
async fn verify_x509_vnc_tls_at(
    stream: TcpStream,
    expected_identity: ServerName<'static>,
    roots: RootCertStore,
    deadline: Instant,
    live: &(impl Fn() -> bool + Sync),
) -> Result<VerifiedX509Vnc, ProbeError> {
    check_attempt(deadline, live)?;
    if roots.is_empty() {
        return Err(ProbeError::TlsConfiguration);
    }
    let config = ClientConfig::builder_with_provider(tls_provider())
        .with_safe_default_protocol_versions()
        .map_err(|_| ProbeError::TlsConfiguration)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    // No session resumption or early data across reviewed attempts.
    // A fresh ClientConfig also has no previous TLS state.
    let mut config = config;
    config.resumption = rustls::client::Resumption::disabled();
    config.enable_early_data = false;
    timeout_at(
        deadline,
        negotiate_tls(stream, expected_identity, Arc::new(config), deadline, live),
    )
    .await
    .map_err(|_| ProbeError::Deadline)?
}

#[cfg(feature = "reviewed-direct-dial")]
async fn authenticate_reviewed_direct<F, Fut, Live>(
    stream: TcpStream,
    expected_identity: ServerName<'static>,
    roots: RootCertStore,
    supply_secret: F,
    deadline: Instant,
    live: Live,
) -> Result<AuthenticatedVnc, ProbeError>
where
    F: FnOnce(PreAuthProof) -> Fut,
    Fut: Future<Output = Result<FixtureVncSecret, FixtureCredentialError>>,
    Live: Fn() -> bool + Sync,
{
    check_attempt(deadline, &live)?;
    let verified =
        verify_x509_vnc_tls_at(stream, expected_identity, roots, deadline, &live).await?;
    timeout_at(deadline, async move {
        check_attempt(deadline, &live)?;
        let supplied = supply_secret(verified.proof).await;
        check_attempt(deadline, &live)?;
        verified.authenticate(supplied?, deadline, &live).await
    })
    .await
    .map_err(|_| ProbeError::Deadline)?
}

// Match the native workspace TLS provider; the isolated proof has no PQ support.
#[allow(deprecated)]
fn tls_provider() -> Arc<rustls::crypto::CryptoProvider> {
    rustls::crypto::ring::default_provider().into()
}

async fn negotiate_tls(
    mut stream: TcpStream,
    expected_identity: ServerName<'static>,
    config: Arc<ClientConfig>,
    deadline: Instant,
    live: &(impl Fn() -> bool + Sync),
) -> Result<VerifiedX509Vnc, ProbeError> {
    check_attempt(deadline, live)?;
    let mut greeting = [0u8; 12];
    stream.read_exact(&mut greeting).await?;
    if &greeting != RFB38 {
        return Err(ProbeError::RfbVersion);
    }
    check_attempt(deadline, live)?;
    stream.write_all(RFB38).await?;

    let count = usize::from(stream.read_u8().await?);
    if count == 0 || count > MAX_SECURITY_TYPES {
        return Err(ProbeError::InvalidOffer);
    }
    let mut offered = [false; 256];
    for _ in 0..count {
        let kind = usize::from(stream.read_u8().await?);
        if offered[kind] {
            return Err(ProbeError::InvalidOffer);
        }
        offered[kind] = true;
    }
    if !offered[usize::from(VENCRYPT)] {
        return Err(ProbeError::RequiredSecurityUnavailable);
    }
    check_attempt(deadline, live)?;
    stream.write_u8(VENCRYPT).await?;

    let mut version = [0u8; 2];
    stream.read_exact(&mut version).await?;
    // Do not guess compatibility with older/newer security exchanges.
    if version != [0, 2] {
        return Err(ProbeError::VeNCryptVersion);
    }
    check_attempt(deadline, live)?;
    stream.write_all(&[0, 2]).await?;
    if stream.read_u8().await? != 0 {
        return Err(ProbeError::VeNCryptRejected);
    }
    let count = usize::from(stream.read_u8().await?);
    if count == 0 || count > MAX_SUBTYPES {
        return Err(ProbeError::InvalidOffer);
    }
    let mut subtypes = [0u32; MAX_SUBTYPES];
    for i in 0..count {
        let subtype = stream.read_u32().await?;
        if subtypes[..i].contains(&subtype) {
            return Err(ProbeError::InvalidOffer);
        }
        subtypes[i] = subtype;
    }
    if !subtypes[..count].contains(&X509_VNC) {
        return Err(ProbeError::RequiredSecurityUnavailable);
    }
    check_attempt(deadline, live)?;
    stream.write_u32(X509_VNC).await?;
    if stream.read_u8().await? != 1 {
        return Err(ProbeError::VeNCryptRejected);
    }

    check_attempt(deadline, live)?;
    let tls = TlsConnector::from(config)
        .connect(expected_identity, stream)
        .await
        .map_err(|_| ProbeError::TlsRejected)?;
    check_attempt(deadline, live)?;
    // No application bytes have been exchanged on this TLS stream. Only
    // the private typed proof can now be moved into the fixture auth stage.
    Ok(VerifiedX509Vnc {
        tls,
        proof: PreAuthProof {
            rfb_major: 3,
            rfb_minor: 8,
            vencrypt_major: 0,
            vencrypt_minor: 2,
            subtype: X509_VNC,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::{ServerConfig, pki_types::CertificateDer};
    use tokio::{net::TcpListener, task::JoinHandle};
    use tokio_rustls::TlsAcceptor;

    use rcgen::{
        BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, KeyPair,
        KeyUsagePurpose,
    };
    use rustls::pki_types::PrivatePkcs8KeyDer;
    use std::sync::OnceLock;

    // Fresh runtime ephemeral CA and leaf; no embedded credential bytes.
    fn tls_fixture() -> (CertificateDer<'static>, Arc<ServerConfig>) {
        let ca_key = KeyPair::generate().unwrap();
        let mut ca_params = CertificateParams::default();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let ca = ca_params.self_signed(&ca_key).unwrap();
        let leaf_key = KeyPair::generate().unwrap();
        let mut params =
            CertificateParams::new(vec!["fixture.invalid".into(), "127.0.0.1".into()]).unwrap();
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let leaf = params.signed_by(&leaf_key, &ca, &ca_key).unwrap();
        let server = ServerConfig::builder_with_provider(tls_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![leaf.der().clone()],
                PrivatePkcs8KeyDer::from(leaf_key.serialize_der()).into(),
            )
            .unwrap();
        (ca.der().clone(), Arc::new(server))
    }

    fn fixture() -> &'static (CertificateDer<'static>, Arc<ServerConfig>) {
        static FIXTURE: OnceLock<(CertificateDer<'static>, Arc<ServerConfig>)> = OnceLock::new();
        FIXTURE.get_or_init(tls_fixture)
    }

    fn roots() -> RootCertStore {
        let mut roots = RootCertStore::empty();
        roots.add(fixture().0.clone()).unwrap();
        roots
    }

    fn identity(name: &str) -> ServerName<'static> {
        ServerName::try_from(name.to_owned()).unwrap()
    }

    fn acceptor() -> TlsAcceptor {
        TlsAcceptor::from(fixture().1.clone())
    }

    // Numeric loopback only; the peer is owned and joined exactly once.
    async fn peer<F, Fut>(handler: F) -> (TcpStream, JoinHandle<()>)
    where
        F: FnOnce(TcpStream) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            timeout(Duration::from_secs(8), async move {
                let (stream, _) = listener.accept().await.unwrap();
                handler(stream).await;
            })
            .await
            .expect("fixture peer deadline");
        });
        (TcpStream::connect(address).await.unwrap(), task)
    }

    async fn greeting(stream: &mut TcpStream) {
        stream.write_all(RFB38).await.unwrap();
        let mut reply = [0u8; 12];
        stream.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, RFB38);
    }

    async fn offer_vencrypt(stream: &mut TcpStream) {
        greeting(stream).await;
        // A downgrade-capable offer must never cause the client to select
        // None, legacy VNC auth, or any other offered option.
        stream.write_all(&[3, 1, 2, VENCRYPT]).await.unwrap();
        assert_eq!(stream.read_u8().await.unwrap(), VENCRYPT);
        stream.write_all(&[0, 2]).await.unwrap();
        let mut version = [0u8; 2];
        stream.read_exact(&mut version).await.unwrap();
        assert_eq!(version, [0, 2]);
        stream.write_u8(0).await.unwrap();
    }

    async fn offer_strict(stream: &mut TcpStream) {
        offer_vencrypt(stream).await;
        stream.write_u8(4).await.unwrap();
        for subtype in [257u32, 258, 260, X509_VNC] {
            stream.write_u32(subtype).await.unwrap();
        }
        assert_eq!(stream.read_u32().await.unwrap(), X509_VNC);
        stream.write_u8(1).await.unwrap();
    }

    async fn no_application_bytes(mut stream: impl AsyncReadExt + Unpin) {
        let mut byte = [0u8; 1];
        match timeout(Duration::from_secs(2), stream.read(&mut byte)).await {
            Ok(Ok(0)) => {}
            Ok(Err(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::BrokenPipe
                ) => {}
            other => panic!("expected no application bytes and closure: {other:?}"),
        }
    }

    #[tokio::test]
    async fn verifies_exact_ca_and_dns_san_without_credentials_or_frame() {
        let (client, server) = peer(|mut stream| async move {
            offer_strict(&mut stream).await;
            let tls = acceptor().accept(stream).await.unwrap();
            no_application_bytes(tls).await;
        })
        .await;
        assert_eq!(
            prove_x509_vnc_pre_auth(client, identity("fixture.invalid"), roots()).await,
            Ok(PreAuthProof {
                rfb_major: 3,
                rfb_minor: 8,
                vencrypt_major: 0,
                vencrypt_minor: 2,
                subtype: 261,
            })
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn verifies_ip_san_without_dns_fallback() {
        let (client, server) = peer(|mut stream| async move {
            offer_strict(&mut stream).await;
            let tls = acceptor().accept(stream).await.unwrap();
            no_application_bytes(tls).await;
        })
        .await;
        assert!(
            prove_x509_vnc_pre_auth(client, identity("127.0.0.1"), roots())
                .await
                .is_ok()
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn rejects_wrong_san_prior_to_application_protocol() {
        let (client, server) = peer(|mut stream| async move {
            offer_strict(&mut stream).await;
            assert!(acceptor().accept(stream).await.is_err());
        })
        .await;
        assert_eq!(
            prove_x509_vnc_pre_auth(client, identity("other.invalid"), roots()).await,
            Err(ProbeError::TlsRejected)
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn rejects_legacy_none_and_anonymous_without_selecting_them() {
        let (client, server) = peer(|mut stream| async move {
            greeting(&mut stream).await;
            stream.write_all(&[2, 1, 2]).await.unwrap();
            no_application_bytes(stream).await;
        })
        .await;
        assert_eq!(
            prove_x509_vnc_pre_auth(client, identity("fixture.invalid"), roots()).await,
            Err(ProbeError::RequiredSecurityUnavailable)
        );
        server.await.unwrap();

        let (client, server) = peer(|mut stream| async move {
            offer_vencrypt(&mut stream).await;
            stream.write_u8(3).await.unwrap();
            for subtype in [257u32, 258, 260] {
                stream.write_u32(subtype).await.unwrap();
            }
            no_application_bytes(stream).await;
        })
        .await;
        assert_eq!(
            prove_x509_vnc_pre_auth(client, identity("fixture.invalid"), roots()).await,
            Err(ProbeError::RequiredSecurityUnavailable)
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn rejects_duplicate_and_oversize_offers_without_selection() {
        for offer in [vec![2, VENCRYPT, VENCRYPT], vec![33]] {
            let (client, server) = peer(move |mut stream| async move {
                greeting(&mut stream).await;
                stream.write_all(&offer).await.unwrap();
                no_application_bytes(stream).await;
            })
            .await;
            assert_eq!(
                prove_x509_vnc_pre_auth(client, identity("fixture.invalid"), roots()).await,
                Err(ProbeError::InvalidOffer)
            );
            server.await.unwrap();
        }
        let (client, server) = peer(|mut stream| async move {
            offer_vencrypt(&mut stream).await;
            stream.write_u8(2).await.unwrap();
            stream.write_u32(X509_VNC).await.unwrap();
            stream.write_u32(X509_VNC).await.unwrap();
            no_application_bytes(stream).await;
        })
        .await;
        assert_eq!(
            prove_x509_vnc_pre_auth(client, identity("fixture.invalid"), roots()).await,
            Err(ProbeError::InvalidOffer)
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn rejects_missing_roots_before_any_rfb_bytes() {
        let (client, server) = peer(|stream| async move {
            no_application_bytes(stream).await;
        })
        .await;
        assert_eq!(
            prove_x509_vnc_pre_auth(client, identity("fixture.invalid"), RootCertStore::empty())
                .await,
            Err(ProbeError::TlsConfiguration)
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn rejects_untrusted_ca_without_vnc_auth() {
        let (client, server) = peer(|mut stream| async move {
            offer_strict(&mut stream).await;
            assert!(acceptor().accept(stream).await.is_err());
        })
        .await;
        let mut wrong_roots = RootCertStore::empty();
        wrong_roots.add(tls_fixture().0).unwrap();
        assert_eq!(
            prove_x509_vnc_pre_auth(client, identity("fixture.invalid"), wrong_roots).await,
            Err(ProbeError::TlsRejected)
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn rejects_other_rfb_versions_and_vencrypt_versions() {
        let (client, server) = peer(|mut stream| async move {
            stream.write_all(b"RFB 003.003\n").await.unwrap();
            no_application_bytes(stream).await;
        })
        .await;
        assert_eq!(
            prove_x509_vnc_pre_auth(client, identity("fixture.invalid"), roots()).await,
            Err(ProbeError::RfbVersion)
        );
        server.await.unwrap();

        let (client, server) = peer(|mut stream| async move {
            greeting(&mut stream).await;
            stream.write_all(&[1, VENCRYPT]).await.unwrap();
            assert_eq!(stream.read_u8().await.unwrap(), VENCRYPT);
            stream.write_all(&[0, 1]).await.unwrap();
            no_application_bytes(stream).await;
        })
        .await;
        assert_eq!(
            prove_x509_vnc_pre_auth(client, identity("fixture.invalid"), roots()).await,
            Err(ProbeError::VeNCryptVersion)
        );
        server.await.unwrap();
    }

    // Test-only ASCII inputs and independent known-answer responses. The
    // expected 16 bytes were generated with OpenSSL 3.5.10 legacy DES-ECB,
    // zero-padded/bits-reversed fixture keys, challenge 00..0f; no real secret.
    const CHALLENGE: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
    const RESPONSE_EIGHT: [u8; 16] = [
        0xc3, 0xe3, 0xe4, 0x89, 0x9d, 0x3f, 0x61, 0xc0, 0x5d, 0x72, 0x88, 0x64, 0xba, 0x98, 0xe2,
        0x48,
    ];
    const RESPONSE_ONE: [u8; 16] = [
        0xfd, 0xcb, 0x4d, 0xb9, 0x9d, 0x4b, 0xe6, 0x91, 0x5c, 0x70, 0x3d, 0x01, 0x22, 0x49, 0xf4,
        0x50,
    ];
    const RESPONSE_WRONG: [u8; 16] = [
        0xed, 0x2a, 0x54, 0x29, 0xad, 0x81, 0xc8, 0x86, 0xf1, 0x28, 0xc2, 0xaf, 0xa1, 0x14, 0x9c,
        0x16,
    ];

    fn fixture_secret(bytes: &[u8]) -> Result<FixtureVncSecret, FixtureCredentialError> {
        FixtureVncSecret::from_ascii_bytes(Zeroizing::new(bytes.to_vec()))
    }

    async fn fixture_eight(
        proof: PreAuthProof,
    ) -> Result<FixtureVncSecret, FixtureCredentialError> {
        assert_eq!(proof.rfb_major, 3);
        assert_eq!(proof.rfb_minor, 8);
        assert_eq!(proof.vencrypt_major, 0);
        assert_eq!(proof.vencrypt_minor, 2);
        assert_eq!(proof.subtype, X509_VNC);
        fixture_secret(b"fixture!")
    }

    async fn auth_peer(mut stream: TcpStream) -> tokio_rustls::server::TlsStream<TcpStream> {
        offer_strict(&mut stream).await;
        acceptor().accept(stream).await.unwrap()
    }

    async fn check_response(
        mut tls: tokio_rustls::server::TlsStream<TcpStream>,
        expected: [u8; 16],
    ) -> tokio_rustls::server::TlsStream<TcpStream> {
        tls.write_all(&CHALLENGE).await.unwrap();
        tls.flush().await.unwrap();
        let mut response = [0u8; 16];
        tls.read_exact(&mut response).await.unwrap();
        assert_eq!(response, expected);
        tls
    }

    #[test]
    fn fixture_secret_rejects_ambiguous_or_out_of_range_bytes() {
        for bad in [
            b"".as_slice(),
            b"123456789".as_slice(),
            b"hi\0".as_slice(),
            b"hi\t".as_slice(),
            b"hi\r".as_slice(),
            b"hi\n".as_slice(),
            &[0x1b],
            &[0x7f],
            &[0x80],
            "雪".as_bytes(),
        ] {
            assert!(matches!(
                fixture_secret(bad),
                Err(FixtureCredentialError::InvalidBytes)
            ));
        }
        for good in [b"X".as_slice(), b"fixture!", b" ", b" A "] {
            assert!(fixture_secret(good).is_ok());
        }
        // Spaces are bytes; they are never trimmed or equated to an empty
        // password. Compare independent input lengths without logging secrets.
        let mut literal = CHALLENGE;
        fixture_secret(b" A ")
            .unwrap()
            .respond(&mut literal)
            .unwrap();
        let mut trimmed = CHALLENGE;
        fixture_secret(b"A").unwrap().respond(&mut trimmed).unwrap();
        assert_ne!(literal, trimmed);
    }

    #[tokio::test]
    async fn authenticates_same_verified_tls_stream_eight_and_one_byte_passwords() {
        for (password, expected) in [
            (b"fixture!".as_slice(), RESPONSE_EIGHT),
            (b"X".as_slice(), RESPONSE_ONE),
        ] {
            let (client, server) = peer(move |stream| async move {
                let tls = auth_peer(stream).await;
                let mut tls = check_response(tls, expected).await;
                tls.write_u32(0).await.unwrap();
                // Only a fixture marker following SecurityResult, never a
                // framebuffer. It proves the opaque token retains the same
                // stream, including following bytes buffered by rustls.
                tls.write_all(&[0xa7, 0x5c]).await.unwrap();
                tls.flush().await.unwrap();
                no_application_bytes(tls).await;
            })
            .await;
            let mut authenticated = prove_x509_vnc_auth(
                client,
                identity("fixture.invalid"),
                roots(),
                |proof| async move {
                    assert_eq!(proof.subtype, X509_VNC);
                    fixture_secret(password)
                },
            )
            .await
            .unwrap();
            assert_eq!(
                authenticated.proof(),
                AuthProof {
                    pre_auth: PreAuthProof {
                        rfb_major: 3,
                        rfb_minor: 8,
                        vencrypt_major: 0,
                        vencrypt_minor: 2,
                        subtype: X509_VNC,
                    },
                    security_result: 0,
                }
            );
            let mut marker = [0u8; 2];
            timeout(
                Duration::from_secs(2),
                authenticated._tls.read_exact(&mut marker),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(marker, [0xa7, 0x5c]);
            drop(authenticated);
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn provider_is_never_invoked_before_verified_tls_or_on_downgrade() {
        use std::cell::Cell;
        for (name, trust) in [
            ("other.invalid", roots()),
            ("fixture.invalid", {
                let mut wrong = RootCertStore::empty();
                wrong.add(tls_fixture().0).unwrap();
                wrong
            }),
        ] {
            let (client, server) = peer(|mut stream| async move {
                offer_strict(&mut stream).await;
                assert!(acceptor().accept(stream).await.is_err());
            })
            .await;
            let calls = Cell::new(0usize);
            let result = prove_x509_vnc_auth(client, identity(name), trust, |proof| {
                calls.set(calls.get() + 1);
                fixture_eight(proof)
            })
            .await;
            assert!(matches!(result, Err(ProbeError::TlsRejected)));
            assert_eq!(calls.get(), 0);
            server.await.unwrap();
        }
        let (client, server) = peer(|mut stream| async move {
            greeting(&mut stream).await;
            stream.write_all(&[2, 1, 2]).await.unwrap();
            no_application_bytes(stream).await;
        })
        .await;
        let calls = Cell::new(0usize);
        let result = prove_x509_vnc_auth(client, identity("fixture.invalid"), roots(), |proof| {
            calls.set(calls.get() + 1);
            fixture_eight(proof)
        })
        .await;
        assert!(matches!(
            result,
            Err(ProbeError::RequiredSecurityUnavailable)
        ));
        assert_eq!(calls.get(), 0);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn cancelled_or_invalid_provider_sends_no_response_or_init() {
        for cancelled in [false, true] {
            let (client, server) = peer(|stream| async move {
                let tls = auth_peer(stream).await;
                no_application_bytes(tls).await;
            })
            .await;
            let result = prove_x509_vnc_auth(
                client,
                identity("fixture.invalid"),
                roots(),
                |_| async move {
                    if cancelled {
                        Err(FixtureCredentialError::Cancelled)
                    } else {
                        fixture_secret(b"123456789")
                    }
                },
            )
            .await;
            assert_eq!(
                result.err(),
                Some(if cancelled {
                    ProbeError::CredentialCancelled
                } else {
                    ProbeError::InvalidCredential
                })
            );
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn wrong_password_and_invalid_security_result_never_read_reason_or_retry() {
        for (status, expected_error) in [
            (1u32, ProbeError::AuthRejected),
            (2, ProbeError::InvalidAuthResult),
            (u32::MAX, ProbeError::InvalidAuthResult),
        ] {
            let (client, server) = peer(move |stream| async move {
                let tls = auth_peer(stream).await;
                let mut tls = check_response(tls, RESPONSE_WRONG).await;
                // A reason length with no payload must not be read, waited
                // on, allocated, or echoed. Send both fields together.
                let mut status_and_reason = [0xff; 8];
                status_and_reason[..4].copy_from_slice(&status.to_be_bytes());
                tls.write_all(&status_and_reason).await.unwrap();
                tls.flush().await.unwrap();
                no_application_bytes(tls).await;
            })
            .await;
            let result =
                prove_x509_vnc_auth(client, identity("fixture.invalid"), roots(), |_| async {
                    fixture_secret(b"wrong123")
                })
                .await;
            assert_eq!(result.err(), Some(expected_error));
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn truncated_challenge_and_result_cannot_create_authenticated_authority() {
        let (client, server) = peer(|stream| async move {
            let mut tls = auth_peer(stream).await;
            tls.write_all(&CHALLENGE[..15]).await.unwrap();
            tls.flush().await.unwrap();
            // Half-close write to produce exact EOF before complete challenge.
            tls.shutdown().await.unwrap();
            no_application_bytes(tls).await;
        })
        .await;
        let result =
            prove_x509_vnc_auth(client, identity("fixture.invalid"), roots(), fixture_eight).await;
        assert_eq!(result.err(), Some(ProbeError::Io));
        server.await.unwrap();

        let (client, server) = peer(|stream| async move {
            let tls = auth_peer(stream).await;
            let mut tls = check_response(tls, RESPONSE_EIGHT).await;
            tls.write_all(&[0, 0]).await.unwrap();
            tls.flush().await.unwrap();
            tls.shutdown().await.unwrap();
            no_application_bytes(tls).await;
        })
        .await;
        let result =
            prove_x509_vnc_auth(client, identity("fixture.invalid"), roots(), fixture_eight).await;
        assert_eq!(result.err(), Some(ProbeError::Io));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn auth_deadline_includes_waiting_for_provider_and_incomplete_challenge() {
        for waiting_for_provider in [true, false] {
            let (client, server) = peer(|stream| async move {
                let mut tls = auth_peer(stream).await;
                tls.write_all(&CHALLENGE[..15]).await.unwrap();
                tls.flush().await.unwrap();
                no_application_bytes(tls).await;
            })
            .await;
            let result = authenticate_with_window(
                client,
                identity("fixture.invalid"),
                roots(),
                |_| async move {
                    if waiting_for_provider {
                        std::future::pending().await
                    } else {
                        fixture_secret(b"fixture!")
                    }
                },
                Duration::from_millis(750),
            )
            .await;
            assert_eq!(result.err(), Some(ProbeError::Deadline));
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn auth_deadline_after_response_never_sends_client_init_or_retries() {
        let (client, server) = peer(|stream| async move {
            let tls = auth_peer(stream).await;
            let tls = check_response(tls, RESPONSE_EIGHT).await;
            // Deliberately withhold SecurityResult after the one response.
            no_application_bytes(tls).await;
        })
        .await;
        let result = authenticate_with_window(
            client,
            identity("fixture.invalid"),
            roots(),
            fixture_eight,
            Duration::from_secs(1),
        )
        .await;
        assert_eq!(result.err(), Some(ProbeError::Deadline));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn cancelling_provider_or_pending_challenge_drops_same_tls_without_response() {
        for waiting_for_provider in [true, false] {
            let (client, server) = peer(|stream| async move {
                let tls = auth_peer(stream).await;
                no_application_bytes(tls).await;
            })
            .await;
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let task = tokio::spawn(prove_x509_vnc_auth(
                client,
                identity("fixture.invalid"),
                roots(),
                move |_| async move {
                    started_tx.send(()).unwrap();
                    if waiting_for_provider {
                        std::future::pending().await
                    } else {
                        fixture_secret(b"fixture!")
                    }
                },
            ));
            timeout(Duration::from_secs(2), started_rx)
                .await
                .unwrap()
                .unwrap();
            task.abort();
            assert!(matches!(task.await, Err(error) if error.is_cancelled()));
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn cancelling_after_response_before_result_never_sends_client_init_or_replays() {
        let (responded_tx, responded_rx) = tokio::sync::oneshot::channel();
        let (client, server) = peer(move |stream| async move {
            let tls = auth_peer(stream).await;
            let tls = check_response(tls, RESPONSE_EIGHT).await;
            responded_tx.send(()).unwrap();
            no_application_bytes(tls).await;
        })
        .await;
        let task = tokio::spawn(prove_x509_vnc_auth(
            client,
            identity("fixture.invalid"),
            roots(),
            fixture_eight,
        ));
        timeout(Duration::from_secs(2), responded_rx)
            .await
            .unwrap()
            .unwrap();
        task.abort();
        assert!(matches!(task.await, Err(error) if error.is_cancelled()));
        server.await.unwrap();
    }

    // Integrated Raw-only fixtures. The peer sees the exact TLS challenge
    // response, then SecurityResult=0, then ClientInit/format/Raw settings
    // directly on THAT TLS stream. No synthetic greeting replay.
    async fn raw_success_peer(stream: TcpStream) -> tokio_rustls::server::TlsStream<TcpStream> {
        let tls = auth_peer(stream).await;
        let mut tls = check_response(tls, RESPONSE_EIGHT).await;
        tls.write_u32(0).await.unwrap();
        tls.flush().await.unwrap();
        tls
    }

    async fn raw_init_peer(
        stream: TcpStream,
        width: u16,
        height: u16,
    ) -> tokio_rustls::server::TlsStream<TcpStream> {
        let mut tls = raw_success_peer(stream).await;
        assert_eq!(
            tls.read_u8().await.unwrap(),
            1,
            "first post-auth byte must be shared ClientInit"
        );
        tls.write_u16(width).await.unwrap();
        tls.write_u16(height).await.unwrap();
        // Offer little-endian 32/24 RGB (red shift0, blue16).
        // Client must set its own little-endian 32/24 BGRX (red16, blue0).
        let server_pf = [32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 0, 8, 16, 0, 0, 0];
        tls.write_all(&server_pf).await.unwrap();
        tls.write_u32(0).await.unwrap(); // unnamed synthetic fixture
        tls.flush().await.unwrap();
        let mut pf = [0u8; 20];
        tls.read_exact(&mut pf).await.unwrap();
        assert_eq!(
            pf,
            [
                0, 0, 0, 0, 32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0
            ]
        );
        let mut encodings = [0u8; 8];
        tls.read_exact(&mut encodings).await.unwrap();
        assert_eq!(encodings, [2, 0, 0, 1, 0, 0, 0, 0]);
        let mut request = [0u8; 10];
        tls.read_exact(&mut request).await.unwrap();
        let mut expected = [3, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        expected[6..8].copy_from_slice(&width.to_be_bytes());
        expected[8..10].copy_from_slice(&height.to_be_bytes());
        assert_eq!(request, expected);
        tls
    }

    fn raw_rectangle(x: u16, y: u16, w: u16, h: u16, bgrx: &[[u8; 4]]) -> Vec<u8> {
        assert_eq!(bgrx.len(), usize::from(w) * usize::from(h));
        let mut wire = Vec::new();
        for value in [x, y, w, h] {
            wire.extend_from_slice(&value.to_be_bytes());
        }
        wire.extend_from_slice(&0_i32.to_be_bytes()); // Raw
        for pixel in bgrx {
            wire.extend_from_slice(pixel);
        }
        wire
    }

    #[tokio::test]
    async fn raw_handoff_same_tls_composes_complete_nonuniform_tiles_and_releases_credit() {
        use crate::raw_handoff::{FixtureOwner, FrameError};
        let (client, server) = peer(|stream| async move {
            let mut tls = raw_init_peer(stream, 3, 2).await;
            let mut update = vec![0, 0, 0, 2];
            // Right column first, then left two columns, both two rows.
            // Unused X bytes are intentionally nonuniform.
            update.extend(raw_rectangle(
                2,
                0,
                1,
                2,
                &[[9, 10, 11, 0], [21, 22, 23, 13]],
            ));
            update.extend(raw_rectangle(
                0,
                0,
                2,
                2,
                &[
                    [1, 2, 3, 91],
                    [5, 6, 7, 92],
                    [13, 14, 15, 93],
                    [17, 18, 19, 94],
                ],
            ));
            tls.write_all(&update).await.unwrap();
            tls.flush().await.unwrap();
            // Exactly one initial full request, no extra handshake,
            // refresh/key/pointer bytes or replay. Close releases the peer.
            no_application_bytes(tls).await;
        })
        .await;
        let mut owner = FixtureOwner::new(41);
        let token = owner
            .begin_attempt(41)
            .unwrap()
            .authenticate(client, identity("fixture.invalid"), roots(), fixture_eight)
            .await
            .unwrap();
        assert!(matches!(
            owner.begin_attempt(41),
            Err(FrameError::OwnerBusy)
        ));
        let frame = token.first_frame().await.unwrap();
        assert_eq!(frame.proof.security_result, 0);
        assert_eq!(frame.proof.pre_auth.subtype, X509_VNC);
        assert_eq!((frame.generation, frame.attempt), (41, 1));
        assert_eq!((frame.width, frame.height, frame.covered_pixels), (3, 2, 6));
        assert_eq!(
            frame.bgra(),
            &[
                1, 2, 3, 255, 5, 6, 7, 255, 9, 10, 11, 255, 13, 14, 15, 255, 17, 18, 19, 255, 21,
                22, 23, 255,
            ]
        );
        assert_eq!(frame.pixel_credit_after_close, 0);
        assert!(matches!(
            owner.begin_attempt(41),
            Err(FrameError::OwnerBusy)
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn raw_handoff_never_starts_on_bad_cert_or_wrong_password() {
        use crate::raw_handoff::{FixtureOwner, FrameError};
        use std::cell::Cell;
        let mut owner = FixtureOwner::new(1);
        for (name, trust) in [
            ("other.invalid", roots()),
            ("fixture.invalid", {
                let mut wrong = RootCertStore::empty();
                wrong.add(tls_fixture().0).unwrap();
                wrong
            }),
        ] {
            let (client, server) = peer(|mut stream| async move {
                offer_strict(&mut stream).await;
                assert!(acceptor().accept(stream).await.is_err());
            })
            .await;
            let calls = Cell::new(0usize);
            let bad = owner
                .begin_attempt(owner.generation())
                .unwrap()
                .authenticate(client, identity(name), trust, |proof| {
                    calls.set(calls.get() + 1);
                    fixture_eight(proof)
                })
                .await;
            assert!(matches!(
                bad,
                Err(FrameError::Auth(ProbeError::TlsRejected))
            ));
            assert_eq!(calls.get(), 0);
            server.await.unwrap();
            owner.advance_generation().unwrap();
        }

        let (client, server) = peer(|stream| async move {
            let tls = auth_peer(stream).await;
            let mut tls = check_response(tls, RESPONSE_WRONG).await;
            tls.write_all(&[0, 0, 0, 1, 0xff, 0xff, 0xff, 0xff])
                .await
                .unwrap();
            tls.flush().await.unwrap();
            no_application_bytes(tls).await;
        })
        .await;
        let bad = owner
            .begin_attempt(owner.generation())
            .unwrap()
            .authenticate(client, identity("fixture.invalid"), roots(), |_| async {
                fixture_secret(b"wrong123")
            })
            .await;
        assert!(matches!(
            bad,
            Err(FrameError::Auth(ProbeError::AuthRejected))
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn stale_or_absent_owner_before_auth_sends_no_greeting_or_secret() {
        use crate::raw_handoff::{FixtureOwner, FrameError};
        use std::cell::Cell;
        for drop_owner in [false, true] {
            let (client, server) = peer(|stream| async move {
                no_application_bytes(stream).await;
            })
            .await;
            let mut owner = Some(FixtureOwner::new(8));
            let attempt = owner.as_mut().unwrap().begin_attempt(8).unwrap();
            if drop_owner {
                drop(owner.take());
                // A newly created owner at the same numeric generation
                // cannot revive the closed original watch-channel ticket.
                owner = Some(FixtureOwner::new(8));
            } else {
                owner.as_mut().unwrap().advance_generation().unwrap();
            }
            let calls = Cell::new(0usize);
            let result = attempt
                .authenticate(client, identity("fixture.invalid"), roots(), |proof| {
                    calls.set(calls.get() + 1);
                    fixture_eight(proof)
                })
                .await;
            assert!(matches!(result, Err(FrameError::OwnerRetired)));
            assert_eq!(calls.get(), 0);
            drop(owner);
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn raw_handoff_rejects_cancelled_advanced_dropped_or_replaced_owner_before_clientinit() {
        use crate::raw_handoff::{FixtureOwner, FrameError};
        for case in 0..4 {
            let (client, server) = peer(|stream| async move {
                let tls = raw_success_peer(stream).await;
                // Actual auth succeeded, but no ClientInit may be sent by a
                // retired owner, including A->new attempt in same generation.
                no_application_bytes(tls).await;
            })
            .await;
            let mut owner = Some(FixtureOwner::new(13));
            let authenticated = owner
                .as_mut()
                .unwrap()
                .begin_attempt(13)
                .unwrap()
                .authenticate(client, identity("fixture.invalid"), roots(), fixture_eight)
                .await
                .unwrap();
            match case {
                0 => owner.as_mut().unwrap().cancel(),
                1 => {
                    owner.as_mut().unwrap().advance_generation().unwrap();
                }
                2 => {
                    drop(owner.take());
                }
                _ => {
                    let current = owner.as_mut().unwrap();
                    current.cancel();
                    let _fresh = current.begin_attempt(13).unwrap();
                }
            }
            assert!(matches!(
                authenticated.first_frame().await,
                Err(FrameError::OwnerRetired)
            ));
            drop(owner);
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn raw_handoff_expired_before_init_writes_no_application_bytes() {
        use crate::raw_handoff::{FixtureOwner, FrameError};
        let (client, server) = peer(|stream| async move {
            let tls = raw_success_peer(stream).await;
            no_application_bytes(tls).await;
        })
        .await;
        let mut owner = FixtureOwner::new(1);
        let authenticated = owner
            .begin_attempt(1)
            .unwrap()
            .authenticate_with_handoff_window(
                client,
                identity("fixture.invalid"),
                roots(),
                fixture_eight,
                Duration::from_millis(75),
            )
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(125)).await;
        assert!(matches!(
            authenticated.first_frame().await,
            Err(FrameError::HandoffDeadline)
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn raw_handoff_rejects_empty_partial_and_overlapping_hole_frames() {
        use crate::raw_handoff::{FixtureOwner, FrameError};
        for case in 0..3 {
            let (client, server) = peer(move |stream| async move {
                let mut tls = raw_init_peer(stream, 2, 2).await;
                let mut update = vec![0, 0, 0, case];
                // case 0: complete framing but empty.
                // case 1: only one row.
                // case 2: duplicate top row, 4 received pixels but only
                //         2 unique pixels; bottom row never initialized.
                for _ in 0..case {
                    update.extend(raw_rectangle(0, 0, 2, 1, &[[1, 2, 3, 0], [4, 5, 6, 0]]));
                }
                tls.write_all(&update).await.unwrap();
                tls.flush().await.unwrap();
                no_application_bytes(tls).await;
            })
            .await;
            let mut owner = FixtureOwner::new(1);
            let auth = owner
                .begin_attempt(1)
                .unwrap()
                .authenticate(client, identity("fixture.invalid"), roots(), fixture_eight)
                .await
                .unwrap();
            assert!(matches!(
                auth.first_frame().await,
                Err(FrameError::IncompleteFrame)
            ));
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn raw_handoff_cancellation_during_serverinit_closes_without_frame() {
        use crate::raw_handoff::{FixtureOwner, FrameError};
        let (init_tx, init_rx) = tokio::sync::oneshot::channel();
        let (client, server) = peer(move |stream| async move {
            let mut tls = raw_success_peer(stream).await;
            assert_eq!(tls.read_u8().await.unwrap(), 1);
            // Valid auth and admitted handoff: one ClientInit was already
            // written before cancellation. Never send ServerInit; no other
            // application bytes or frame may follow after retirement.
            init_tx.send(()).unwrap();
            no_application_bytes(tls).await;
        })
        .await;
        let mut owner = FixtureOwner::new(9);
        let auth = owner
            .begin_attempt(9)
            .unwrap()
            .authenticate(client, identity("fixture.invalid"), roots(), fixture_eight)
            .await
            .unwrap();
        let task = tokio::spawn(auth.first_frame());
        timeout(Duration::from_secs(2), init_rx)
            .await
            .unwrap()
            .unwrap();
        owner.cancel();
        assert!(matches!(
            timeout(Duration::from_secs(2), task)
                .await
                .unwrap()
                .unwrap(),
            Err(FrameError::OwnerRetired)
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn raw_handoff_waiting_for_frame_deadline_closes_peer_without_receipt() {
        use crate::raw_handoff::{FixtureOwner, FrameError};
        let (client, server) = peer(|stream| async move {
            let tls = raw_init_peer(stream, 2, 2).await;
            no_application_bytes(tls).await;
        })
        .await;
        let mut owner = FixtureOwner::new(1);
        let auth = owner
            .begin_attempt(1)
            .unwrap()
            .authenticate(client, identity("fixture.invalid"), roots(), fixture_eight)
            .await
            .unwrap();
        assert!(matches!(
            auth.first_frame_with_window(Duration::from_millis(300))
                .await,
            Err(FrameError::FrameDeadline)
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn owned_auth_cancellation_while_provider_waits_never_enters_decoder() {
        use crate::raw_handoff::{FixtureOwner, FrameError};
        let (client, server) = peer(|stream| async move {
            let tls = auth_peer(stream).await;
            no_application_bytes(tls).await;
        })
        .await;
        let mut owner = FixtureOwner::new(2);
        let attempt = owner.begin_attempt(2).unwrap();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(attempt.authenticate(
            client,
            identity("fixture.invalid"),
            roots(),
            move |_| async move {
                started_tx.send(()).unwrap();
                std::future::pending().await
            },
        ));
        timeout(Duration::from_secs(2), started_rx)
            .await
            .unwrap()
            .unwrap();
        owner.cancel();
        assert!(matches!(
            timeout(Duration::from_secs(2), task)
                .await
                .unwrap()
                .unwrap(),
            Err(FrameError::OwnerRetired)
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn raw_handoff_cancel_during_incomplete_frame_never_publishes_and_closes_peer() {
        use crate::raw_handoff::{FixtureOwner, FrameError};
        let (partial_tx, partial_rx) = tokio::sync::oneshot::channel();
        let (client, server) = peer(move |stream| async move {
            let mut tls = raw_init_peer(stream, 2, 2).await;
            // The update promises two rectangles; the second never arrives.
            let mut update = vec![0, 0, 0, 2];
            update.extend(raw_rectangle(0, 0, 2, 1, &[[1, 2, 3, 0], [4, 5, 6, 0]]));
            tls.write_all(&update).await.unwrap();
            tls.flush().await.unwrap();
            partial_tx.send(()).unwrap();
            no_application_bytes(tls).await;
        })
        .await;
        let mut owner = FixtureOwner::new(5);
        let auth = owner
            .begin_attempt(5)
            .unwrap()
            .authenticate(client, identity("fixture.invalid"), roots(), fixture_eight)
            .await
            .unwrap();
        let task = tokio::spawn(auth.first_frame());
        timeout(Duration::from_secs(2), partial_rx)
            .await
            .unwrap()
            .unwrap();
        owner.cancel();
        assert!(matches!(
            timeout(Duration::from_secs(3), task)
                .await
                .unwrap()
                .unwrap(),
            Err(FrameError::OwnerRetired)
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn aborting_raw_handoff_future_after_init_drops_decoder_and_same_tls_peer() {
        use crate::raw_handoff::FixtureOwner;
        let (init_tx, init_rx) = tokio::sync::oneshot::channel();
        let (client, server) = peer(move |stream| async move {
            let tls = raw_init_peer(stream, 2, 2).await;
            init_tx.send(()).unwrap();
            no_application_bytes(tls).await;
        })
        .await;
        let mut owner = FixtureOwner::new(3);
        let auth = owner
            .begin_attempt(3)
            .unwrap()
            .authenticate(client, identity("fixture.invalid"), roots(), fixture_eight)
            .await
            .unwrap();
        let task = tokio::spawn(auth.first_frame());
        timeout(Duration::from_secs(2), init_rx)
            .await
            .unwrap()
            .unwrap();
        task.abort();
        assert!(matches!(task.await,Err(error) if error.is_cancelled()));
        server.await.unwrap();
    }

    async fn incremental_request(
        tls: &mut tokio_rustls::server::TlsStream<TcpStream>,
        width: u16,
        height: u16,
    ) {
        let mut request = [0; 10];
        tls.read_exact(&mut request).await.unwrap();
        let mut expected = [3, 1, 0, 0, 0, 0, 0, 0, 0, 0];
        expected[6..8].copy_from_slice(&width.to_be_bytes());
        expected[8..10].copy_from_slice(&height.to_be_bytes());
        assert_eq!(request, expected, "only an incremental framebuffer request");
    }

    async fn write_update(
        tls: &mut tokio_rustls::server::TlsStream<TcpStream>,
        rectangles: &[Vec<u8>],
    ) {
        let [hi, lo] = u16::try_from(rectangles.len()).unwrap().to_be_bytes();
        tls.write_all(&[0, 0, hi, lo]).await.unwrap();
        for rectangle in rectangles {
            tls.write_all(rectangle).await.unwrap();
        }
        tls.flush().await.unwrap();
    }

    fn persistent_a() -> Vec<u8> {
        raw_rectangle(
            0,
            0,
            3,
            2,
            &[
                [1, 2, 3, 0],
                [5, 6, 7, 1],
                [9, 10, 11, 2],
                [13, 14, 15, 3],
                [17, 18, 19, 4],
                [21, 22, 23, 5],
            ],
        )
    }

    async fn fixture_session_token(
        owner: &mut crate::raw_handoff::FixtureOwner,
        client: TcpStream,
    ) -> crate::raw_handoff::FixtureAuthenticated {
        owner
            .begin_attempt(owner.generation())
            .unwrap()
            .authenticate(client, identity("fixture.invalid"), roots(), fixture_eight)
            .await
            .unwrap()
    }

    async fn barrier(receiver: tokio::sync::oneshot::Receiver<()>) {
        timeout(Duration::from_secs(3), receiver)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn persistent_raw_keeps_complete_base_and_coalesces_latest_only() {
        use crate::raw_handoff::{FixtureOwner, SessionCleanup, SessionEnd};
        use tokio::sync::oneshot;

        let (a_tx, a_rx) = oneshot::channel();
        let (allow_b_tx, allow_b_rx) = oneshot::channel();
        let (partial_tx, partial_rx) = oneshot::channel();
        let (allow_rest_tx, allow_rest_rx) = oneshot::channel();
        let (b_tx, b_rx) = oneshot::channel();
        let (allow_cd_tx, allow_cd_rx) = oneshot::channel();
        let (d_tx, d_rx) = oneshot::channel();
        let (client, server) = peer(move |stream| async move {
            let mut tls = raw_init_peer(stream, 3, 2).await;
            write_update(&mut tls, &[persistent_a()]).await;
            incremental_request(&mut tls, 3, 2).await;
            a_tx.send(()).unwrap();
            allow_b_rx.await.unwrap();

            // B is two overlapping incremental rectangles. The untouched
            // bottom row stays A; overlap resolves in exact wire order.
            tls.write_all(&[0, 0, 0, 2]).await.unwrap();
            tls.write_all(&raw_rectangle(
                0,
                0,
                2,
                1,
                &[[31, 32, 33, 0], [35, 36, 37, 8]],
            ))
            .await
            .unwrap();
            tls.flush().await.unwrap();
            // More than one refresh interval: a partial B never earns the
            // next request, even if its first rectangle reached the consumer.
            assert!(
                timeout(Duration::from_millis(175), tls.read_u8())
                    .await
                    .is_err()
            );
            partial_tx.send(()).unwrap();
            allow_rest_rx.await.unwrap();
            tls.write_all(&raw_rectangle(
                1,
                0,
                2,
                1,
                &[[41, 42, 43, 9], [45, 46, 47, 7]],
            ))
            .await
            .unwrap();
            tls.flush().await.unwrap();
            incremental_request(&mut tls, 3, 2).await;
            b_tx.send(()).unwrap();
            allow_cd_rx.await.unwrap();

            // C and D published while the frontend deliberately doesn't
            // consume C. D must replace C, never queue both.
            write_update(&mut tls, &[raw_rectangle(1, 1, 1, 1, &[[51, 52, 53, 4]])]).await;
            incremental_request(&mut tls, 3, 2).await;
            write_update(&mut tls, &[raw_rectangle(2, 1, 1, 1, &[[61, 62, 63, 6]])]).await;
            incremental_request(&mut tls, 3, 2).await;
            d_tx.send(()).unwrap();
            no_application_bytes(tls).await;
        })
        .await;

        let mut owner = FixtureOwner::new(42);
        let mut session = fixture_session_token(&mut owner, client)
            .await
            .start_session()
            .unwrap();
        barrier(a_rx).await;
        let a = session.take_latest(&owner).unwrap();
        assert_eq!(a.proof().security_result, 0);
        assert_eq!(
            (a.generation(), a.attempt(), a.sequence(), a.dimensions()),
            (42, 1, 1, (3, 2))
        );
        assert_eq!(
            a.bgra(),
            &[
                1, 2, 3, 255, 5, 6, 7, 255, 9, 10, 11, 255, 13, 14, 15, 255, 17, 18, 19, 255, 21,
                22, 23, 255
            ]
        );
        assert!(session.frame_is_current(&owner, &a));
        let other_owner = FixtureOwner::new(42);
        assert!(!session.frame_is_current(&other_owner, &a));
        assert!(session.take_latest(&other_owner).is_none());
        allow_b_tx.send(()).unwrap();
        barrier(partial_rx).await;
        assert!(session.take_latest(&owner).is_none());
        assert!(session.frame_is_current(&owner, &a));
        allow_rest_tx.send(()).unwrap();
        barrier(b_rx).await;
        let b = session.take_latest(&owner).unwrap();
        assert_eq!(b.sequence(), 2);
        assert_eq!(
            b.bgra(),
            &[
                31, 32, 33, 255, 41, 42, 43, 255, 45, 46, 47, 255, 13, 14, 15, 255, 17, 18, 19,
                255, 21, 22, 23, 255
            ]
        );
        assert!(!session.frame_is_current(&owner, &a));
        assert!(session.frame_is_current(&owner, &b));
        allow_cd_tx.send(()).unwrap();
        barrier(d_rx).await;
        let d = session.take_latest(&owner).unwrap();
        assert_eq!(d.sequence(), 4);
        assert_eq!(
            d.bgra(),
            &[
                31, 32, 33, 255, 41, 42, 43, 255, 45, 46, 47, 255, 13, 14, 15, 255, 51, 52, 53,
                255, 61, 62, 63, 255
            ]
        );
        assert!(session.take_latest(&owner).is_none());
        assert!(!session.frame_is_current(&owner, &b));
        assert!(session.frame_is_current(&owner, &d));

        // Dropping a pending join await does not lose the actual worker.
        assert!(
            timeout(Duration::from_millis(30), session.join())
                .await
                .is_err()
        );
        let receipt = timeout(Duration::from_secs(3), session.shutdown())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(receipt.end, SessionEnd::Stopped);
        assert_eq!(
            receipt.cleanup,
            SessionCleanup::Joined {
                pixel_credit_after_close: Some(0)
            }
        );
        assert_eq!(
            (
                receipt.completed_updates,
                receipt.published_frames,
                receipt.incremental_requests
            ),
            (4, 4, 4)
        );
        assert!(!session.frame_is_current(&owner, &d));
        assert!(session.take_latest(&owner).is_none());
        assert!(session.join().await.is_err());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn interactive_reviewed_key_pointer_on_same_tls_stream() {
        use crate::raw_handoff::{FixtureInput, FixtureOwner, FrameError, SessionEnd};
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (read_tx, read_rx) = tokio::sync::oneshot::channel();
        let (client, server) = peer(move |stream| async move {
            let mut tls = raw_init_peer(stream, 3, 2).await;
            write_update(&mut tls, &[persistent_a()]).await;
            incremental_request(&mut tls, 3, 2).await;
            ready_tx.send(()).unwrap();
            let mut key = [0; 8];
            tls.read_exact(&mut key).await.unwrap();
            assert_eq!(key, [4, 1, 0, 0, 0, 0, 0, 65]);
            let mut pointer = [0; 6];
            tls.read_exact(&mut pointer).await.unwrap();
            assert_eq!(pointer, [5, 1, 0, 2, 0, 1]);
            read_tx.send(()).unwrap();
            no_application_bytes(tls).await;
        })
        .await;
        let mut owner = FixtureOwner::new(1);
        let stranger = FixtureOwner::new(1);
        let mut session = fixture_session_token(&mut owner, client)
            .await
            .start_interactive_session()
            .unwrap();
        barrier(ready_rx).await;
        let frame = session.take_latest(&owner).unwrap();
        let key = FixtureInput::Key {
            keysym: 65,
            down: true,
        };
        assert!(matches!(
            session.submit_input(&stranger, &frame, key),
            Err(FrameError::InputRejected)
        ));
        assert!(matches!(
            session.submit_input(
                &owner,
                &frame,
                FixtureInput::Pointer {
                    x: 3,
                    y: 1,
                    buttons: 0
                }
            ),
            Err(FrameError::InputRejected)
        ));
        let receipt = session.submit_input(&owner, &frame, key).unwrap();
        assert_eq!(
            timeout(Duration::from_secs(1), receipt)
                .await
                .unwrap()
                .unwrap(),
            Ok(())
        );
        let receipt = session
            .submit_input(
                &owner,
                &frame,
                FixtureInput::Pointer {
                    x: 2,
                    y: 1,
                    buttons: 1,
                },
            )
            .unwrap();
        assert_eq!(
            timeout(Duration::from_secs(1), receipt)
                .await
                .unwrap()
                .unwrap(),
            Ok(())
        );
        barrier(read_rx).await;
        assert_eq!(session.shutdown().await.unwrap().end, SessionEnd::Stopped);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn interactive_retired_queued_event_is_not_replayed() {
        use crate::raw_handoff::{FixtureInput, FixtureOwner, FrameError, SessionEnd};
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (client, server) = peer(move |stream| async move {
            let mut tls = raw_init_peer(stream, 3, 2).await;
            write_update(&mut tls, &[persistent_a()]).await;
            incremental_request(&mut tls, 3, 2).await;
            ready_tx.send(()).unwrap();
            no_application_bytes(tls).await;
        })
        .await;
        let mut owner = FixtureOwner::new(1);
        let mut session = fixture_session_token(&mut owner, client)
            .await
            .start_interactive_session()
            .unwrap();
        barrier(ready_rx).await;
        let frame = session.take_latest(&owner).unwrap();
        let event = FixtureInput::Key {
            keysym: 65,
            down: true,
        };
        let receipt = session.submit_input(&owner, &frame, event).unwrap();
        assert!(matches!(
            session.submit_input(&owner, &frame, event),
            Err(FrameError::InputBusy)
        ));
        owner.advance_generation().unwrap();
        assert!(matches!(
            session.submit_input(&owner, &frame, event),
            Err(FrameError::InputRejected)
        ));
        // Current-thread test: no worker poll between enqueue and retirement.
        assert_ne!(
            timeout(Duration::from_secs(1), receipt).await.unwrap().ok(),
            Some(Ok(()))
        );
        assert_eq!(session.join().await.unwrap().end, SessionEnd::OwnerRetired);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn interactive_modifier_and_directional_wheel_pulses_exact_wire() {
        use crate::raw_handoff::{
            FixtureInput, FixtureOwner, FrameError, SessionEnd, WheelDirection,
        };
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (read_tx, read_rx) = tokio::sync::oneshot::channel();
        let (client, server) = peer(move |stream| async move {
            let mut tls = raw_init_peer(stream, 3, 2).await;
            write_update(&mut tls, &[persistent_a()]).await;
            incremental_request(&mut tls, 3, 2).await;
            ready_tx.send(()).unwrap();
            // Actual RFB key messages, network-order keysyms.
            for (keysym, down) in [(0xffe3_u32, 1), (97, 1), (97, 0), (0xffe3, 0)] {
                let mut message = [0u8; 8];
                tls.read_exact(&mut message).await.unwrap();
                let mut expected = [4, down, 0, 0, 0, 0, 0, 0];
                expected[4..].copy_from_slice(&keysym.to_be_bytes());
                assert_eq!(message, expected);
            }
            for mask in [8, 16, 32, 64] {
                for bits in [mask, 0] {
                    let mut pointer = [0u8; 6];
                    tls.read_exact(&mut pointer).await.unwrap();
                    assert_eq!(pointer, [5, bits, 0, 2, 0, 1]);
                }
            }
            read_tx.send(()).unwrap();
            no_application_bytes(tls).await;
        })
        .await;
        let mut owner = FixtureOwner::new(3);
        let mut session = fixture_session_token(&mut owner, client)
            .await
            .start_interactive_session()
            .unwrap();
        barrier(ready_rx).await;
        let frame = session.take_latest(&owner).unwrap();
        assert!(matches!(
            session.submit_input(
                &owner,
                &frame,
                FixtureInput::Pointer {
                    x: 2,
                    y: 1,
                    buttons: 8,
                }
            ),
            Err(FrameError::InputRejected)
        ));
        assert!(matches!(
            session.submit_input(
                &owner,
                &frame,
                FixtureInput::Wheel {
                    x: 3,
                    y: 1,
                    direction: WheelDirection::Up,
                }
            ),
            Err(FrameError::InputRejected)
        ));
        for (keysym, down) in [(0xffe3, true), (97, true), (97, false), (0xffe3, false)] {
            let receipt = session
                .submit_input(&owner, &frame, FixtureInput::Key { keysym, down })
                .unwrap();
            assert_eq!(
                timeout(Duration::from_secs(1), receipt)
                    .await
                    .unwrap()
                    .unwrap(),
                Ok(())
            );
        }
        for direction in [
            WheelDirection::Up,
            WheelDirection::Down,
            WheelDirection::Left,
            WheelDirection::Right,
        ] {
            let receipt = session
                .submit_input(
                    &owner,
                    &frame,
                    FixtureInput::Wheel {
                        x: 2,
                        y: 1,
                        direction,
                    },
                )
                .unwrap();
            assert_eq!(
                timeout(Duration::from_secs(1), receipt)
                    .await
                    .unwrap()
                    .unwrap(),
                Ok(())
            );
        }
        barrier(read_rx).await;
        assert_eq!(session.shutdown().await.unwrap().end, SessionEnd::Stopped);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn reviewed_text_exact_wire_and_consumes_one_review() {
        use crate::raw_handoff::{FixtureOwner, FrameError, SessionEnd};
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (read_tx, read_rx) = tokio::sync::oneshot::channel();
        let (client, server) = peer(move |stream| async move {
            let mut tls = raw_init_peer(stream, 3, 2).await;
            write_update(&mut tls, &[persistent_a()]).await;
            incremental_request(&mut tls, 3, 2).await;
            ready_tx.send(()).unwrap();
            let mut message = [0; 11];
            tls.read_exact(&mut message).await.unwrap();
            assert_eq!(message, [6, 0, 0, 0, 0, 0, 0, 3, b'a', b' ', b'z']);
            read_tx.send(()).unwrap();
            no_application_bytes(tls).await;
        })
        .await;
        let mut owner = FixtureOwner::new(1);
        let mut session = fixture_session_token(&mut owner, client)
            .await
            .start_interactive_session()
            .unwrap();
        barrier(ready_rx).await;
        let frame = session.take_latest(&owner).unwrap();
        assert!(
            session
                .fixture_review_text(&owner, &frame, "\n".into())
                .is_err()
        );
        assert!(
            session
                .fixture_review_text(&owner, &frame, "".into())
                .is_err()
        );
        assert!(
            session
                .fixture_review_text(&owner, &frame, "a".repeat(1025))
                .is_err()
        );
        let mut review = session
            .fixture_review_text(&owner, &frame, "a z".into())
            .unwrap();
        let receipt = session
            .submit_text_review(&owner, &frame, &mut review)
            .unwrap();
        assert!(matches!(
            session.submit_text_review(&owner, &frame, &mut review),
            Err(FrameError::InputRejected)
        ));
        assert_eq!(
            timeout(Duration::from_secs(1), receipt)
                .await
                .unwrap()
                .unwrap(),
            Ok(())
        );
        barrier(read_rx).await;
        assert!(
            session
                .submit_text_review(&owner, &frame, &mut review)
                .is_err()
        );
        assert_eq!(session.shutdown().await.unwrap().end, SessionEnd::Stopped);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn reviewed_text_revoked_or_dropped_before_worker_claim_is_zero_wire() {
        use crate::raw_handoff::{FixtureOwner, FrameError, SessionEnd};
        for drop_review in [false, true] {
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            let (client, server) = peer(move |stream| async move {
                let mut tls = raw_init_peer(stream, 3, 2).await;
                write_update(&mut tls, &[persistent_a()]).await;
                incremental_request(&mut tls, 3, 2).await;
                ready_tx.send(()).unwrap();
                no_application_bytes(tls).await;
            })
            .await;
            let mut owner = FixtureOwner::new(1);
            let mut session = fixture_session_token(&mut owner, client)
                .await
                .start_interactive_session()
                .unwrap();
            barrier(ready_rx).await;
            let frame = session.take_latest(&owner).unwrap();
            let mut review = session
                .fixture_review_text(&owner, &frame, "test".into())
                .unwrap();
            let receipt = session
                .submit_text_review(&owner, &frame, &mut review)
                .unwrap();
            // Single-thread Tokio runtime: no await between queue and revoke.
            if drop_review {
                drop(review);
            } else {
                review.revoke();
                assert!(
                    session
                        .submit_text_review(&owner, &frame, &mut review)
                        .is_err()
                );
            }
            assert_eq!(
                timeout(Duration::from_secs(1), receipt)
                    .await
                    .unwrap()
                    .unwrap(),
                Err(FrameError::InputRejected)
            );
            assert_eq!(
                session.join().await.unwrap().end,
                SessionEnd::Failed(FrameError::InputRejected)
            );
            server.await.unwrap();
        }
    }

    /// Feature-enabled actual public session-adapter route over the reviewed
    /// loopback TLS peer. The synthetic atomic stands in for a GPUI epoch;
    /// no GUI/clipboard or actual remote server is touched.
    #[cfg(feature = "reviewed-text-transport")]
    #[tokio::test]
    async fn reviewed_text_adapter_scope_revocation_and_typed_receipt() {
        use crate::session_adapter::{
            Access, FramePoll, ReviewedTextOutcome, ReviewedTextPoll, SessionEnd, SessionError,
            SessionOwner, VncPassword,
        };
        use std::sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };

        for case in 0..3 {
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            let (client, server) = peer(move |stream| async move {
                let mut tls = raw_init_peer(stream, 3, 2).await;
                write_update(&mut tls, &[persistent_a()]).await;
                incremental_request(&mut tls, 3, 2).await;
                ready_tx.send(()).unwrap();
                if case == 0 {
                    let mut wire = [0; 11];
                    tls.read_exact(&mut wire).await.unwrap();
                    assert_eq!(wire, [6, 0, 0, 0, 0, 0, 0, 3, b'a', b' ', b'z']);
                }
                no_application_bytes(tls).await;
            })
            .await;
            let endpoint = client.peer_addr().unwrap();
            let mut owner = SessionOwner::new(1);
            let mut session = owner
                .begin_attempt(1, adapter_review(endpoint, Access::Interactive).confirm())
                .unwrap()
                .start(client, |_| async {
                    VncPassword::from_ascii_bytes(Zeroizing::new(b"fixture!".to_vec()))
                })
                .await
                .ok()
                .unwrap();
            barrier(ready_rx).await;
            let FramePoll::Frame(frame) = session.poll_frame(&owner) else {
                panic!("missing frame");
            };
            let (witness, _) = frame.into_render_parts();
            // Definite before-admission refusal, no write and no retry.
            assert!(matches!(
                session.submit_reviewed_ascii_text(&owner, &witness, "no".into(), || false),
                Err(SessionError::InputRejected)
            ));
            let live = Arc::new(AtomicBool::new(true));
            let scope = Arc::clone(&live);
            let polls = Arc::new(AtomicUsize::new(0));
            let scope_polls = Arc::clone(&polls);
            let mut receipt = session
                .submit_reviewed_ascii_text(&owner, &witness, "a z".into(), move || {
                    // Case 2: allow review, queue, worker preflight and
                    // vendor admission, then revoke at next wire guard.
                    // Zero wire bytes, but only unconfirmed after admission.
                    scope.load(Ordering::Acquire)
                        && (case != 2 || scope_polls.fetch_add(1, Ordering::AcqRel) < 4)
                })
                .unwrap();
            // No await between queue and revoke; current-thread runtime
            // proves the worker cannot have claimed this request yet.
            if case == 1 {
                live.store(false, Ordering::Release);
            }
            let outcome = timeout(Duration::from_secs(1), async {
                loop {
                    match receipt.poll() {
                        ReviewedTextPoll::Finished(outcome) => break outcome,
                        ReviewedTextPoll::Pending => tokio::task::yield_now().await,
                        ReviewedTextPoll::Consumed => panic!("receipt prematurely consumed"),
                    }
                }
            })
            .await
            .unwrap();
            assert_eq!(
                outcome,
                match case {
                    0 => ReviewedTextOutcome::WrittenLocally,
                    1 => ReviewedTextOutcome::RejectedBeforeWire,
                    _ => ReviewedTextOutcome::Unconfirmed(Some(SessionError::InputUnconfirmed)),
                }
            );
            assert_eq!(receipt.poll(), ReviewedTextPoll::Consumed);
            if case == 0 {
                session.request_stop();
            } else if case == 2 {
                assert!(polls.load(Ordering::Acquire) >= 5);
            }
            let end = session.join().await.unwrap().end;
            assert_eq!(
                end,
                match case {
                    0 => SessionEnd::Stopped,
                    1 => SessionEnd::Failed(SessionError::InputRejected),
                    _ => SessionEnd::Failed(SessionError::InputUnconfirmed),
                }
            );
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn reviewed_text_rejects_view_only_and_wrong_owner_without_wire() {
        use crate::raw_handoff::{FixtureOwner, SessionEnd};
        for interactive in [false, true] {
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            let (client, server) = peer(move |stream| async move {
                let mut tls = raw_init_peer(stream, 3, 2).await;
                write_update(&mut tls, &[persistent_a()]).await;
                incremental_request(&mut tls, 3, 2).await;
                ready_tx.send(()).unwrap();
                no_application_bytes(tls).await;
            })
            .await;
            let mut owner = FixtureOwner::new(1);
            let token = fixture_session_token(&mut owner, client).await;
            let mut session = if interactive {
                token.start_interactive_session()
            } else {
                token.start_session()
            }
            .unwrap();
            barrier(ready_rx).await;
            let frame = session.take_latest(&owner).unwrap();
            let stranger = FixtureOwner::new(1);
            assert!(
                session
                    .fixture_review_text(&stranger, &frame, "test".into())
                    .is_err()
            );
            if interactive {
                let mut review = session
                    .fixture_review_text(&owner, &frame, "test".into())
                    .unwrap();
                assert!(
                    session
                        .submit_text_review(&stranger, &frame, &mut review)
                        .is_err()
                );
                assert!(
                    session
                        .submit_text_review(&owner, &frame, &mut review)
                        .is_err()
                );
            } else {
                assert!(
                    session
                        .fixture_review_text(&owner, &frame, "test".into())
                        .is_err()
                );
            }
            assert_eq!(session.shutdown().await.unwrap().end, SessionEnd::Stopped);
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn wheel_enqueued_from_stale_frame_fails_before_either_wire_message() {
        use crate::raw_handoff::{
            FixtureInput, FixtureOwner, FrameError, SessionEnd, WheelDirection,
        };
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (client, server) = peer(move |stream| async move {
            let mut tls = raw_init_peer(stream, 3, 2).await;
            write_update(&mut tls, &[persistent_a()]).await;
            incremental_request(&mut tls, 3, 2).await;
            ready_tx.send(()).unwrap();
            no_application_bytes(tls).await;
        })
        .await;
        let mut owner = FixtureOwner::new(4);
        let mut session = fixture_session_token(&mut owner, client)
            .await
            .start_interactive_session()
            .unwrap();
        barrier(ready_rx).await;
        let frame = session.take_latest(&owner).unwrap();
        let receipt = session.fixture_enqueue_stale_input(
            frame.sequence() - 1,
            FixtureInput::Wheel {
                x: 2,
                y: 1,
                direction: WheelDirection::Up,
            },
        );
        assert_eq!(
            timeout(Duration::from_secs(1), receipt)
                .await
                .unwrap()
                .unwrap(),
            Err(FrameError::InputRejected)
        );
        assert_eq!(
            session.join().await.unwrap().end,
            SessionEnd::Failed(FrameError::InputRejected)
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn wheel_retired_before_worker_claim_writes_neither_half() {
        use crate::raw_handoff::{FixtureInput, FixtureOwner, SessionEnd, WheelDirection};
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (client, server) = peer(move |stream| async move {
            let mut tls = raw_init_peer(stream, 3, 2).await;
            write_update(&mut tls, &[persistent_a()]).await;
            incremental_request(&mut tls, 3, 2).await;
            ready_tx.send(()).unwrap();
            no_application_bytes(tls).await;
        })
        .await;
        let mut owner = FixtureOwner::new(5);
        let mut session = fixture_session_token(&mut owner, client)
            .await
            .start_interactive_session()
            .unwrap();
        barrier(ready_rx).await;
        let frame = session.take_latest(&owner).unwrap();
        let receipt = session
            .submit_input(
                &owner,
                &frame,
                FixtureInput::Wheel {
                    x: 2,
                    y: 1,
                    direction: WheelDirection::Down,
                },
            )
            .unwrap();
        owner.cancel();
        assert_ne!(
            timeout(Duration::from_secs(1), receipt).await.unwrap().ok(),
            Some(Ok(()))
        );
        assert_eq!(session.join().await.unwrap().end, SessionEnd::OwnerRetired);
        server.await.unwrap();
    }

    fn adapter_review(
        endpoint: std::net::SocketAddr,
        access: crate::session_adapter::Access,
    ) -> crate::session_adapter::EndpointReview {
        crate::session_adapter::EndpointReview::new(
            endpoint,
            "fixture.invalid".into(),
            vec![fixture().0.clone()],
            access,
        )
        .unwrap()
    }

    #[test]
    fn adapter_review_rejects_bad_identity_roots_and_endpoint() {
        use crate::session_adapter::{Access, EndpointReview, ReviewError};
        let endpoint = "127.0.0.1:5900".parse().unwrap();
        assert!(matches!(
            EndpointReview::new(
                endpoint,
                "127.0.0.2".into(),
                vec![fixture().0.clone()],
                Access::ViewOnly
            ),
            Err(ReviewError::InvalidIdentity)
        ));
        assert!(matches!(
            EndpointReview::new(endpoint, "fixture.invalid".into(), vec![], Access::ViewOnly),
            Err(ReviewError::EmptyOrOversizedRoots)
        ));
        assert!(matches!(
            EndpointReview::new(
                endpoint,
                "fixture.invalid".into(),
                vec![fixture().0.clone(), fixture().0.clone()],
                Access::ViewOnly
            ),
            Err(ReviewError::DuplicateRoot)
        ));
        assert!(matches!(
            EndpointReview::new(
                "0.0.0.0:5900".parse().unwrap(),
                "fixture.invalid".into(),
                vec![fixture().0.clone()],
                Access::ViewOnly
            ),
            Err(ReviewError::InvalidEndpoint)
        ));
        // Invalid DER does not silently fall back to platform roots.
        assert!(matches!(
            EndpointReview::new(
                endpoint,
                "fixture.invalid".into(),
                vec![CertificateDer::from(vec![1, 2, 3])],
                Access::ViewOnly
            ),
            Err(ReviewError::InvalidRoot)
        ));
    }

    #[tokio::test]
    async fn adapter_exact_endpoint_mismatch_sends_nothing_and_old_failure_cannot_clear_new_attempt()
     {
        use crate::session_adapter::{Access, SessionOwner, StartError};
        let (client, server) = peer(|stream| async move {
            no_application_bytes(stream).await;
        })
        .await;
        let actual = client.peer_addr().unwrap();
        let other = std::net::SocketAddr::new(actual.ip(), if actual.port() == 1 { 2 } else { 1 });
        let mut owner = SessionOwner::new(1);
        let old = owner
            .begin_attempt(1, adapter_review(other, Access::ViewOnly).confirm())
            .unwrap();
        // The credential provider MUST NOT run for this mismatch.
        let failed = old
            .start(client, |_| async {
                panic!("provider invoked before endpoint match")
            })
            .await
            .err()
            .unwrap();
        assert_eq!(failed.error(), StartError::EndpointMismatch);
        server.await.unwrap();
        owner.cancel_current();
        let _new = owner
            .begin_attempt(1, adapter_review(actual, Access::ViewOnly).confirm())
            .unwrap();
        assert!(!owner.release_failed(failed));
        assert!(matches!(
            owner.begin_attempt(1, adapter_review(actual, Access::ViewOnly).confirm()),
            Err(crate::session_adapter::SessionError::OwnerBusy)
        ));
        owner.cancel_current();
    }

    #[tokio::test]
    async fn adapter_tls_review_rgba_manual_poll_and_exact_join_release() {
        use crate::session_adapter::{
            Access, FramePoll, InputPoll, ManualInput, SessionEnd, SessionOwner, VncPassword,
        };
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (key_tx, key_rx) = tokio::sync::oneshot::channel();
        let (client, server) = peer(move |stream| async move {
            let mut tls = raw_init_peer(stream, 3, 2).await;
            write_update(&mut tls, &[persistent_a()]).await;
            incremental_request(&mut tls, 3, 2).await;
            ready_tx.send(()).unwrap();
            let mut key = [0; 8];
            tls.read_exact(&mut key).await.unwrap();
            assert_eq!(key, [4, 1, 0, 0, 0, 0, 0, 65]);
            key_tx.send(()).unwrap();
            no_application_bytes(tls).await;
        })
        .await;
        let endpoint = client.peer_addr().unwrap();
        let mut owner = SessionOwner::new(7);
        let review = adapter_review(endpoint, Access::Interactive);
        let fingerprints = review.root_fingerprints().to_vec();
        assert_eq!(fingerprints.len(), 1);
        let attempt = owner.begin_attempt(7, review.confirm()).unwrap();
        let mut session = attempt
            .start(client, move |review| async move {
                assert_eq!(review.endpoint(), endpoint);
                assert_eq!(review.identity(), "fixture.invalid");
                assert_eq!(review.access(), Access::Interactive);
                assert_eq!(review.root_fingerprints(), fingerprints.as_slice());
                assert_eq!(review.proof().subtype, X509_VNC);
                VncPassword::from_ascii_bytes(Zeroizing::new(b"fixture!".to_vec()))
            })
            .await
            .ok()
            .unwrap();
        barrier(ready_rx).await;
        let FramePoll::Frame(frame) = session.poll_frame(&owner) else {
            panic!("missing RGBA image")
        };
        assert_eq!(frame.generation(), 7);
        assert_eq!(frame.attempt(), 1);
        assert_eq!(frame.dimensions(), (3, 2));
        assert_eq!(frame.proof().security_result, 0);
        assert_eq!(
            frame.rgba(),
            &[
                3, 2, 1, 255, 7, 6, 5, 255, 11, 10, 9, 255, 15, 14, 13, 255, 19, 18, 17, 255, 23,
                22, 21, 255
            ]
        );
        let stranger = SessionOwner::new(7);
        assert!(!session.frame_is_current(&stranger, &frame));
        assert!(matches!(session.poll_frame(&owner), FramePoll::Empty));
        assert!(!owner.release_joined(&session));
        // Render projection moves the same complete pixels without a second
        // copy. Its witness remains exact for manual events and stale checks.
        let (witness, pixels) = frame.into_render_parts();
        assert_eq!(&pixels[..4], &[3, 2, 1, 255]);
        assert!(session.frame_witness_is_current(&owner, &witness));
        assert!(!session.frame_witness_is_current(&stranger, &witness));
        let mut receipt = session
            .submit_manual_witness(
                &owner,
                &witness,
                ManualInput::Key {
                    keysym: 65,
                    down: true,
                },
            )
            .unwrap();
        barrier(key_rx).await;
        timeout(Duration::from_secs(1), async {
            loop {
                match receipt.poll() {
                    InputPoll::Pending => tokio::task::yield_now().await,
                    InputPoll::WrittenLocally => break,
                    other => panic!("unexpected manual receipt {other:?}"),
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(receipt.poll(), InputPoll::Consumed);
        session.request_stop();
        assert!(!session.frame_witness_is_current(&owner, &witness));
        assert!(matches!(session.poll_frame(&owner), FramePoll::Retired));
        assert!(!owner.release_joined(&session));
        assert_eq!(session.join().await.unwrap().end, SessionEnd::Stopped);
        assert!(owner.release_joined(&session));
        let _new = owner
            .begin_attempt(7, adapter_review(endpoint, Access::ViewOnly).confirm())
            .unwrap();
        assert!(!owner.release_joined(&session));
        owner.cancel_current();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn adapter_wrong_san_never_calls_provider_and_failed_release_is_exact() {
        use crate::session_adapter::{
            Access, EndpointReview, SessionError, SessionOwner, StartError,
        };
        let (client, server) = peer(|mut stream| async move {
            offer_strict(&mut stream).await;
            assert!(acceptor().accept(stream).await.is_err());
        })
        .await;
        let endpoint = client.peer_addr().unwrap();
        let review = EndpointReview::new(
            endpoint,
            "other.invalid".into(),
            vec![fixture().0.clone()],
            Access::ViewOnly,
        )
        .unwrap();
        let mut owner = SessionOwner::new(1);
        let attempt = owner.begin_attempt(1, review.confirm()).unwrap();
        let failed = attempt
            .start(client, |_| async {
                panic!("provider invoked before SAN verification")
            })
            .await
            .err()
            .unwrap();
        assert_eq!(
            failed.error(),
            StartError::Session(SessionError::Auth(ProbeError::TlsRejected))
        );
        assert!(owner.release_failed(failed));
        let _fresh = owner
            .begin_attempt(1, adapter_review(endpoint, Access::ViewOnly).confirm())
            .unwrap();
        owner.cancel_current();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn adapter_callback_retires_owner_before_returning_password_writes_zero_response() {
        use crate::session_adapter::{Access, SessionError, SessionOwner, StartError, VncPassword};
        // Send the challenge before allowing the callback to retire the owner.
        // Otherwise the client can correctly close before the server flushes it.
        let (challenge_sent, challenge_ready) = tokio::sync::oneshot::channel();
        let (client, server) = peer(move |stream| async move {
            let mut tls = auth_peer(stream).await;
            tls.write_all(&CHALLENGE).await.unwrap();
            tls.flush().await.unwrap();
            challenge_sent.send(()).unwrap();
            no_application_bytes(tls).await;
        })
        .await;
        let endpoint = client.peer_addr().unwrap();
        let mut owner = SessionOwner::new(1);
        let attempt = owner
            .begin_attempt(1, adapter_review(endpoint, Access::Interactive).confirm())
            .unwrap();
        let owner_ref = &mut owner;
        let failed = attempt
            .start(client, move |_| async move {
                challenge_ready.await.unwrap();
                owner_ref.cancel_current();
                VncPassword::from_ascii_bytes(Zeroizing::new(b"fixture!".to_vec()))
            })
            .await
            .err()
            .unwrap();
        assert_eq!(
            failed.error(),
            StartError::Session(SessionError::OwnerRetired)
        );
        assert!(!owner.release_failed(failed));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn adapter_view_only_rejects_input_and_owner_retire_invalidates_frame() {
        use crate::session_adapter::{
            Access, FramePoll, ManualInput, SessionEnd, SessionError, SessionOwner, VncPassword,
        };
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (client, server) = peer(move |stream| async move {
            let mut tls = raw_init_peer(stream, 3, 2).await;
            write_update(&mut tls, &[persistent_a()]).await;
            incremental_request(&mut tls, 3, 2).await;
            ready_tx.send(()).unwrap();
            no_application_bytes(tls).await;
        })
        .await;
        let endpoint = client.peer_addr().unwrap();
        let mut owner = SessionOwner::new(1);
        let attempt = owner
            .begin_attempt(1, adapter_review(endpoint, Access::ViewOnly).confirm())
            .unwrap();
        let mut session = attempt
            .start(client, |review| async move {
                assert_eq!(review.access(), Access::ViewOnly);
                VncPassword::from_ascii_bytes(Zeroizing::new(b"fixture!".to_vec()))
            })
            .await
            .ok()
            .unwrap();
        barrier(ready_rx).await;
        let FramePoll::Frame(frame) = session.poll_frame(&owner) else {
            panic!("missing frame")
        };
        assert!(matches!(
            session.submit_manual(
                &owner,
                &frame,
                ManualInput::Key {
                    keysym: 65,
                    down: true
                }
            ),
            Err(SessionError::InputRejected)
        ));
        owner.advance_generation().unwrap();
        assert!(!session.frame_is_current(&owner, &frame));
        assert!(matches!(session.poll_frame(&owner), FramePoll::Retired));
        assert_eq!(session.join().await.unwrap().end, SessionEnd::OwnerRetired);
        assert!(!owner.release_joined(&session));
        server.await.unwrap();
    }

    // Actual self-dial path, deliberately separate from supplied-loopback
    // peer() above. Every listener is synthetic loopback; the helper
    // accepts exactly one connection and checks that there was no retry.
    #[cfg(feature = "reviewed-direct-dial")]
    async fn reviewed_peer<F, Fut>(handler: F) -> (std::net::SocketAddr, JoinHandle<()>)
    where
        F: FnOnce(TcpStream) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            timeout(Duration::from_secs(8), async {
                let (stream, peer) = listener.accept().await.unwrap();
                assert!(peer.ip().is_loopback());
                handler(stream).await;
                assert!(
                    timeout(Duration::from_millis(60), listener.accept())
                        .await
                        .is_err()
                );
            })
            .await
            .expect("reviewed fixture peer deadline");
        });
        (address, task)
    }

    #[cfg(feature = "reviewed-direct-dial")]
    #[tokio::test]
    async fn direct_numeric_self_dial_auth_same_worker_frame_and_stop() {
        use crate::session_adapter::{Access, FramePoll, SessionEnd, SessionOwner, VncPassword};
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (endpoint, server) = reviewed_peer(move |stream| async move {
            let mut tls = raw_init_peer(stream, 3, 2).await;
            write_update(&mut tls, &[persistent_a()]).await;
            incremental_request(&mut tls, 3, 2).await;
            ready_tx.send(()).unwrap();
            no_application_bytes(tls).await;
        })
        .await;
        let mut owner = SessionOwner::new(11);
        let review = adapter_review(endpoint, Access::ViewOnly);
        let fingerprints = review.root_fingerprints().to_vec();
        let mut session = owner
            .begin_attempt(11, review.confirm())
            .unwrap()
            .start_reviewed_direct(move |review| async move {
                assert_eq!(review.endpoint(), endpoint);
                assert_eq!(review.identity(), "fixture.invalid");
                assert_eq!(review.root_fingerprints(), fingerprints);
                assert_eq!(review.access(), Access::ViewOnly);
                assert_eq!(review.proof().subtype, X509_VNC);
                VncPassword::from_ascii_bytes(Zeroizing::new(b"fixture!".to_vec()))
            })
            .await
            .ok()
            .unwrap();
        barrier(ready_rx).await;
        let FramePoll::Frame(frame) = session.poll_frame(&owner) else {
            panic!("missing direct RGBA frame")
        };
        assert_eq!(frame.dimensions(), (3, 2));
        let (witness, pixels) = frame.into_render_parts();
        assert_eq!(&pixels[..4], &[3, 2, 1, 255]);
        assert!(session.frame_witness_is_current(&owner, &witness));
        session.request_stop();
        assert_eq!(session.join().await.unwrap().end, SessionEnd::Stopped);
        assert!(owner.release_joined(&session));
        assert!(!session.frame_witness_is_current(&owner, &witness));
        server.await.unwrap();
    }

    #[cfg(feature = "reviewed-direct-dial")]
    #[tokio::test]
    async fn direct_wrong_san_or_ca_zero_credential_and_no_retry() {
        use crate::session_adapter::{
            Access, EndpointReview, SessionError, SessionOwner, StartError,
        };
        for wrong_ca in [false, true] {
            let (endpoint, server) = reviewed_peer(|mut stream| async move {
                offer_strict(&mut stream).await;
                assert!(acceptor().accept(stream).await.is_err());
            })
            .await;
            let (identity, trust) = if wrong_ca {
                ("fixture.invalid", tls_fixture().0)
            } else {
                ("wrong.invalid", fixture().0.clone())
            };
            let review =
                EndpointReview::new(endpoint, identity.into(), vec![trust], Access::ViewOnly)
                    .unwrap();
            let mut owner = SessionOwner::new(2);
            let failed = owner
                .begin_attempt(2, review.confirm())
                .unwrap()
                .start_reviewed_direct(|_| async {
                    panic!("credential callback despite rejected TLS")
                })
                .await
                .err()
                .unwrap();
            assert_eq!(
                failed.error(),
                StartError::Session(SessionError::Auth(ProbeError::TlsRejected))
            );
            assert!(owner.release_failed(failed));
            server.await.unwrap();
        }
    }

    #[cfg(feature = "reviewed-direct-dial")]
    #[tokio::test]
    async fn direct_legacy_plaintext_auth_offer_rejected_without_credential() {
        use crate::session_adapter::{Access, SessionError, SessionOwner, StartError};
        let (endpoint, server) = reviewed_peer(|mut stream| async move {
            greeting(&mut stream).await;
            stream.write_all(&[2, 1, 2]).await.unwrap();
            no_application_bytes(stream).await;
        })
        .await;
        let mut owner = SessionOwner::new(1);
        let failed = owner
            .begin_attempt(1, adapter_review(endpoint, Access::Interactive).confirm())
            .unwrap()
            .start_reviewed_direct(|_| async {
                panic!("credential callback on legacy plaintext offer")
            })
            .await
            .err()
            .unwrap();
        assert_eq!(
            failed.error(),
            StartError::Session(SessionError::Auth(ProbeError::RequiredSecurityUnavailable))
        );
        assert!(owner.release_failed(failed));
        server.await.unwrap();
    }

    #[cfg(feature = "reviewed-direct-dial")]
    #[tokio::test]
    async fn direct_retired_or_expired_reservation_never_dials() {
        use crate::session_adapter::{Access, SessionError, SessionOwner, StartError};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap();
        let mut owner = SessionOwner::new(1);
        let old = owner
            .begin_attempt(1, adapter_review(endpoint, Access::ViewOnly).confirm())
            .unwrap();
        owner.cancel_current();
        let mut current = owner
            .begin_attempt(1, adapter_review(endpoint, Access::ViewOnly).confirm())
            .unwrap();
        current.shorten_direct_deadline(Duration::ZERO);
        let failed = old
            .start_reviewed_direct(|_| async { panic!("retired provider") })
            .await
            .err()
            .unwrap();
        assert_eq!(
            failed.error(),
            StartError::Session(SessionError::OwnerRetired)
        );
        assert!(!owner.release_failed(failed));
        let failed = current
            .start_reviewed_direct(|_| async { panic!("expired provider") })
            .await
            .err()
            .unwrap();
        assert_eq!(
            failed.error(),
            StartError::Session(SessionError::DirectStartDeadline)
        );
        assert!(owner.release_failed(failed));
        assert!(
            timeout(Duration::from_millis(60), listener.accept())
                .await
                .is_err()
        );
    }

    #[cfg(feature = "reviewed-direct-dial")]
    #[tokio::test]
    async fn direct_partial_greeting_absolute_deadline_closes_with_no_reply() {
        use crate::session_adapter::{Access, SessionError, SessionOwner, StartError};
        let (endpoint, server) = reviewed_peer(|mut stream| async move {
            stream.write_all(&RFB38[..1]).await.unwrap();
            no_application_bytes(stream).await;
        })
        .await;
        let mut owner = SessionOwner::new(1);
        let mut attempt = owner
            .begin_attempt(1, adapter_review(endpoint, Access::ViewOnly).confirm())
            .unwrap();
        attempt.shorten_direct_deadline(Duration::from_millis(250));
        let failed = attempt
            .start_reviewed_direct(|_| async { panic!("incomplete greeting provider") })
            .await
            .err()
            .unwrap();
        assert_eq!(
            failed.error(),
            StartError::Session(SessionError::DirectStartDeadline)
        );
        assert!(owner.release_failed(failed));
        server.await.unwrap();
    }

    #[cfg(feature = "reviewed-direct-dial")]
    #[tokio::test]
    async fn direct_cancel_waiting_greeting_never_dials_again() {
        use crate::session_adapter::{Access, SessionError, SessionOwner, StartError};
        let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel();
        let (endpoint, server) = reviewed_peer(move |stream| async move {
            accepted_tx.send(()).unwrap();
            no_application_bytes(stream).await;
        })
        .await;
        let mut owner = SessionOwner::new(1);
        let attempt = owner
            .begin_attempt(1, adapter_review(endpoint, Access::ViewOnly).confirm())
            .unwrap();
        let (failed, ()) = tokio::join!(
            attempt.start_reviewed_direct(|_| async { panic!("retired provider") }),
            async {
                accepted_rx.await.unwrap();
                owner.cancel_current();
            }
        );
        let failed = failed.err().unwrap();
        assert_eq!(
            failed.error(),
            StartError::Session(SessionError::OwnerRetired)
        );
        assert!(!owner.release_failed(failed));
        server.await.unwrap();
    }

    #[cfg(feature = "reviewed-direct-dial")]
    #[tokio::test]
    async fn direct_retirement_during_credential_callback_zero_response() {
        use crate::session_adapter::{Access, SessionError, SessionOwner, StartError, VncPassword};
        let (challenge_sent, challenge_ready) = tokio::sync::oneshot::channel();
        let (endpoint, server) = reviewed_peer(move |stream| async move {
            let mut tls = auth_peer(stream).await;
            tls.write_all(&CHALLENGE).await.unwrap();
            tls.flush().await.unwrap();
            challenge_sent.send(()).unwrap();
            no_application_bytes(tls).await;
        })
        .await;
        let mut owner = SessionOwner::new(1);
        let attempt = owner
            .begin_attempt(1, adapter_review(endpoint, Access::Interactive).confirm())
            .unwrap();
        let owner_ref = &mut owner;
        let failed = attempt
            .start_reviewed_direct(move |_| async move {
                challenge_ready.await.unwrap();
                owner_ref.advance_generation().unwrap();
                VncPassword::from_ascii_bytes(Zeroizing::new(b"fixture!".to_vec()))
            })
            .await
            .err()
            .unwrap();
        assert_eq!(
            failed.error(),
            StartError::Session(SessionError::OwnerRetired)
        );
        assert!(!owner.release_failed(failed));
        server.await.unwrap();
    }

    #[cfg(feature = "reviewed-direct-dial")]
    #[tokio::test]
    async fn direct_password_wait_uses_original_deadline_and_no_response() {
        use crate::session_adapter::{Access, SessionError, SessionOwner, StartError};
        let (challenge_sent, challenge_ready) = tokio::sync::oneshot::channel();
        let (endpoint, server) = reviewed_peer(move |stream| async move {
            let mut tls = auth_peer(stream).await;
            tls.write_all(&CHALLENGE).await.unwrap();
            tls.flush().await.unwrap();
            challenge_sent.send(()).unwrap();
            no_application_bytes(tls).await;
        })
        .await;
        let mut owner = SessionOwner::new(1);
        let mut attempt = owner
            .begin_attempt(1, adapter_review(endpoint, Access::Interactive).confirm())
            .unwrap();
        attempt.shorten_direct_deadline(Duration::from_millis(700));
        let called = std::cell::Cell::new(false);
        let failed = attempt
            .start_reviewed_direct(|_| async {
                challenge_ready.await.unwrap();
                called.set(true);
                std::future::pending().await
            })
            .await
            .err()
            .unwrap();
        assert!(called.get());
        assert_eq!(
            failed.error(),
            StartError::Session(SessionError::DirectStartDeadline)
        );
        assert!(owner.release_failed(failed));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn interactive_static_over_five_seconds_then_input_and_late_update() {
        use crate::raw_handoff::{FixtureInput, FixtureOwner, SessionEnd};
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (idle_tx, idle_rx) = tokio::sync::oneshot::channel();
        let (late_tx, late_rx) = tokio::sync::oneshot::channel();
        let (client, server) = peer(move |stream| async move {
            let mut tls = raw_init_peer(stream, 3, 2).await;
            write_update(&mut tls, &[persistent_a()]).await;
            incremental_request(&mut tls, 3, 2).await;
            ready_tx.send(()).unwrap();
            // Static desktop: no response, duplicate refresh, or EOF.
            assert!(
                timeout(Duration::from_millis(5200), tls.read_u8())
                    .await
                    .is_err()
            );
            idle_tx.send(()).unwrap();
            let mut key = [0; 8];
            tls.read_exact(&mut key).await.unwrap();
            assert_eq!(key, [4, 1, 0, 0, 0, 0, 0, 65]);
            write_update(&mut tls, &[raw_rectangle(0, 0, 1, 1, &[[31, 32, 33, 0]])]).await;
            incremental_request(&mut tls, 3, 2).await;
            late_tx.send(()).unwrap();
            no_application_bytes(tls).await;
        })
        .await;
        let mut owner = FixtureOwner::new(1);
        let mut session = fixture_session_token(&mut owner, client)
            .await
            .start_interactive_session()
            .unwrap();
        barrier(ready_rx).await;
        let frame = session.take_latest(&owner).unwrap();
        timeout(Duration::from_secs(7), idle_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(session.frame_is_current(&owner, &frame));
        assert!(session.take_latest(&owner).is_none());
        let receipt = session
            .submit_input(
                &owner,
                &frame,
                FixtureInput::Key {
                    keysym: 65,
                    down: true,
                },
            )
            .unwrap();
        assert_eq!(
            timeout(Duration::from_secs(1), receipt)
                .await
                .unwrap()
                .unwrap(),
            Ok(())
        );
        barrier(late_rx).await;
        let updated = session.take_latest(&owner).unwrap();
        assert_eq!(updated.sequence(), 2);
        assert_eq!(&updated.bgra()[..4], &[31, 32, 33, 255]);
        assert_eq!(&updated.bgra()[4..], &frame.bgra()[4..]);
        assert!(!session.frame_is_current(&owner, &frame));
        let receipt = session.shutdown().await.unwrap();
        assert_eq!(receipt.end, SessionEnd::Stopped);
        assert_eq!(
            (receipt.completed_updates, receipt.incremental_requests),
            (2, 2)
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn persistent_partial_first_byte_after_dormancy_has_absolute_deadline() {
        use crate::raw_handoff::{FixtureOwner, FrameError, SessionCleanup, SessionEnd};
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (byte_tx, byte_rx) = tokio::sync::oneshot::channel();
        let (client, server) = peer(move |stream| async move {
            let mut tls = raw_init_peer(stream, 3, 2).await;
            write_update(&mut tls, &[persistent_a()]).await;
            incremental_request(&mut tls, 3, 2).await;
            ready_tx.send(()).unwrap();
            // Longer than configured per-frame deadline before first byte.
            assert!(
                timeout(Duration::from_millis(900), tls.read_u8())
                    .await
                    .is_err()
            );
            tls.write_all(&[0]).await.unwrap();
            tls.flush().await.unwrap();
            byte_tx.send(()).unwrap();
            // Drip one header byte partway through; must NOT restart deadline.
            tokio::time::sleep(Duration::from_millis(400)).await;
            tls.write_all(&[0]).await.unwrap();
            tls.flush().await.unwrap();
            no_application_bytes(tls).await;
        })
        .await;
        let mut owner = FixtureOwner::new(1);
        let mut session = fixture_session_token(&mut owner, client)
            .await
            .start_session_with_windows(Duration::from_millis(800), Duration::from_millis(50))
            .unwrap();
        barrier(ready_rx).await;
        let frame = session.take_latest(&owner).unwrap();
        barrier(byte_rx).await;
        assert!(session.frame_is_current(&owner, &frame));
        let receipt = timeout(Duration::from_millis(1100), session.join())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(receipt.end, SessionEnd::Failed(FrameError::FrameDeadline));
        assert_eq!(
            receipt.cleanup,
            SessionCleanup::Joined {
                pixel_credit_after_close: Some(0)
            }
        );
        assert_eq!(
            (
                receipt.completed_updates,
                receipt.published_frames,
                receipt.incremental_requests
            ),
            (1, 1, 1)
        );
        assert!(!session.frame_is_current(&owner, &frame));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn persistent_dormant_stop_owner_retire_and_lease_expiry_join() {
        use crate::raw_handoff::{FixtureOwner, FrameError, SessionCleanup, SessionEnd};
        for mode in 0..3 {
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            let (idle_tx, idle_rx) = tokio::sync::oneshot::channel();
            let (client, server) = peer(move |stream| async move {
                let mut tls = raw_init_peer(stream, 3, 2).await;
                write_update(&mut tls, &[persistent_a()]).await;
                incremental_request(&mut tls, 3, 2).await;
                ready_tx.send(()).unwrap();
                assert!(
                    timeout(Duration::from_millis(450), tls.read_u8())
                        .await
                        .is_err()
                );
                idle_tx.send(()).unwrap();
                no_application_bytes(tls).await;
            })
            .await;
            let mut owner = FixtureOwner::new(1);
            let lease = if mode == 2 {
                Duration::from_millis(1200)
            } else {
                Duration::from_secs(5)
            };
            let mut session = fixture_session_token(&mut owner, client)
                .await
                .start_session_with_lease(
                    Duration::from_millis(400),
                    Duration::from_millis(50),
                    lease,
                    true,
                )
                .unwrap();
            barrier(ready_rx).await;
            let frame = session.take_latest(&owner).unwrap();
            barrier(idle_rx).await;
            assert!(session.frame_is_current(&owner, &frame));
            let expected = match mode {
                0 => {
                    session.request_stop();
                    SessionEnd::Stopped
                }
                1 => {
                    owner.advance_generation().unwrap();
                    SessionEnd::OwnerRetired
                }
                _ => SessionEnd::Failed(FrameError::SessionLeaseExpired),
            };
            let receipt = timeout(Duration::from_secs(2), session.join())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(receipt.end, expected);
            assert_eq!(
                receipt.cleanup,
                SessionCleanup::Joined {
                    pixel_credit_after_close: Some(0)
                }
            );
            assert_eq!(
                (receipt.completed_updates, receipt.incremental_requests),
                (1, 1)
            );
            assert!(!session.frame_is_current(&owner, &frame));
            assert!(session.take_latest(&owner).is_none());
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn persistent_empty_incremental_is_no_new_frame_and_no_request_pileup() {
        use crate::raw_handoff::{FixtureOwner, SessionCleanup, SessionEnd};
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (client, server) = peer(move |stream| async move {
            let mut tls = raw_init_peer(stream, 3, 2).await;
            write_update(&mut tls, &[persistent_a()]).await;
            incremental_request(&mut tls, 3, 2).await;
            write_update(&mut tls, &[]).await;
            incremental_request(&mut tls, 3, 2).await;
            ready_tx.send(()).unwrap();
            no_application_bytes(tls).await;
        })
        .await;
        let mut owner = FixtureOwner::new(1);
        let mut session = fixture_session_token(&mut owner, client)
            .await
            .start_session()
            .unwrap();
        barrier(ready_rx).await;
        let a = session.take_latest(&owner).unwrap();
        assert_eq!(a.sequence(), 1);
        assert!(session.take_latest(&owner).is_none());
        assert!(session.frame_is_current(&owner, &a));
        let receipt = session.shutdown().await.unwrap();
        assert_eq!(receipt.end, SessionEnd::Stopped);
        assert_eq!(
            receipt.cleanup,
            SessionCleanup::Joined {
                pixel_credit_after_close: Some(0)
            }
        );
        assert_eq!(
            (
                receipt.completed_updates,
                receipt.published_frames,
                receipt.incremental_requests
            ),
            (2, 1, 2)
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn persistent_owner_retirement_immediately_invalidates_latest_and_joins() {
        use crate::raw_handoff::{FixtureOwner, SessionCleanup, SessionEnd};
        for case in 0..3 {
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            let (client, server) = peer(move |stream| async move {
                let mut tls = raw_init_peer(stream, 3, 2).await;
                write_update(&mut tls, &[persistent_a()]).await;
                incremental_request(&mut tls, 3, 2).await;
                ready_tx.send(()).unwrap();
                no_application_bytes(tls).await;
            })
            .await;
            let mut owner = FixtureOwner::new(5);
            let mut session = fixture_session_token(&mut owner, client)
                .await
                .start_session()
                .unwrap();
            barrier(ready_rx).await;
            let old = session.take_latest(&owner).unwrap();
            match case {
                0 => {
                    owner.advance_generation().unwrap();
                }
                1 => {
                    owner.cancel();
                    let _fresh = owner.begin_attempt(5).unwrap();
                }
                _ => {
                    drop(owner);
                    owner = FixtureOwner::new(5);
                }
            }
            assert!(!session.frame_is_current(&owner, &old));
            assert!(session.take_latest(&owner).is_none());
            let receipt = timeout(Duration::from_secs(3), session.join())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(receipt.end, SessionEnd::OwnerRetired);
            assert_eq!(
                receipt.cleanup,
                SessionCleanup::Joined {
                    pixel_credit_after_close: Some(0)
                }
            );
            assert_eq!(receipt.published_frames, 1);
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn persistent_rejects_overlapping_first_frame_hole_without_incremental_request() {
        use crate::raw_handoff::{FixtureOwner, FrameError, SessionCleanup, SessionEnd};
        let (client, server) = peer(|stream| async move {
            let mut tls = raw_init_peer(stream, 2, 2).await;
            let top = raw_rectangle(0, 0, 2, 1, &[[1, 2, 3, 4], [5, 6, 7, 8]]);
            write_update(&mut tls, &[top.clone(), top]).await;
            no_application_bytes(tls).await;
        })
        .await;
        let mut owner = FixtureOwner::new(1);
        let mut session = fixture_session_token(&mut owner, client)
            .await
            .start_session()
            .unwrap();
        let receipt = timeout(Duration::from_secs(3), session.join())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(receipt.end, SessionEnd::Failed(FrameError::IncompleteFrame));
        assert_eq!(
            receipt.cleanup,
            SessionCleanup::Joined {
                pixel_credit_after_close: Some(0)
            }
        );
        assert_eq!(
            (
                receipt.completed_updates,
                receipt.published_frames,
                receipt.incremental_requests
            ),
            (0, 0, 0)
        );
        assert!(session.take_latest(&owner).is_none());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn persistent_invalid_or_incomplete_incremental_never_publishes_and_retires_base() {
        use crate::raw_handoff::{FixtureOwner, FrameError, SessionCleanup, SessionEnd};
        for malformed in [true, false] {
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            let (bad_tx, bad_rx) = tokio::sync::oneshot::channel();
            let (client, server) = peer(move |stream| async move {
                let mut tls = raw_init_peer(stream, 3, 2).await;
                write_update(&mut tls, &[persistent_a()]).await;
                incremental_request(&mut tls, 3, 2).await;
                ready_tx.send(()).unwrap();
                bad_rx.await.unwrap();
                tls.write_all(&[0, 0, 0, 2]).await.unwrap();
                tls.write_all(&raw_rectangle(0, 0, 1, 1, &[[31, 32, 33, 0]]))
                    .await
                    .unwrap();
                if malformed {
                    // Second rectangle extends outside the confirmed screen.
                    tls.write_all(&raw_rectangle(3, 0, 1, 1, &[[41, 42, 43, 0]]))
                        .await
                        .unwrap();
                }
                // Otherwise withhold the second rectangle until the absolute
                // per-update deadline. Partial B must never be displayed.
                tls.flush().await.unwrap();
                no_application_bytes(tls).await;
            })
            .await;
            let mut owner = FixtureOwner::new(2);
            let mut session = fixture_session_token(&mut owner, client)
                .await
                .start_session_with_windows(Duration::from_millis(800), Duration::from_millis(50))
                .unwrap();
            barrier(ready_rx).await;
            let old = session.take_latest(&owner).unwrap();
            bad_tx.send(()).unwrap();
            let receipt = timeout(Duration::from_secs(3), session.join())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                receipt.end,
                SessionEnd::Failed(if malformed {
                    FrameError::DecoderClosed
                } else {
                    FrameError::FrameDeadline
                })
            );
            assert_eq!(
                receipt.cleanup,
                SessionCleanup::Joined {
                    pixel_credit_after_close: Some(0)
                }
            );
            assert_eq!(
                (
                    receipt.completed_updates,
                    receipt.published_frames,
                    receipt.incremental_requests
                ),
                (1, 1, 1)
            );
            assert!(!session.frame_is_current(&owner, &old));
            assert!(session.take_latest(&owner).is_none());
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn persistent_unsolicited_update_in_refresh_gap_fails_closed() {
        use crate::raw_handoff::{FixtureOwner, FrameError, SessionCleanup, SessionEnd};
        let (client, server) = peer(|stream| async move {
            let mut tls = raw_init_peer(stream, 3, 2).await;
            write_update(&mut tls, &[persistent_a()]).await;
            write_update(&mut tls, &[raw_rectangle(0, 0, 1, 1, &[[31, 32, 33, 0]])]).await;
            no_application_bytes(tls).await;
        })
        .await;
        let mut owner = FixtureOwner::new(8);
        let mut session = fixture_session_token(&mut owner, client)
            .await
            .start_session()
            .unwrap();
        let receipt = timeout(Duration::from_secs(3), session.join())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            receipt.end,
            SessionEnd::Failed(FrameError::UnsolicitedUpdate)
        );
        assert_eq!(
            receipt.cleanup,
            SessionCleanup::Joined {
                pixel_credit_after_close: Some(0)
            }
        );
        assert_eq!(
            (
                receipt.completed_updates,
                receipt.published_frames,
                receipt.incremental_requests
            ),
            (1, 1, 0)
        );
        assert!(session.take_latest(&owner).is_none());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn persistent_stale_prestart_sends_no_clientinit() {
        use crate::raw_handoff::{FixtureOwner, FrameError};
        let (client, server) = peer(|stream| async move {
            let tls = raw_success_peer(stream).await;
            no_application_bytes(tls).await;
        })
        .await;
        let mut owner = FixtureOwner::new(7);
        let auth = fixture_session_token(&mut owner, client).await;
        owner.advance_generation().unwrap();
        assert!(matches!(
            auth.start_session(),
            Err(FrameError::OwnerRetired)
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn persistent_dropped_controller_releases_peer_without_claiming_join() {
        use crate::raw_handoff::FixtureOwner;
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (client, server) = peer(move |stream| async move {
            let mut tls = raw_init_peer(stream, 3, 2).await;
            write_update(&mut tls, &[persistent_a()]).await;
            incremental_request(&mut tls, 3, 2).await;
            ready_tx.send(()).unwrap();
            no_application_bytes(tls).await;
        })
        .await;
        let mut owner = FixtureOwner::new(3);
        let session = fixture_session_token(&mut owner, client)
            .await
            .start_session()
            .unwrap();
        barrier(ready_rx).await;
        drop(session);
        server.await.unwrap();
    }
}
