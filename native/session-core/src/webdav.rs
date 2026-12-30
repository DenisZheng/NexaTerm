//! 原生 WebDAV 单次传输：仅明确审阅的 HTTPS/数字回环 HTTP 请求，
//! 不自动创建目录、同步、覆盖、迁移凭据、连接代理或进行重定向。
use crate::one_shot_http::{SendError, send_once};
use base64::{Engine, engine::general_purpose::STANDARD};
use http_body_util::{BodyExt, Full};
use hyper::{
    Method, Request, StatusCode,
    body::Bytes,
    header::{self, HeaderMap, HeaderValue},
};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use std::{fmt, net::IpAddr, time::Duration};
use tokio_util::sync::CancellationToken;
use url::{Host, Url};
use zeroize::Zeroizing;

pub const MANIFEST_MAX_BYTES: usize = 512 * 1024;
pub const DATA_MAX_BYTES: usize = 64 * 1024 * 1024;
pub const SECRETS_MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_URI_BYTES: usize = 8192;
const MAX_ENDPOINT_BYTES: usize = 4096;
const MAX_SEGMENTS: usize = 64;
const MAX_SEGMENT_BYTES: usize = 255;
const MAX_CREDENTIAL_BYTES: usize = 4096;
const MAX_ETAG_BYTES: usize = 1024;
const TOTAL_TIMEOUT: Duration = Duration::from_secs(120);
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const PROPFIND_BODY: &[u8] = b"<?xml version=\"1.0\" encoding=\"utf-8\"?><d:propfind xmlns:d=\"DAV:\"><d:prop><d:resourcetype/><d:getetag/></d:prop></d:propfind>";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PrepareError {
    Endpoint,
    Path,
    Limit,
    Credential,
    Etag,
}

/// 经过验证和规范化的服务根地址；不含凭据、query 或 fragment。
#[derive(Clone, Eq, PartialEq)]
pub struct WebDavEndpoint {
    url: Url,
    depth: usize,
}
impl WebDavEndpoint {
    pub fn new(value: &str) -> Result<Self, PrepareError> {
        if value.is_empty()
            || value.len() > MAX_ENDPOINT_BYTES
            || value.trim() != value
            || value.chars().any(char::is_control)
            || value.contains(['\\', '?', '#'])
        {
            return Err(PrepareError::Endpoint);
        }
        let (scheme, rest) = value.split_once("://").ok_or(PrepareError::Endpoint)?;
        if !matches!(scheme, "http" | "https") {
            return Err(PrepareError::Endpoint);
        }
        let (authority, raw_path) = rest.split_once('/').unwrap_or((rest, ""));
        // URL crate may normalize empty/encoded userinfo and numeric host aliases.
        // Validate the original authority before trusting its canonical output.
        if authority.is_empty()
            || authority.contains(['@', '%'])
            || authority.chars().any(char::is_whitespace)
        {
            return Err(PrepareError::Endpoint);
        }
        let mut url = Url::parse(value).map_err(|_| PrepareError::Endpoint)?;
        if url.cannot_be_a_base()
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || !matches!(url.port_or_known_default(), Some(1..))
        {
            return Err(PrepareError::Endpoint);
        }
        if scheme == "http" {
            let raw_ip = if let Some(rest) = authority.strip_prefix('[') {
                let (host, _) = rest.split_once(']').ok_or(PrepareError::Endpoint)?;
                host.parse::<IpAddr>().map_err(|_| PrepareError::Endpoint)?
            } else {
                authority
                    .split(':')
                    .next()
                    .ok_or(PrepareError::Endpoint)?
                    .parse::<IpAddr>()
                    .map_err(|_| PrepareError::Endpoint)?
            };
            let parsed = match url.host() {
                Some(Host::Ipv4(ip)) => IpAddr::V4(ip),
                Some(Host::Ipv6(ip)) => IpAddr::V6(ip),
                _ => return Err(PrepareError::Endpoint),
            };
            if !raw_ip.is_loopback() || raw_ip != parsed {
                return Err(PrepareError::Endpoint);
            }
        }
        // The URL parser normalizes raw and escaped dot segments. Inspect each
        // original segment first, decode once, then reconstruct the same prefix.
        let base = raw_path.strip_suffix('/').unwrap_or(raw_path);
        let mut segments = Vec::new();
        if !base.is_empty() {
            for segment in base.split('/') {
                let mut at = 0;
                while let Some(&byte) = segment.as_bytes().get(at) {
                    if byte == b'%' {
                        let pair = segment
                            .as_bytes()
                            .get(at + 1..at + 3)
                            .ok_or(PrepareError::Path)?;
                        if !pair.iter().all(u8::is_ascii_hexdigit) {
                            return Err(PrepareError::Path);
                        }
                        at += 3;
                    } else {
                        at += 1;
                    }
                }
                let decoded = percent_decode_str(segment)
                    .decode_utf8()
                    .map_err(|_| PrepareError::Path)?;
                validate_segment(&decoded)?;
                segments.push(decoded);
                if segments.len() > MAX_SEGMENTS {
                    return Err(PrepareError::Limit);
                }
            }
        } else if !raw_path.is_empty() {
            return Err(PrepareError::Path);
        }
        let mut encoded = format!("/{}", encode_segments(segments.iter().map(|v| v.as_ref())));
        if !segments.is_empty() && raw_path.ends_with('/') {
            encoded.push('/');
        }
        url.set_path(&encoded);
        if url.as_str().len() > MAX_ENDPOINT_BYTES {
            return Err(PrepareError::Limit);
        }
        Ok(Self {
            url,
            depth: segments.len(),
        })
    }
    pub fn canonical(&self) -> &str {
        self.url.as_str()
    }
    pub fn prepare(
        &self,
        segments: &[String],
        operation: Operation,
    ) -> Result<PreparedRequest, PrepareError> {
        if segments.len().saturating_add(self.depth) > MAX_SEGMENTS {
            return Err(PrepareError::Limit);
        }
        for segment in segments {
            validate_segment(segment)?;
        }
        match &operation {
            Operation::Get { max_bytes } if *max_bytes > DATA_MAX_BYTES => {
                return Err(PrepareError::Limit);
            }
            Operation::Put { bytes, .. } if bytes.len() > DATA_MAX_BYTES => {
                return Err(PrepareError::Limit);
            }
            Operation::Mkcol | Operation::Put { .. } if segments.is_empty() => {
                return Err(PrepareError::Path);
            }
            _ => {}
        }
        let mut url = self.url.clone();
        if !segments.is_empty() {
            let path = format!(
                "{}/{}",
                url.path().trim_end_matches('/'),
                encode_segments(segments.iter().map(String::as_str))
            );
            url.set_path(&path);
        }
        if url.as_str().len() > MAX_URI_BYTES {
            return Err(PrepareError::Limit);
        }
        Ok(PreparedRequest {
            target: url,
            operation,
        })
    }
}

