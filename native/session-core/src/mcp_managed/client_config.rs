//! Formatting only for an explicitly reviewed live loopback MCP disclosure.
//! No process, file, service, clipboard or bearer lookup. The trusted UI
//! additionally checks its exact worker receipt and calls BearerSecret's
//! own one-shot live disclosure before handing the result to a sink.
use super::{TOKEN_LEN, token_shape};
use serde::Serialize;
use std::net::{Ipv4Addr, SocketAddrV4};
use zeroize::Zeroizing;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CopyFormat {
    RawBearer,
    StreamableHttp,
}

fn valid_endpoint(endpoint: SocketAddrV4) -> bool {
    *endpoint.ip() == Ipv4Addr::LOCALHOST && endpoint.port() != 0
}

#[derive(Serialize)]
struct ClientConfig<'a> {
    #[serde(rename = "mcpServers")]
    servers: ServerMap<'a>,
}
#[derive(Serialize)]
struct ServerMap<'a> {
    nexaterm: Server<'a>,
}
#[derive(Serialize)]
struct Server<'a> {
    #[serde(rename = "type")]
    transport: &'static str,
    url: String,
    headers: Headers<'a>,
}
#[derive(Serialize)]
struct Headers<'a> {
    #[serde(rename = "Authorization")]
    authorization: &'a str,
}

fn streamable_http_config(endpoint: SocketAddrV4, authorization: &str) -> Option<String> {
    if !valid_endpoint(endpoint) {
        return None;
    }
    let config = ClientConfig {
        servers: ServerMap {
            nexaterm: Server {
                transport: "streamable-http",
                url: format!("http://{endpoint}/mcp"),
                headers: Headers { authorization },
            },
        },
    };
    serde_json::to_string_pretty(&config).ok()
}

/// Same actual JSON shape as the eventual explicit clipboard payload, but
/// no token is looked up, rendered or stored for the preview.
pub fn preview(endpoint: SocketAddrV4) -> Option<String> {
    streamable_http_config(endpoint, "Bearer <ONE-SHOT-BEARER>")
}

impl CopyFormat {
    /// The user chooses one format, with the exact disclosed token from
    /// BearerSecret and its exact ready IPv4 loopback endpoint. The payload
    /// is handed directly to the supplied explicit sink, not retained.
    pub fn deliver(self, endpoint: SocketAddrV4, token: &str, sink: impl FnOnce(String)) -> bool {
        if !valid_endpoint(endpoint) || !token_shape(token.as_bytes(), TOKEN_LEN) {
            return false;
        }
        let data = match self {
            Self::RawBearer => token.to_owned(),
            Self::StreamableHttp => {
                // Avoid an intermediate non-zeroizing JSON Value containing
                // token copies. The final clipboard string and serializer /
                // platform buffers are intentional disclosures, not claimed
                // zeroized or retractable.
                let authorization = Zeroizing::new(format!("Bearer {token}"));
                let Some(data) = streamable_http_config(endpoint, &authorization) else {
                    return false;
                };
                data
            }
        };
        sink(data);
        true
    }
}

