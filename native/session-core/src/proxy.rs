//! One-shot, bounded HTTP CONNECT / SOCKS5 negotiation.
//! Only a validated proxy endpoint is resolved locally. No direct fallback.
use crate::ephemeral_proxy_transfer::EphemeralProxyTransfer;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use std::{
    error::Error,
    fmt,
    future::poll_fn,
    net::{IpAddr, Ipv6Addr},
    task::Poll,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpStream, lookup_host},
    time::{Instant, timeout_at},
};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

const MAX_HTTP_HEADER: usize = 8192;
const LIMIT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyError {
    InvalidEndpoint,
    InvalidCredential,
    CredentialRequired,
    ProxyUnavailable,
    Io,
    UnexpectedEof,
    Timeout,
    Cancelled,
    InvalidResponse,
    HeaderTooLarge,
    HttpRejected(u16),
    SocksRejected(u8),
    MethodRejected,
    AuthenticationRejected,
}
impl fmt::Display for ProxyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // No proxy address, response text, credential, or underlying I/O error.
        match self {
            Self::InvalidEndpoint => f.write_str("代理或目的端点格式无效。"),
            Self::InvalidCredential => f.write_str("代理凭据格式或方式无效。"),
            Self::CredentialRequired => f.write_str("此代理需要本次用户名和密码。"),
            Self::ProxyUnavailable => f.write_str("无法连接指定代理。"),
            Self::Io => f.write_str("代理协商通信未完成。"),
            Self::UnexpectedEof => f.write_str("代理在协商完成前关闭连接。"),
            Self::Timeout => f.write_str("代理协商超时。"),
            Self::Cancelled => f.write_str("代理协商已取消。"),
            Self::InvalidResponse => f.write_str("代理响应不符合支持的协议。"),
            Self::HeaderTooLarge => f.write_str("HTTP 代理响应头过大。"),
            Self::HttpRejected(code) => write!(f, "HTTP 代理拒绝 CONNECT（{code}）。"),
            Self::SocksRejected(code) => write!(f, "SOCKS5 代理拒绝 CONNECT（{code}）。"),
            Self::MethodRejected => f.write_str("代理未接受所选认证方式。"),
            Self::AuthenticationRejected => f.write_str("代理拒绝本次认证。"),
        }
    }
}
impl Error for ProxyError {}

#[derive(Clone, Eq, PartialEq)]
enum Host {
    Ip(IpAddr),
    Dns(String),
}

#[derive(Clone, Eq, PartialEq)]
pub struct ProxyEndpoint {
    host: Host,
    port: u16,
}

impl ProxyEndpoint {
    pub fn new(host: &str, port: u16) -> Result<Self, ProxyError> {
        if port == 0 || host.is_empty() || host.len() > 253 || !host.is_ascii() {
            return Err(ProxyError::InvalidEndpoint);
        }
        let ip = if let Some(bracket) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            Some(IpAddr::V6(
                bracket
                    .parse::<Ipv6Addr>()
                    .map_err(|_| ProxyError::InvalidEndpoint)?,
            ))
        } else {
            host.parse::<IpAddr>().ok()
        };
        let host = if let Some(ip) = ip {
            Host::Ip(ip)
        } else {
            // A single trailing root-dot is valid. No local IDNA conversion,
            // IPv6 zone id, URI/userinfo, whitespace, or unreviewed escapes.
            let labels = host.strip_suffix('.').unwrap_or(host);
            if labels.is_empty()
                || labels.split('.').any(|label| {
                    label.is_empty()
                        || label.len() > 63
                        || label.starts_with('-')
                        || label.ends_with('-')
                        || !label
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                })
                || labels.bytes().all(|b| b.is_ascii_digit() || b == b'.')
            {
                return Err(ProxyError::InvalidEndpoint);
            }
            Host::Dns(host.to_string())
        };
        Ok(Self { host, port })
    }

    pub(crate) fn from_address(address: &str) -> Result<Self, ProxyError> {
        if !crate::profiles::valid_address(address) {
            return Err(ProxyError::InvalidEndpoint);
        }
        let (host, port) = address
            .rsplit_once(':')
            .ok_or(ProxyError::InvalidEndpoint)?;
        Self::new(host, port.parse().map_err(|_| ProxyError::InvalidEndpoint)?)
    }

    fn authority(&self) -> String {
        match &self.host {
            Host::Ip(IpAddr::V6(ip)) => format!("[{ip}]:{}", self.port),
            Host::Ip(ip) => format!("{ip}:{}", self.port),
            Host::Dns(host) => format!("{host}:{}", self.port),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyKind {
    HttpConnect,
    Socks5,
}

/// Explicit selected method. Missing legacy JSON means NoAuth; no mode
/// negotiation or downgrade occurs on a rejected method.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyAuthMode {
    #[default]
    NoAuth,
    UserPassword,
}
impl ProxyAuthMode {
    fn is_default(value: &Self) -> bool {
        *value == Self::NoAuth
    }
}

/// Saved route deliberately has no credential field. A configured route
/// never falls back to a direct SSH socket or auto-selects authentication.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProxyRoute {
    pub kind: ProxyKind,
    pub address: String,
    #[serde(default, skip_serializing_if = "ProxyAuthMode::is_default")]
    pub auth_mode: ProxyAuthMode,
}

