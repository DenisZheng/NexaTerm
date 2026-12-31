//! Test-only synthetic loopback transport experiment. Not compiled into the
//! production library or exposed as a live service/GUI entry point. The
//! actual policy and mature request-head parser are reused; no real data,
//! client credentials, remote service or operation authority is involved.
use crate::{
    mcp_head_experiment::{HeadCollector, HeadProgress},
    mcp_managed::{AuthorizedReply, Gateway, ManagedReview, ServiceOwner},
    mcp_protocol::{ConnectionProjection, SnapshotReview},
};
use hyper::Request;
use std::{
    future::Future,
    io::ErrorKind,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    num::NonZeroU16,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Notify,
    task::{JoinHandle, JoinSet},
    time::{self, Instant},
};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

const MAX_CONNECTIONS: usize = 8;
const HEAD_TIMEOUT: Duration = Duration::from_secs(2);
const WRITE_TIMEOUT: Duration = Duration::from_secs(3);
const TEST_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Default)]
struct Observations {
    accepted: AtomicUsize,
    body_admitted: AtomicUsize,
    body_complete: AtomicUsize,
    written: AtomicUsize,
    // Deterministic test seam: pause exactly once after sending headers,
    // retaining the actual permit and checking cancellation before the body.
    pause_writer: AtomicBool,
    writer_paused: Notify,
    release_writer: Notify,
}

async fn bounded<T>(
    stop: &CancellationToken,
    generation: &CancellationToken,
    deadline: Instant,
    work: impl Future<Output = Option<T>>,
) -> Option<T> {
    if Instant::now() >= deadline || stop.is_cancelled() || generation.is_cancelled() {
        return None;
    }
    let result = tokio::select! {
        biased;
        _ = stop.cancelled() => None,
        _ = generation.cancelled() => None,
        result = time::timeout_at(deadline, work) => result.ok().flatten(),
    };
    if Instant::now() >= deadline || stop.is_cancelled() || generation.is_cancelled() {
        return None;
    }
    result
}

async fn read_head(stream: &mut TcpStream, endpoint: SocketAddrV4) -> Option<Request<()>> {
    let mut collector = HeadCollector::new(endpoint).ok()?;
    loop {
        // Do not prefetch body bytes into the application buffer.
        // No buffer/codec ever sees a body before Gateway admission.
        match collector.push_byte(stream.read_u8().await.ok()?).ok()? {
            HeadProgress::Pending => (),
            HeadProgress::Complete => return Some(collector.finish().ok()?.into_request()),
        }
    }
}

