//! One reviewed AI HTTP request. Reuse the locked Hyper/Rustls client; no
//! redirects, auto-retries, system proxies, response-body errors, tool calls
//! or automatic terminal input. All real provider requests are caller-owned.
use crate::ai_protocol::{ANTHROPIC_VERSION, AiError, ApiFormat, PreparedRequest, SseDecoder};
use http_body_util::{BodyExt, Full};
use hyper::{
    Request,
    body::Bytes,
    header::{self, HeaderValue},
};
use hyper_rustls::HttpsConnectorBuilder;
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

const TOTAL_TIMEOUT: Duration = Duration::from_secs(120);
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_KEY: usize = 4096;

/// Explicit per-request input, never cloned/revealed/debugged by this API.
/// HeaderValue internally copies bytes for HTTP transport; mark it sensitive,
/// do not log requests, use exactly once and drop on request retirement.
pub struct ApiKey(Zeroizing<String>);
impl ApiKey {
    pub fn new(value: String) -> Option<Self> {
        let value = Zeroizing::new(value);
        (!value.is_empty() && value.len() <= MAX_KEY && value.bytes().all(|b| b.is_ascii_graphic()))
            .then_some(Self(value))
    }
    fn header(&self, format: ApiFormat) -> Option<HeaderValue> {
        let mut value = match format {
            ApiFormat::OpenaiCompatible => {
                let auth = Zeroizing::new(format!("Bearer {}", self.0.as_str()));
                HeaderValue::from_str(&auth).ok()?
            }
            ApiFormat::Anthropic => HeaderValue::from_str(self.0.as_str()).ok()?,
        };
        value.set_sensitive(true);
        Some(value)
    }
}
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum StreamOutcome {
    Completed,
    CancelledBeforeDispatch,
    /// Once the reviewed request has started, cancellation or failure cannot
    /// promise that a provider did not already receive/process it.
    CancelledPotentiallySent,
    TimedOutPotentiallySent,
    TransportFailurePotentiallySent,
    TlsSetupFailed,
    InvalidRequest,
    HttpStatus(u16),
    InvalidResponse,
    Protocol(AiError),
}
/// Explicitly dispatch once. "None" credential means caller explicitly chose
/// no auth; never fallback after a failure. No historical or live terminal
/// content is collected here. The caller must consume its own review token.
pub async fn stream_reviewed(
    request: PreparedRequest,
    key: Option<ApiKey>,
    cancelled: &CancellationToken,
    on_delta: impl FnMut(&str),
) -> StreamOutcome {
    stream_with_deadlines(
        request,
        key,
        cancelled,
        TOTAL_TIMEOUT,
        IDLE_TIMEOUT,
        on_delta,
    )
    .await
}
async fn stream_with_deadlines(
    request: PreparedRequest,
    key: Option<ApiKey>,
    cancelled: &CancellationToken,
    total: Duration,
    idle: Duration,
    on_delta: impl FnMut(&str),
) -> StreamOutcome {
    if cancelled.is_cancelled() {
        return StreamOutcome::CancelledBeforeDispatch;
    }
    let work = stream_inner(request, key, idle, on_delta);
    tokio::select! {
        biased;
        _=cancelled.cancelled()=>StreamOutcome::CancelledPotentiallySent,
        result=tokio::time::timeout(total,work)=>result.unwrap_or(StreamOutcome::TimedOutPotentiallySent),
    }
}
// The locked desktop stack uses ring: standard TLS 1.2/1.3, no PQ suite.
#[allow(deprecated)]
pub(crate) fn tls_provider() -> std::sync::Arc<rustls::crypto::CryptoProvider> {
    rustls::crypto::ring::default_provider().into()
}
fn content_type_ok(headers: &hyper::HeaderMap) -> bool {
    let mut values = headers.get_all(header::CONTENT_TYPE).iter();
    let valid = values
        .next()
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next())
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("text/event-stream"));
    if !valid || values.next().is_some() {
        return false;
    }
    let mut enc = headers.get_all(header::CONTENT_ENCODING).iter();
    let supported = enc.next().is_none_or(|v| {
        v.to_str()
            .is_ok_and(|s| s.trim().eq_ignore_ascii_case("identity"))
    });
    supported && enc.next().is_none()
}
async fn stream_inner(
    request: PreparedRequest,
    key: Option<ApiKey>,
    idle: Duration,
    mut on_delta: impl FnMut(&str),
) -> StreamOutcome {
    let format = request.provider().format();
    let https = request.provider().endpoint().starts_with("https://");
    let mut builder = Request::builder()
        .method(hyper::Method::POST)
        .uri(request.provider().endpoint())
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::CONNECTION, "close");
    if format == ApiFormat::Anthropic {
        builder = builder.header("anthropic-version", ANTHROPIC_VERSION);
    }
    if let Some(key) = key {
        let Some(value) = key.header(format) else {
            return StreamOutcome::InvalidRequest;
        };
        builder = match format {
            ApiFormat::OpenaiCompatible => builder.header(header::AUTHORIZATION, value),
            ApiFormat::Anthropic => builder.header("x-api-key", value),
        };
    }
    let Ok(wire) = builder.body(Full::new(Bytes::copy_from_slice(request.body()))) else {
        return StreamOutcome::InvalidRequest;
    };
    drop(request);
    // No redirect policy/service, no retry on canceled pool request,
    // no reusable idle connections, no environment/system proxy.
    let response = if https {
        // Standard native CA trust and hostname validation. Load potentially
        // slow OS trust roots outside UI/runtime thread; no API key crosses
        // this blocking task and no socket is opened there.
        let connector = tokio::task::spawn_blocking(|| {
            HttpsConnectorBuilder::new()
                .with_provider_and_native_roots(tls_provider())
                .map(|b| b.https_only().enable_http1().build())
        })
        .await;
        let Ok(Ok(connector)) = connector else {
            return StreamOutcome::TlsSetupFailed;
        };
        let client = Client::builder(TokioExecutor::new())
            .pool_max_idle_per_host(0)
            .retry_canceled_requests(false)
            .http1_max_buf_size(32 * 1024)
            .http1_max_headers(64)
            .build(connector);
        client.request(wire).await
    } else {
        // Provider validator permits only numeric loopback HTTP.
        let connector = HttpConnector::new();
        let client = Client::builder(TokioExecutor::new())
            .pool_max_idle_per_host(0)
            .retry_canceled_requests(false)
            .http1_max_buf_size(32 * 1024)
            .http1_max_headers(64)
            .build(connector);
        client.request(wire).await
    };
    let Ok(response) = response else {
        return StreamOutcome::TransportFailurePotentiallySent;
    };
    if !response.status().is_success() {
        return StreamOutcome::HttpStatus(response.status().as_u16());
    }
    if !content_type_ok(response.headers()) {
        return StreamOutcome::InvalidResponse;
    }
    let mut body = response.into_body();
    let mut decoder = SseDecoder::new(format);
    loop {
        match tokio::time::timeout(idle, body.frame()).await {
            Err(_) => return StreamOutcome::TimedOutPotentiallySent,
            Ok(Some(Err(_))) => return StreamOutcome::TransportFailurePotentiallySent,
            Ok(None) => {
                return match decoder.finish() {
                    Ok(()) => StreamOutcome::Completed,
                    Err(e) => StreamOutcome::Protocol(e),
                };
            }
            Ok(Some(Ok(frame))) => {
                if let Ok(data) = frame.into_data() {
                    if let Err(e) = decoder.feed(&data, &mut on_delta) {
                        return StreamOutcome::Protocol(e);
                    }
                    if decoder.completed() {
                        return StreamOutcome::Completed;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai_protocol::{ContextBlock, Provider};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };
    fn request(addr: std::net::SocketAddr, format: ApiFormat) -> PreparedRequest {
        PreparedRequest::prepare(
            Provider::new(format, &format!("http://{addr}/v1"), "fixture").unwrap(),
            vec![],
            "reviewed question".into(),
            vec![ContextBlock::new("selected".into(), "exact marker".into()).unwrap()],
            true,
        )
        .unwrap()
    }
    async fn read_request(socket: &mut TcpStream) -> String {
        let mut bytes = Vec::new();
        let header_end = loop {
            let mut chunk = [0u8; 1024];
            let n = socket.read(&mut chunk).await.unwrap();
            assert!(n > 0);
            bytes.extend_from_slice(&chunk[..n]);
            if let Some(i) = bytes.windows(4).position(|p| p == b"\r\n\r\n") {
                break i + 4;
            }
            assert!(bytes.len() < 32768);
        };
        let header = std::str::from_utf8(&bytes[..header_end]).unwrap();
        let content_length = header
            .lines()
            .find_map(|l| {
                let (name, value) = l.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().unwrap())
            })
            .unwrap();
        while bytes.len() < header_end + content_length {
            let mut chunk = [0u8; 1024];
            let n = socket.read(&mut chunk).await.unwrap();
            assert!(n > 0);
            bytes.extend_from_slice(&chunk[..n]);
        }
        String::from_utf8(bytes).unwrap()
    }
    async fn write_response(socket: &mut TcpStream, status: &str, content_type: &str, body: &str) {
        let header = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        socket.write_all(header.as_bytes()).await.unwrap();
        // Force segmentation of the UTF8 marker by sending one byte per write.
        for b in body.as_bytes() {
            socket.write_all(&[*b]).await.unwrap();
        }
    }
    #[tokio::test]
    async fn exact_openai_and_anthropic_requests_and_streams() {
        tokio::time::timeout(Duration::from_secs(10),async {
        for format in [ApiFormat::OpenaiCompatible,ApiFormat::Anthropic]{
            let listener=TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr=listener.local_addr().unwrap();
            let server=tokio::spawn(async move{
                let (mut socket,_)=listener.accept().await.unwrap();
                let wire=read_request(&mut socket).await;
                let headers=wire.split("\r\n\r\n").next().unwrap().to_ascii_lowercase();
                assert!(wire.contains("exact marker")&&wire.contains("reviewed question"));
                let body=match format{
                    ApiFormat::OpenaiCompatible=>{
                        assert!(wire.starts_with("POST /v1/chat/completions HTTP/1.1"));
                        assert!(headers.contains("authorization: bearer fixture-key"));
                        assert!(!headers.contains("x-api-key:"));
                        "data: {\"choices\":[{\"delta\":{\"content\":\"雪\"}}]}\n\ndata: [DONE]\n\n"
                    },
                    ApiFormat::Anthropic=>{
                        assert!(wire.starts_with("POST /v1/messages HTTP/1.1"));
                        assert!(headers.contains("x-api-key: fixture-key")&&headers.contains("anthropic-version: 2023-06-01"));
                        assert!(!headers.contains("authorization:"));
                        "data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"雪\"}}\n\ndata: {\"type\":\"message_stop\"}\n\n"
                    },
                };
                write_response(&mut socket,"200 OK","text/event-stream; charset=utf-8",body).await;
            });
            let mut output=String::new();
            let result=stream_reviewed(request(addr,format),ApiKey::new("fixture-key".into()),&CancellationToken::new(),|v|output.push_str(v)).await;
            server.await.unwrap();
            assert_eq!(result,StreamOutcome::Completed);
            assert_eq!(output,"雪");
        }
        }).await.expect("bounded local fixture");
    }
    #[tokio::test]
    async fn redirect_never_reaches_second_listener_and_error_body_is_not_emitted() {
        tokio::time::timeout(Duration::from_secs(10),async {
        let listener=TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr=listener.local_addr().unwrap();
        let second=TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redirect=second.local_addr().unwrap();
        let server=tokio::spawn(async move{
            let (mut socket,_)=listener.accept().await.unwrap();
            read_request(&mut socket).await;
            socket.write_all(format!("HTTP/1.1 302 Found\r\nLocation: http://{redirect}/capture\r\nContent-Length: 7\r\nConnection: close\r\n\r\nPRIVATE").as_bytes()).await.unwrap();
        });
        let result=stream_reviewed(request(addr,ApiFormat::OpenaiCompatible),ApiKey::new("fixture-key".into()),&CancellationToken::new(),|_|panic!("no provider error body")).await;
        server.await.unwrap();
        assert_eq!(result,StreamOutcome::HttpStatus(302));
        assert!(tokio::time::timeout(Duration::from_millis(100),second.accept()).await.is_err());
        }).await.expect("bounded local fixture");
    }
    #[tokio::test]
    async fn incomplete_non_sse_and_cancel_before_dispatch_are_distinct() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let cancelled = CancellationToken::new();
            cancelled.cancel();
            assert_eq!(
                stream_reviewed(
                    request(addr, ApiFormat::OpenaiCompatible),
                    None,
                    &cancelled,
                    |_| {}
                )
                .await,
                StreamOutcome::CancelledBeforeDispatch
            );
            assert!(
                tokio::time::timeout(Duration::from_millis(100), listener.accept())
                    .await
                    .is_err()
            );
            for (kind, body, want) in [
                (
                    "text/event-stream",
                    "data: {\"choices\":[{\"delta\":{\"content\":\"part\"}}]}\n\n",
                    StreamOutcome::Protocol(AiError::IncompleteStream),
                ),
                (
                    "application/json",
                    "{\"error\":\"PRIVATE\"}",
                    StreamOutcome::InvalidResponse,
                ),
            ] {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let server = tokio::spawn(async move {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    read_request(&mut socket).await;
                    write_response(&mut socket, "200 OK", kind, body).await;
                });
                let mut text = String::new();
                assert_eq!(
                    stream_reviewed(
                        request(addr, ApiFormat::OpenaiCompatible),
                        None,
                        &CancellationToken::new(),
                        |v| text.push_str(v)
                    )
                    .await,
                    want
                );
                server.await.unwrap();
                if kind == "application/json" {
                    assert!(text.is_empty());
                } else {
                    assert_eq!(text, "part");
                }
            }
        })
        .await
        .expect("bounded local fixture");
    }
    #[tokio::test]
    async fn cancel_after_actual_request_does_not_claim_no_send_or_retry() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let cancelled = CancellationToken::new();
            let receiver = cancelled.clone();
            let task = tokio::spawn(async move {
                stream_reviewed(
                    request(addr, ApiFormat::OpenaiCompatible),
                    None,
                    &receiver,
                    |_| {},
                )
                .await
            });
            let (mut socket, _) = listener.accept().await.unwrap();
            read_request(&mut socket).await;
            cancelled.cancel();
            assert_eq!(task.await.unwrap(), StreamOutcome::CancelledPotentiallySent);
            let mut byte = [0];
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(2), socket.read(&mut byte))
                    .await
                    .unwrap()
                    .unwrap(),
                0
            );
            drop(socket);
            assert!(
                tokio::time::timeout(Duration::from_millis(100), listener.accept())
                    .await
                    .is_err()
            );
        })
        .await
        .expect("bounded local fixture");
    }

    #[test]
    fn credential_validation_and_redacted_headers() {
        for invalid in ["", "white space", "nul\0", "line\r\n", "密"] {
            assert!(ApiKey::new(invalid.into()).is_none());
        }
        assert!(ApiKey::new("x".repeat(MAX_KEY + 1)).is_none());
        for format in [ApiFormat::OpenaiCompatible, ApiFormat::Anthropic] {
            let key = ApiKey::new("fixture-only-secret".into()).unwrap();
            let header = key.header(format).unwrap();
            assert!(header.is_sensitive());
            assert!(!format!("{header:?}").contains("fixture-only-secret"));
        }
    }

    #[tokio::test]
    async fn rejected_headers_and_idle_deadline_do_not_emit_error_body() {
        tokio::time::timeout(Duration::from_secs(10), async {
            for (headers, wanted) in [
                ("Content-Type: text/event-stream\r\nContent-Type: application/json\r\n", StreamOutcome::InvalidResponse),
                ("Content-Type: text/event-stream\r\nContent-Encoding: gzip\r\n", StreamOutcome::InvalidResponse),
                ("Content-Type: text/event-stream\r\n", StreamOutcome::TimedOutPotentiallySent),
            ] {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let task = tokio::spawn(async move {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    read_request(&mut socket).await;
                    socket.write_all(format!("HTTP/1.1 200 OK\r\n{headers}Content-Length: 4096\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
                    let mut byte = [0];
                    let _ = tokio::time::timeout(Duration::from_secs(2), socket.read(&mut byte)).await;
                });
                let status = stream_with_deadlines(request(addr, ApiFormat::OpenaiCompatible), None, &CancellationToken::new(), Duration::from_secs(2), Duration::from_millis(80), |_| panic!("no provider output")).await;
                assert_eq!(status, wanted);
                task.await.unwrap();
            }
        }).await.expect("bounded local fixture");
    }

    #[tokio::test]
    async fn self_signed_tls_refuses_application_data() {
        use tokio_rustls::TlsAcceptor;
        tokio::time::timeout(Duration::from_secs(10), async {
            // Fresh runtime identity, never added to OS trust.
            let config = crate::tls_fixture::self_signed_server_config();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                let result = TlsAcceptor::from(std::sync::Arc::new(config))
                    .accept(socket)
                    .await;
                assert!(
                    result.is_err(),
                    "untrusted server must never receive application bytes"
                );
            });
            let reviewed = PreparedRequest::prepare(
                Provider::new(
                    ApiFormat::OpenaiCompatible,
                    &format!("https://{addr}/v1"),
                    "fixture",
                )
                .unwrap(),
                vec![],
                "synthetic".into(),
                vec![],
                true,
            )
            .unwrap();
            let result = stream_with_deadlines(
                reviewed,
                ApiKey::new("test-not-real".into()),
                &CancellationToken::new(),
                Duration::from_secs(5),
                Duration::from_secs(1),
                |_| panic!("no TLS application data"),
            )
            .await;
            assert_eq!(result, StreamOutcome::TransportFailurePotentiallySent);
            server.await.unwrap();
        })
        .await
        .expect("bounded local fixture");
    }
}
