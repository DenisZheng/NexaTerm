//! Synthetic loopback-only proxy; no external destination or secrets.
use tokio::{net::TcpListener, task::JoinHandle};
// A synthetic proxy with exact reviewed endpoint and one expected method.
// It never dials arbitrary input or an external service.
#[derive(Clone, Copy)]
#[allow(dead_code)] // each integration-test executable uses its own subset
pub enum AuthProxyReply {
    Accept,
    Reject,
    Downgrade,
}

pub fn synthetic_proxy_credential() -> session_core::proxy::ProxyCredential {
    session_core::proxy::ProxyCredential::new("proxy-fixture".into(), "local-test-only".into())
        .unwrap()
}

pub async fn authenticated_proxy_fixture(
    target: &str,
    kind: session_core::proxy::ProxyKind,
    reply: AuthProxyReply,
) -> (session_core::proxy::ProxyRoute, JoinHandle<()>) {
    authenticated_proxy_fixture_n(target, kind, reply, 1).await
}
pub async fn authenticated_proxy_fixture_n(
    target: &str,
    kind: session_core::proxy::ProxyKind,
    reply: AuthProxyReply,
    attempts: usize,
) -> (session_core::proxy::ProxyRoute, JoinHandle<()>) {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use session_core::proxy::{ProxyAuthMode, ProxyKind, ProxyRoute};
    use tokio::io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional};
    let target: std::net::SocketAddrV4 = target.parse().unwrap();
    assert!(target.ip().is_loopback());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let worker = tokio::spawn(async move {
        for _ in 0..attempts {
            let (mut client, _) = listener.accept().await.unwrap();
            match kind {
                ProxyKind::HttpConnect => {
                    let mut header = Vec::new();
                    while !header.ends_with(b"\r\n\r\n") {
                        assert!(header.len() < 8192);
                        header.push(client.read_u8().await.unwrap());
                    }
                    let expected = format!(
                        "CONNECT {target} HTTP/1.1\r\nHost: {target}\r\nProxy-Authorization: Basic {}\r\n\r\n",
                        STANDARD.encode(b"proxy-fixture:local-test-only")
                    );
                    assert_eq!(header, expected.as_bytes());
                    if !matches!(reply, AuthProxyReply::Accept) {
                        client
                            .write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n")
                            .await
                            .unwrap();
                        continue;
                    }
                    let mut remote = tokio::net::TcpStream::connect(target).await.unwrap();
                    client
                        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                        .await
                        .unwrap();
                    let _ = copy_bidirectional(&mut client, &mut remote).await;
                }
                ProxyKind::Socks5 => {
                    let mut greeting = [0; 3];
                    client.read_exact(&mut greeting).await.unwrap();
                    assert_eq!(greeting, [5, 1, 2]);
                    if matches!(reply, AuthProxyReply::Downgrade) {
                        client.write_all(&[5, 0]).await.unwrap();
                        // No negotiation or target request after an unsolicited method.
                        assert!(client.read_u8().await.is_err());
                        continue;
                    }
                    client.write_all(&[5, 2]).await.unwrap();
                    let mut auth = vec![0; 3 + b"proxy-fixture".len() + b"local-test-only".len()];
                    client.read_exact(&mut auth).await.unwrap();
                    let mut expected = vec![1, b"proxy-fixture".len() as u8];
                    expected.extend_from_slice(b"proxy-fixture");
                    expected.push(b"local-test-only".len() as u8);
                    expected.extend_from_slice(b"local-test-only");
                    assert_eq!(auth, expected);
                    if matches!(reply, AuthProxyReply::Reject) {
                        client.write_all(&[1, 1]).await.unwrap();
                        continue;
                    }
                    client.write_all(&[1, 0]).await.unwrap();
                    let mut request = [0; 10];
                    client.read_exact(&mut request).await.unwrap();
                    let mut expected = vec![5, 1, 0, 1];
                    expected.extend_from_slice(&target.ip().octets());
                    expected.extend_from_slice(&target.port().to_be_bytes());
                    assert_eq!(request.as_slice(), expected);
                    let mut remote = tokio::net::TcpStream::connect(target).await.unwrap();
                    client
                        .write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0])
                        .await
                        .unwrap();
                    let _ = copy_bidirectional(&mut client, &mut remote).await;
                }
            }
        }
    });
    (
        ProxyRoute {
            kind,
            address,
            auth_mode: ProxyAuthMode::UserPassword,
        },
        worker,
    )
}

/// Exact HTTP CONNECT with no credentials; only the predetermined fixture
/// endpoint may be opened. Failure must never reach that endpoint.
#[allow(dead_code)]
pub async fn noauth_http_proxy_fixture(
    target: &str,
    allow: bool,
) -> (session_core::proxy::ProxyRoute, JoinHandle<()>) {
    use session_core::proxy::{ProxyAuthMode, ProxyKind, ProxyRoute};
    use tokio::io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional};
    let target: std::net::SocketAddrV4 = target.parse().unwrap();
    assert!(target.ip().is_loopback());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let worker = tokio::spawn(async move {
        let (mut client, _) = listener.accept().await.unwrap();
        let mut header = Vec::new();
        while !header.ends_with(b"\r\n\r\n") {
            assert!(header.len() < 8192);
            header.push(client.read_u8().await.unwrap());
        }
        assert_eq!(
            header,
            format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n").as_bytes()
        );
        if !allow {
            client
                .write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n")
                .await
                .unwrap();
            return;
        }
        let mut remote = tokio::net::TcpStream::connect(target).await.unwrap();
        client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .unwrap();
        let _ = copy_bidirectional(&mut client, &mut remote).await;
    });
    (
        ProxyRoute {
            kind: ProxyKind::HttpConnect,
            address,
            auth_mode: ProxyAuthMode::NoAuth,
        },
        worker,
    )
}