async fn write_current(
    stream: &mut TcpStream,
    reply: AuthorizedReply,
    stop: &CancellationToken,
    seen: &Observations,
) -> Option<()> {
    // Reply owns the exact policy permit throughout actual writing and close,
    // including a partial write. Never serialize after cancellation/rotation.
    let generation = reply.cancellation();
    let deadline = Instant::now() + WRITE_TIMEOUT;
    let status = reply.status();
    let mut head = Zeroizing::new(format!(
        "HTTP/1.1 {} {}\r\nConnection: close\r\nCache-Control: {}\r\nContent-Length: {}\r\n",
        status.as_u16(),
        status.canonical_reason()?,
        reply.read_only_cache_control(),
        reply.body().ok()?.len(),
    ));
    if let Some(content_type) = reply.content_type() {
        head.push_str("Content-Type: ");
        head.push_str(content_type);
        head.push_str("\r\n");
    }
    if let Some(session) = reply.session_id().ok()? {
        // Policy creates a fixed-format ASCII session ID, not caller text.
        head.push_str("MCP-Session-Id: ");
        head.push_str(session);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    bounded(stop, &generation, deadline, async {
        stream.write_all(head.as_bytes()).await.ok()
    })
    .await?;
    if seen.pause_writer.swap(false, Ordering::AcqRel) {
        seen.writer_paused.notify_one();
        bounded(stop, &generation, deadline, async {
            seen.release_writer.notified().await;
            Some(())
        })
        .await?;
    }
    let body = reply.body().ok()?;
    bounded(stop, &generation, deadline, async {
        stream.write_all(body).await.ok()?;
        stream.flush().await.ok()?;
        stream.shutdown().await.ok()
    })
    .await?;
    seen.written.fetch_add(1, Ordering::Release);
    // No second request; unread bytes are never dispatched. TCP cannot
    // retract a response prefix already handed to the kernel.
    drop(reply);
    Some(())
}

async fn connection(
    mut stream: TcpStream,
    endpoint: SocketAddrV4,
    epoch: crate::mcp_managed::ConnectionEpoch,
    gateway: Arc<Gateway>,
    stop: CancellationToken,
    seen: Arc<Observations>,
    head_deadline: Instant,
) -> Option<()> {
    let generation = epoch.cancellation();
    let request = bounded(
        &stop,
        &generation,
        head_deadline,
        read_head(&mut stream, endpoint),
    )
    .await?;
    // Any parse/admission failure simply closes; no error body or token
    // echo and no attempt to drain/reinterpret the untrusted request.
    let permit = gateway.admit(epoch, &request).ok()?;
    drop(request);
    let len = permit.expected_body_len();
    let cancel = permit.cancellation();
    let mut body = Zeroizing::new(vec![0; len]);
    if len != 0 {
        seen.body_admitted.fetch_add(1, Ordering::Release);
        bounded(
            &stop,
            &cancel,
            Instant::from_std(permit.deadline()),
            async { stream.read_exact(&mut body).await.ok() },
        )
        .await?;
        seen.body_complete.fetch_add(1, Ordering::Release);
    }
    let reply = gateway
        .finish(permit, &body)
        .ok()?
        .authorize_write(&gateway)
        .ok()?;
    drop(body);
    write_current(&mut stream, reply, &stop, &seen).await
}

/// Only test code calls this with a listener already bound by synthetic
/// fixture setup and a reviewed policy owner for its exact numeric endpoint.
async fn serve(
    listener: TcpListener,
    endpoint: SocketAddrV4,
    gateway: Arc<Gateway>,
    seen: Arc<Observations>,
    stop: CancellationToken,
) {
    assert_eq!(listener.local_addr().unwrap(), SocketAddr::V4(endpoint));
    assert_eq!(endpoint.ip(), &Ipv4Addr::LOCALHOST);
    assert_ne!(endpoint.port(), 0);
    let lease = Instant::from_std(gateway.deadline());
    let mut owner_check = time::interval(Duration::from_millis(20));
    owner_check.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => break,
            _ = time::sleep_until(lease) => break,
            _ = owner_check.tick() => {
                // Existing policy exposes generation cancellation for sockets
                // but no public listener-lifetime token. Poll only this
                // synthetic owner; rotation remains live, retirement closes.
                if !gateway.status().is_ok_and(|s| s.authorized) { break; }
            }
            finished = tasks.join_next(), if !tasks.is_empty() => {
                assert!(finished.is_some_and(|r| r.is_ok()));
            }
            accepted = listener.accept() => {
                let Ok((stream, peer)) = accepted else { break; };
                // No waiting queue or error write for over-capacity peers.
                if tasks.len() >= MAX_CONNECTIONS { continue; }
                let Ok(epoch) = gateway.capture_peer(peer) else { continue; };
                let deadline = Instant::now() + HEAD_TIMEOUT;
                seen.accepted.fetch_add(1, Ordering::Release);
                tasks.spawn(connection(stream, endpoint, epoch, gateway.clone(), stop.clone(), seen.clone(), deadline));
            }
        }
    }
    drop(listener);
    stop.cancel();
    while let Some(done) = tasks.join_next().await {
        assert!(done.is_ok());
    }
}

struct Fixture {
    owner: ServiceOwner,
    gateway: Arc<Gateway>,
    endpoint: SocketAddrV4,
    token: Zeroizing<String>,
    seen: Arc<Observations>,
    join: JoinHandle<()>,
}

