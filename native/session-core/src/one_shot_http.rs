//! 内部单次 HTTP/1 传输；只接纳已审阅请求。无自动代理、重定向、重试或复用连接。
use http_body_util::Full;
use hyper::{
    Request, Response,
    body::{Bytes, Incoming},
};
use hyper_rustls::HttpsConnectorBuilder;
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use std::net::IpAddr;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SendError {
    InvalidRequest,
    TlsSetupFailed,
    Transport,
}

// 已锁定的 ring provider，标准 TLS 1.2/1.3，使用系统 CA 并校验主机名。
#[allow(deprecated)]
pub(crate) fn tls_provider() -> std::sync::Arc<rustls::crypto::CryptoProvider> {
    rustls::crypto::ring::default_provider().into()
}

pub(crate) async fn send_once(wire: Request<Full<Bytes>>) -> Result<Response<Incoming>, SendError> {
    let https = match wire.uri().scheme_str() {
        Some("https") if wire.uri().host().is_some() => true,
        Some("http")
            if wire.uri().host().is_some_and(|host| {
                let host = host
                    .strip_prefix('[')
                    .and_then(|v| v.strip_suffix(']'))
                    .unwrap_or(host);
                host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
            }) =>
        {
            false
        }
        _ => return Err(SendError::InvalidRequest),
    };
    let response = if https {
        // 加载系统证书可能较慢；阻塞任务不持有请求、认证头或正文。
        let connector = tokio::task::spawn_blocking(|| {
            HttpsConnectorBuilder::new()
                .with_provider_and_native_roots(tls_provider())
                .map(|b| b.https_only().enable_http1().build())
        })
        .await;
        let Ok(Ok(connector)) = connector else {
            return Err(SendError::TlsSetupFailed);
        };
        let client = Client::builder(TokioExecutor::new())
            .pool_max_idle_per_host(0)
            .retry_canceled_requests(false)
            .http1_max_buf_size(32 * 1024)
            .http1_max_headers(64)
            .build(connector);
        client.request(wire).await
    } else {
        let client = Client::builder(TokioExecutor::new())
            .pool_max_idle_per_host(0)
            .retry_canceled_requests(false)
            .http1_max_buf_size(32 * 1024)
            .http1_max_headers(64)
            .build(HttpConnector::new());
        client.request(wire).await
    };
    response.map_err(|_| SendError::Transport)
}