// Tauri 的 WebDAV 编码语义：只保留 RFC 3986 unreserved；其他字符
// （尤其 ; : @ + =）作为片段字面数据编码，避免服务端路径参数歧义。
const SEGMENT_ENCODE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');
fn encode_segments<'a>(segments: impl Iterator<Item = &'a str>) -> String {
    segments
        .map(|segment| utf8_percent_encode(segment, SEGMENT_ENCODE).to_string())
        .collect::<Vec<_>>()
        .join("/")
}
fn validate_segment(value: &str) -> Result<(), PrepareError> {
    if value.len() > MAX_SEGMENT_BYTES {
        return Err(PrepareError::Limit);
    }
    // Literal percent is allowed, but pre-encoded octets are ambiguous under
    // noncompliant multi-decode servers; never treat them as path escapes.
    if matches!(value.trim(), "" | "." | "..")
        || value.contains(['/', '\\'])
        || value.chars().any(char::is_control)
        || value
            .as_bytes()
            .windows(3)
            .any(|p| p[0] == b'%' && p[1].is_ascii_hexdigit() && p[2].is_ascii_hexdigit())
    {
        return Err(PrepareError::Path);
    }
    Ok(())
}

/// 用户显式提供本次请求的 Basic 认证；不复制、不 Debug、不持久化。
/// 使用 UTF-8 原字节，不 trim 用户名/密码；密码可为空，用户名不能为空或含冒号。
pub struct BasicCredential {
    username: Zeroizing<String>,
    password: Zeroizing<String>,
}
impl BasicCredential {
    pub fn new(username: String, password: String) -> Result<Self, PrepareError> {
        let username = Zeroizing::new(username);
        let password = Zeroizing::new(password);
        if !Self::valid_username(&username)
            || password.chars().any(char::is_control)
            || password.len() > MAX_CREDENTIAL_BYTES
        {
            return Err(PrepareError::Credential);
        }
        Ok(Self { username, password })
    }
    pub(crate) fn valid_username(username: &str) -> bool {
        !username.is_empty()
            && !username.contains(':')
            && !username.chars().any(char::is_control)
            && username.len() <= MAX_CREDENTIAL_BYTES
    }
    /// 仅用于同一已审阅会话 scope 的本次认证输入核对；不返回用户名或密码。
    pub(crate) fn matches_username(&self, username: &str) -> bool {
        self.username.as_str() == username
    }
    fn into_header(self) -> Result<HeaderValue, PrepareError> {
        let mut plain = Zeroizing::new(String::with_capacity(
            self.username.len() + self.password.len() + 1,
        ));
        plain.push_str(&self.username);
        plain.push(':');
        plain.push_str(&self.password);
        let encoded = Zeroizing::new(STANDARD.encode(plain.as_bytes()));
        let mut auth = Zeroizing::new(String::with_capacity(6 + encoded.len()));
        auth.push_str("Basic ");
        auth.push_str(&encoded);
        let mut value = HeaderValue::from_str(&auth).map_err(|_| PrepareError::Credential)?;
        value.set_sensitive(true);
        Ok(value)
    }
}