impl Fixture {
    async fn start(pause_writer: bool) -> Self {
        // OS chooses a synthetic test-only available port. The exact
        // resulting nonzero endpoint is reviewed *before* presentation.
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let SocketAddr::V4(endpoint) = listener.local_addr().unwrap() else {
            panic!("non-IPv4 fixture")
        };
        let row = ConnectionProjection::new(
            "fixture-a".into(),
            "Synthetic A".into(),
            "fixture.invalid".into(),
            22,
            "fixture-user".into(),
        )
        .unwrap();
        let review = ManagedReview::new(
            NonZeroU16::new(endpoint.port()).unwrap(),
            "synthetic localhost fixture".into(),
            SnapshotReview::new(vec![row]).unwrap(),
        )
        .unwrap();
        assert_eq!(review.endpoint(), endpoint);
        let (owner, gateway, presentation) = review.approve(true).unwrap();
        let gateway = Arc::new(gateway);
        let seen = Arc::new(Observations::default());
        seen.pause_writer.store(pause_writer, Ordering::Release);
        let join = tokio::spawn(serve(
            listener,
            endpoint,
            gateway.clone(),
            seen.clone(),
            CancellationToken::new(),
        ));
        // Bind already succeeded and exact synthetic owner exists. No
        // real-client/token presentation or default service path.
        let token = presentation
            .reveal(&owner)
            .unwrap()
            .disclose(|s| Zeroizing::new(s.to_owned()))
            .unwrap();
        Self {
            owner,
            gateway,
            endpoint,
            token,
            seen,
            join,
        }
    }

    async fn connect(&self) -> TcpStream {
        time::timeout(TEST_TIMEOUT, TcpStream::connect(self.endpoint))
            .await
            .unwrap()
            .unwrap()
    }

    fn head(
        &self,
        method: &str,
        path: &str,
        token: Option<&str>,
        other: &str,
    ) -> Zeroizing<String> {
        let mut head = Zeroizing::new(format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\n",
            self.endpoint
        ));
        if let Some(token) = token {
            head.push_str("Authorization: Bearer ");
            head.push_str(token);
            head.push_str("\r\n");
        }
        head.push_str(other);
        head.push_str("\r\n");
        head
    }

    fn rpc(&self, token: &str, session: Option<&str>, body: &[u8]) -> Zeroizing<Vec<u8>> {
        let mut headers = format!(
            "Content-Length: {}\r\nContent-Type: application/json\r\n",
            body.len()
        );
        if let Some(session) = session {
            headers.push_str(&format!("MCP-Session-Id: {session}\r\n"));
        }
        let mut bytes = Zeroizing::new(
            self.head("POST", "/mcp", Some(token), &headers)
                .as_bytes()
                .to_vec(),
        );
        bytes.extend_from_slice(body);
        bytes
    }

    async fn send(&self, request: &[u8]) -> Vec<u8> {
        let mut stream = self.connect().await;
        stream.write_all(request).await.unwrap();
        read_closed(&mut stream).await
    }

    async fn stop(self) {
        self.owner.stop();
        time::timeout(TEST_TIMEOUT, self.join)
            .await
            .unwrap()
            .unwrap();
        assert!(TcpStream::connect(self.endpoint).await.is_err());
    }
}