/// Pure local admission facts; no service or token authority comes from
/// these booleans. Caller derives them from the current presentation and
/// exact pending worker receipt; BearerSecret checks live authority again.
#[derive(Clone, Copy)]
pub struct CopyGate {
    pub same_context: bool,
    pub active_window: bool,
    pub exact_pending: bool,
    pub exact_ready: bool,
    pub unexpired: bool,
}
impl CopyGate {
    /// Both formats share one claim bit for a single service generation.
    /// Claim before disclosure, including failures; only actual worker
    /// rotation receipt can reset it. A stale receipt makes no claim.
    pub fn claim(self, copied: &mut bool, endpoint: SocketAddrV4) -> bool {
        if *copied
            || !valid_endpoint(endpoint)
            || !self.same_context
            || !self.active_window
            || !self.exact_pending
            || !self.exact_ready
            || !self.unexpired
        {
            return false;
        }
        *copied = true;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn endpoint(port: u16) -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)
    }
    fn all_current() -> CopyGate {
        CopyGate {
            same_context: true,
            active_window: true,
            exact_pending: true,
            exact_ready: true,
            unexpired: true,
        }
    }
    #[test]
    fn exact_config_json_and_preview_without_raw_bearer() {
        let token = "Ab_09-".repeat(7) + "A";
        let mut written = Vec::new();
        assert!(
            CopyFormat::StreamableHttp.deliver(endpoint(65535), &token, |data| written.push(data))
        );
        assert_eq!(written.len(), 1);
        assert_eq!(
            serde_json::from_str::<Value>(&written[0]).unwrap(),
            json!({"mcpServers":{"nexaterm":{
                "type":"streamable-http",
                "url":"http://127.0.0.1:65535/mcp",
                "headers":{"Authorization":format!("Bearer {token}")}
            }}})
        );
        let shown = preview(endpoint(65535)).unwrap();
        assert!(!shown.contains(&token));
        assert_eq!(shown.replace("<ONE-SHOT-BEARER>", &token), written[0]);
        assert!(written[0].starts_with("{\n  \"mcpServers\":"));
        // Serializer handles JSON escaping independently; real input rejects
        // quotes, slashes, backslashes or CR/LF before payload construction.
        let escaped = streamable_http_config(endpoint(7), "Bearer synthetic\"\\\n").unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&escaped).unwrap()["mcpServers"]["nexaterm"]["headers"]["Authorization"],
            "Bearer synthetic\"\\\n"
        );
    }

    #[test]
    fn invalid_endpoint_or_bearer_never_reaches_fake_sink() {
        let token = "A".repeat(TOKEN_LEN);
        for invalid in [
            endpoint(0),
            SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 2), 8765),
            SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 8765),
            SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 8765),
        ] {
            assert!(preview(invalid).is_none());
            for format in [CopyFormat::RawBearer, CopyFormat::StreamableHttp] {
                assert!(!format.deliver(invalid, &token, |_| panic!("invalid endpoint disclosed")));
                let mut copied = false;
                assert!(!all_current().claim(&mut copied, invalid));
                assert!(!copied);
            }
        }
        for invalid in [
            "".to_owned(),
            "X".repeat(TOKEN_LEN - 1),
            "X".repeat(TOKEN_LEN + 1),
            "X".repeat(TOKEN_LEN - 1) + "\n",
            "X".repeat(TOKEN_LEN - 1) + "\"",
            "X".repeat(TOKEN_LEN - 1) + "/",
        ] {
            for format in [CopyFormat::RawBearer, CopyFormat::StreamableHttp] {
                assert!(!format.deliver(endpoint(8765), &invalid, |_| panic!(
                    "invalid token disclosed"
                )));
            }
        }
    }

    #[test]
    fn actual_move_only_bearer_disclosure_rejects_rotated_secret_before_formatting() {
        use super::super::{ManagedReview, PolicyError};
        use crate::mcp_protocol::{ConnectionProjection, SnapshotReview};
        let projection = ConnectionProjection::new(
            "synthetic".into(),
            "Synthetic".into(),
            "fixture.invalid".into(),
            22,
            "fixture".into(),
        )
        .unwrap();
        let snapshot = SnapshotReview::new(vec![projection]).unwrap();
        let review = ManagedReview::new(
            std::num::NonZeroU16::new(8765).unwrap(),
            "synthetic".into(),
            snapshot,
        )
        .unwrap();
        // Pure policy fixture, deliberately no actual listener or user token.
        let (owner, _, old) = review.approve(true).unwrap();
        let secret = old.reveal(&owner).unwrap();
        let next = owner.rotate(1, true).unwrap();
        let mut writes = Vec::new();
        assert!(matches!(
            secret.disclose(|token| CopyFormat::StreamableHttp.deliver(
                endpoint(8765),
                token,
                |payload| writes.push(payload)
            )),
            Err(PolicyError::Retired)
        ));
        assert!(writes.is_empty());
        let secret = next.reveal(&owner).unwrap();
        let mut claim = false;
        assert!(all_current().claim(&mut claim, endpoint(8765)));
        assert!(
            secret
                .disclose(|token| CopyFormat::StreamableHttp.deliver(
                    endpoint(8765),
                    token,
                    |payload| writes.push(payload)
                ))
                .unwrap()
        );
        assert_eq!(writes.len(), 1);
        assert!(!all_current().claim(&mut claim, endpoint(8765)));
        // A new token rotates rather than issuing a second copy of this token.
        owner.stop();
    }

    #[test]
    fn both_formats_share_single_claim_and_stale_receipts_never_write() {
        let token = "A".repeat(TOKEN_LEN);
        let mut copied = false;
        let mut written = Vec::new();
        let current = all_current();
        for gate in [
            CopyGate {
                same_context: false,
                ..current
            },
            CopyGate {
                active_window: false,
                ..current
            },
            CopyGate {
                exact_pending: false,
                ..current
            },
            CopyGate {
                exact_ready: false,
                ..current
            },
            CopyGate {
                unexpired: false,
                ..current
            },
        ] {
            if gate.claim(&mut copied, endpoint(1)) {
                CopyFormat::StreamableHttp.deliver(endpoint(1), &token, |s| written.push(s));
            }
        }
        assert!(!copied);
        assert!(written.is_empty());
        if current.claim(&mut copied, endpoint(1)) {
            CopyFormat::RawBearer.deliver(endpoint(1), &token, |s| written.push(s));
        }
        // Duplicate receipt or a switch to the other copy format has no
        // authority, even with otherwise-current admission facts.
        if current.claim(&mut copied, endpoint(1)) {
            CopyFormat::StreamableHttp.deliver(endpoint(1), &token, |s| written.push(s));
        }
        assert_eq!(written, [token]);
        // A new generation is separately initiated and its receipt resets
        // the claim bit. An old receipt still fails exact_ready.
        copied = false;
        let stale = CopyGate {
            exact_ready: false,
            ..current
        };
        assert!(!stale.claim(&mut copied, endpoint(1)));
        assert!(current.claim(&mut copied, endpoint(1)));
        assert!(!current.claim(&mut copied, endpoint(1)));
    }
}