/// HTTP strong entity-tag，必须是 single quoted opaque tag；不能代入弱标签、通配符或列表。
#[derive(Clone, Eq, PartialEq)]
pub struct StrongEtag(String);
impl StrongEtag {
    pub fn parse(value: &str) -> Result<Self, PrepareError> {
        if value.len() > MAX_ETAG_BYTES
            || value.len() < 2
            || !value.starts_with('"')
            || !value.ends_with('"')
            || !value.as_bytes()[1..value.len() - 1]
                .iter()
                .all(|&b| b == b'!' || (b'#'..=b'~').contains(&b))
        {
            return Err(PrepareError::Etag);
        }
        Ok(Self(value.to_owned()))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
impl fmt::Debug for StrongEtag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("StrongEtag(<opaque>)")
    }
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EntityTag {
    Absent,
    Strong(StrongEtag),
    Weak,
    Invalid,
}
fn response_etag(headers: &HeaderMap) -> EntityTag {
    let mut tags = headers.get_all(header::ETAG).iter();
    let Some(tag) = tags.next() else {
        return EntityTag::Absent;
    };
    if tags.next().is_some() {
        return EntityTag::Invalid;
    }
    let Ok(tag) = tag.to_str() else {
        return EntityTag::Invalid;
    };
    if let Ok(strong) = StrongEtag::parse(tag) {
        EntityTag::Strong(strong)
    } else if tag
        .strip_prefix("W/")
        .is_some_and(|tag| StrongEtag::parse(tag).is_ok())
    {
        EntityTag::Weak
    } else {
        EntityTag::Invalid
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PutCondition {
    CreateOnly,
    Match(StrongEtag),
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PutType {
    OctetStream,
    Json,
}
/// 仅这些方法可审阅；形成 PUT 必须带明确 CAS 条件。
pub enum Operation {
    PropfindDepth0,
    Get {
        max_bytes: usize,
    },
    Mkcol,
    Put {
        bytes: Vec<u8>,
        condition: PutCondition,
        content_type: PutType,
    },
}
/// 精确目的端和操作快照；不可复制，正文不进入 Debug。
pub struct PreparedRequest {
    target: Url,
    operation: Operation,
}
impl PreparedRequest {
    pub fn target(&self) -> &str {
        self.target.as_str()
    }
    pub fn method(&self) -> &'static str {
        match self.operation {
            Operation::PropfindDepth0 => "PROPFIND",
            Operation::Get { .. } => "GET",
            Operation::Mkcol => "MKCOL",
            Operation::Put { .. } => "PUT",
        }
    }
}
#[derive(Clone, Copy)]
enum ReadBody {
    StatusOnly,
    Get(usize),
    Propfind,
}
impl ReadBody {
    fn limit(self, status: StatusCode) -> Option<usize> {
        match self {
            Self::Get(max) if status == StatusCode::OK => Some(max),
            Self::Propfind if matches!(status.as_u16(), 200 | 207) => Some(MANIFEST_MAX_BYTES),
            _ => None,
        }
    }
}
fn build_request(
    prepared: PreparedRequest,
    credential: Option<BasicCredential>,
) -> Result<(Request<Full<Bytes>>, ReadBody), PrepareError> {
    let mut builder = Request::builder()
        .method(
            Method::from_bytes(prepared.method().as_bytes()).map_err(|_| PrepareError::Endpoint)?,
        )
        .uri(prepared.target.as_str())
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::CONNECTION, "close")
        .header(header::ACCEPT_ENCODING, "identity");
    if let Some(credential) = credential {
        builder = builder.header(header::AUTHORIZATION, credential.into_header()?);
    }
    let (body, read) = match prepared.operation {
        Operation::PropfindDepth0 => {
            builder = builder
                .header("Depth", "0")
                .header(header::CONTENT_TYPE, "application/xml; charset=utf-8");
            (Bytes::from_static(PROPFIND_BODY), ReadBody::Propfind)
        }
        Operation::Get { max_bytes } => (Bytes::new(), ReadBody::Get(max_bytes)),
        Operation::Mkcol => (Bytes::new(), ReadBody::StatusOnly),
        Operation::Put {
            bytes,
            condition,
            content_type,
        } => {
            builder = match condition {
                PutCondition::CreateOnly => builder.header(header::IF_NONE_MATCH, "*"),
                PutCondition::Match(tag) => {
                    let mut value =
                        HeaderValue::from_str(tag.as_str()).map_err(|_| PrepareError::Etag)?;
                    value.set_sensitive(true);
                    builder.header(header::IF_MATCH, value)
                }
            };
            builder = builder.header(
                header::CONTENT_TYPE,
                match content_type {
                    PutType::OctetStream => "application/octet-stream",
                    PutType::Json => "application/json",
                },
            );
            (Bytes::from(bytes), ReadBody::StatusOnly)
        }
    };
    Ok((
        builder
            .body(Full::new(body))
            .map_err(|_| PrepareError::Endpoint)?,
        read,
    ))
}

/// 对 GET 仅 200 完整响应携带 body；PROPFIND 的 2xx 原始受限体不代表其中资源成功。
/// 非成功及状态型操作不读取错误/响应正文，不返回 Location。
pub struct WebDavResponse {
    pub status: u16,
    pub etag: EntityTag,
    body: Option<Zeroizing<Vec<u8>>>,
}
impl WebDavResponse {
    pub fn body(&self) -> Option<&[u8]> {
        self.body.as_ref().map(|body| body.as_slice())
    }
    pub fn into_body(self) -> Option<Zeroizing<Vec<u8>>> {
        self.body
    }
}
impl fmt::Debug for WebDavResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebDavResponse")
            .field("status", &self.status)
            .field("etag", &self.etag)
            .field("body_bytes", &self.body().map(<[u8]>::len))
            .finish()
    }
}
#[derive(Debug)]
pub enum Outcome {
    Response(WebDavResponse),
    CancelledBeforeDispatch,
    CancelledPotentiallySent,
    TimedOutPotentiallySent,
    TransportFailurePotentiallySent,
    TlsSetupFailed,
    InvalidRequest,
    ResponseTooLarge(u16),
    InvalidResponse(u16),
}