impl ProxyRoute {
    pub fn validate(&self) -> Result<(), ProxyError> {
        ProxyEndpoint::from_address(&self.address).map(|_| ())
    }

    pub(crate) fn validate_credential(
        &self,
        credential: Option<&ProxyCredential>,
    ) -> Result<(), ProxyError> {
        self.validate()?;
        match (self.auth_mode, credential) {
            (ProxyAuthMode::NoAuth, None) => Ok(()),
            (ProxyAuthMode::UserPassword, Some(credential)) => credential.validate_for(self.kind),
            (ProxyAuthMode::UserPassword, None) => Err(ProxyError::CredentialRequired),
            (ProxyAuthMode::NoAuth, Some(_)) => Err(ProxyError::InvalidCredential),
        }
    }

    pub(crate) async fn stream(
        &self,
        target: &str,
        credential: Option<ProxyCredential>,
        cancel: &CancellationToken,
    ) -> Result<TcpStream, ProxyError> {
        self.stream_guarded(target, credential, cancel, None).await
    }

    pub(crate) async fn stream_guarded(
        &self,
        target: &str,
        credential: Option<ProxyCredential>,
        cancel: &CancellationToken,
        transfer: Option<&EphemeralProxyTransfer>,
    ) -> Result<TcpStream, ProxyError> {
        self.validate_credential(credential.as_ref())?;
        let proxy = ProxyEndpoint::from_address(&self.address)?;
        let target = ProxyEndpoint::from_address(target)?;
        connect_with_limit(
            &proxy, &target, self.kind, credential, cancel, LIMIT, transfer,
        )
        .await
    }
}

/// For exactly one explicit proxy attempt. No Clone/Debug/serialization.
pub struct ProxyCredential {
    username: Zeroizing<String>,
    password: Zeroizing<String>,
}

impl ProxyCredential {
    pub fn new(username: String, password: String) -> Result<Self, ProxyError> {
        let username = Zeroizing::new(username);
        let password = Zeroizing::new(password);
        if !(1..=255).contains(&username.len())
            || !(1..=255).contains(&password.len())
            || username.chars().any(char::is_control)
            || password.chars().any(char::is_control)
        {
            return Err(ProxyError::InvalidCredential);
        }
        Ok(Self { username, password })
    }

    fn validate_for(&self, kind: ProxyKind) -> Result<(), ProxyError> {
        if kind == ProxyKind::HttpConnect && self.username.contains(':') {
            return Err(ProxyError::InvalidCredential);
        }
        Ok(())
    }
}

/// Connect and negotiate exactly once. The returned TCP stream starts at the
/// first tunneled byte, suitable for russh::client::connect_stream. This does
/// not perform SSH fingerprint verification; that remains the caller's job.
pub async fn connect_proxy(
    proxy: &ProxyEndpoint,
    target: &ProxyEndpoint,
    kind: ProxyKind,
    credential: Option<ProxyCredential>,
    cancel: &CancellationToken,
) -> Result<TcpStream, ProxyError> {
    connect_with_limit(proxy, target, kind, credential, cancel, LIMIT, None).await
}

async fn connect_with_limit(
    proxy: &ProxyEndpoint,
    target: &ProxyEndpoint,
    kind: ProxyKind,
    credential: Option<ProxyCredential>,
    cancel: &CancellationToken,
    limit: Duration,
    transfer: Option<&EphemeralProxyTransfer>,
) -> Result<TcpStream, ProxyError> {
    if transfer.is_some_and(|guard| !guard.current()) {
        return Err(ProxyError::Cancelled);
    }
    if let Some(credential) = credential.as_ref() {
        credential.validate_for(kind)?;
    }
    // One absolute deadline includes DNS, TCP and every negotiation read/write.
    // The proxy DNS name is the only host resolved locally, picking one
    // address explicitly rather than implicitly attempting multiple addresses.
    let deadline = Instant::now() + limit;
    let attempt = async {
        let addr = match &proxy.host {
            Host::Ip(ip) => (*ip, proxy.port).into(),
            Host::Dns(name) => lookup_host((name.as_str(), proxy.port))
                .await
                .map_err(|_| ProxyError::ProxyUnavailable)?
                .next()
                .ok_or(ProxyError::ProxyUnavailable)?,
        };
        if cancel.is_cancelled() || transfer.is_some_and(|guard| !guard.current()) {
            return Err(ProxyError::Cancelled);
        }
        let mut stream = TcpStream::connect(addr)
            .await
            .map_err(|_| ProxyError::ProxyUnavailable)?;
        match kind {
            ProxyKind::HttpConnect => {
                http_connect(&mut stream, target, credential, cancel, transfer).await?
            }
            ProxyKind::Socks5 => {
                socks_connect(&mut stream, target, credential, cancel, transfer).await?
            }
        }
        if cancel.is_cancelled() || transfer.is_some_and(|guard| !guard.current()) {
            return Err(ProxyError::Cancelled);
        }
        if Instant::now() >= deadline {
            return Err(ProxyError::Timeout);
        }
        Ok(stream)
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(ProxyError::Cancelled),
        result = timeout_at(deadline, attempt) => result.map_err(|_| ProxyError::Timeout)?,
    }
}