async fn wait_count(counter: &AtomicUsize, value: usize) {
    time::timeout(TEST_TIMEOUT, async {
        while counter.load(Ordering::Acquire) < value {
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

async fn read_closed(stream: &mut TcpStream) -> Vec<u8> {
    read_closed_after_traffic(stream, false).await
}

fn windows_late_write_disconnected(raw_os_error: Option<i32>, after_late_write: bool) -> bool {
    // Winsock recv on a previously connected TCP socket may report an
    // aborted (WSAECONNABORTED) or now-disconnected (WSAENOTCONN) connection.
    // Only the slow-deadline fixture deliberately writes after peer closure.
    cfg!(windows) && after_late_write && matches!(raw_os_error, Some(10053 | 10057))
}

async fn read_closed_after_traffic(stream: &mut TcpStream, after_late_write: bool) -> Vec<u8> {
    let mut out = Vec::new();
    let result = time::timeout(TEST_TIMEOUT, stream.read_to_end(&mut out))
        .await
        .unwrap();
    // Rejected requests may leave unread bytes in the kernel receive queue.
    // Some platforms deliver reset rather than orderly EOF when closing.
    if let Err(e) = result {
        let late_write_disconnected =
            windows_late_write_disconnected(e.raw_os_error(), after_late_write);
        assert!(
            matches!(e.kind(), ErrorKind::ConnectionReset | ErrorKind::BrokenPipe)
                || late_write_disconnected,
            "unexpected TCP close: kind={:?}, raw_os_error={:?}, buffered_bytes={}",
            e.kind(),
            e.raw_os_error(),
            out.len()
        );
        if late_write_disconnected {
            eprintln!(
                "Windows late-write TCP disconnect: kind={:?}, raw_os_error={:?}, buffered_bytes={}",
                e.kind(),
                e.raw_os_error(),
                out.len()
            );
        }
    }
    out
}

#[test]
fn windows_late_write_disconnect_allowlist_is_narrow() {
    for raw in [10053, 10057] {
        assert_eq!(
            windows_late_write_disconnected(Some(raw), true),
            cfg!(windows)
        );
        assert!(!windows_late_write_disconnected(Some(raw), false));
    }
    for raw in [None, Some(10035), Some(10058), Some(10060), Some(10061)] {
        assert!(!windows_late_write_disconnected(raw, true));
        assert!(!windows_late_write_disconnected(raw, false));
    }
}

fn response(bytes: &[u8]) -> (&str, &[u8]) {
    let end = bytes.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    let head = std::str::from_utf8(&bytes[..end]).unwrap();
    let len = head
        .lines()
        .find_map(|line| line.strip_prefix("Content-Length: "))
        .unwrap()
        .parse::<usize>()
        .unwrap();
    assert_eq!(len, bytes.len() - end);
    assert!(head.contains("Connection: close\r\n"));
    assert!(head.contains("Cache-Control: no-store\r\n"));
    (head, &bytes[end..])
}

fn init() -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "jsonrpc": "2.0", "id":1, "method":"initialize",
        "params":{"protocolVersion":crate::mcp_protocol::PROTOCOL_VERSION,
          "capabilities":{},"clientInfo":{"name":"synthetic","version":"1"}}
    }))
    .unwrap()
}

#[tokio::test]
async fn actual_tcp_auth_gate_before_body_and_strict_single_request() {
    let f = Fixture::start(false).await;
    let bad_head = f.head(
        "POST",
        "/mcp",
        None,
        "Content-Length: 1000\r\nContent-Type: application/json\r\n",
    );
    let mut blocked = f.connect().await;
    blocked.write_all(bad_head.as_bytes()).await.unwrap();
    // No body sent; if the server attempted to read before admission this
    // could not close promptly. Both counters must remain zero.
    assert!(
        time::timeout(Duration::from_secs(2), read_closed(&mut blocked))
            .await
            .unwrap()
            .is_empty()
    );
    let wrong = f.head("GET", "/health", Some("wrong"), "");
    assert!(f.send(wrong.as_bytes()).await.is_empty());
    for extra in [
        "Origin: http://127.0.0.1\r\n",
        "Transfer-Encoding: chunked\r\nContent-Length: 2\r\n",
        "Host: bad.invalid\r\n",
    ] {
        let prohibited = f.head("GET", "/health", Some(&f.token), extra);
        assert!(f.send(prohibited.as_bytes()).await.is_empty());
    }
    assert_eq!(f.seen.body_admitted.load(Ordering::Acquire), 0);
    assert_eq!(f.seen.body_complete.load(Ordering::Acquire), 0);
    let valid = f.head(
        "GET",
        "/health",
        Some(&f.token),
        "Connection: keep-alive\r\n",
    );
    let mut pipeline = Zeroizing::new(valid.as_bytes().to_vec());
    pipeline.extend_from_slice(valid.as_bytes());
    let actual = f.send(&pipeline).await;
    let (head, body) = response(&actual);
    assert!(head.starts_with("HTTP/1.1 200 "));
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(body).unwrap()["transport_bound"],
        false
    );
    // Actual socket exists only in fixture. The policy health intentionally
    // does not attest any production listener.
    assert!(!f.gateway.status().unwrap().transport_bound);
    wait_count(&f.seen.written, 1).await;
    assert_eq!(f.seen.written.load(Ordering::Acquire), 1);
    f.stop().await;
}

