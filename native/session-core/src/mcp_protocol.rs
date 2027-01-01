//! Bounded MCP server subset compatible with the pinned Tauri stdio version.
//! A trusted local caller alone can review/grant a frozen typed projection;
//! JSON-RPC never opens the profile catalog, creates a grant, reads secrets,
//! connects SSH, launches a process, or receives terminal input/output.
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{self, MapAccess, SeqAccess, Visitor},
};
use serde_json::{Map, Value, json};
use std::{
    collections::BTreeSet,
    fmt,
    io::{self, BufRead, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

pub mod offline_snapshot;

pub const PROTOCOL_VERSION: &str = "2024-11-05";
pub const MAX_FRAME: usize = 64 * 1024;
pub const MAX_RESPONSE: usize = 128 * 1024;
pub const MAX_ROWS: usize = 64;
pub const MAX_FRAMES: usize = 1024;
const MAX_ID: usize = 128;
const GRANT_LIFETIME: Duration = Duration::from_secs(600);

const STATUS: &str = "get_nexaterm_mcp_status";
const LEGACY_STATUS: &str = "get_mxterm_mcp_status";
const LIST: &str = "list_connections";
const SEARCH: &str = "search_connections";
const GET: &str = "get_connection";

/// Deliberately not Profile/SavedProfile (those include routes, secret
/// references and local paths). This small type is the *entire* disclosure
/// projection, to be shown to the local reviewer before a grant.
#[derive(Clone, Eq, PartialEq, Serialize)]
pub struct ConnectionProjection {
    id: String,
    name: String,
    protocol: &'static str,
    host: String,
    port: u16,
    username: String,
    redacted: bool,
    // Only selected managed catalog rows may add this explicitly shown
    // organizer metadata. Offline V1 and synthetic fixture rows omit it.
    #[serde(skip_serializing_if = "Option::is_none")]
    group: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_favorite: Option<bool>,
}
impl ConnectionProjection {
    pub fn new(
        id: String,
        name: String,
        host: String,
        port: u16,
        username: String,
    ) -> Result<Self, ReviewError> {
        // Reuse native endpoint grammar without resolving/connecting.
        let address = format!("{host}:{port}");
        if !valid_id(&id)
            || !valid_text(&name, 128)
            || !valid_text(&username, 128)
            || host.len() > 255
            || !crate::profiles::valid_address(&address)
        {
            return Err(ReviewError::InvalidProjection);
        }
        Ok(Self {
            id,
            name,
            protocol: "ssh",
            host,
            port,
            username,
            redacted: true,
            group: None,
            is_favorite: None,
        })
    }
    pub(crate) fn with_organizer(
        mut self,
        group: String,
        favorite: bool,
    ) -> Result<Self, ReviewError> {
        if !group.is_empty() && !valid_text(&group, 128) {
            return Err(ReviewError::InvalidProjection);
        }
        self.group = Some(group);
        self.is_favorite = Some(favorite);
        Ok(self)
    }
}
pub(super) fn valid_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_ID
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}
fn valid_text(s: &str, max: usize) -> bool {
    !s.trim().is_empty()
        && s.len() <= max
        && !s.chars().any(|c| {
            c.is_control()
                || matches!(c,'\u{061c}'|'\u{200e}'|'\u{200f}'|'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
        })
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReviewError {
    InvalidProjection,
    DuplicateId,
    Capacity,
    Declined,
}
/// Move-only draft. Explicit approval must come from the trusted local
/// application, not a JSON-RPC argument. No method obtains a user's catalog.
pub struct SnapshotReview {
    rows: Vec<ConnectionProjection>,
    preview: String,
}
impl SnapshotReview {
    pub fn new(rows: Vec<ConnectionProjection>) -> Result<Self, ReviewError> {
        if rows.is_empty() || rows.len() > MAX_ROWS {
            return Err(ReviewError::Capacity);
        }
        let unique = rows.iter().map(|r| r.id.as_str()).collect::<BTreeSet<_>>();
        if unique.len() != rows.len() {
            return Err(ReviewError::DuplicateId);
        }
        let preview = serde_json::to_string_pretty(&rows).map_err(|_| ReviewError::Capacity)?;
        // Bound the nested text response including its escaping + a worst
        // supported identifier. Reject the whole snapshot; never truncate.
        let response = tool_success(
            Value::String("\\\"".repeat(MAX_ID / 2)),
            json!({"connections":rows}),
        );
        if serde_json::to_vec(&response)
            .map_err(|_| ReviewError::Capacity)?
            .len()
            > MAX_RESPONSE
        {
            return Err(ReviewError::Capacity);
        }
        Ok(Self { rows, preview })
    }
    pub fn preview(&self) -> &str {
        &self.preview
    }
    pub(crate) fn has_organizer(&self) -> bool {
        self.rows
            .iter()
            .any(|row| row.group.is_some() || row.is_favorite.is_some())
    }
    /// No approval means no grant. The owner must be kept alive by the
    /// trusted caller; dropping or revoking it invalidates the grant.
    pub fn approve(
        self,
        explicitly_approved: bool,
    ) -> Result<(SnapshotGrant, GrantOwner), ReviewError> {
        if !explicitly_approved {
            return Err(ReviewError::Declined);
        }
        if self.has_organizer() {
            return Err(ReviewError::InvalidProjection);
        }
        self.approve_inner(true)
    }
    // Actual bound manager calls this only with its private post-bind
    // TransportLife marker. It does not widen a previously approved grant.
    pub(crate) fn approve_bound(
        self,
        _admission: crate::mcp_managed::BoundGrantAdmission,
    ) -> Result<(SnapshotGrant, GrantOwner), ReviewError> {
        self.approve_inner(true)
    }
    fn approve_inner(
        self,
        explicitly_approved: bool,
    ) -> Result<(SnapshotGrant, GrantOwner), ReviewError> {
        if !explicitly_approved {
            return Err(ReviewError::Declined);
        }
        let live = Arc::new(AtomicBool::new(true));
        Ok((
            SnapshotGrant {
                rows: self.rows,
                live: live.clone(),
                expires: Instant::now() + GRANT_LIFETIME,
            },
            GrantOwner { live },
        ))
    }
}
pub struct GrantOwner {
    live: Arc<AtomicBool>,
}
impl GrantOwner {
    pub fn revoke(&self) {
        self.live.store(false, Ordering::Release);
    }
}
impl Drop for GrantOwner {
    fn drop(&mut self) {
        self.revoke();
    }
}
pub struct SnapshotGrant {
    rows: Vec<ConnectionProjection>,
    live: Arc<AtomicBool>,
    expires: Instant,
}
impl SnapshotGrant {
    fn active(&self) -> bool {
        self.active_at(Instant::now())
    }
    pub(crate) fn active_at(&self, now: Instant) -> bool {
        self.live.load(Ordering::Acquire) && now < self.expires
    }
    pub(super) fn contains_connection(&self, id: &str) -> bool {
        self.rows.iter().any(|row| row.id == id)
    }
    pub(crate) fn deadline(&self) -> Instant {
        self.expires
    }
}

// Value's default deserializer silently accepts duplicate object keys. A
// bounded input frame also uses a recursive strict visitor to reject them at
// every level. serde_json retains its default recursion limit.
struct StrictValue(Value);
impl<'de> Deserialize<'de> for StrictValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Strict;
        impl<'de> Visitor<'de> for Strict {
            type Value = StrictValue;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("JSON value with unique object keys")
            }
            fn visit_bool<E: de::Error>(self, v: bool) -> Result<Self::Value, E> {
                Ok(StrictValue(v.into()))
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(StrictValue(v.into()))
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(StrictValue(v.into()))
            }
            fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
                serde_json::Number::from_f64(v)
                    .map(|n| StrictValue(Value::Number(n)))
                    .ok_or_else(|| E::custom("invalid number"))
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(StrictValue(Value::String(v.to_owned())))
            }
            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(StrictValue(Value::String(v)))
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(StrictValue(Value::Null))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut values = Vec::new();
                while let Some(value) = seq.next_element::<StrictValue>()? {
                    values.push(value.0);
                }
                Ok(StrictValue(Value::Array(values)))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut values = Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    if values.contains_key(&key) {
                        return Err(de::Error::custom("duplicate object key"));
                    }
                    values.insert(key, map.next_value::<StrictValue>()?.0);
                }
                Ok(StrictValue(Value::Object(values)))
            }
        }
        deserializer.deserialize_any(Strict)
    }
}
fn exact_keys(o: &Map<String, Value>, names: &[&str]) -> bool {
    o.keys().all(|k| names.contains(&k.as_str()))
}
#[derive(Eq, PartialEq, Ord, PartialOrd)]
pub(super) enum RequestKey {
    Integer(i128),
    Text(String),
}
pub(super) fn request_key(value: &Value) -> Option<RequestKey> {
    match value {
        Value::String(s) if valid_text(s, MAX_ID) => Some(RequestKey::Text(s.clone())),
        Value::Number(n) => n
            .as_i64()
            .map(i128::from)
            .or_else(|| n.as_u64().map(i128::from))
            .map(RequestKey::Integer),
        _ => None,
    }
}
fn empty_params(params: Option<&Value>) -> bool {
    params.is_none_or(|p| p.as_object().is_some_and(Map::is_empty))
}
fn valid_initialize(params: Option<&Value>) -> bool {
    params.and_then(Value::as_object).is_some_and(|p| {
        exact_keys(p, &["protocolVersion", "capabilities", "clientInfo"])
            && p.get("protocolVersion")
                .and_then(Value::as_str)
                .is_some_and(|s| valid_text(s, 32))
            && p.get("capabilities").is_some_and(Value::is_object)
            && p.get("clientInfo")
                .and_then(Value::as_object)
                .is_some_and(|info| {
                    exact_keys(info, &["name", "version"])
                        && ["name", "version"].iter().all(|key| {
                            info.get(*key)
                                .and_then(Value::as_str)
                                .is_some_and(|s| valid_text(s, 128))
                        })
                })
    })
}
#[derive(Clone, Copy, Eq, PartialEq)]
enum State {
    New,
    AwaitInitialized,
    Ready,
    Closed,
}
struct Reply {
    value: Value,
    requires_grant: bool,
}
impl Reply {
    fn plain(value: Value) -> Self {
        Self {
            value,
            requires_grant: false,
        }
    }
}
/// Exact typed call extracted only by the existing strict Session codec,
/// after lifecycle and unique request-id admission. No shell command,
/// credentials, reply bytes, target endpoint or caller-supplied authority.
pub(super) struct DeferredMonitorCall {
    id: Value,
    selected_id: String,
}
impl DeferredMonitorCall {
    pub(super) fn key(&self) -> Option<RequestKey> {
        request_key(&self.id)
    }
    pub(super) fn selected_id(&self) -> &str {
        &self.selected_id
    }
    pub(super) fn response(
        self,
        snapshot: Option<&crate::remote_monitor::mcp_probe::ApprovedSnapshot>,
    ) -> Result<Vec<u8>, ()> {
        let response = match snapshot {
            Some(reviewed) => rpc_ok(
                self.id,
                json!({
                    "content":[{"type":"text","text":reviewed.json()}],
                    "isError":false,
                }),
            ),
            None => tool_error(self.id, "tool unavailable"),
        };
        let bytes = serde_json::to_vec(&response).map_err(|_| ())?;
        if bytes.len() > MAX_RESPONSE {
            return Err(());
        }
        Ok(bytes)
    }
}
enum Decoded {
    Immediate(Reply),
    Deferred(DeferredMonitorCall),
}
fn immediate(reply: Reply) -> Option<Decoded> {
    Some(Decoded::Immediate(reply))
}
pub(super) enum ManagedDispatch {
    Immediate(Option<Vec<u8>>),
    Deferred(DeferredMonitorCall),
}
/// One independent stdio session. Not a general MCP client or HTTP server.
pub struct Session {
    state: State,
    grant: Option<Arc<SnapshotGrant>>,
    seen: BTreeSet<RequestKey>,
    managed_policy: bool,
    offline_export: bool,
}
impl Default for Session {
    fn default() -> Self {
        Self {
            state: State::New,
            grant: None,
            seen: BTreeSet::new(),
            managed_policy: false,
            offline_export: false,
        }
    }
}
impl Session {
    pub fn with_grant(grant: SnapshotGrant) -> Self {
        Self {
            grant: Some(Arc::new(grant)),
            ..Self::default()
        }
    }
    // The transport policy is the only crate-internal bridge. Sharing the
    // immutable grant preserves the same expiry/revocation, not a new consent.
    pub(crate) fn managed(grant: Arc<SnapshotGrant>) -> Self {
        Self {
            grant: Some(grant),
            managed_policy: true,
            ..Self::default()
        }
    }
    pub(crate) fn negotiated(&self) -> bool {
        matches!(self.state, State::AwaitInitialized | State::Ready)
    }
    pub(crate) fn managed_frame(
        &mut self,
        frame: &[u8],
        bound: Option<&crate::mcp_managed::BoundFrame<'_>>,
    ) -> Option<Vec<u8>> {
        match self.managed_dispatch(frame, bound, None) {
            ManagedDispatch::Immediate(bytes) => bytes,
            // No offer is supplied by the metadata-only entry.
            ManagedDispatch::Deferred(_) => None,
        }
    }
    pub(super) fn managed_dispatch(
        &mut self,
        frame: &[u8],
        bound: Option<&crate::mcp_managed::BoundFrame<'_>>,
        offer: Option<&crate::mcp_managed::MonitorOffer<'_>>,
    ) -> ManagedDispatch {
        if !self.managed_policy || self.state == State::Closed || frame.len() > MAX_FRAME {
            return ManagedDispatch::Immediate(None);
        }
        let transport_bound = bound.is_some_and(|proof| proof.ready());
        let offer = if transport_bound { offer } else { None };
        match self.reply_with_transport(frame, transport_bound, offer) {
            Some(Decoded::Immediate(reply)) => ManagedDispatch::Immediate(Some(self.encode(reply))),
            Some(Decoded::Deferred(call)) => ManagedDispatch::Deferred(call),
            None => ManagedDispatch::Immediate(None),
        }
    }
    fn active_rows(&self) -> Option<&[ConnectionProjection]> {
        self.grant
            .as_ref()
            .filter(|g| g.active())
            .map(|g| g.rows.as_slice())
    }
    fn reply(&mut self, frame: &[u8]) -> Option<Reply> {
        match self.reply_with_transport(frame, false, None) {
            Some(Decoded::Immediate(reply)) => Some(reply),
            _ => None,
        }
    }
    fn reply_with_transport(
        &mut self,
        frame: &[u8],
        transport_bound: bool,
        offer: Option<&crate::mcp_managed::MonitorOffer<'_>>,
    ) -> Option<Decoded> {
        let parsed = match serde_json::from_slice::<StrictValue>(frame) {
            Ok(value) => value.0,
            Err(error) => {
                let (code, message) = if error.is_data() {
                    (-32600, "invalid request")
                } else {
                    (-32700, "parse error")
                };
                return immediate(Reply::plain(rpc_error(Value::Null, code, message)));
            }
        };
        let Some(object) = parsed.as_object() else {
            return immediate(Reply::plain(rpc_error(
                Value::Null,
                -32600,
                "invalid request",
            )));
        };
        // Strict envelope. A present null/invalid id is not a notification.
        let id = object.get("id");
        let key = id.and_then(request_key);
        let valid = id.is_none() || key.is_some();
        let echo = id.filter(|_| valid).cloned().unwrap_or(Value::Null);
        let method = object.get("method").and_then(Value::as_str);
        if !valid
            || !exact_keys(object, &["jsonrpc", "id", "method", "params"])
            || object.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
            || method.is_none_or(|s| {
                s.is_empty()
                    || s.len() > 64
                    || !s.bytes().all(|b| {
                        b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'.')
                    })
            })
        {
            return immediate(Reply::plain(rpc_error(echo, -32600, "invalid request")));
        }
        let method = method.expect("validated");
        let params = object.get("params");
        if id.is_none() {
            // Notifications cannot execute tools or mint grants. No reply.
            if method == "notifications/initialized"
                && self.state == State::AwaitInitialized
                && empty_params(params)
            {
                self.state = State::Ready;
            }
            return None;
        }
        // The ID is consumed for every valid request envelope, even if its
        // method/params/lifecycle are later rejected. Strings and integers
        // have distinct typed identity. No state change on a repeated ID.
        let key = key.expect("valid request id");
        if self.seen.len() >= MAX_FRAMES || !self.seen.insert(key) {
            return immediate(Reply::plain(rpc_error(
                echo,
                -32600,
                "duplicate or exhausted request id",
            )));
        }
        let answer = match method {
            "initialize" if self.state == State::New => {
                if !valid_initialize(params) {
                    return immediate(Reply::plain(rpc_error(echo, -32602, "invalid params")));
                }
                self.state = State::AwaitInitialized;
                // This baseline subset supports one negotiated version.
                rpc_ok(
                    echo,
                    json!({"protocolVersion":PROTOCOL_VERSION,
                    "serverInfo":{"name":if self.offline_export{"nexaterm-native-mcp-offline-snapshot"}else if transport_bound{"nexaterm-native-mcp-loopback"}else{"nexaterm-native-mcp-fixture"},"version":"0.1.0"},
                    "capabilities":{"tools":{}}}),
                )
            }
            "initialize" | "notifications/initialized" => {
                rpc_error(echo, -32600, "invalid lifecycle")
            }
            "ping" if self.state != State::New && self.state != State::Closed => {
                if empty_params(params) {
                    rpc_ok(echo, json!({}))
                } else {
                    rpc_error(echo, -32602, "invalid params")
                }
            }
            "tools/list" | "tools/call" if self.state != State::Ready => {
                rpc_error(echo, -32600, "not initialized")
            }
            "tools/list" => {
                if !empty_params(params) {
                    rpc_error(echo, -32602, "invalid params")
                } else {
                    let active = self.active_rows().is_some();
                    return immediate(Reply {
                        value: rpc_ok(echo, json!({"tools":schemas(active)})),
                        requires_grant: active,
                    });
                }
            }
            "tools/call" => {
                // Reuse this already-parsed strict envelope and consumed
                // unique typed request id. No second JSON parser. The
                // caller cannot mint MonitorOffer through any JSON field.
                if let Some(offer) = offer
                    && self.deferred_monitor_selected(params, offer)
                {
                    return Some(Decoded::Deferred(DeferredMonitorCall {
                        id: echo,
                        selected_id: offer.selected().to_owned(),
                    }));
                }
                return immediate(self.call(echo, params, transport_bound));
            }
            _ => rpc_error(echo, -32601, "method not found"),
        };
        immediate(Reply::plain(answer))
    }
    fn deferred_monitor_selected(
        &self,
        params: Option<&Value>,
        offer: &crate::mcp_managed::MonitorOffer<'_>,
    ) -> bool {
        let Some(rows) = self.active_rows() else {
            return false;
        };
        let Some(p) = params.and_then(Value::as_object) else {
            return false;
        };
        if !exact_keys(p, &["name", "arguments"])
            || p.get("name").and_then(Value::as_str) != Some("server_monitor")
        {
            return false;
        }
        let Some(args) = p.get("arguments").and_then(Value::as_object) else {
            return false;
        };
        exact_keys(args, &["connection_id"])
            && args
                .get("connection_id")
                .and_then(Value::as_str)
                .is_some_and(|id| {
                    valid_id(id) && id == offer.selected() && rows.iter().any(|row| row.id == id)
                })
    }
    fn call(&self, id: Value, params: Option<&Value>, transport_bound: bool) -> Reply {
        let Some(p) = params
            .and_then(Value::as_object)
            .filter(|p| exact_keys(p, &["name", "arguments"]))
        else {
            return Reply::plain(rpc_error(id, -32602, "invalid params"));
        };
        let Some(name) = p
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| valid_text(s, 64))
        else {
            return Reply::plain(rpc_error(id, -32602, "invalid params"));
        };
        let empty = Map::new();
        let args = match p.get("arguments") {
            None => &empty,
            Some(Value::Object(a)) => a,
            _ => return Reply::plain(rpc_error(id, -32602, "invalid params")),
        };
        let rows = self.active_rows();
        if matches!(name, STATUS | LEGACY_STATUS) {
            if !args.is_empty() {
                return Reply::plain(tool_error(id, "invalid arguments"));
            }
            let active = rows.is_some();
            let names = tool_names(active);
            let summary = rows.map(|r| json!({"connections":r.len()}));
            let mut status = json!({
                "enabled":true,"expose_connections":active,"ssh_operations_enabled":false,
                "allow_dangerous_commands":false,"stdio_only":!self.managed_policy,"remote_enabled":false,
                "tools":names,"read_only_snapshot":true,
                "fixture_scope":!self.offline_export && !transport_bound,"offline_snapshot":self.offline_export
            });
            // Keep existing offline and stdio fixture response shapes.
            // Bound here means only the actual authenticated numeric IPv4
            // loopback metadata listener; SSH tools remain unavailable.
            if self.managed_policy {
                status["transport_bound"] = transport_bound.into();
                status["loopback_only"] = transport_bound.into();
                status["listener_enabled"] = transport_bound.into();
            }
            return Reply {
                value: tool_success(id, json!({"status":status,"summary":summary})),
                requires_grant: active,
            };
        }
        let Some(rows) = rows else {
            return Reply::plain(tool_error(id, "tool unavailable"));
        };
        if !transport_bound
            && rows
                .iter()
                .any(|row| row.group.is_some() || row.is_favorite.is_some())
        {
            return Reply::plain(tool_error(id, "tool unavailable"));
        }
        let result = match name {
            LIST if args.is_empty() => Some(json!({"connections":rows})),
            SEARCH if exact_keys(args, &["query"]) => {
                let Some(q) = args
                    .get("query")
                    .and_then(Value::as_str)
                    .filter(|q| valid_text(q, 128))
                else {
                    return Reply::plain(tool_error(id, "invalid arguments"));
                };
                let q = q.trim().to_lowercase();
                Some(json!({"connections":rows.iter().filter(|r|[
                    r.id.as_str(),r.name.as_str(),r.host.as_str(),r.username.as_str(),r.group.as_deref().unwrap_or_default()
                ].iter().any(|text|text.to_lowercase().contains(&q))).collect::<Vec<_>>() }))
            }
            GET if exact_keys(args, &["connection_id"]) => {
                let Some(key) = args
                    .get("connection_id")
                    .and_then(Value::as_str)
                    .filter(|k| valid_id(k))
                else {
                    return Reply::plain(tool_error(id, "invalid arguments"));
                };
                rows.iter()
                    .find(|r| r.id == key)
                    .map(|row| json!({"connection":row}))
            }
            LIST | SEARCH | GET => return Reply::plain(tool_error(id, "invalid arguments")),
            _ => None,
        };
        match result {
            Some(result) => Reply {
                value: tool_success(id, result),
                requires_grant: true,
            },
            // Identical error for unknown/hidden ids and unavailable tools.
            None => Reply::plain(tool_error(id, "tool unavailable")),
        }
    }
    // Last check *before* encoding/writing. If revoke wins while bytes are
    // already being written, bytes cannot be retracted; outer owner closes
    // pipe. This fixture has no external data or asynchronous operation.
    fn encode(&self, reply: Reply) -> Vec<u8> {
        let id = reply.value.get("id").cloned().unwrap_or(Value::Null);
        let value = if reply.requires_grant && self.active_rows().is_none() {
            tool_error(id.clone(), "tool unavailable")
        } else {
            reply.value
        };
        let encoded = match serde_json::to_vec(&value) {
            Ok(bytes) if bytes.len() <= MAX_RESPONSE => bytes,
            _ => serde_json::to_vec(&rpc_error(id.clone(), -32603, "response limit"))
                .expect("small static error"),
        };
        // Recheck after serialization, immediately before handing bytes to
        // the writer. A later revocation still cannot retract written bytes.
        if reply.requires_grant && self.active_rows().is_none() {
            return serde_json::to_vec(&tool_error(id, "tool unavailable"))
                .expect("small static error");
        }
        encoded
    }
}
fn tool_names(active: bool) -> Vec<&'static str> {
    let mut names = vec![STATUS, LEGACY_STATUS];
    if active {
        names.extend([LIST, SEARCH, GET]);
    }
    names
}
fn schemas(active: bool) -> Vec<Value> {
    tool_names(active).into_iter().map(|name|{
        let (description,properties,required)=match name{
            STATUS=>("Get native bounded snapshot status.",json!({}),json!([])),
            LEGACY_STATUS=>("Legacy alias for native snapshot status.",json!({}),json!([])),
            LIST=>("List only reviewed, redacted snapshot rows.",json!({}),json!([])),
            SEARCH=>("Search the reviewed snapshot.",json!({"query":{"type":"string","maxLength":128}}),json!(["query"])),
            GET=>("Get one reviewed row by exact id.",json!({"connection_id":{"type":"string","maxLength":MAX_ID}}),json!(["connection_id"])),
            _=>unreachable!(),
        };
        json!({"name":name,"description":description,"inputSchema":{"type":"object","properties":properties,
            "required":required,"additionalProperties":false}})
    }).collect()
}
fn rpc_ok(id: Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":result})
}
fn rpc_error(id: Value, code: i64, message: &'static str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}
fn tool_success(id: Value, result: Value) -> Value {
    rpc_ok(
        id,
        json!({"content":[{"type":"text","text":result.to_string()}]}),
    )
}
fn tool_error(id: Value, message: &'static str) -> Value {
    rpc_ok(
        id,
        json!({"isError":true,"content":[{"type":"text","text":message}]}),
    )
}

enum Frame {
    Line(Vec<u8>),
    Eof,
    Partial,
    Oversize,
}
fn read_frame(reader: &mut impl BufRead) -> io::Result<Frame> {
    let mut line = Vec::new();
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            return Ok(if line.is_empty() {
                Frame::Eof
            } else {
                Frame::Partial
            });
        }
        let remaining = MAX_FRAME.saturating_sub(line.len());
        // Even a custom BufRead may expose a huge buffer. Inspect only
        // remaining+1 bytes; never scan the rest of a rejected frame.
        let inspected = &buf[..buf.len().min(remaining + 1)];
        let newline = inspected.iter().position(|b| *b == b'\n');
        let take = newline.unwrap_or(inspected.len());
        if take > remaining {
            // No unbounded discard/resync. The owner must close this stream.
            return Ok(Frame::Oversize);
        }
        line.extend_from_slice(&buf[..take]);
        reader.consume(take + usize::from(newline.is_some()));
        if newline.is_some() {
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            return Ok(Frame::Line(line));
        }
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StopReason {
    Eof,
    PartialFrame,
    FrameLimit,
    RequestLimit,
    AlreadyClosed,
}
/// Sequential NDJSON fixture transport. No startup listener, shell or catalog.
/// Blocking stdio cannot enforce idle time or force a hostile writer to
/// drain; production owner will require cancellable pipes + deadline.
pub fn serve(
    session: &mut Session,
    reader: &mut impl BufRead,
    writer: &mut impl Write,
) -> io::Result<StopReason> {
    if session.state == State::Closed {
        return Ok(StopReason::AlreadyClosed);
    }
    let result = serve_inner(session, reader, writer);
    // EOF/error/limit closes this session irreversibly, without replay.
    session.state = State::Closed;
    session.grant = None;
    result
}
fn send(writer: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    writer.write_all(bytes)?;
    writer.write_all(b"\n")?;
    writer.flush()
}
fn serve_inner(
    session: &mut Session,
    reader: &mut impl BufRead,
    writer: &mut impl Write,
) -> io::Result<StopReason> {
    for _ in 0..MAX_FRAMES {
        match read_frame(reader)? {
            Frame::Eof => return Ok(StopReason::Eof),
            Frame::Partial => {
                send(
                    writer,
                    &serde_json::to_vec(&rpc_error(Value::Null, -32700, "partial frame"))?,
                )?;
                return Ok(StopReason::PartialFrame);
            }
            Frame::Oversize => {
                send(
                    writer,
                    &serde_json::to_vec(&rpc_error(Value::Null, -32700, "frame limit"))?,
                )?;
                return Ok(StopReason::FrameLimit);
            }
            Frame::Line(line) => {
                if line.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                if let Some(reply) = session.reply(&line) {
                    let bytes = session.encode(reply);
                    send(writer, &bytes)?;
                }
            }
        }
    }
    Ok(StopReason::RequestLimit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufReader, Cursor};

    fn row(id: &str, name: &str) -> ConnectionProjection {
        ConnectionProjection::new(
            id.into(),
            name.into(),
            "fixture.invalid".into(),
            2222,
            "fixture-user".into(),
        )
        .unwrap()
    }
    fn init() -> Value {
        json!({"jsonrpc":"2.0","id":"init","method":"initialize","params":{
        "protocolVersion":PROTOCOL_VERSION,"capabilities":{},"clientInfo":{"name":"fixture","version":"1"}}})
    }
    fn initialized() -> Value {
        json!({"jsonrpc":"2.0","method":"notifications/initialized"})
    }
    fn rpc(id: Value, method: &str, params: Value) -> Value {
        json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
    }
    fn call(id: Value, name: &str, args: Value) -> Value {
        rpc(id, "tools/call", json!({"name":name,"arguments":args}))
    }
    fn run(session: &mut Session, values: &[Value]) -> (StopReason, Vec<Value>) {
        let input = values
            .iter()
            .map(|v| v.to_string() + "\n")
            .collect::<String>();
        let mut reader = BufReader::with_capacity(7, Cursor::new(input.as_bytes()));
        let mut output = vec![];
        let reason = serve(session, &mut reader, &mut output).unwrap();
        let responses = std::str::from_utf8(&output)
            .unwrap()
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        (reason, responses)
    }
    fn content(v: &Value) -> Value {
        serde_json::from_str(v["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    }
    fn approved() -> (Session, GrantOwner) {
        let review = SnapshotReview::new(vec![row("fixture-a", "Synthetic A 雪")]).unwrap();
        assert!(review.preview().contains("Synthetic A 雪"));
        let (grant, owner) = review.approve(true).unwrap();
        (Session::with_grant(grant), owner)
    }
    #[test]
    fn enriched_projection_never_enters_offline_v1_or_unbound_stdio() {
        let projection = row("fixture-a", "Synthetic Group Row")
            .with_organizer("Synthetic Group".into(), true)
            .unwrap();
        let snapshot = SnapshotReview::new(vec![projection.clone()]).unwrap();
        assert!(matches!(
            snapshot.approve(false),
            Err(ReviewError::Declined)
        ));
        let snapshot = SnapshotReview::new(vec![projection.clone()]).unwrap();
        assert!(matches!(
            snapshot.approve(true),
            Err(ReviewError::InvalidProjection)
        ));
        let snapshot = SnapshotReview::new(vec![projection]).unwrap();
        assert!(matches!(
            offline_snapshot::OfflineSnapshotReview::new(snapshot, "fixture".into(), 120),
            Err(offline_snapshot::OfflineError::InvalidReview)
        ));
    }
    #[test]
    fn exact_approved_snapshot_real_ndjson_selects_only_granted_rows() {
        let (mut s, _owner) = approved();
        let (stop, out) = run(
            &mut s,
            &[
                init(),
                initialized(),
                rpc(json!(1), "tools/list", json!({})),
                call(json!(2), STATUS, json!({})),
                call(json!(3), LEGACY_STATUS, json!({})),
                call(json!(4), LIST, json!({})),
                call(json!("search"), SEARCH, json!({"query":"synthetic a"})),
                call(json!(6), GET, json!({"connection_id":"fixture-a"})),
                call(json!(7), GET, json!({"connection_id":"fixture-hidden-b"})),
                call(json!(8), GET, json!({"connection_id":"fixture-unknown"})),
                call(
                    json!(9),
                    "execute_command",
                    json!({"command":"DO_NOT_ECHO_SYNTHETIC"}),
                ),
                call(json!(10), LIST, json!({"password":"DO_NOT_ECHO_SYNTHETIC"})),
                rpc(json!(11), "ping", json!({})),
            ],
        );
        assert_eq!(stop, StopReason::Eof);
        assert_eq!(out.len(), 12);
        assert_eq!(out[0]["id"], "init");
        assert_eq!(out[0]["result"]["protocolVersion"], PROTOCOL_VERSION);
        let tools = out[1]["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 5);
        assert!(
            tools
                .iter()
                .all(|t| t["inputSchema"]["additionalProperties"] == false)
        );
        assert_eq!(content(&out[2]), content(&out[3]));
        assert_eq!(content(&out[2])["summary"]["connections"], 1);
        let list = content(&out[4]);
        assert_eq!(list["connections"].as_array().unwrap().len(), 1);
        assert_eq!(list["connections"][0]["id"], "fixture-a");
        assert_eq!(list["connections"][0]["protocol"], "ssh");
        assert_eq!(content(&out[5]), list);
        assert_eq!(content(&out[6])["connection"], list["connections"][0]);
        assert_eq!(out[7]["result"], out[8]["result"]);
        for invalid in &out[7..11] {
            assert_eq!(invalid["result"]["isError"], true);
        }
        let wire = out.iter().map(Value::to_string).collect::<String>();
        assert!(!wire.contains("fixture-hidden-b") && !wire.contains("DO_NOT_ECHO_SYNTHETIC"));
        for field in [
            "identity",
            "host_key",
            "vault_password_ref",
            "proxy",
            "notes",
            "credential_id",
            "initial_dir",
        ] {
            assert!(list["connections"][0].get(field).is_none());
        }
        assert_eq!(out[11]["result"], json!({}));
        let (stop, out) = run(&mut s, &[init()]);
        assert_eq!(stop, StopReason::AlreadyClosed);
        assert!(out.is_empty());
    }
    #[test]
    fn no_grant_or_decline_is_status_only_and_rpc_cannot_mint_grant() {
        assert!(matches!(
            SnapshotReview::new(vec![row("a", "A")])
                .unwrap()
                .approve(false),
            Err(ReviewError::Declined)
        ));
        let mut s = Session::default();
        let (_, out) = run(
            &mut s,
            &[
                init(),
                initialized(),
                rpc(json!(1), "tools/list", json!({})),
                call(json!(2), STATUS, json!({})),
                call(json!(3), LIST, json!({"approve":true})),
                rpc(json!(4), "grant", json!({"rows":[{"id":"spoof"}]})),
                call(json!(5), GET, json!({"connection_id":"a"})),
            ],
        );
        assert_eq!(out[1]["result"]["tools"].as_array().unwrap().len(), 2);
        assert_eq!(content(&out[2])["summary"], Value::Null);
        assert_eq!(content(&out[2])["status"]["expose_connections"], false);
        assert_eq!(out[3]["result"]["isError"], true);
        assert_eq!(out[4]["error"]["code"], -32601);
        assert_eq!(out[5]["result"]["isError"], true);
    }
    #[test]
    fn lifecycle_notifications_and_strict_rpc_envelope() {
        let (mut s, _owner) = approved();
        let (_, out) = run(
            &mut s,
            &[
                call(json!(1), LIST, json!({})),
                initialized(), // too early, ignored
                rpc(json!(2), "tools/list", json!({})),
                init(),
                init(), // second initialize rejected
                rpc(json!(3), "tools/list", json!({})),
                rpc(json!(4), "notifications/initialized", json!({})), // request, not notification
                initialized(),
                json!({"jsonrpc":"2.0","method":"tools/call","params":{"name":GET,"arguments":{"connection_id":"fixture-a"}}}),
                json!({"jsonrpc":"2.0","method":"unknown"}),
                rpc(json!(-1), "tools/list", json!({})),
                rpc(json!(8), "tools/list", json!({"cursor":"unsupported"})),
            ],
        );
        assert_eq!(out.len(), 8);
        assert_eq!(out[0]["error"]["code"], -32600);
        assert_eq!(out[1]["error"]["code"], -32600);
        assert!(out[2].get("result").is_some());
        assert_eq!(out[3]["error"]["code"], -32600);
        assert_eq!(out[4]["error"]["code"], -32600);
        assert_eq!(out[5]["error"]["code"], -32600);
        assert_eq!(out[6]["id"], -1);
        assert_eq!(out[6]["result"]["tools"].as_array().unwrap().len(), 5);
        assert_eq!(out[7]["error"]["code"], -32602);
    }
    #[test]
    fn request_ids_are_typed_unique_and_duplicate_does_not_change_handshake() {
        let (mut s, _owner) = approved();
        let mut numeric = init();
        numeric["id"] = json!(7);
        // Consume id 7 with a valid request envelope, even if wrong lifecycle.
        let bad = s
            .reply(call(json!(7), LIST, json!({})).to_string().as_bytes())
            .unwrap();
        assert_eq!(bad.value["error"]["code"], -32600);
        let duplicate = s.reply(numeric.to_string().as_bytes()).unwrap();
        assert_eq!(
            duplicate.value["error"]["message"],
            "duplicate or exhausted request id"
        );
        assert!(s.state == State::New);
        assert!(s.reply(initialized().to_string().as_bytes()).is_none());
        assert!(s.state == State::New);
        // Text "7" is distinct from integer 7.
        let mut text = init();
        text["id"] = json!("7");
        let init = s.reply(text.to_string().as_bytes()).unwrap();
        assert_eq!(init.value["id"], "7");
        assert!(s.state == State::AwaitInitialized);
        assert!(s.reply(initialized().to_string().as_bytes()).is_none());
        assert!(s.state == State::Ready);
        let duplicate = s
            .reply(call(json!("7"), LIST, json!({})).to_string().as_bytes())
            .unwrap();
        assert_eq!(duplicate.value["error"]["code"], -32600);
        let first = s
            .reply(rpc(json!(9), "ping", json!({})).to_string().as_bytes())
            .unwrap();
        assert_eq!(first.value["result"], json!({}));
        let reused = s
            .reply(
                call(json!(9), GET, json!({"connection_id":"fixture-a"}))
                    .to_string()
                    .as_bytes(),
            )
            .unwrap();
        assert_eq!(reused.value["error"]["code"], -32600);
        assert!(!reused.value.to_string().contains("fixture-a"));
        let distinct = s
            .reply(
                call(json!("9"), GET, json!({"connection_id":"fixture-a"}))
                    .to_string()
                    .as_bytes(),
            )
            .unwrap();
        assert_eq!(content(&distinct.value)["connection"]["id"], "fixture-a");
        assert!(s.state == State::Ready);
        assert_eq!(s.seen.len(), 4);
    }
    #[test]
    fn negotiation_returns_only_supported_version_and_preserves_bounded_id() {
        let mut session = Session::default();
        let mut start = init();
        start["params"]["protocolVersion"] = json!("2025-06-18");
        let id = "\\\"".repeat(MAX_ID / 2);
        let (_, out) = run(
            &mut session,
            &[start, rpc(json!(id), "ping", json!({})), initialized()],
        );
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["result"]["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(out[1]["id"], id);
    }
    #[test]
    fn malformed_duplicate_keys_oversized_ids_no_raw_echo() {
        let (mut s, _owner) = approved();
        let mut input = vec![];
        for frame in [
            br#"{"jsonrpc":"2.0","id":1,"method":"ping","method":"tools/call"}"#.as_slice(),
            br#"{"jsonrpc":"2.0","id":"BAD","method":"tools/call","params":{"name":"get_connection","arguments":{"connection_id":"SYNTHETIC_SECRET","connection_id":"a"}}}"#,
            br#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#,
            br#"{"jsonrpc":"2.0","id":1.25,"method":"ping"}"#,
            br#"{"jsonrpc":"2.0","id":1,"method":"ping","extra":true}"#,
            br#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#,
            b"\xff",
            b"{not-json SYNTHETIC_SECRET",
            br#"{"jsonrpc":"2.0","id":1,"method":"bad method"}"#,
        ]{
            input.extend_from_slice(frame);input.push(b'\n');
        }
        input.extend_from_slice(
            rpc(json!("x".repeat(MAX_ID + 1)), "ping", json!({}))
                .to_string()
                .as_bytes(),
        );
        input.push(b'\n');
        let mut nested = "[".repeat(180);
        nested.push_str("null");
        nested.push_str(&"]".repeat(180));
        nested.push('\n');
        input.extend_from_slice(nested.as_bytes());
        let mut reader = Cursor::new(input);
        let mut output = Vec::new();
        assert_eq!(
            serve(&mut s, &mut reader, &mut output).unwrap(),
            StopReason::Eof
        );
        let text = String::from_utf8(output).unwrap();
        assert!(!text.contains("SYNTHETIC_SECRET") && !text.contains(&"x".repeat(MAX_ID + 1)));
        let out = text
            .lines()
            .map(|s| serde_json::from_str::<Value>(s).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(out.len(), 11);
        assert!(out.iter().all(|v| v.get("error").is_some()));
        assert_eq!(out[0]["error"]["code"], -32600);
        assert_eq!(out[1]["id"], Value::Null);
        assert_eq!(out[2]["id"], Value::Null);
        assert_eq!(out[3]["id"], Value::Null);
        assert_eq!(out[6]["error"]["code"], -32700);
    }
    #[test]
    fn revoke_and_owner_drop_or_expiry_stop_disclosure_even_after_response_prepared() {
        let (mut s, owner) = approved();
        s.reply(init().to_string().as_bytes()).unwrap();
        assert!(s.reply(initialized().to_string().as_bytes()).is_none());
        let reply = s
            .reply(call(json!("one"), LIST, json!({})).to_string().as_bytes())
            .unwrap();
        assert!(reply.requires_grant);
        owner.revoke();
        let encoded = s.encode(reply);
        let response: Value = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(response["id"], "one");
        assert_eq!(response["result"]["isError"], true);
        assert!(!String::from_utf8(encoded).unwrap().contains("fixture-a"));
        assert!(s.active_rows().is_none());
        let (s, owner) = approved();
        drop(owner);
        assert!(s.active_rows().is_none());
        let (mut s, _owner) = approved();
        Arc::get_mut(s.grant.as_mut().unwrap()).unwrap().expires = Instant::now();
        assert!(s.active_rows().is_none());
    }
    #[test]
    fn bounded_frame_and_response_and_request_limits_close_without_resync() {
        let mut oversized = vec![b'x'; MAX_FRAME + 2];
        oversized.extend_from_slice(b"\n");
        oversized.extend_from_slice(init().to_string().as_bytes());
        oversized.push(b'\n');
        let mut reader = Cursor::new(oversized);
        let mut out = vec![];
        let mut s = Session::default();
        assert_eq!(
            serve(&mut s, &mut reader, &mut out).unwrap(),
            StopReason::FrameLimit
        );
        assert!(reader.position() <= MAX_FRAME as u64);
        assert_eq!(String::from_utf8(out).unwrap().lines().count(), 1);
        let mut s = Session::default();
        let mut reader = BufReader::with_capacity(
            31,
            Cursor::new([vec![b' '; MAX_FRAME], b"\n".to_vec()].concat()),
        );
        let mut out = vec![];
        assert_eq!(
            serve(&mut s, &mut reader, &mut out).unwrap(),
            StopReason::Eof
        );
        assert!(out.is_empty());
        let mut s = Session::default();
        let mut reader = Cursor::new(init().to_string());
        assert_eq!(
            serve(&mut s, &mut reader, &mut out).unwrap(),
            StopReason::PartialFrame
        );
        assert_eq!(String::from_utf8(out).unwrap().lines().count(), 1);
        let mut s = Session::default();
        let mut reader = Cursor::new(vec![b'\n'; MAX_FRAMES + 1]);
        let mut out = vec![];
        assert_eq!(
            serve(&mut s, &mut reader, &mut out).unwrap(),
            StopReason::RequestLimit
        );
        assert_eq!(reader.position(), MAX_FRAMES as u64);
        assert!(out.is_empty());
        let s = Session::default();
        let large = Reply::plain(rpc_ok(json!("id"), json!("a".repeat(MAX_RESPONSE + 1))));
        let bytes = s.encode(large);
        assert!(bytes.len() < MAX_RESPONSE);
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["id"], "id");
        assert_eq!(v["error"]["code"], -32603);
    }
    #[test]
    fn projection_validation_and_output_bound_no_hidden_paths() {
        assert!(matches!(
            SnapshotReview::new(vec![]),
            Err(ReviewError::Capacity)
        ));
        assert!(matches!(
            SnapshotReview::new(vec![row("same", "A"), row("same", "B")]),
            Err(ReviewError::DuplicateId)
        ));
        let too_many = (0..=MAX_ROWS)
            .map(|i| row(&format!("id-{i}"), "A"))
            .collect::<Vec<_>>();
        assert!(matches!(
            SnapshotReview::new(too_many),
            Err(ReviewError::Capacity)
        ));
        for (id, name, host, port, user) in [
            ("bad/id", "A", "ok.invalid", 22, "user"),
            ("id", "bad\u{202e}", "ok.invalid", 22, "user"),
            ("id", "A", "user@host", 22, "user"),
            ("id", "A", "ok.invalid", 0, "user"),
            ("id", "A", "ok.invalid", 22, "user\n"),
        ] {
            assert!(
                ConnectionProjection::new(id.into(), name.into(), host.into(), port, user.into())
                    .is_err()
            );
        }
        assert!(
            ConnectionProjection::new(
                "id".into(),
                "Fixture".into(),
                "[::1]".into(),
                22,
                "user".into()
            )
            .is_ok()
        );
    }
    #[test]
    fn broken_writer_irreversibly_closes_session() {
        struct Broken;
        impl Write for Broken {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "fixture"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let (mut s, _owner) = approved();
        let mut input = Cursor::new(init().to_string() + "\n");
        assert!(serve(&mut s, &mut input, &mut Broken).is_err());
        assert!(s.active_rows().is_none());
        let mut input = Cursor::new(init().to_string() + "\n");
        let mut out = vec![];
        assert_eq!(
            serve(&mut s, &mut input, &mut out).unwrap(),
            StopReason::AlreadyClosed
        );
        assert!(out.is_empty());
    }
}