async fn write(
    stream: &mut TcpStream,
    bytes: &[u8],
    cancel: &CancellationToken,
) -> Result<(), ProxyError> {
    // Explicit sensitive-write admission in addition to the overall select.
    // Cancellation after bytes are accepted by the socket cannot retract them.
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(ProxyError::Cancelled),
        result = stream.write_all(bytes) => result.map_err(|_| ProxyError::Io),
    }
}
async fn write_credential(
    stream: &mut TcpStream,
    bytes: &[u8],
    cancel: &CancellationToken,
    transfer: Option<&EphemeralProxyTransfer>,
) -> Result<(), ProxyError> {
    let Some(guard) = transfer else {
        return write(stream, bytes, cancel).await;
    };
    let mut remaining = bytes;
    while !remaining.is_empty() {
        let written = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ProxyError::Cancelled),
            result = poll_fn(|cx| {
                if !guard.admit_proxy_write() {
                    return Poll::Ready(Err(ProxyError::Cancelled));
                }
                match Pin::new(&mut *stream).poll_write(cx, remaining) {
                    Poll::Ready(Ok(0)) => Poll::Ready(Err(ProxyError::Io)),
                    Poll::Ready(Ok(n)) => Poll::Ready(Ok(n)),
                    Poll::Ready(Err(_)) => Poll::Ready(Err(ProxyError::Io)),
                    Poll::Pending => Poll::Pending,
                }
            }) => result?,
        };
        remaining = &remaining[written..];
    }
    Ok(())
}

async fn read(stream: &mut TcpStream, bytes: &mut [u8]) -> Result<(), ProxyError> {
    stream.read_exact(bytes).await.map(|_| ()).map_err(|error| {
        if error.kind() == std::io::ErrorKind::UnexpectedEof {
            ProxyError::UnexpectedEof
        } else {
            ProxyError::Io
        }
    })
}

async fn http_connect(
    stream: &mut TcpStream,
    target: &ProxyEndpoint,
    cred: Option<ProxyCredential>,
    cancel: &CancellationToken,
    transfer: Option<&EphemeralProxyTransfer>,
) -> Result<(), ProxyError> {
    let authority = target.authority();
    // Capacity is computed before writing any secret: Vec reallocation would
    // free an old backing buffer without zeroizing it.
    let mut request = Zeroizing::new(Vec::with_capacity(2048));
    request.extend_from_slice(
        format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n").as_bytes(),
    );
    let credential_bearing = cred.is_some();
    if let Some(cred) = cred {
        if transfer.is_some_and(|guard| !guard.current()) {
            return Err(ProxyError::Cancelled);
        }
        let length = cred.username.len() + 1 + cred.password.len();
        let mut raw = Zeroizing::new(Vec::with_capacity(length));
        raw.extend_from_slice(cred.username.as_bytes());
        raw.push(b':');
        raw.extend_from_slice(cred.password.as_bytes());
        let encoded = base64::encoded_len(raw.len(), true).ok_or(ProxyError::InvalidCredential)?;
        let mut token = Zeroizing::new(vec![0; encoded]);
        let n = STANDARD
            .encode_slice(&raw, &mut token)
            .map_err(|_| ProxyError::InvalidCredential)?;
        request.extend_from_slice(b"Proxy-Authorization: Basic ");
        request.extend_from_slice(&token[..n]);
        request.extend_from_slice(b"\r\n");
    }
    request.extend_from_slice(b"\r\n");
    if credential_bearing {
        write_credential(stream, &request, cancel, transfer).await?;
    } else {
        write(stream, &request, cancel).await?;
    }
    drop(request);
    // Byte-at-a-time reads deliberately do not overread bytes from a server
    // greeting coalesced after the header; bounded to 8 KiB inclusive.
    let mut header = Zeroizing::new(Vec::with_capacity(MAX_HTTP_HEADER));
    while header.len() < MAX_HTTP_HEADER {
        let mut byte = [0];
        read(stream, &mut byte).await?;
        header.push(byte[0]);
        if header.ends_with(b"\r\n\r\n") {
            let code = http_status(&header)?;
            return if (200..300).contains(&code) {
                Ok(())
            } else {
                Err(ProxyError::HttpRejected(code))
            };
        }
    }
    Err(ProxyError::HeaderTooLarge)
}