/// 逐次消费已审阅请求和此次认证。任何取消/断线/超时后均不重送，
/// 接受请求后可能已被远端处理，不能宣称远端未变更。
pub async fn send_reviewed(
    request: PreparedRequest,
    credential: Option<BasicCredential>,
    cancelled: &CancellationToken,
) -> Outcome {
    send_with_deadlines(request, credential, cancelled, TOTAL_TIMEOUT, IDLE_TIMEOUT).await
}
async fn send_with_deadlines(
    request: PreparedRequest,
    credential: Option<BasicCredential>,
    cancelled: &CancellationToken,
    total: Duration,
    idle: Duration,
) -> Outcome {
    if cancelled.is_cancelled() {
        return Outcome::CancelledBeforeDispatch;
    }
    let Ok((wire, read)) = build_request(request, credential) else {
        return Outcome::InvalidRequest;
    };
    if cancelled.is_cancelled() {
        return Outcome::CancelledBeforeDispatch;
    }
    tokio::select! { biased;
        _ = cancelled.cancelled() => Outcome::CancelledPotentiallySent,
        result = tokio::time::timeout(total, receive(wire, read, idle)) => result.unwrap_or(Outcome::TimedOutPotentiallySent),
    }
}
fn declared_length(headers: &HeaderMap) -> Result<Option<usize>, ()> {
    let mut values = headers.get_all(header::CONTENT_LENGTH).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(());
    }
    let length = value.to_str().map_err(|_| ())?;
    if length.is_empty() || !length.bytes().all(|b| b.is_ascii_digit()) {
        return Err(());
    }
    length.parse::<usize>().map(Some).map_err(|_| ())
}
fn identity_encoding(headers: &HeaderMap) -> bool {
    let mut values = headers.get_all(header::CONTENT_ENCODING).iter();
    let ok = values
        .next()
        .is_none_or(|v| v.to_str().is_ok_and(|s| s.eq_ignore_ascii_case("identity")));
    ok && values.next().is_none()
}
async fn receive(wire: Request<Full<Bytes>>, read: ReadBody, idle: Duration) -> Outcome {
    let response = match send_once(wire).await {
        Ok(response) => response,
        Err(SendError::TlsSetupFailed) => return Outcome::TlsSetupFailed,
        Err(SendError::InvalidRequest) => return Outcome::InvalidRequest,
        Err(SendError::Transport) => return Outcome::TransportFailurePotentiallySent,
    };
    let status = response.status();
    let code = status.as_u16();
    let etag = response_etag(response.headers());
    let Some(limit) = read.limit(status) else {
        return Outcome::Response(WebDavResponse {
            status: code,
            etag,
            body: None,
        });
    };
    if !identity_encoding(response.headers())
        || (matches!(read, ReadBody::Get(_))
            && response.headers().contains_key(header::CONTENT_RANGE))
    {
        return Outcome::InvalidResponse(code);
    }
    let Ok(declared) = declared_length(response.headers()) else {
        return Outcome::InvalidResponse(code);
    };
    // A connection-close-only response cannot distinguish a complete snapshot
    // from truncation. Require explicit Content-Length or one chunked framing.
    let mut transfers = response.headers().get_all(header::TRANSFER_ENCODING).iter();
    let transfer = transfers.next();
    if transfers.next().is_some()
        || (match declared {
            Some(_) => transfer.is_some(),
            None => !transfer
                .is_some_and(|v| v.to_str().is_ok_and(|s| s.eq_ignore_ascii_case("chunked"))),
        })
    {
        return Outcome::InvalidResponse(code);
    }
    if declared.is_some_and(|length| length > limit) {
        return Outcome::ResponseTooLarge(code);
    }
    // Response bodies may contain private snapshot data. Buffer is bounded and
    // cleared when dropped, but transport buffering/copies are not guaranteed wiped.
    let mut bytes = Zeroizing::new(Vec::new());
    if bytes
        .try_reserve_exact(declared.unwrap_or_default())
        .is_err()
    {
        return Outcome::ResponseTooLarge(code);
    }
    let mut body = response.into_body();
    loop {
        match tokio::time::timeout(idle, body.frame()).await {
            Err(_) => return Outcome::TimedOutPotentiallySent,
            Ok(Some(Err(_))) => return Outcome::TransportFailurePotentiallySent,
            Ok(None) => break,
            Ok(Some(Ok(frame))) => {
                if let Ok(data) = frame.into_data() {
                    let Some(required) = bytes
                        .len()
                        .checked_add(data.len())
                        .filter(|&len| len <= limit)
                    else {
                        return Outcome::ResponseTooLarge(code);
                    };
                    if required > bytes.capacity() {
                        // Geometric growth is bounded by the caller-reviewed cap.
                        let capacity = required
                            .max(bytes.capacity().saturating_mul(2))
                            .max(4096.min(limit))
                            .min(limit);
                        let additional = capacity - bytes.len();
                        if bytes.try_reserve_exact(additional).is_err() {
                            return Outcome::ResponseTooLarge(code);
                        }
                    }
                    bytes.extend_from_slice(&data);
                }
            }
        }
    }
    if declared.is_some_and(|length| length != bytes.len()) {
        return Outcome::InvalidResponse(code);
    }
    Outcome::Response(WebDavResponse {
        status: code,
        etag,
        body: Some(bytes),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        sync::oneshot,
    };

    fn prepare(addr: SocketAddr, path: &[&str], operation: Operation) -> PreparedRequest {
        WebDavEndpoint::new(&format!("http://{addr}/dav/"))
            .unwrap()
            .prepare(
                &path.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                operation,
            )
            .unwrap()
    }
    fn sample_auth() -> Option<BasicCredential> {
        Some(BasicCredential::new("fixture-user".into(), "fixture-password".into()).unwrap())
    }
    fn fixture_header() -> String {
        format!("basic {}", STANDARD.encode("fixture-user:fixture-password"))
    }
    fn expect_response(outcome: Outcome, status: u16) -> WebDavResponse {
        let Outcome::Response(response) = outcome else {
            panic!("expected response status {status}, got {outcome:?}");
        };
        assert_eq!(response.status, status);
        response
    }
    async fn read_request(stream: &mut TcpStream) -> (String, Vec<u8>) {
        let mut bytes = Vec::new();
        let end = loop {
            let mut buf = [0u8; 1024];
            let count = stream.read(&mut buf).await.unwrap();
            assert_ne!(count, 0);
            bytes.extend_from_slice(&buf[..count]);
            if let Some(at) = bytes.windows(4).position(|p| p == b"\r\n\r\n") {
                break at + 4;
            }
            assert!(bytes.len() < 32768);
        };
        let headers = std::str::from_utf8(&bytes[..end]).unwrap().to_owned();
        let length = headers
            .lines()
            .find_map(|line| {
                line.split_once(':')
                    .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                    .map(|(_, value)| value.trim().parse::<usize>().unwrap())
            })
            .unwrap_or(0);
        while bytes.len() < end + length {
            let mut buf = [0u8; 1024];
            let count = stream.read(&mut buf).await.unwrap();
            assert_ne!(count, 0);
            bytes.extend_from_slice(&buf[..count]);
        }
        assert_eq!(bytes.len(), end + length);
        (headers, bytes[end..].to_vec())
    }
    fn header_value<'a>(headers: &'a str, expected: &str) -> Option<&'a str> {
        headers.lines().find_map(|line| {
            line.split_once(':')
                .filter(|(name, _)| name.eq_ignore_ascii_case(expected))
                .map(|(_, value)| value.trim())
        })
    }
    async fn respond(stream: &mut TcpStream, status: &str, extras: &str, body: &[u8]) {
        stream
            .write_all(
                format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n{extras}\r\n",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        stream.write_all(body).await.unwrap();
    }

    #[test]
    fn endpoint_canonical_prefix_and_literal_segments_no_escapes() {
        for bad in [
            "ftp://dav.test/x",
            "http://dav.test/x",
            "http://localhost/x",
            "http://127.1/x",
            "http://2130706433/x",
            "http://0x7f000001/x",
            "http://[::ffff:127.0.0.1]/x",
            "https://@dav.test/x",
            "https://u:p@dav.test/x",
            "https://u%40v@dav.test/x",
            "https://dav.test/x?",
            "https://dav.test/x#",
            "https://dav.test/a/../b",
            "https://dav.test/a/%2e/b",
            "https://dav.test/a/%2E./b",
            "https://dav.test/a/%2E.%20/b",
            "https://dav.test/a/%2fb",
            "https://dav.test/a/%5cb",
            "https://dav.test/a/%252fb",
            "https://dav.test/a/%00",
            "https://dav.test/a/%ff",
            "https://dav.test/a/%x",
            "https://dav.test/a//b",
            "https://dav.test//",
            "https://dav.test:0/a",
            "https://dav.test/a\\b",
            "https://dav.test/a\n",
        ] {
            assert!(
                WebDavEndpoint::new(bad).is_err(),
                "accepted bad synthetic endpoint {bad}"
            );
        }
        assert!(WebDavEndpoint::new("http://127.0.0.1:8080/dav").is_ok());
        assert!(WebDavEndpoint::new("http://[::1]:8080/dav").is_ok());
        let endpoint =
            WebDavEndpoint::new("https://DAV.example.test:443/remote.php/%E7%94%9F%E4%BA%A7/")
                .unwrap();
        assert_eq!(
            endpoint.canonical(),
            "https://dav.example.test/remote.php/%E7%94%9F%E4%BA%A7/"
        );
        let target = endpoint
            .prepare(
                &["file #?% ready.json".into()],
                Operation::Get { max_bytes: 50 },
            )
            .unwrap();
        assert_eq!(
            target.target(),
            "https://dav.example.test/remote.php/%E7%94%9F%E4%BA%A7/file%20%23%3F%25%20ready.json"
        );
        let reserved = endpoint
            .prepare(&["a:;@+$&=,!".into()], Operation::Get { max_bytes: 1 })
            .unwrap();
        assert_eq!(
            reserved.target(),
            "https://dav.example.test/remote.php/%E7%94%9F%E4%BA%A7/a%3A%3B%40%2B%24%26%3D%2C%21"
        );
        assert_eq!(
            endpoint
                .prepare(&[], Operation::PropfindDepth0)
                .unwrap()
                .target(),
            endpoint.canonical()
        );
        for path in [
            "", ".", "..", ".. ", " .", " ", "a/b", "a\\b", "a%2F", "%2e", "%25", "a\n", "a\0",
        ] {
            assert!(
                endpoint
                    .prepare(&[path.into()], Operation::Get { max_bytes: 10 })
                    .is_err()
            );
        }
        assert!(endpoint.prepare(&[], Operation::Mkcol).is_err());
        assert!(
            endpoint
                .prepare(
                    &[],
                    Operation::Put {
                        bytes: vec![],
                        condition: PutCondition::CreateOnly,
                        content_type: PutType::Json
                    }
                )
                .is_err()
        );
        assert!(
            endpoint
                .prepare(
                    &["a".repeat(MAX_SEGMENT_BYTES + 1)],
                    Operation::Get { max_bytes: 10 }
                )
                .is_err()
        );
        assert!(
            endpoint
                .prepare(
                    &vec!["abc".into(); MAX_SEGMENTS],
                    Operation::Get { max_bytes: 10 }
                )
                .is_err()
        );
        assert!(
            endpoint
                .prepare(
                    &["x".into()],
                    Operation::Get {
                        max_bytes: DATA_MAX_BYTES + 1
                    }
                )
                .is_err()
        );
    }
    #[test]
    fn exact_strong_etag_and_sensitive_basic_headers() {
        for raw in [
            "*",
            "W/\"abc\"",
            "\"a\", \"b\"",
            "word",
            " \"space\"",
            "\"a\n\"",
            "\"a b\"",
        ] {
            assert!(StrongEtag::parse(raw).is_err());
        }
        assert_eq!(
            StrongEtag::parse("\"opaque,123\"").unwrap().as_str(),
            "\"opaque,123\""
        );
        assert!(StrongEtag::parse("\"\"").is_ok());
        let mut headers = HeaderMap::new();
        assert_eq!(response_etag(&headers), EntityTag::Absent);
        headers.insert(header::ETAG, HeaderValue::from_static("W/\"old\""));
        assert_eq!(response_etag(&headers), EntityTag::Weak);
        headers.append(header::ETAG, HeaderValue::from_static("\"another\""));
        assert_eq!(response_etag(&headers), EntityTag::Invalid);
        assert!(BasicCredential::new("bad:username".into(), "fixture".into()).is_err());
        assert!(BasicCredential::new("".into(), "fixture".into()).is_err());
        assert!(BasicCredential::new("fixture".into(), "bad\r\nheader".into()).is_err());
        assert!(BasicCredential::new("x".repeat(MAX_CREDENTIAL_BYTES + 1), "".into()).is_err());
        let key = BasicCredential::new("用户".into(), "口令".into())
            .unwrap()
            .into_header()
            .unwrap();
        assert!(key.is_sensitive());
        assert_eq!(
            key.to_str().unwrap(),
            format!("Basic {}", STANDARD.encode("用户:口令"))
        );
        assert!(!format!("{key:?}").contains("Basic"));
        assert!(
            !format!("{:?}", StrongEtag::parse("\"fixture-tag\"").unwrap()).contains("fixture-tag")
        );
    }
    #[tokio::test]
    async fn actual_depth_zero_get_mkcol_and_conditional_put_cas() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap(); let addr=listener.local_addr().unwrap();
            let server=tokio::spawn(async move {
                let mut stored = b"old".to_vec();
                for index in 0..5 {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let (headers, body) = read_request(&mut socket).await;
                    assert_eq!(header_value(&headers,"authorization").map(|v| v[..5].to_ascii_lowercase()+&v[5..]).as_deref(),Some(fixture_header().as_str()));
                    assert_eq!(header_value(&headers,"connection"), Some("close"));
                    match index {
                        0 => { assert!(headers.starts_with("PROPFIND /dav/%E7%94%9F%E4%BA%A7 HTTP/1.1\r\n")); assert_eq!(header_value(&headers,"depth"),Some("0")); assert_eq!(body,PROPFIND_BODY); respond(&mut socket,"207 Multi-Status","ETag: \"collection\"\r\n", b"<multistatus/>").await; }
                        1 => { assert!(headers.starts_with("GET /dav/manifest%20%23.json HTTP/1.1\r\n")); assert!(body.is_empty()); socket.write_all(b"HTTP/1.1 200 OK\r\nETag: \"v1\"\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n2\r\nab\r\n1\r\nc\r\n0\r\n\r\n").await.unwrap(); }
                        2 => { assert!(headers.starts_with("MKCOL /dav/new-dir HTTP/1.1\r\n")); assert!(body.is_empty()); respond(&mut socket,"201 Created","",b"").await; }
                        3 => { assert!(headers.starts_with("PUT /dav/data.enc HTTP/1.1\r\n")); assert_eq!(header_value(&headers,"if-none-match"),Some("*")); assert!(header_value(&headers,"if-match").is_none()); assert_eq!(body,b"never-overwrite"); assert_eq!(stored,b"old"); respond(&mut socket,"412 Precondition Failed","ETag: \"v1\"\r\n",b"synthetic error body").await; }
                        4 => { assert!(headers.starts_with("PUT /dav/data.enc HTTP/1.1\r\n")); assert_eq!(header_value(&headers,"if-match"),Some("\"v1\"")); assert!(header_value(&headers,"if-none-match").is_none()); assert_eq!(header_value(&headers,"content-type"),Some("application/octet-stream")); assert_eq!(stored,b"old"); stored=body; respond(&mut socket,"204 No Content","ETag: \"v2\"\r\n",b"").await; }
                        _ => unreachable!(),
                    }
                }
                assert_eq!(stored,b"new");
                assert!(tokio::time::timeout(Duration::from_millis(150),listener.accept()).await.is_err(),"unexpected extra request/retry");
            });
            let stop=CancellationToken::new();
            let response=expect_response(send_reviewed(prepare(addr,&["生产"],Operation::PropfindDepth0),sample_auth(),&stop).await,207);
            assert_eq!(response.body(),Some(b"<multistatus/>".as_slice()));
            let get=expect_response(send_reviewed(prepare(addr,&["manifest #.json"],Operation::Get {max_bytes:3}),sample_auth(),&stop).await,200);
            assert_eq!(get.body(),Some(b"abc".as_slice()));
            let EntityTag::Strong(previous) = get.etag else { panic!("missing strong tag"); };
            assert_eq!(previous.as_str(),"\"v1\"");
            assert!(expect_response(send_reviewed(prepare(addr,&["new-dir"],Operation::Mkcol),sample_auth(),&stop).await,201).body().is_none());
            let rejected=expect_response(send_reviewed(prepare(addr,&["data.enc"],Operation::Put {bytes:b"never-overwrite".to_vec(),condition:PutCondition::CreateOnly,content_type:PutType::OctetStream}),sample_auth(),&stop).await,412);
            assert!(rejected.body().is_none()); assert!(!format!("{rejected:?}").contains("synthetic error body"));
            let updated=expect_response(send_reviewed(prepare(addr,&["data.enc"],Operation::Put {bytes:b"new".to_vec(),condition:PutCondition::Match(previous),content_type:PutType::OctetStream}),sample_auth(),&stop).await,204);
            assert_eq!(updated.etag,EntityTag::Strong(StrongEtag::parse("\"v2\"").unwrap()));
            server.await.unwrap();
        }).await.unwrap();
    }
    #[tokio::test]
    async fn redirects_authentication_failures_and_missing_never_fallback() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = origin.local_addr().unwrap();
            let redirect = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let target = redirect.local_addr().unwrap();
            let server = tokio::spawn(async move {
                for (status, extras) in [
                    (
                        "307 Temporary Redirect",
                        format!("Location: http://{target}/steal\r\n"),
                    ),
                    (
                        "401 Unauthorized",
                        "WWW-Authenticate: Basic realm=\"fixture\"\r\n".into(),
                    ),
                    ("404 Not Found", String::new()),
                ] {
                    let (mut socket, _) = origin.accept().await.unwrap();
                    let (h, _) = read_request(&mut socket).await;
                    assert!(h.starts_with("GET /dav/item HTTP/1.1\r\n"));
                    assert!(header_value(&h, "authorization").is_some());
                    respond(&mut socket, status, &extras, b"synthetic body ignored").await;
                }
                assert!(
                    tokio::time::timeout(Duration::from_millis(150), origin.accept())
                        .await
                        .is_err()
                );
            });
            let stop = CancellationToken::new();
            for code in [307, 401, 404] {
                let result = expect_response(
                    send_reviewed(
                        prepare(addr, &["item"], Operation::Get { max_bytes: 0 }),
                        sample_auth(),
                        &stop,
                    )
                    .await,
                    code,
                );
                assert!(result.body().is_none());
            }
            assert!(
                tokio::time::timeout(Duration::from_millis(150), redirect.accept())
                    .await
                    .is_err(),
                "authorization could have crossed origins"
            );
            server.await.unwrap();
        })
        .await
        .unwrap();
    }
    #[tokio::test]
    async fn bounded_get_complete_framing_no_error_or_compressed_body() {
        tokio::time::timeout(Duration::from_secs(10),async {
            let listener=TcpListener::bind("127.0.0.1:0").await.unwrap();let addr=listener.local_addr().unwrap();
            let server=tokio::spawn(async move {
                let responses: &[&[u8]]=&[
                    b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n",
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n3\r\nabc\r\n3\r\ndef\r\n0\r\n\r\n",
                    b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nContent-Encoding: gzip\r\nConnection: close\r\n\r\nabc",
                    b"HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 0-2/9\r\nConnection: close\r\n\r\nabc",
                    b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nContent-Range: bytes 0-2/9\r\nConnection: close\r\n\r\nabc",
                    b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nabc",
                    b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nabc",
                    b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    b"HTTP/1.1 207 Multi-Status\r\nContent-Length: 999999\r\nConnection: close\r\n\r\n",
                ];
                for response in responses { let (mut socket,_)=listener.accept().await.unwrap(); let (h,_)=read_request(&mut socket).await; assert!(header_value(&h,"authorization").is_none()); socket.write_all(response).await.unwrap(); }
            });
            let stop=CancellationToken::new();
            async fn get(addr:SocketAddr,stop:&CancellationToken)->Outcome {send_reviewed(prepare(addr,&["item"],Operation::Get {max_bytes:4}),None,stop).await}
            assert!(matches!(get(addr,&stop).await,Outcome::ResponseTooLarge(200)));
            assert!(matches!(get(addr,&stop).await,Outcome::ResponseTooLarge(200)));
            assert!(matches!(get(addr,&stop).await,Outcome::InvalidResponse(200)));
            assert!(expect_response(get(addr,&stop).await,206).body().is_none());
            assert!(matches!(get(addr,&stop).await,Outcome::InvalidResponse(200)));
            assert!(matches!(get(addr,&stop).await,Outcome::InvalidResponse(200)));
            assert!(matches!(get(addr,&stop).await,Outcome::TransportFailurePotentiallySent | Outcome::InvalidResponse(200)));
            assert_eq!(expect_response(get(addr,&stop).await,200).body(),Some(b"".as_slice()));
            assert!(matches!(send_reviewed(prepare(addr,&["item"],Operation::PropfindDepth0),None,&stop).await,Outcome::ResponseTooLarge(207)));
            server.await.unwrap();
        }).await.unwrap();
    }
    #[tokio::test]
    async fn cancellation_before_zero_after_dispatch_unknown_and_no_retry() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let cancelled = CancellationToken::new();
            cancelled.cancel();
            let operation = || Operation::Put {
                bytes: b"fixture".to_vec(),
                condition: PutCondition::CreateOnly,
                content_type: PutType::OctetStream,
            };
            assert!(matches!(
                send_reviewed(
                    prepare(addr, &["item"], operation()),
                    sample_auth(),
                    &cancelled
                )
                .await,
                Outcome::CancelledBeforeDispatch
            ));
            assert!(
                tokio::time::timeout(Duration::from_millis(100), listener.accept())
                    .await
                    .is_err()
            );
            let (sent, received) = oneshot::channel();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let (h, b) = read_request(&mut socket).await;
                assert!(h.starts_with("PUT /dav/item HTTP/1.1\r\n"));
                assert_eq!(b, b"fixture");
                sent.send(()).unwrap();
                assert!(
                    tokio::time::timeout(Duration::from_millis(250), listener.accept())
                        .await
                        .is_err()
                );
            });
            let stop = CancellationToken::new();
            let child = stop.clone();
            let task = tokio::spawn(async move {
                send_reviewed(prepare(addr, &["item"], operation()), sample_auth(), &child).await
            });
            received.await.unwrap();
            stop.cancel();
            assert!(matches!(
                task.await.unwrap(),
                Outcome::CancelledPotentiallySent
            ));
            server.await.unwrap();
        })
        .await
        .unwrap();
    }
    #[tokio::test]
    async fn lost_mutation_reply_and_timeout_are_not_replayed() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = server.local_addr().unwrap();
            let task = tokio::spawn(async move {
                let (mut first, _) = server.accept().await.unwrap();
                let (h, b) = read_request(&mut first).await;
                assert!(h.starts_with("PUT /dav/item HTTP/1.1\r\n"));
                assert_eq!(b, b"body");
                drop(first);
                let (mut second, _) = server.accept().await.unwrap();
                let (h, _) = read_request(&mut second).await;
                assert!(h.starts_with("MKCOL /dav/dir HTTP/1.1\r\n"));
                assert!(
                    tokio::time::timeout(Duration::from_millis(250), server.accept())
                        .await
                        .is_err()
                );
            });
            let stop = CancellationToken::new();
            assert!(matches!(
                send_reviewed(
                    prepare(
                        addr,
                        &["item"],
                        Operation::Put {
                            bytes: b"body".to_vec(),
                            condition: PutCondition::CreateOnly,
                            content_type: PutType::Json
                        }
                    ),
                    None,
                    &stop
                )
                .await,
                Outcome::TransportFailurePotentiallySent
            ));
            assert!(matches!(
                send_with_deadlines(
                    prepare(addr, &["dir"], Operation::Mkcol),
                    None,
                    &stop,
                    Duration::from_millis(50),
                    Duration::from_millis(50)
                )
                .await,
                Outcome::TimedOutPotentiallySent
            ));
            task.await.unwrap();
        })
        .await
        .unwrap();
    }
    #[tokio::test]
    async fn untrusted_tls_never_receives_basic_or_application_bytes() {
        use tokio_rustls::TlsAcceptor;
        tokio::time::timeout(Duration::from_secs(10), async {
            // Fresh runtime identity, never added to OS trust.
            let config = crate::tls_fixture::self_signed_server_config();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                assert!(
                    TlsAcceptor::from(std::sync::Arc::new(config))
                        .accept(socket)
                        .await
                        .is_err(),
                    "untrusted server must not receive Basic auth or application data"
                );
            });
            let prepared = WebDavEndpoint::new(&format!("https://{addr}/dav"))
                .unwrap()
                .prepare(&["item".into()], Operation::Get { max_bytes: 10 })
                .unwrap();
            assert!(matches!(
                send_with_deadlines(
                    prepared,
                    sample_auth(),
                    &CancellationToken::new(),
                    Duration::from_secs(5),
                    Duration::from_secs(1)
                )
                .await,
                Outcome::TransportFailurePotentiallySent
            ));
            server.await.unwrap();
        })
        .await
        .unwrap();
    }
}
