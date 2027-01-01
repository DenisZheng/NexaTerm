//! One explicitly reviewed, key-only SSH hop. The parent transport is retained
//! for the entire final session; no intermediate shell, no direct fallback.
use super::{CLOSE_LIMIT, Pin, SshClient, StartError, authenticate, connect_authenticated};
use crate::{AttemptInputs, Target, TargetAuth};
use russh::{Disconnect, client};
use std::{
    ops::Deref,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

/// Own both handles. The final server alone receives terminal/SFTP/exec.
/// On cancellation/drop the connection worker's runtime retires both tasks.
pub(super) struct SessionOwner {
    final_client: SshClient,
    parent: Option<SshClient>,
}
impl SessionOwner {
    pub(super) fn direct(final_client: SshClient) -> Self {
        Self {
            final_client,
            parent: None,
        }
    }

    pub(super) async fn close(&self) {
        disconnect(&self.final_client).await;
        if let Some(parent) = &self.parent {
            disconnect(parent).await;
        }
    }
}
impl Deref for SessionOwner {
    type Target = SshClient;
    fn deref(&self) -> &SshClient {
        &self.final_client
    }
}

async fn disconnect(handle: &SshClient) {
    let _ = timeout(
        CLOSE_LIMIT,
        handle.disconnect(Disconnect::ByApplication, "", ""),
    )
    .await;
}

fn node_error(role: &str, error: StartError) -> StartError {
    match error {
        StartError::Failed(e) => StartError::Failed(format!("{role}：{e}")),
        // B1 does not display an ambiguous password/passphrase prompt for
        // either node. A later slice will bind inputs to specific node roles.
        _ => StartError::Failed(format!("{role}需要额外认证；该单跳切片仅支持无口令私钥。")),
    }
}

pub(super) fn destination_endpoint(address: &str) -> Result<(String, u32), StartError> {
    if !crate::profiles::valid_address(address) {
        return Err("跳板目标地址无效。".into());
    }
    let (host, port) = address
        .rsplit_once(':')
        .ok_or_else(|| StartError::from("跳板目标地址无效。"))?;
    let host = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    let port = port
        .parse::<u16>()
        .map_err(|_| StartError::from("跳板目标端口无效。"))?;
    // Host string is sent to the authenticated parent to resolve, never to a
    // local resolver/socket. valid_address strictly validates DNS/IP syntax.
    Ok((host.to_owned(), u32::from(port)))
}

pub(super) async fn connect(
    parent: Target,
    target: Target,
    credentials: AttemptInputs,
    cancel: &CancellationToken,
) -> Result<SessionOwner, StartError> {
    // Defense in depth: public reviewed caller also checks the complete
    // snapshots before a worker is allocated.
    if parent.proxy.is_some()
        || target.proxy.is_some()
        || !matches!(parent.auth, TargetAuth::PrivateKey(_))
        || !matches!(target.auth, TargetAuth::PrivateKey(_))
        || credentials.proxy.is_some()
        || credentials.ssh.is_some()
        || parent.address == target.address
    {
        return Err("单跳切片只接受两个独立的直连、无口令私钥节点。".into());
    }
    let (host, port) = destination_endpoint(&target.address)?;
    let parent = connect_authenticated(parent, AttemptInputs::new(), cancel)
        .await
        .map_err(|e| node_error("跳板", e))?;
    if cancel.is_cancelled() {
        disconnect(&parent).await;
        return Err("跳板连接已取消。".into());
    }
    let result = async {
        // No target TCP socket locally. The authenticated parent must approve
        // the exact direct-tcpip channel before starting the target handshake.
        let channel = parent
            .channel_open_direct_tcpip(host, port, "127.0.0.1", 0)
            .await
            .map_err(|_| StartError::from("跳板未打开目标通道；未尝试直连。"))?;
        if cancel.is_cancelled() {
            let _ = timeout(CLOSE_LIMIT, channel.close()).await;
            return Err("跳板连接已取消。".into());
        }
        let mut config = client::Config::default();
        config.keepalive_interval = Some(Duration::from_secs(15));
        config.nodelay = true;
        let config = Arc::new(config);
        let rejected = Arc::new(Mutex::new(None));
        let pin = Pin {
            expected: target.host_key,
            rejected: rejected.clone(),
            remote_forward: None,
            x11: None,
        };
        let mut final_client = client::connect_stream(config, channel.into_stream(), pin)
            .await
            .map_err(|_| match rejected.lock().unwrap().as_ref() {
                Some(actual) => StartError::Failed(format!(
                    "目标：主机指纹不匹配，已拒绝登录。服务器返回：{actual}"
                )),
                None => StartError::from("目标 SSH 握手失败；未尝试直连。"),
            })?;
        if cancel.is_cancelled() {
            disconnect(&final_client).await;
            return Err("跳板连接已取消。".into());
        }
        // Only after this node's fresh trusted host-key check may its own
        // reviewed private key be opened/decrypted.
        if let Err(error) = authenticate(&mut final_client, target.user, target.auth, None).await {
            disconnect(&final_client).await;
            return Err(node_error("目标", error));
        }
        Ok(final_client)
    }
    .await;
    match result {
        Ok(final_client) => Ok(SessionOwner {
            final_client,
            parent: Some(parent),
        }),
        Err(error) => {
            disconnect(&parent).await;
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn child_host_format_never_rewrites_or_locally_resolves() {
        assert_eq!(
            destination_endpoint("internal.invalid:2200").ok().unwrap(),
            ("internal.invalid".into(), 2200)
        );
        assert_eq!(
            destination_endpoint("[::1]:22").ok().unwrap(),
            ("::1".into(), 22)
        );
        assert!(destination_endpoint("host:0").is_err());
        assert!(destination_endpoint("user@host:22").is_err());
        assert!(destination_endpoint("host:22\n").is_err());
    }
}