#[tokio::test]
async fn actual_tcp_exact_body_session_and_only_reviewed_metadata() {
    let f = Fixture::start(false).await;
    let request = f.rpc(&f.token, None, &init());
    let bytes = f.send(&request).await;
    let (head, body) = response(&bytes);
    assert!(head.starts_with("HTTP/1.1 200 "));
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(body).unwrap()["result"]["protocolVersion"],
        crate::mcp_protocol::PROTOCOL_VERSION
    );
    let id = head
        .lines()
        .find_map(|line| line.strip_prefix("MCP-Session-Id: "))
        .unwrap()
        .to_owned();
    let notice = f.rpc(
        &f.token,
        Some(&id),
        br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
    );
    let bytes = f.send(&notice).await;
    assert!(response(&bytes).0.starts_with("HTTP/1.1 202 "));
    let call = f.rpc(&f.token, Some(&id), br#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"list_connections","arguments":{}}}"#);
    let bytes = f.send(&call).await;
    let payload = std::str::from_utf8(response(&bytes).1).unwrap();
    assert!(payload.contains("fixture-a"));
    assert!(payload.contains("fixture.invalid"));
    assert!(!payload.contains("private_key"));
    assert_eq!(f.seen.body_admitted.load(Ordering::Acquire), 3);
    assert_eq!(f.seen.body_complete.load(Ordering::Acquire), 3);
    f.stop().await;
}

#[tokio::test]
async fn actual_tcp_absolute_slow_head_and_slow_body_deadlines() {
    let f = Fixture::start(false).await;
    let mut slow_head = f.connect().await;
    wait_count(&f.seen.accepted, 1).await;
    let started = Instant::now();
    for byte in b"GET /health HTTP/1.1\r\n" {
        if slow_head.write_all(&[*byte]).await.is_err() {
            break;
        }
        time::sleep(Duration::from_millis(120)).await;
        if started.elapsed() > HEAD_TIMEOUT + Duration::from_millis(250) {
            break;
        }
    }
    assert!(
        read_closed_after_traffic(&mut slow_head, true)
            .await
            .is_empty()
    );
    assert_eq!(f.seen.body_admitted.load(Ordering::Acquire), 0);
    let head = f.head(
        "POST",
        "/mcp",
        Some(&f.token),
        "Content-Length: 100\r\nContent-Type: application/json\r\n",
    );
    let mut slow_body = f.connect().await;
    slow_body.write_all(head.as_bytes()).await.unwrap();
    wait_count(&f.seen.body_admitted, 1).await;
    let body_started = Instant::now();
    slow_body.write_all(b"{").await.unwrap();
    for _ in 0..4 {
        time::sleep(Duration::from_millis(500)).await;
        if slow_body.write_all(b" ").await.is_err() {
            break;
        }
    }
    assert!(
        time::timeout(
            Duration::from_secs(5),
            read_closed_after_traffic(&mut slow_body, true),
        )
        .await
        .unwrap()
        .is_empty()
    );
    assert!(body_started.elapsed() < Duration::from_secs(5));
    assert_eq!(f.seen.body_complete.load(Ordering::Acquire), 0);
    assert!(!f.gateway.status().unwrap().busy);
    let valid = f.head("GET", "/health", Some(&f.token), "");
    assert!(
        response(&f.send(valid.as_bytes()).await)
            .0
            .starts_with("HTTP/1.1 200 ")
    );
    f.stop().await;
}