fn valid_field_name(name: &[u8]) -> bool {
    !name.is_empty()
        && name
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^`_|~".contains(b))
}

fn http_status(header: &[u8]) -> Result<u16, ProxyError> {
    // The first complete response only: reject interim, redirect, challenge,
    // invalid status/line framing or obs-fold rather than guessing.
    if !header.ends_with(b"\r\n\r\n") {
        return Err(ProxyError::InvalidResponse);
    }
    let mut lines = header[..header.len() - 2].split(|&b| b == b'\n').peekable();
    let status = lines
        .next()
        .and_then(|l| l.strip_suffix(b"\r"))
        .ok_or(ProxyError::InvalidResponse)?;
    let rest = status
        .strip_prefix(b"HTTP/1.1 ")
        .or_else(|| status.strip_prefix(b"HTTP/1.0 "))
        .ok_or(ProxyError::InvalidResponse)?;
    if rest.len() < 4
        || !rest[..3].iter().all(u8::is_ascii_digit)
        || rest[3] != b' '
        || rest[4..].iter().any(|&b| b < 32 && b != b'\t' || b == 127)
    {
        return Err(ProxyError::InvalidResponse);
    }
    while let Some(line) = lines.next() {
        if line.is_empty() {
            if lines.peek().is_none() {
                break;
            }
            return Err(ProxyError::InvalidResponse);
        }
        let line = line
            .strip_suffix(b"\r")
            .ok_or(ProxyError::InvalidResponse)?;
        let i = line
            .iter()
            .position(|&b| b == b':')
            .ok_or(ProxyError::InvalidResponse)?;
        if !valid_field_name(&line[..i])
            || line[i + 1..]
                .iter()
                .any(|&b| b < 32 && b != b'\t' || b == 127)
        {
            return Err(ProxyError::InvalidResponse);
        }
    }
    let code = u16::from(rest[0] - b'0') * 100
        + u16::from(rest[1] - b'0') * 10
        + u16::from(rest[2] - b'0');
    if (100..=599).contains(&code) {
        Ok(code)
    } else {
        Err(ProxyError::InvalidResponse)
    }
}

async fn socks_connect(
    stream: &mut TcpStream,
    target: &ProxyEndpoint,
    cred: Option<ProxyCredential>,
    cancel: &CancellationToken,
    transfer: Option<&EphemeralProxyTransfer>,
) -> Result<(), ProxyError> {
    let method = if cred.is_some() { 2 } else { 0 };
    // Offer exactly one method, no implicit downgrade/upgrade.
    write(stream, &[5, 1, method], cancel).await?;
    let mut reply = [0; 2];
    read(stream, &mut reply).await?;
    if reply[0] != 5 {
        return Err(ProxyError::InvalidResponse);
    }
    if reply[1] != method {
        return Err(ProxyError::MethodRejected);
    }
    if let Some(cred) = cred {
        if transfer.is_some_and(|guard| !guard.current()) {
            return Err(ProxyError::Cancelled);
        }
        let len = 3 + cred.username.len() + cred.password.len();
        let mut auth = Zeroizing::new(Vec::with_capacity(len));
        auth.push(1);
        auth.push(cred.username.len() as u8);
        auth.extend_from_slice(cred.username.as_bytes());
        auth.push(cred.password.len() as u8);
        auth.extend_from_slice(cred.password.as_bytes());
        write_credential(stream, &auth, cancel, transfer).await?;
        drop(auth);
        read(stream, &mut reply).await?;
        if reply[0] != 1 {
            return Err(ProxyError::InvalidResponse);
        }
        if reply[1] != 0 {
            return Err(ProxyError::AuthenticationRejected);
        }
    }

    let mut request = vec![5, 1, 0];
    match &target.host {
        Host::Ip(IpAddr::V4(ip)) => {
            request.push(1);
            request.extend_from_slice(&ip.octets());
        }
        Host::Ip(IpAddr::V6(ip)) => {
            request.push(4);
            request.extend_from_slice(&ip.octets());
        }
        Host::Dns(host) => {
            request.push(3);
            request.push(host.len() as u8);
            request.extend_from_slice(host.as_bytes());
        }
    }
    request.extend_from_slice(&target.port.to_be_bytes());
    write(stream, &request, cancel).await?;
    let mut response = [0; 4];
    read(stream, &mut response).await?;
    if response[0] != 5 || response[2] != 0 {
        return Err(ProxyError::InvalidResponse);
    }
    if response[1] != 0 {
        return Err(if (1..=8).contains(&response[1]) {
            ProxyError::SocksRejected(response[1])
        } else {
            ProxyError::InvalidResponse
        });
    }
    let len = match response[3] {
        1 => 4,
        4 => 16,
        3 => {
            let mut len = [0];
            read(stream, &mut len).await?;
            if len[0] == 0 {
                return Err(ProxyError::InvalidResponse);
            }
            usize::from(len[0])
        }
        _ => return Err(ProxyError::InvalidResponse),
    };
    // BND.ADDR/BND.PORT are never used to select another destination.
    // Consume precisely their declared length, leaving all greeting bytes.
    let mut bound = [0; 257];
    read(stream, &mut bound[..len + 2]).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{net::TcpListener, time::timeout};

    fn endpoint(host: &str, port: u16) -> ProxyEndpoint {
        ProxyEndpoint::new(host, port).unwrap()
    }

    async fn listen() -> (TcpListener, ProxyEndpoint) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = endpoint("127.0.0.1", listener.local_addr().unwrap().port());
        (listener, proxy)
    }

    async fn header(stream: &mut TcpStream) -> Vec<u8> {
        let mut header = Vec::new();
        while header.len() < MAX_HTTP_HEADER {
            let mut byte = [0];
            stream.read_exact(&mut byte).await.unwrap();
            header.push(byte[0]);
            if header.ends_with(b"\r\n\r\n") {
                return header;
            }
        }
        panic!("fixture request exceeds limit")
    }
    async fn expect(stream: &mut TcpStream, bytes: &[u8]) {
        let mut actual = vec![0; bytes.len()];
        stream.read_exact(&mut actual).await.unwrap();
        assert_eq!(actual, bytes);
    }
    async fn closed(stream: &mut TcpStream) {
        let result = timeout(Duration::from_secs(2), stream.read(&mut [0u8; 1]))
            .await
            .unwrap();
        // Windows may report connection reset when the client closes with
        // unread refused response bytes.
        assert!(matches!(result, Ok(0)) || result.is_err());
    }
    async fn join(task: tokio::task::JoinHandle<()>) {
        timeout(Duration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    fn endpoints_reject_injection_ambiguous_or_oversized_inputs() {
        for bad in [
            "",
            " ",
            "ssh://example.org",
            "user@example.org",
            "foo:22",
            "example.org\r\nProxy: hi",
            "example\0org",
            "a_b",
            "-foo",
            "foo-",
            "a..b",
            ".",
            "127.0.0.999",
            "12345",
            "[127.0.0.1]",
            "[::1",
            "::1%eth0",
            "☃.invalid",
        ] {
            assert!(ProxyEndpoint::new(bad, 22).is_err());
        }
        assert!(ProxyEndpoint::new(&"a".repeat(64), 22).is_err());
        assert!(
            ProxyEndpoint::new(
                &format!(
                    "{}.{}.{}.{}",
                    "a".repeat(63),
                    "b".repeat(63),
                    "c".repeat(63),
                    "d".repeat(63)
                ),
                22
            )
            .is_err()
        );
        assert!(ProxyEndpoint::new("valid.invalid", 0).is_err());
        assert_eq!(
            endpoint("[2001:db8::1]", 22).authority(),
            "[2001:db8::1]:22"
        );
        assert_eq!(endpoint("dns.example.", 22).authority(), "dns.example.:22");
        assert!(ProxyCredential::new("x\r\ny".into(), "p".into()).is_err());
        assert!(ProxyCredential::new("x".into(), "p".repeat(256)).is_err());
    }

    #[tokio::test]
    async fn guarded_http_stale_witness_never_dials_or_builds_credential_request() {
        use crate::ephemeral_proxy_transfer::TransferPhase;
        let (listener, proxy) = listen().await;
        let guard = EphemeralProxyTransfer::new(|| false);
        let receipt = guard.receipt();
        assert_eq!(
            connect_with_limit(
                &proxy,
                &endpoint("target.invalid", 22),
                ProxyKind::HttpConnect,
                Some(ProxyCredential::new("fixture".into(), "synthetic".into()).unwrap()),
                &CancellationToken::new(),
                LIMIT,
                Some(&guard),
            )
            .await
            .unwrap_err(),
            ProxyError::Cancelled
        );
        assert!(
            timeout(Duration::from_millis(60), listener.accept())
                .await
                .is_err()
        );
        assert_eq!(receipt.snapshot().phase, TransferPhase::NotDispatched);
        assert!(receipt.snapshot().revoked);
    }

    #[tokio::test]
    async fn guarded_socks_epoch_aba_after_method_negotiation_never_sends_auth() {
        use crate::ephemeral_proxy_transfer::TransferPhase;
        use std::sync::{
            Arc,
            atomic::{AtomicU64, Ordering},
        };
        // The epoch stand-in is monotonic like GPUI's opaque witness.
        // This exercises actual SOCKS negotiation, not a mock writer.
        for changes in [1, 2, 3] {
            let (listener, proxy) = listen().await;
            let epoch = Arc::new(AtomicU64::new(1));
            let actor_epoch = epoch.clone();
            let guard = EphemeralProxyTransfer::new(move || epoch.load(Ordering::Acquire) == 1);
            let receipt = guard.receipt();
            let task = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                expect(&mut stream, &[5, 1, 2]).await;
                // Revoke before sending method acceptance. Multiple
                // revisions represent distinct invalidations including ABA.
                actor_epoch.fetch_add(changes, Ordering::AcqRel);
                stream.write_all(&[5, 2]).await.unwrap();
                closed(&mut stream).await;
            });
            assert_eq!(
                connect_with_limit(
                    &proxy,
                    &endpoint("target.invalid", 22),
                    ProxyKind::Socks5,
                    Some(ProxyCredential::new("fixture".into(), "synthetic".into()).unwrap()),
                    &CancellationToken::new(),
                    LIMIT,
                    Some(&guard),
                )
                .await
                .unwrap_err(),
                ProxyError::Cancelled
            );
            join(task).await;
            assert_eq!(receipt.snapshot().phase, TransferPhase::NotDispatched);
            assert!(receipt.snapshot().revoked);
        }
    }

    #[tokio::test]
    async fn http_split_complete_header_and_coalesced_greeting_bidirectional() {
        let (listener, proxy) = listen().await;
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            assert_eq!(
                header(&mut stream).await,
                b"CONNECT [2001:db8::bb]:22 HTTP/1.1\r\nHost: [2001:db8::bb]:22\r\n\r\n"
            );
            for fragment in [
                b"HTTP/1.1 ".as_slice(),
                b"200",
                b" Connection",
                b" established\r",
                b"\nX-Test: ok\r\n\r",
                b"\nSSH-2.0-fixture\r\n",
            ] {
                stream.write_all(fragment).await.unwrap();
                tokio::task::yield_now().await;
            }
            expect(&mut stream, b"\x00\xffpayload").await;
            stream.write_all(b"echo").await.unwrap();
        });
        let mut stream = connect_proxy(
            &proxy,
            &endpoint("2001:db8::bb", 22),
            ProxyKind::HttpConnect,
            None,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        expect(&mut stream, b"SSH-2.0-fixture\r\n").await;
        stream.write_all(b"\x00\xffpayload").await.unwrap();
        expect(&mut stream, b"echo").await;
        join(task).await;
    }

    #[tokio::test]
    async fn http_basic_explicit_only_and_challenge_does_not_retry() {
        let (listener, proxy) = listen().await;
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            assert_eq!(header(&mut stream).await,format!("CONNECT server.invalid:22 HTTP/1.1\r\nHost: server.invalid:22\r\nProxy-Authorization: Basic {}\r\n\r\n",STANDARD.encode(b"test-user:synthetic pass")).as_bytes());
            stream.write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic\r\n\r\n").await.unwrap();
            closed(&mut stream).await;
            assert!(
                timeout(Duration::from_millis(100), listener.accept())
                    .await
                    .is_err()
            );
        });
        let err = connect_proxy(
            &proxy,
            &endpoint("server.invalid", 22),
            ProxyKind::HttpConnect,
            Some(ProxyCredential::new("test-user".into(), "synthetic pass".into()).unwrap()),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert_eq!(err, ProxyError::HttpRejected(407));
        join(task).await;

        let (listener, proxy) = listen().await;
        let error = connect_proxy(
            &proxy,
            &endpoint("target.invalid", 22),
            ProxyKind::HttpConnect,
            Some(ProxyCredential::new("bad:user".into(), "test".into()).unwrap()),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert_eq!(error, ProxyError::InvalidCredential);
        assert!(
            timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn http_basic_success_with_coalesced_payload_and_no_credentials_in_tunnel() {
        let (listener, proxy) = listen().await;
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            assert_eq!(header(&mut stream).await,format!("CONNECT target.invalid:22 HTTP/1.1\r\nHost: target.invalid:22\r\nProxy-Authorization: Basic {}\r\n\r\n",STANDARD.encode(b"test:synthetic")).as_bytes());
            stream
                .write_all(b"HTTP/1.0 200 OK\r\n\r\nSSH")
                .await
                .unwrap();
            expect(&mut stream, b"payload").await;
        });
        let mut stream = connect_proxy(
            &proxy,
            &endpoint("target.invalid", 22),
            ProxyKind::HttpConnect,
            Some(ProxyCredential::new("test".into(), "synthetic".into()).unwrap()),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        expect(&mut stream, b"SSH").await;
        stream.write_all(b"payload").await.unwrap();
        join(task).await;
    }

    async fn http_response(response: Vec<u8>, expected: ProxyError) {
        let (listener, proxy) = listen().await;
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            assert_eq!(
                header(&mut stream).await,
                b"CONNECT target.invalid:22 HTTP/1.1\r\nHost: target.invalid:22\r\n\r\n"
            );
            let _ = stream.write_all(&response).await;
            stream.shutdown().await.unwrap();
        });
        assert_eq!(
            connect_proxy(
                &proxy,
                &endpoint("target.invalid", 22),
                ProxyKind::HttpConnect,
                None,
                &CancellationToken::new()
            )
            .await
            .unwrap_err(),
            expected
        );
        join(task).await;
    }

    #[tokio::test]
    async fn http_status_rejections_invalid_framing_eof_header_limit() {
        for (response, error) in [
            (
                b"HTTP/1.1 302 Redirect\r\nLocation: http://other.invalid\r\n\r\n".as_slice(),
                ProxyError::HttpRejected(302),
            ),
            (
                b"HTTP/1.1 407 Credentials required\r\n\r\n",
                ProxyError::HttpRejected(407),
            ),
            (
                b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\n\r\n",
                ProxyError::HttpRejected(100),
            ),
            (b"HTTP/1.1 2000 Wrong\r\n\r\n", ProxyError::InvalidResponse),
            (b"HTTP/1.1 999 Wrong\r\n\r\n", ProxyError::InvalidResponse),
            (b"HTTP/1.1 2xx Wrong\r\n\r\n", ProxyError::InvalidResponse),
            (b"HTTP/2 200 OK\r\n\r\n", ProxyError::InvalidResponse),
            (
                b"HTTP/1.1 200 OK\r\nBad Header: x\r\n\r\n",
                ProxyError::InvalidResponse,
            ),
            (
                b"HTTP/1.1 200 OK\r\n\nX: x\r\n\r\n",
                ProxyError::InvalidResponse,
            ),
            (
                b"HTTP/1.1 200 OK\r\n X: folded\r\n\r\n",
                ProxyError::InvalidResponse,
            ),
            (
                b"HTTP/1.1 200 OK\r\nX: incomplete",
                ProxyError::UnexpectedEof,
            ),
            (b"HTTP/1.1 200 OK\n\n", ProxyError::UnexpectedEof),
        ] {
            http_response(response.to_vec(), error).await;
        }
        let mut large = b"HTTP/1.1 200 OK\r\nX: ".to_vec();
        large.resize(MAX_HTTP_HEADER, b'x');
        large.extend_from_slice(b"\r\n\r\n");
        http_response(large, ProxyError::HeaderTooLarge).await;
    }

    #[tokio::test]
    async fn http_exact_header_limit_and_299_status() {
        let (listener, proxy) = listen().await;
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            header(&mut stream).await;
            let mut response = b"HTTP/1.1 299 OK\r\nX: ".to_vec();
            response.resize(MAX_HTTP_HEADER - 4, b'x');
            response.extend_from_slice(b"\r\n\r\nSSH");
            stream.write_all(&response).await.unwrap();
        });
        let mut stream = connect_proxy(
            &proxy,
            &endpoint("target.invalid", 22),
            ProxyKind::HttpConnect,
            None,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        expect(&mut stream, b"SSH").await;
        join(task).await;
    }

    #[tokio::test]
    async fn socks5_no_auth_ipv4_ipv6_and_domain_remote_parse_preserve_greeting() {
        for (target, addr, reply) in [
            (
                "192.0.2.3",
                vec![1, 192, 0, 2, 3],
                vec![1, 0, 0, 0, 0, 0, 0],
            ),
            (
                "2001:db8::44",
                vec![
                    4, 0x20, 1, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x44,
                ],
                vec![4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            ),
            (
                "not-resolved.invalid",
                {
                    let host = b"not-resolved.invalid";
                    let mut addr = vec![3, host.len() as u8];
                    addr.extend_from_slice(host);
                    addr
                },
                vec![3, 3, b'f', b'o', b'o', 0, 0],
            ),
        ] {
            let (listener, proxy) = listen().await;
            let task = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                expect(&mut stream, &[5, 1, 0]).await;
                stream.write_all(&[5]).await.unwrap();
                tokio::task::yield_now().await;
                stream.write_all(&[0]).await.unwrap();
                let mut request = vec![5, 1, 0];
                request.extend_from_slice(&addr);
                request.extend_from_slice(&22u16.to_be_bytes());
                expect(&mut stream, &request).await;
                let mut response = vec![5, 0, 0];
                response.extend_from_slice(&reply);
                response.extend_from_slice(b"SSH-2.0-fixture\r\n");
                stream.write_all(&response).await.unwrap();
                expect(&mut stream, b"\x00\xff").await;
                stream.write_all(b"ok").await.unwrap();
            });
            let mut stream = connect_proxy(
                &proxy,
                &endpoint(target, 22),
                ProxyKind::Socks5,
                None,
                &CancellationToken::new(),
            )
            .await
            .unwrap();
            expect(&mut stream, b"SSH-2.0-fixture\r\n").await;
            stream.write_all(b"\x00\xff").await.unwrap();
            expect(&mut stream, b"ok").await;
            join(task).await;
        }
    }

    #[tokio::test]
    async fn socks5_explicit_auth_no_downgrade_or_unrequested_auth() {
        for (cred, reply_code) in [(true, 0), (false, 2), (true, 0xff)] {
            let (listener, proxy) = listen().await;
            let task = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                expect(&mut stream, &[5, 1, if cred { 2 } else { 0 }]).await;
                stream.write_all(&[5, reply_code]).await.unwrap();
                closed(&mut stream).await;
                assert!(
                    timeout(Duration::from_millis(60), listener.accept())
                        .await
                        .is_err()
                );
            });
            let cred =
                cred.then(|| ProxyCredential::new("test".into(), "synthetic".into()).unwrap());
            assert_eq!(
                connect_proxy(
                    &proxy,
                    &endpoint("target.invalid", 22),
                    ProxyKind::Socks5,
                    cred,
                    &CancellationToken::new()
                )
                .await
                .unwrap_err(),
                ProxyError::MethodRejected
            );
            join(task).await;
        }

        for (status, expected) in [(1, Some(ProxyError::AuthenticationRejected)), (0, None)] {
            let (listener, proxy) = listen().await;
            let task = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                expect(&mut stream, &[5, 1, 2]).await;
                stream.write_all(&[5, 2]).await.unwrap();
                expect(&mut stream, b"\x01\x04test\x09synthetic").await;
                stream.write_all(&[1, status]).await.unwrap();
                if status != 0 {
                    closed(&mut stream).await;
                    return;
                }
                expect(&mut stream, &[5, 1, 0, 1, 192, 0, 2, 3, 0, 22]).await;
                stream
                    .write_all(b"\x05\x00\x00\x01\x00\x00\x00\x00\x00\x00SSH")
                    .await
                    .unwrap();
            });
            let result = connect_proxy(
                &proxy,
                &endpoint("192.0.2.3", 22),
                ProxyKind::Socks5,
                Some(ProxyCredential::new("test".into(), "synthetic".into()).unwrap()),
                &CancellationToken::new(),
            )
            .await;
            if let Some(error) = expected {
                assert_eq!(result.unwrap_err(), error);
            } else {
                expect(&mut result.unwrap(), b"SSH").await;
            }
            join(task).await;
        }
    }

    #[tokio::test]
    async fn socks5_cancel_before_auth_and_invalid_method_reply_do_not_write_secret() {
        for cancel_before_reply in [true, false] {
            let (listener, proxy) = listen().await;
            let cancel = CancellationToken::new();
            let server_cancel = cancel.clone();
            let task = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                expect(&mut stream, &[5, 1, 2]).await;
                if cancel_before_reply {
                    server_cancel.cancel();
                }
                let reply = if cancel_before_reply { [5, 2] } else { [4, 2] };
                let _ = stream.write_all(&reply).await;
                closed(&mut stream).await;
            });
            let result = connect_proxy(
                &proxy,
                &endpoint("target.invalid", 22),
                ProxyKind::Socks5,
                Some(ProxyCredential::new("test".into(), "synthetic".into()).unwrap()),
                &cancel,
            )
            .await;
            assert_eq!(
                result.unwrap_err(),
                if cancel_before_reply {
                    ProxyError::Cancelled
                } else {
                    ProxyError::InvalidResponse
                }
            );
            join(task).await;
        }
    }

    #[tokio::test]
    async fn socks5_connect_error_shapes_and_eof() {
        for (reply, error) in [
            (&[4, 0, 0, 1][..], ProxyError::InvalidResponse),
            (&[5, 0, 1, 1], ProxyError::InvalidResponse),
            (&[5, 5, 0, 1], ProxyError::SocksRejected(5)),
            (&[5, 9, 0, 1], ProxyError::InvalidResponse),
            (&[5, 0, 0, 9], ProxyError::InvalidResponse),
            (&[5, 0, 0, 3, 0], ProxyError::InvalidResponse),
            (&[5, 0, 0, 4, 1, 2], ProxyError::UnexpectedEof),
        ] {
            let (listener, proxy) = listen().await;
            let task = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                expect(&mut stream, &[5, 1, 0]).await;
                stream.write_all(&[5, 0]).await.unwrap();
                expect(&mut stream, &[5, 1, 0, 1, 192, 0, 2, 3, 0, 22]).await;
                stream.write_all(reply).await.unwrap();
            });
            assert_eq!(
                connect_proxy(
                    &proxy,
                    &endpoint("192.0.2.3", 22),
                    ProxyKind::Socks5,
                    None,
                    &CancellationToken::new()
                )
                .await
                .unwrap_err(),
                error
            );
            join(task).await;
        }
    }

    #[tokio::test]
    async fn cancellation_and_absolute_deadline_no_retry() {
        let (listener, proxy) = listen().await;
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert_eq!(
            connect_proxy(
                &proxy,
                &endpoint("target.invalid", 22),
                ProxyKind::HttpConnect,
                None,
                &cancel
            )
            .await
            .unwrap_err(),
            ProxyError::Cancelled
        );
        assert!(
            timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err()
        );

        let (listener, proxy) = listen().await;
        let cancel = CancellationToken::new();
        let server_cancel = cancel.clone();
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            header(&mut stream).await;
            server_cancel.cancel();
            closed(&mut stream).await;
            assert!(
                timeout(Duration::from_millis(50), listener.accept())
                    .await
                    .is_err()
            );
        });
        assert_eq!(
            connect_proxy(
                &proxy,
                &endpoint("target.invalid", 22),
                ProxyKind::HttpConnect,
                None,
                &cancel
            )
            .await
            .unwrap_err(),
            ProxyError::Cancelled
        );
        join(task).await;

        let (listener, proxy) = listen().await;
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            header(&mut stream).await;
            for byte in b"HTTP/1.1 200 OK\r\n\r\n" {
                if stream.write_all(&[*byte]).await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(
                timeout(Duration::from_millis(50), listener.accept())
                    .await
                    .is_err()
            );
        });
        assert_eq!(
            connect_with_limit(
                &proxy,
                &endpoint("target.invalid", 22),
                ProxyKind::HttpConnect,
                None,
                &CancellationToken::new(),
                Duration::from_millis(120),
                None,
            )
            .await
            .unwrap_err(),
            ProxyError::Timeout
        );
        join(task).await;
    }
}