#[tokio::test]
async fn actual_tcp_old_accepted_epoch_rejected_after_rotation_and_stop() {
    let f = Fixture::start(false).await;
    let mut old = f.connect().await;
    old.write_all(b"G").await.unwrap();
    wait_count(&f.seen.accepted, 1).await;
    let presentation = f.owner.rotate(1, true).unwrap();
    let new = presentation
        .reveal(&f.owner)
        .unwrap()
        .disclose(|s| Zeroizing::new(s.to_owned()))
        .unwrap();
    let fresh = f.head("GET", "/health", Some(&new), "");
    let _ = old.write_all(&fresh.as_bytes()[1..]).await;
    assert!(read_closed(&mut old).await.is_empty());
    let stale = f.head("GET", "/health", Some(&f.token), "");
    assert!(f.send(stale.as_bytes()).await.is_empty());
    let bytes = f.send(fresh.as_bytes()).await;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(response(&bytes).1).unwrap()["generation"],
        2
    );
    let mut idle = f.connect().await;
    wait_count(&f.seen.accepted, 4).await;
    f.stop().await;
    assert!(read_closed(&mut idle).await.is_empty());
}

#[tokio::test]
async fn actual_tcp_partial_writer_retains_permit_and_stops_before_body() {
    let f = Fixture::start(true).await;
    let head = f.head("GET", "/health", Some(&f.token), "");
    let mut writer = f.connect().await;
    writer.write_all(head.as_bytes()).await.unwrap();
    time::timeout(TEST_TIMEOUT, f.seen.writer_paused.notified())
        .await
        .unwrap();
    assert!(f.gateway.status().unwrap().busy);
    // Same generation cannot obtain a second permit while bytes are being
    // written. The pause is a deterministic test seam after real header IO,
    // not a claim to reproduce platform-specific socket backpressure.
    assert!(f.send(head.as_bytes()).await.is_empty());
    assert_eq!(f.seen.written.load(Ordering::Acquire), 0);
    f.stop().await;
    let bytes = read_closed(&mut writer).await;
    assert!(bytes.starts_with(b"HTTP/1.1 200 "));
    assert!(bytes.ends_with(b"\r\n\r\n"));
    assert!(
        !std::str::from_utf8(&bytes)
            .unwrap()
            .contains("transport_bound")
    );
}

#[tokio::test]
async fn actual_tcp_capacity_rejects_without_queue_and_stop_joins_all() {
    let f = Fixture::start(false).await;
    let mut held = Vec::new();
    for _ in 0..MAX_CONNECTIONS {
        held.push(f.connect().await);
    }
    wait_count(&f.seen.accepted, MAX_CONNECTIONS).await;
    let mut extra = f.connect().await;
    assert!(read_closed(&mut extra).await.is_empty());
    assert_eq!(f.seen.accepted.load(Ordering::Acquire), MAX_CONNECTIONS);
    assert_eq!(f.seen.body_admitted.load(Ordering::Acquire), 0);
    f.stop().await;
    for mut stream in held {
        assert!(read_closed(&mut stream).await.is_empty());
    }
}

#[tokio::test]
async fn actual_tcp_short_body_and_rotate_during_body_never_dispatch() {
    let f = Fixture::start(false).await;
    let partial = f.head(
        "POST",
        "/mcp",
        Some(&f.token),
        "Content-Length: 100\r\nContent-Type: application/json\r\n",
    );
    let mut short = f.connect().await;
    short.write_all(partial.as_bytes()).await.unwrap();
    wait_count(&f.seen.body_admitted, 1).await;
    short.write_all(b"{").await.unwrap();
    short.shutdown().await.unwrap();
    assert!(read_closed(&mut short).await.is_empty());
    assert!(!f.gateway.status().unwrap().busy);
    let mut rotating = f.connect().await;
    rotating.write_all(partial.as_bytes()).await.unwrap();
    wait_count(&f.seen.body_admitted, 2).await;
    rotating.write_all(b"{").await.unwrap();
    let presentation = f.owner.rotate(1, true).unwrap();
    let new = presentation
        .reveal(&f.owner)
        .unwrap()
        .disclose(|s| Zeroizing::new(s.to_owned()))
        .unwrap();
    assert!(read_closed(&mut rotating).await.is_empty());
    assert_eq!(f.seen.body_complete.load(Ordering::Acquire), 0);
    assert!(!f.gateway.status().unwrap().session_present);
    let valid = f.rpc(&new, None, &init());
    let actual = f.send(&valid).await;
    assert!(response(&actual).0.starts_with("HTTP/1.1 200 "));
    assert_eq!(f.seen.body_complete.load(Ordering::Acquire), 1);
    f.stop().await;
}
