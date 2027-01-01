//! Device-local non-SSH protocol templates. Loading is inert; only validates
//! a bounded document and pure typed fields. No credential, executable path,
//! arbitrary runner arguments, device enumeration/open, network or launch.
//! External RDP/VNC remain launcher modes; V3 strict VNC stores only inert
//! identity metadata for a separate TLS-first review; V4 adds inert strict RDP.
use super::{
    Group, GroupId, Organization, Organizer, ProfileId, RECENT_LIMIT, lower_hex, ordinary_path,
    query_contains_password, writer_lock,
};
use crate::{
    external_desktop::{Protocol, RunnerKind, template_endpoint},
    local_profiles::path_ok,
    serial::{DataBits, FlowControl, Parity, SerialBackspace, SerialConfig, StopBits},
    telnet::Config as TelnetConfig,
    telnet_protocol::{BackspaceMode, EnterMode},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    io::{self, Error, ErrorKind, Write},
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    time::Instant,
};
use tempfile::NamedTempFile;

const SCHEMA: &str = "nexaterm-native-protocol-templates";
const FILE: &str = "protocol-templates.json";
const VERSION: u32 = 1;
const ORGANIZED_VERSION: u32 = 2;
const STRICT_VNC_VERSION: u32 = 3;
const STRICT_RDP_VERSION: u32 = 4;
const SEARCH_LIMIT: usize = 50;
const MAX_BYTES: u64 = 1024 * 1024;
pub const MAX_TEMPLATES: usize = 128;
pub const MAX_LABEL_CHARS: usize = 96;
/// Maximum same-snapshot observed receipts in one metadata-only commit.
pub const MAX_PROTOCOL_USAGE_BATCH: usize = 16;

fn invalid() -> Error {
    Error::new(
        ErrorKind::InvalidInput,
        "协议模板字段无效、重复、当前平台不支持或超限。",
    )
}
fn bad() -> Error {
    Error::new(
        ErrorKind::InvalidData,
        "协议模板损坏、未知版本、平台不匹配或超限；保留原文件。",
    )
}
fn stale() -> Error {
    Error::new(ErrorKind::WouldBlock, "协议模板已变化，请重新读取并审核。")
}
fn nonce() -> String {
    format!("{:032x}", rand::random::<u128>())
}

/// Device-local on purpose: do not reinterpret COM names, Unix device paths,
/// or preferred platform-specific external clients on another OS.
#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Platform {
    Windows,
    Linux,
    Macos,
}
impl Platform {
    fn current() -> io::Result<Self> {
        if cfg!(windows) {
            Ok(Self::Windows)
        } else if cfg!(target_os = "linux") {
            Ok(Self::Linux)
        } else if cfg!(target_os = "macos") {
            Ok(Self::Macos)
        } else {
            Err(invalid())
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProtocolKind {
    Telnet,
    Serial,
    Rdp,
    Vnc,
    StrictVnc,
    StrictRdp,
}
impl ProtocolKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Telnet => "Telnet（明文）",
            Self::Serial => "串口",
            Self::Rdp => "RDP（外部）",
            Self::Vnc => "VNC（外部）",
            Self::StrictVnc => "VNC（严格 TLS，原生）",
            Self::StrictRdp => "RDP（严格 NLA，原生）",
        }
    }
}

// Wire representations reuse actual serial enum variants without adding
// serialport serde feature flags to the shared dependency.
#[derive(Serialize, Deserialize)]
#[serde(remote = "Parity", rename_all = "snake_case")]
enum ParityWire {
    None,
    Even,
    Odd,
}
#[derive(Serialize, Deserialize)]
#[serde(remote = "FlowControl", rename_all = "snake_case")]
enum FlowWire {
    None,
    Software,
    Hardware,
}
#[derive(Serialize, Deserialize)]
#[serde(remote = "SerialBackspace", rename_all = "snake_case")]
enum SerialBackspaceWire {
    Delete,
    Backspace,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "protocol", rename_all = "snake_case", deny_unknown_fields)]
enum Binding {
    Telnet {
        host: String,
        port: u16,
        enter: EnterMode,
        backspace: BackspaceMode,
    },
    Serial {
        port: String,
        baud_rate: u32,
        data_bits: u8,
        #[serde(with = "ParityWire")]
        parity: Parity,
        stop_bits: u8,
        #[serde(with = "FlowWire")]
        flow_control: FlowControl,
        #[serde(with = "SerialBackspaceWire")]
        backspace: SerialBackspace,
    },
    Rdp {
        host: String,
        port: u16,
        desired_runner: Option<RunnerKind>,
    },
    Vnc {
        host: String,
        port: u16,
        desired_runner: Option<RunnerKind>,
    },
    StrictVnc {
        endpoint: String,
        san: String,
        ca_sha256: String,
        access: StrictVncAccess,
    },
    StrictRdp {
        endpoint: String,
        san: String,
        ca_sha256: String,
        leaf_sha256: String,
        access: StrictRdpAccess,
        resolution: StrictRdpResolution,
    },
}

impl Binding {
    fn kind(&self) -> ProtocolKind {
        match self {
            Self::Telnet { .. } => ProtocolKind::Telnet,
            Self::Serial { .. } => ProtocolKind::Serial,
            Self::Rdp { .. } => ProtocolKind::Rdp,
            Self::Vnc { .. } => ProtocolKind::Vnc,
            Self::StrictVnc { .. } => ProtocolKind::StrictVnc,
            Self::StrictRdp { .. } => ProtocolKind::StrictRdp,
        }
    }
    fn from_telnet(config: &TelnetConfig) -> Self {
        Self::Telnet {
            host: config.host().to_owned(),
            port: config.port(),
            enter: config.enter(),
            backspace: config.backspace(),
        }
    }
    fn from_serial(config: &SerialConfig) -> Self {
        Self::Serial {
            port: config.port.clone(),
            baud_rate: config.baud_rate,
            data_bits: config.data_bits.into(),
            parity: config.parity,
            stop_bits: config.stop_bits.into(),
            flow_control: config.flow_control,
            backspace: config.backspace,
        }
    }
    fn external(
        protocol: Protocol,
        host: &str,
        port: u16,
        desired_runner: Option<RunnerKind>,
    ) -> io::Result<Self> {
        let canonical = template_endpoint(protocol, host, port).map_err(|_| invalid())?;
        let binding = match protocol {
            Protocol::Rdp => Self::Rdp {
                host: canonical,
                port,
                desired_runner,
            },
            Protocol::Vnc => Self::Vnc {
                host: canonical,
                port,
                desired_runner,
            },
        };
        binding.draft()?;
        Ok(binding)
    }
    fn draft(&self) -> io::Result<ProtocolDraft> {
        match self {
            Self::Telnet {
                host,
                port,
                enter,
                backspace,
            } => {
                let config =
                    TelnetConfig::new(host, *port, *enter, *backspace).map_err(|_| invalid())?;
                // The record stores canonical literal IP spelling, not
                // unreviewed aliases reconstructed at launch.
                if config.host() != host {
                    return Err(invalid());
                }
                Ok(ProtocolDraft::Telnet(config))
            }
            Self::Serial {
                port,
                baud_rate,
                data_bits,
                parity,
                stop_bits,
                flow_control,
                backspace,
            } => {
                let config = SerialConfig {
                    port: port.clone(),
                    baud_rate: *baud_rate,
                    data_bits: DataBits::try_from(*data_bits).map_err(|_| invalid())?,
                    parity: *parity,
                    stop_bits: StopBits::try_from(*stop_bits).map_err(|_| invalid())?,
                    flow_control: *flow_control,
                    backspace: *backspace,
                };
                config.validate().map_err(|_| invalid())?;
                Ok(ProtocolDraft::Serial(config))
            }
            Self::StrictVnc {
                endpoint,
                san,
                ca_sha256,
                access,
            } => Ok(ProtocolDraft::StrictVnc(StrictVncDraft::new(
                endpoint, san, ca_sha256, *access,
            )?)),
            Self::StrictRdp {
                endpoint,
                san,
                ca_sha256,
                leaf_sha256,
                access,
                resolution,
            } => Ok(ProtocolDraft::StrictRdp(StrictRdpDraft::new(
                endpoint,
                san,
                ca_sha256,
                leaf_sha256,
                *access,
                *resolution,
            )?)),
            Self::Rdp {
                host,
                port,
                desired_runner,
            }
            | Self::Vnc {
                host,
                port,
                desired_runner,
            } => {
                let protocol = if matches!(self, Self::Rdp { .. }) {
                    Protocol::Rdp
                } else {
                    Protocol::Vnc
                };
                let canonical = template_endpoint(protocol, host, *port).map_err(|_| invalid())?;
                if &canonical != host
                    || desired_runner
                        .is_some_and(|kind| kind.protocol() != protocol || !kind.supported_here())
                {
                    return Err(invalid());
                }
                Ok(ProtocolDraft::External(ExternalDraft {
                    protocol,
                    host: canonical,
                    port: *port,
                    desired_runner: *desired_runner,
                }))
            }
        }
    }
}

/// Pure desired endpoint and optional runner preference. No executable path,
/// version, credential, verification or launch authority. None means choose
/// a current supported runner explicitly, never silently fall back.
pub struct ExternalDraft {
    protocol: Protocol,
    host: String,
    port: u16,
    desired_runner: Option<RunnerKind>,
}
impl ExternalDraft {
    pub fn protocol(&self) -> Protocol {
        self.protocol
    }
    pub fn host(&self) -> &str {
        &self.host
    }
    pub fn port(&self) -> u16 {
        self.port
    }
    pub fn desired_runner(&self) -> Option<RunnerKind> {
        self.desired_runner
    }
    pub fn accepts_runner(&self, kind: RunnerKind) -> bool {
        kind.supported_here()
            && kind.protocol() == self.protocol
            && self.desired_runner.is_none_or(|wanted| wanted == kind)
    }
}

/// The strict route is always RFB 3.8 / VeNCrypt X509Vnc with a fresh
/// post-TLS prompt. No serialized auth mode, credential, certificate or path.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StrictVncAccess {
    ViewOnly,
    Interactive,
}

#[derive(Clone, Eq, PartialEq)]
pub struct StrictVncDraft {
    endpoint: SocketAddr,
    san: String,
    ca_sha256: String,
    access: StrictVncAccess,
}
impl StrictVncDraft {
    fn new(
        endpoint: &str,
        san: &str,
        ca_sha256: &str,
        access: StrictVncAccess,
    ) -> io::Result<Self> {
        let address: SocketAddr = endpoint.parse().map_err(|_| invalid())?;
        let ip = address.ip();
        if address.to_string() != endpoint
            || address.port() == 0
            || ip.is_unspecified()
            || ip.is_multicast()
            || matches!(ip, IpAddr::V4(v4) if v4.is_broadcast())
            || matches!(address, SocketAddr::V6(v6) if v6.ip().to_ipv4_mapped().is_some() || v6.flowinfo() != 0 || v6.scope_id() != 0)
            || san.is_empty()
            || san.len() > 253
            || !lower_hex(ca_sha256, 64)
        {
            return Err(invalid());
        }
        use rustls::pki_types::ServerName;
        let name = ServerName::try_from(san.to_owned()).map_err(|_| invalid())?;
        match &name {
            ServerName::IpAddress(addr) if IpAddr::from(*addr) == ip && name.to_str() == san => {}
            ServerName::DnsName(_)
                if name.to_str() == san
                    && !san.bytes().any(|b| b.is_ascii_uppercase())
                    && !san.ends_with('.') => {}
            _ => return Err(invalid()),
        }
        Ok(Self {
            endpoint: address,
            san: san.to_owned(),
            ca_sha256: ca_sha256.to_owned(),
            access,
        })
    }
    pub fn endpoint(&self) -> SocketAddr {
        self.endpoint
    }
    pub fn san(&self) -> &str {
        &self.san
    }
    pub fn ca_sha256(&self) -> &str {
        &self.ca_sha256
    }
    pub fn access(&self) -> StrictVncAccess {
        self.access
    }
}

/// Strict RDP metadata has no authentication or connection authority. NLA,
/// fresh TLS review and ephemeral credentials remain separate launch gates.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StrictRdpAccess {
    ViewOnly,
    Interactive,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum StrictRdpResolution {
    #[serde(rename = "1024x768")]
    Xga,
    #[serde(rename = "1280x720")]
    Hd,
    #[serde(rename = "1920x1080")]
    FullHd,
}
impl StrictRdpResolution {
    pub fn dimensions(self) -> (u16, u16) {
        match self {
            Self::Xga => (1024, 768),
            Self::Hd => (1280, 720),
            Self::FullHd => (1920, 1080),
        }
    }
}
#[derive(Clone, Eq, PartialEq)]
pub struct StrictRdpDraft {
    endpoint: SocketAddr,
    san: String,
    ca_sha256: String,
    leaf_sha256: String,
    access: StrictRdpAccess,
    resolution: StrictRdpResolution,
}
impl StrictRdpDraft {
    fn new(
        endpoint: &str,
        san: &str,
        ca_sha256: &str,
        leaf_sha256: &str,
        access: StrictRdpAccess,
        resolution: StrictRdpResolution,
    ) -> io::Result<Self> {
        // Reuse the exact numeric endpoint, canonical SAN and CA hash checks
        // already used by strict VNC; RDP additionally excludes link-local
        // IPv6 and requires a reviewed nonzero leaf pin.
        let identity = StrictVncDraft::new(endpoint, san, ca_sha256, StrictVncAccess::ViewOnly)?;
        if matches!(identity.endpoint.ip(), IpAddr::V6(ip) if ip.is_unicast_link_local())
            || !lower_hex(leaf_sha256, 64)
            || leaf_sha256.bytes().all(|b| b == b'0')
        {
            return Err(invalid());
        }
        Ok(Self {
            endpoint: identity.endpoint,
            san: identity.san,
            ca_sha256: identity.ca_sha256,
            leaf_sha256: leaf_sha256.to_owned(),
            access,
            resolution,
        })
    }
    pub fn endpoint(&self) -> SocketAddr {
        self.endpoint
    }
    pub fn san(&self) -> &str {
        &self.san
    }
    pub fn ca_sha256(&self) -> &str {
        &self.ca_sha256
    }
    pub fn leaf_sha256(&self) -> &str {
        &self.leaf_sha256
    }
    pub fn access(&self) -> StrictRdpAccess {
        self.access
    }
    pub fn resolution(&self) -> StrictRdpResolution {
        self.resolution
    }
}

/// Inert typed values for separate, fresh protocol-specific launch review.
/// Telnet still requires plaintext and measured viewport approval; serial
/// still requires explicit current device selection; external desktop still
/// requires actual runner discovery, version and endpoint confirmation.
pub enum ProtocolDraft {
    Telnet(TelnetConfig),
    Serial(SerialConfig),
    External(ExternalDraft),
    StrictVnc(StrictVncDraft),
    StrictRdp(StrictRdpDraft),
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Spec {
    label: String,
    binding: Binding,
}
impl Spec {
    fn new(label: &str, binding: Binding) -> io::Result<Self> {
        let result = Self {
            label: label.trim().to_owned(),
            binding,
        };
        result.validate()?;
        Ok(result)
    }
    fn validate(&self) -> io::Result<()> {
        if self.label.trim() != self.label
            || self.label.is_empty()
            || self.label.len() > MAX_LABEL_CHARS * 4
            || self.label.chars().count() > MAX_LABEL_CHARS
            || self.label.chars().any(char::is_control)
        {
            return Err(invalid());
        }
        self.binding.draft()?;
        Ok(())
    }
}

/// Explicit Save input; never runtime approval. Do not put secrets in labels.
pub struct ProtocolInput(Spec);
impl ProtocolInput {
    /// Inert Save input; requires an explicit V3 migration before persistence.
    pub fn strict_vnc(
        label: &str,
        endpoint: &str,
        san: &str,
        ca_sha256: &str,
        access: StrictVncAccess,
    ) -> io::Result<Self> {
        Ok(Self(Spec::new(
            label,
            Binding::StrictVnc {
                endpoint: endpoint.to_owned(),
                san: san.to_owned(),
                ca_sha256: ca_sha256.to_owned(),
                access,
            },
        )?))
    }
    /// Inert Save input; requires a separate explicit V4 migration.
    pub fn strict_rdp(
        label: &str,
        endpoint: &str,
        san: &str,
        ca_sha256: &str,
        leaf_sha256: &str,
        access: StrictRdpAccess,
        resolution: StrictRdpResolution,
    ) -> io::Result<Self> {
        Ok(Self(Spec::new(
            label,
            Binding::StrictRdp {
                endpoint: endpoint.to_owned(),
                san: san.to_owned(),
                ca_sha256: ca_sha256.to_owned(),
                leaf_sha256: leaf_sha256.to_owned(),
                access,
                resolution,
            },
        )?))
    }
    pub fn telnet(label: &str, config: &TelnetConfig) -> io::Result<Self> {
        Ok(Self(Spec::new(label, Binding::from_telnet(config))?))
    }
    pub fn serial(label: &str, config: &SerialConfig) -> io::Result<Self> {
        Ok(Self(Spec::new(label, Binding::from_serial(config))?))
    }
    pub fn external(
        label: &str,
        protocol: Protocol,
        host: &str,
        port: u16,
        desired_runner: Option<RunnerKind>,
    ) -> io::Result<Self> {
        Ok(Self(Spec::new(
            label,
            Binding::external(protocol, host, port, desired_runner)?,
        )?))
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProtocolTemplate {
    id: String,
    spec: Spec,
}
impl ProtocolTemplate {
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn label(&self) -> &str {
        &self.spec.label
    }
    pub fn kind(&self) -> ProtocolKind {
        self.spec.binding.kind()
    }
    /// For display only, no launch or external I/O. Actual use requires a
    /// current store preparation and subsequent protocol-specific review.
    pub fn preview(&self) -> io::Result<ProtocolDraft> {
        self.spec.binding.draft()
    }
    /// Explicit duplicate draft with fresh label; create assigns a new ID.
    /// The existing record and authorization remain unchanged.
    pub fn duplicate_input(&self, label: &str) -> io::Result<ProtocolInput> {
        Ok(ProtocolInput(Spec::new(label, self.spec.binding.clone())?))
    }
    fn validate(&self) -> io::Result<()> {
        if !lower_hex(&self.id, 32) {
            return Err(invalid());
        }
        self.spec.validate()
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyDocument {
    schema: String,
    version: u32,
    platform: Platform,
    revision: String,
    templates: Vec<ProtocolTemplate>,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OrganizedDocument {
    schema: String,
    version: u32,
    platform: Platform,
    revision: String,
    catalog_id: String,
    templates: Vec<ProtocolTemplate>,
    organizer: Organizer,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
enum Document {
    V1(LegacyDocument),
    // V2–V4 share exact organizer wire fields; version is checked below.
    V2(OrganizedDocument),
}

// Keys are private input to the reused organizer metadata algorithms only.
// They do not leave ProtocolStore, become SSH ProfileStore IDs, or identify
// any launch target.
fn metadata_key(row: &ProtocolTemplate) -> ProfileId {
    ProfileId(format!("protocol-template-{}", row.id))
}
impl Document {
    fn empty() -> io::Result<Self> {
        Ok(Self::V1(LegacyDocument {
            schema: SCHEMA.into(),
            version: VERSION,
            platform: Platform::current()?,
            revision: nonce(),
            templates: Vec::new(),
        }))
    }
    fn templates(&self) -> &[ProtocolTemplate] {
        match self {
            Self::V1(d) => &d.templates,
            Self::V2(d) => &d.templates,
        }
    }
    fn templates_mut(&mut self) -> &mut Vec<ProtocolTemplate> {
        match self {
            Self::V1(d) => &mut d.templates,
            Self::V2(d) => &mut d.templates,
        }
    }
    fn revision(&self) -> &str {
        match self {
            Self::V1(d) => &d.revision,
            Self::V2(d) => &d.revision,
        }
    }
    fn bump_revision(&mut self) {
        match self {
            Self::V1(d) => d.revision = nonce(),
            Self::V2(d) => d.revision = nonce(),
        }
    }
    fn organizer(&self) -> Option<&Organizer> {
        match self {
            Self::V1(_) => None,
            Self::V2(d) => Some(&d.organizer),
        }
    }
    fn organized_mut(&mut self) -> &mut OrganizedDocument {
        // Only invoked during an explicit metadata mutation on an isolated
        // clone. Reading V1 never allocates an identity, changes IDs, or writes.
        if let Self::V1(old) = self {
            *self = Self::V2(OrganizedDocument {
                schema: old.schema.clone(),
                version: ORGANIZED_VERSION,
                platform: old.platform,
                revision: old.revision.clone(),
                catalog_id: nonce(),
                templates: old.templates.clone(),
                organizer: Organizer::empty(),
            });
        }
        let Self::V2(d) = self else { unreachable!() };
        d
    }
    fn validate(&mut self) -> io::Result<()> {
        let (schema, version, supported, platform, revision) = match self {
            Self::V1(d) => (
                &d.schema,
                d.version,
                d.version == VERSION,
                d.platform,
                &d.revision,
            ),
            Self::V2(d) => (
                &d.schema,
                d.version,
                matches!(
                    d.version,
                    ORGANIZED_VERSION | STRICT_VNC_VERSION | STRICT_RDP_VERSION
                ),
                d.platform,
                &d.revision,
            ),
        };
        if schema != SCHEMA
            || !supported
            || Platform::current().ok() != Some(platform)
            || !lower_hex(revision, 32)
            || self.templates().len() > MAX_TEMPLATES
        {
            return Err(bad());
        }
        let mut ids = BTreeSet::new();
        let mut labels = BTreeSet::new();
        for row in self.templates() {
            row.validate().map_err(|_| bad())?;
            if (row.kind() == ProtocolKind::StrictVnc
                && !matches!(version, STRICT_VNC_VERSION | STRICT_RDP_VERSION))
                || (row.kind() == ProtocolKind::StrictRdp && version != STRICT_RDP_VERSION)
            {
                return Err(bad());
            }
            if !ids.insert(row.id()) || !labels.insert(row.label()) {
                return Err(bad());
            }
        }
        if let Self::V2(doc) = self {
            if !lower_hex(&doc.catalog_id, 32) {
                return Err(bad());
            }
            let keys: Vec<_> = doc.templates.iter().map(metadata_key).collect();
            doc.organizer
                .validate_ids(&doc.catalog_id, keys.iter().collect())
                .map_err(|_| bad())?;
        }
        Ok(())
    }
}

#[derive(Clone, Eq, PartialEq)]
pub struct ProtocolGroupDeletePlan {
    pub root: GroupId,
    pub groups: Vec<Group>,
    pub members: Vec<(ProtocolTemplate, GroupId)>,
}

#[derive(Clone, Eq, PartialEq)]
pub struct ProtocolSearchEntry {
    pub template: ProtocolTemplate,
    pub path: Vec<Group>,
    pub favorite: bool,
    pub recent: Option<u64>,
    pub score: u64,
    catalog_revision: String,
}
impl ProtocolSearchEntry {
    pub fn group_label(&self) -> String {
        if self.path.is_empty() {
            "未分组".into()
        } else {
            self.path
                .iter()
                .map(|g| g.name.as_str())
                .collect::<Vec<_>>()
                .join(" / ")
        }
    }
    pub fn same_source(&self, other: &Self) -> bool {
        self.template == other.template
            && self.path == other.path
            && self.catalog_revision == other.catalog_revision
    }
}

fn read(path: &Path) -> io::Result<Option<Document>> {
    ordinary_path(path.parent().ok_or_else(invalid)?, true)?;
    ordinary_path(path, false)?;
    match path.symlink_metadata() {
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    }
    let bytes = crate::sftp::read_local_regular_bounded(path, MAX_BYTES).map_err(|_| bad())?;
    let mut doc: Document = serde_json::from_slice(&bytes).map_err(|_| bad())?;
    // A persisted v2 organizer is canonical. Reject manual reorder/tampering
    // instead of normalizing a different on-disk catalog into a stale match.
    let original = doc.clone();
    doc.validate()?;
    if doc != original {
        return Err(bad());
    }
    Ok(Some(doc))
}

/// Separate local file, neither SSH organizer IDs nor portable backup/sync.
/// Groups and their assignments share this exact atomic catalog document.
pub struct ProtocolStore {
    path: PathBuf,
    doc: Option<Document>,
}
impl ProtocolStore {
    pub fn open() -> io::Result<Self> {
        let dir = dirs::data_local_dir().ok_or_else(|| Error::other("找不到本机用户数据目录。"))?;
        Self::at(dir.join("NexaTermNativePreview").join(FILE))
    }
    pub fn at(path: PathBuf) -> io::Result<Self> {
        if !path_ok(&path, false) || path.file_name().and_then(|n| n.to_str()) != Some(FILE) {
            return Err(invalid());
        }
        Platform::current()?;
        let doc = read(&path)?;
        Ok(Self { path, doc })
    }
    pub fn templates(&self) -> &[ProtocolTemplate] {
        self.doc.as_ref().map_or(&[], Document::templates)
    }
    pub fn reload(&mut self) -> io::Result<()> {
        *self = Self::at(self.path.clone())?;
        Ok(())
    }
    fn verify(&self) -> io::Result<()> {
        if read(&self.path)? != self.doc {
            return Err(stale());
        }
        Ok(())
    }
    fn edit_document(&self) -> io::Result<Document> {
        self.doc.clone().map_or_else(Document::empty, Ok)
    }
    fn exact_row(&self, row: &ProtocolTemplate) -> io::Result<()> {
        if self.templates().contains(row) {
            Ok(())
        } else {
            Err(stale())
        }
    }
    fn organizer(&self) -> Option<&Organizer> {
        self.doc.as_ref().and_then(Document::organizer)
    }
    /// Capability of the loaded catalog snapshot only. An absent file or a
    /// legacy document does not support strict VNC; reading this flag never creates or upgrades it.
    /// Writes still require the complete document CAS.
    pub fn strict_vnc_v3(&self) -> bool {
        matches!(&self.doc, Some(Document::V2(d)) if matches!(d.version, STRICT_VNC_VERSION | STRICT_RDP_VERSION))
    }
    /// Explicit irreversible format upgrade only; no record creation or launch.
    /// Existing IDs, catalog identity, groups, favorites and recent order remain.
    /// Old readers reject V3, so callers must obtain explicit user approval.
    pub fn migrate_strict_vnc_v3(&mut self) -> io::Result<()> {
        // V4 also supports strict VNC; the old upgrade cannot demote it.
        if self.strict_rdp_v4() {
            return self.verify();
        }
        let mut next = self.edit_document()?;
        next.organized_mut().version = STRICT_VNC_VERSION;
        self.commit(next)
    }
    /// Loaded V4 capability only, independent of platform preview support.
    pub fn strict_rdp_v4(&self) -> bool {
        matches!(&self.doc, Some(Document::V2(d)) if d.version == STRICT_RDP_VERSION)
    }
    /// Explicit V3 -> V4 upgrade. Old readers reject V4, including when empty.
    /// Never implicitly upgrades, creates a row, or changes organizer identity.
    pub fn migrate_strict_rdp_v4(&mut self) -> io::Result<()> {
        self.verify()?;
        if self.strict_rdp_v4() {
            return Ok(());
        }
        if !matches!(&self.doc, Some(Document::V2(d)) if d.version == STRICT_VNC_VERSION) {
            return Err(invalid());
        }
        let mut next = self.edit_document()?;
        next.organized_mut().version = STRICT_RDP_VERSION;
        self.commit(next)
    }
    pub fn create(&mut self, input: ProtocolInput) -> io::Result<ProtocolTemplate> {
        self.create_in_group(input, None)
    }
    pub fn create_in_group(
        &mut self,
        input: ProtocolInput,
        parent: Option<&[Group]>,
    ) -> io::Result<ProtocolTemplate> {
        let mut next = self.edit_document()?;
        let row = Self::add_row(&mut next, input)?;
        if let Some(parent) = parent {
            let d = next.organized_mut();
            d.organizer
                .assign_group(&metadata_key(&row), None, Some(parent))?;
        }
        self.commit(next)?;
        Ok(row)
    }
    fn add_row(doc: &mut Document, input: ProtocolInput) -> io::Result<ProtocolTemplate> {
        if doc.templates().len() >= MAX_TEMPLATES {
            return Err(invalid());
        }
        let row = ProtocolTemplate {
            id: nonce(),
            spec: input.0,
        };
        doc.templates_mut().push(row.clone());
        Ok(row)
    }
    pub fn duplicate_in_group(
        &mut self,
        expected: &ProtocolTemplate,
        expected_parent: Option<&[Group]>,
        input: ProtocolInput,
    ) -> io::Result<ProtocolTemplate> {
        self.exact_row(expected)?;
        let org = self.organization(expected)?;
        let expected_group = expected_parent.and_then(|p| p.last()).map(|g| &g.id);
        if org.group.as_ref() != expected_group
            || expected_parent.is_some_and(|p| p.is_empty())
            || expected.kind() != input.0.binding.kind()
        {
            return Err(stale());
        }
        // Exact current path and row; new ID inherits only assignment,
        // not the source favorite or recency.
        self.create_in_group(input, expected_parent)
    }
    pub fn replace(
        &mut self,
        expected: &ProtocolTemplate,
        input: ProtocolInput,
    ) -> io::Result<ProtocolTemplate> {
        let mut next = self.edit_document()?;
        let row = next
            .templates_mut()
            .iter_mut()
            .find(|row| *row == expected)
            .ok_or_else(stale)?;
        if row.kind() != input.0.binding.kind() {
            return Err(invalid());
        }
        row.spec = input.0;
        let saved = row.clone();
        self.commit(next)?;
        Ok(saved)
    }
    pub fn remove(&mut self, expected: &ProtocolTemplate) -> io::Result<()> {
        let mut next = self.edit_document()?;
        let index = next
            .templates()
            .iter()
            .position(|row| row == expected)
            .ok_or_else(stale)?;
        next.templates_mut().remove(index);
        if let Document::V2(doc) = &mut next {
            doc.organizer.remove_profile(&metadata_key(expected));
        }
        self.commit(next)
    }

    pub fn groups(&self) -> &[Group] {
        self.organizer().map_or(&[], Organizer::groups)
    }
    pub fn group_path(&self, id: &GroupId) -> io::Result<Vec<Group>> {
        self.organizer().ok_or_else(stale)?.group_path(id)
    }
    pub fn organization(&self, row: &ProtocolTemplate) -> io::Result<Organization> {
        self.exact_row(row)?;
        Ok(self.organizer().map_or_else(Organization::default, |org| {
            org.organization(&metadata_key(row))
        }))
    }
    pub fn save_group(
        &mut self,
        expected: Option<&Group>,
        parent: Option<&[Group]>,
        name: &str,
        color: &str,
    ) -> io::Result<GroupId> {
        let mut next = self.edit_document()?;
        let d = next.organized_mut();
        let id = d
            .organizer
            .save_group(&d.catalog_id, expected, parent, name, color)?;
        self.commit(next)?;
        Ok(id)
    }
    pub fn assign_group(
        &mut self,
        row: &ProtocolTemplate,
        old: Option<&GroupId>,
        parent: Option<&[Group]>,
    ) -> io::Result<()> {
        let org = self.organization(row)?;
        if org.group.as_ref() != old {
            return Err(stale());
        }
        if old.is_none() && parent.is_none() {
            return self.verify();
        }
        let mut next = self.edit_document()?;
        next.organized_mut()
            .organizer
            .assign_group(&metadata_key(row), old, parent)?;
        self.commit(next)
    }
    pub fn set_favorite(&mut self, row: &ProtocolTemplate, old: bool, new: bool) -> io::Result<()> {
        if self.organization(row)?.favorite != old {
            return Err(stale());
        }
        if old == new {
            return self.verify();
        }
        let mut next = self.edit_document()?;
        next.organized_mut()
            .organizer
            .set_favorite(&metadata_key(row), old, new)?;
        self.commit(next)
    }
    pub fn group_delete_plan(&self, root: &GroupId) -> io::Result<ProtocolGroupDeletePlan> {
        let organizer = self.organizer().ok_or_else(stale)?;
        let ids = organizer.subtree_ids(root)?;
        let mut groups: Vec<_> = organizer
            .groups()
            .iter()
            .filter(|g| ids.contains(&g.id))
            .cloned()
            .collect();
        groups.sort_by(|a, b| a.id.cmp(&b.id));
        let mut members = Vec::new();
        for row in self.templates() {
            if let Some(group) = organizer.organization(&metadata_key(row)).group
                && ids.contains(&group)
            {
                members.push((row.clone(), group));
            }
        }
        members.sort_by(|(a, _), (b, _)| a.id.cmp(&b.id));
        Ok(ProtocolGroupDeletePlan {
            root: root.clone(),
            groups,
            members,
        })
    }
    pub fn delete_group(&mut self, plan: &ProtocolGroupDeletePlan) -> io::Result<()> {
        if self.group_delete_plan(&plan.root)? != *plan {
            return Err(stale());
        }
        let mut next = self.edit_document()?;
        next.organized_mut().organizer.detach_subtree(&plan.root)?;
        self.commit(next)
    }
    pub fn recent_limit(&self) -> usize {
        self.organizer()
            .map_or(RECENT_LIMIT, Organizer::recent_limit)
    }
    // No implicit recent update: actual typed usage receipts will be wired
    // separately. This view merely projects stored metadata.
    pub fn projections(&self) -> (Vec<&ProtocolTemplate>, Vec<&ProtocolTemplate>) {
        let mut rows: Vec<_> = self
            .templates()
            .iter()
            .filter_map(|row| self.organization(row).ok().map(|org| (row, org)))
            .collect();
        rows.sort_by(|(a, ao), (b, bo)| {
            bo.recent
                .cmp(&ao.recent)
                .then(a.label().cmp(b.label()))
                .then(a.id().cmp(b.id()))
        });
        let favorites = rows
            .iter()
            .filter(|(_, org)| org.favorite)
            .map(|(row, _)| *row)
            .collect();
        let recent = rows
            .into_iter()
            .filter(|(_, org)| org.recent.is_some())
            .map(|(row, _)| row)
            .take(self.recent_limit())
            .collect();
        (favorites, recent)
    }

    pub fn connection_search(&self, query: &str) -> Vec<ProtocolSearchEntry> {
        // Protocol metadata never includes URI userinfo or escaped values.
        // Conservatively refuse the entire search if a potential credential
        // string was pasted, rather than parse/retain it.
        if query.len() > 1024
            || query.chars().any(char::is_control)
            || query_contains_password(query)
            || query.contains(['@', '%'])
        {
            return vec![];
        }
        let Some(doc) = &self.doc else {
            return vec![];
        };
        let lower = query.to_lowercase();
        let terms: Vec<_> = lower.split_whitespace().collect();
        let mut out = Vec::new();
        for row in self.templates() {
            let Ok(org) = self.organization(row) else {
                continue;
            };
            let path = match org.group.as_ref() {
                Some(id) => match self.group_path(id) {
                    Ok(path) => path,
                    Err(_) => continue,
                },
                None => vec![],
            };
            let (kind, endpoint) = match row.preview() {
                Ok(ProtocolDraft::Telnet(c)) => ("telnet", c.authority()),
                Ok(ProtocolDraft::Serial(c)) => {
                    ("serial 串口", format!("{} {}", c.port, c.baud_rate))
                }
                Ok(ProtocolDraft::External(c)) => (
                    if c.protocol() == Protocol::Rdp {
                        "rdp"
                    } else {
                        "vnc"
                    },
                    format!("{}:{}", c.host(), c.port()),
                ),
                Ok(ProtocolDraft::StrictVnc(c)) => {
                    ("vnc strict tls 原生", c.endpoint().to_string())
                }
                Ok(ProtocolDraft::StrictRdp(c)) => {
                    ("rdp strict nla tls 原生", c.endpoint().to_string())
                }
                Err(_) => continue,
            };
            let mut entry = ProtocolSearchEntry {
                template: row.clone(),
                path,
                favorite: org.favorite,
                recent: org.recent,
                score: if org.favorite { 6 } else { 0 },
                catalog_revision: doc.revision().to_owned(),
            };
            let name = row.label().to_lowercase();
            let endpoint = endpoint.to_lowercase();
            let group = entry.group_label().to_lowercase();
            let mut matched = true;
            for term in &terms {
                entry.score += if name.starts_with(term) {
                    120
                } else if name.contains(term) {
                    90
                } else if endpoint.contains(term) {
                    70
                } else if group.contains(term) {
                    45
                } else if kind.contains(term) {
                    10
                } else {
                    matched = false;
                    break;
                };
            }
            if matched {
                out.push(entry);
            }
        }
        out.sort_by(|a, b| {
            (if terms.is_empty() {
                std::cmp::Ordering::Equal
            } else {
                b.score.cmp(&a.score)
            })
            .then(b.recent.cmp(&a.recent))
            .then(a.template.label().cmp(b.template.label()))
            .then(a.template.id().cmp(b.template.id()))
        });
        out.truncate(SEARCH_LIMIT);
        out
    }
    pub fn verify_search_entry(&self, expected: &ProtocolSearchEntry) -> io::Result<()> {
        self.verify()?;
        if self
            .doc
            .as_ref()
            .is_none_or(|d| d.revision() != expected.catalog_revision)
        {
            return Err(stale());
        }
        let org = self.organization(&expected.template)?;
        let path = match org.group.as_ref() {
            Some(id) => self.group_path(id)?,
            None => vec![],
        };
        if path == expected.path {
            Ok(())
        } else {
            Err(stale())
        }
    }
    pub fn prepare_search_entry(
        &self,
        expected: &ProtocolSearchEntry,
    ) -> io::Result<PreparedProtocolTemplate> {
        self.verify_search_entry(expected)?;
        self.prepare(&expected.template)
    }

    fn commit(&mut self, mut next: Document) -> io::Result<()> {
        next.validate().map_err(|_| invalid())?;
        let _lock = writer_lock(&self.path)?;
        self.verify()?;
        // Compare whole catalog (including organizer), while unchanged
        // revision is still captured from the exact current document.
        if self.doc.as_ref() == Some(&next) {
            return Ok(());
        }
        next.bump_revision();
        let bytes = serde_json::to_vec_pretty(&next).map_err(|_| invalid())?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(invalid());
        }
        let dir = self.path.parent().ok_or_else(invalid)?;
        let mut temp = NamedTempFile::new_in(dir)?;
        temp.write_all(&bytes)?;
        temp.as_file().sync_all()?;
        ordinary_path(dir, true)?;
        ordinary_path(&self.path, false)?;
        self.verify()?;
        let result = if self.doc.is_some() {
            temp.persist(&self.path)
        } else {
            temp.persist_noclobber(&self.path)
        };
        result.map_err(|e| e.error)?;
        #[cfg(unix)]
        std::fs::File::open(dir)
            .and_then(|file| file.sync_all())
            .map_err(|_| Error::other("协议模板可能已保存，但目录持久化未确认；请重新读取。"))?;
        self.doc = Some(next);
        Ok(())
    }

    /// Select only the exact current record, with no connect/open/probe. The
    /// prepared value must be retained until actual explicit launch review.
    pub fn prepare(&self, expected: &ProtocolTemplate) -> io::Result<PreparedProtocolTemplate> {
        self.verify()?;
        if !self.templates().contains(expected) {
            return Err(stale());
        }
        let draft = expected.spec.binding.draft()?;
        self.verify()?;
        Ok(PreparedProtocolTemplate {
            path: self.path.clone(),
            doc: self.doc.clone().ok_or_else(stale)?,
            row: Box::new(expected.clone()),
            draft,
        })
    }
}

/// Move-only catalog guard. Confirmation returns inert typed fields, not a
/// Reviewed Telnet or external runner launch ticket and not an open serial port.
pub struct PreparedProtocolTemplate {
    path: PathBuf,
    doc: Document,
    row: Box<ProtocolTemplate>,
    draft: ProtocolDraft,
}
impl PreparedProtocolTemplate {
    pub fn draft(&self) -> &ProtocolDraft {
        &self.draft
    }
    /// Point-in-time exact document guard. Retain the same move-only ticket
    /// across a reviewed asynchronous operation; never reload it on failure.
    pub fn verify_current(&self) -> io::Result<()> {
        if read(&self.path)?.as_ref() != Some(&self.doc) {
            return Err(stale());
        }
        Ok(())
    }
    pub fn confirm_current(self) -> io::Result<ProtocolDraft> {
        self.verify_current()?;
        Ok(self.draft)
    }

    /// Resolve the same exact final catalog guard and optionally return an
    /// inert, move-only V2/V3/V4 usage ticket. The ticket says which saved record
    /// was reviewed, **not** that a device or connection has started. The
    /// actual owner must retain it only for a successfully admitted launch
    /// and consume it solely after the correct real readiness receipt.
    /// Legacy V1 and strict desktops never create a usage ticket here; no upgrade.
    pub fn confirm_for_launch(self) -> io::Result<(ProtocolDraft, Option<ProtocolUsageTicket>)> {
        self.verify_current()?;
        let ticket = match self.doc {
            _ if matches!(
                self.row.kind(),
                ProtocolKind::StrictVnc | ProtocolKind::StrictRdp
            ) =>
            {
                None
            }
            Document::V1(_) => None,
            Document::V2(doc) => Some(ProtocolUsageTicket {
                path: self.path,
                doc,
                row: *self.row,
            }),
        };
        Ok((self.draft, ticket))
    }

    /// Capture a separate inert strict-desktop usage authority. Keep the
    /// original prepared guard for subsequent setup checks. The caller may
    /// retain this ticket only with the exact admitted owner and consume it
    /// after an authenticated complete first frame, never merely on dialing
    /// or lane insertion. No upgrade, connect, or metadata write occurs here.
    pub fn prepare_strict_desktop_usage(&self) -> io::Result<StrictDesktopUsageTicket> {
        self.verify_current()?;
        let Document::V2(doc) = &self.doc else {
            return Err(invalid());
        };
        if !strict_usage_version(self.row.kind(), doc.version)
            || !doc.templates.contains(self.row.as_ref())
        {
            return Err(invalid());
        }
        Ok(StrictDesktopUsageTicket {
            path: self.path.clone(),
            doc: doc.clone(),
            row: (*self.row).clone(),
        })
    }
}

fn strict_usage_version(kind: ProtocolKind, version: u32) -> bool {
    match kind {
        ProtocolKind::StrictVnc => matches!(version, STRICT_VNC_VERSION | STRICT_RDP_VERSION),
        ProtocolKind::StrictRdp => version == STRICT_RDP_VERSION,
        _ => false,
    }
}

/// Observed by the transport/desktop lane, not generated or independently
/// proven by the catalog. An authenticated connection alone, external client
/// handoff, or a lane without a complete current frame is insufficient.
/// Callers must bind the observation to the exact admitted live owner.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StrictDesktopUsageEvidence {
    RdpAuthenticatedFirstFrameAdmitted,
    VncAuthenticatedFirstFrameAdmitted,
}

/// Move-only, non-serializable authority for one strict saved record and the
/// exact whole catalog captured during review. No public constructor, launch
/// operation, reload or retry. Duplicate authorities from one snapshot become
/// stale after the first successful metadata revision.
pub struct StrictDesktopUsageTicket {
    path: PathBuf,
    doc: OrganizedDocument,
    row: ProtocolTemplate,
}

impl StrictDesktopUsageTicket {
    /// Consume one actual, owner-bound authenticated complete-frame receipt.
    /// Wrong-kind evidence cannot write. The caller must not retry a stale or
    /// durability-uncertain result with a fresh ticket.
    pub fn commit_after_receipt(self, evidence: StrictDesktopUsageEvidence) -> io::Result<()> {
        let kind = self.row.kind();
        if !strict_usage_version(kind, self.doc.version)
            || !self.doc.templates.contains(&self.row)
            || !matches!(
                (kind, evidence),
                (
                    ProtocolKind::StrictRdp,
                    StrictDesktopUsageEvidence::RdpAuthenticatedFirstFrameAdmitted
                ) | (
                    ProtocolKind::StrictVnc,
                    StrictDesktopUsageEvidence::VncAuthenticatedFirstFrameAdmitted
                )
            )
        {
            return Err(invalid());
        }
        let mut next = self.doc.clone();
        next.organizer.mark_connected(&metadata_key(&self.row))?;
        let mut store = ProtocolStore {
            path: self.path,
            doc: Some(Document::V2(self.doc)),
        };
        store.commit(Document::V2(next))
    }
}

/// A classifier for an externally observed readiness receipt. This module
/// does not produce such receipts or prove actual success; the transport or
/// owned external runner is responsible for that. A process-start or macOS
/// handoff receipt is not evidence of remote desktop authentication.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProtocolUsageEvidence {
    TelnetTcpConnected,
    SerialDeviceOpened,
    ExternalProcessRunning(RunnerKind),
    ExternalHandoffSubmitted(RunnerKind),
}

/// Captures a specific V2 document and exact saved row from final review.
/// Deliberately no public constructor, Clone, Debug, serde or launch method.
/// It cannot generate readiness: a caller must supply actual observed
/// evidence and its monotonic timestamp from the corresponding owner.
pub struct ProtocolUsageTicket {
    path: PathBuf,
    doc: OrganizedDocument,
    row: ProtocolTemplate,
}
impl ProtocolUsageTicket {
    fn accepts(&self, evidence: ProtocolUsageEvidence) -> bool {
        match (self.row.preview(), evidence) {
            (Ok(ProtocolDraft::Telnet(_)), ProtocolUsageEvidence::TelnetTcpConnected) => true,
            (Ok(ProtocolDraft::Serial(_)), ProtocolUsageEvidence::SerialDeviceOpened) => true,
            (
                Ok(ProtocolDraft::External(draft)),
                ProtocolUsageEvidence::ExternalProcessRunning(kind),
            ) => {
                draft.accepts_runner(kind)
                    && !matches!(
                        kind,
                        RunnerKind::MacWindowsApp | RunnerKind::MacMicrosoftRemoteDesktop
                    )
            }
            (
                Ok(ProtocolDraft::External(draft)),
                ProtocolUsageEvidence::ExternalHandoffSubmitted(kind),
            ) => {
                draft.accepts_runner(kind)
                    && matches!(
                        kind,
                        RunnerKind::MacWindowsApp | RunnerKind::MacMicrosoftRemoteDesktop
                    )
            }
            _ => false,
        }
    }

    /// Single already-observed actual usage receipt. A stale catalog is
    /// never reloaded/rebased or retried. Only metadata changes on success.
    pub fn commit_after_receipt(
        self,
        evidence: ProtocolUsageEvidence,
        at: Instant,
    ) -> io::Result<()> {
        commit_protocol_usage_receipts(vec![(self, evidence, at)]).map(|_| ())
    }
}

/// Atomically record a bounded batch of externally observed actual usage
/// receipts from the *same* captured V2/V3 path and document. This preserves
/// concurrent ready events without letting the first metadata revision
/// invalidate the rest of one same-snapshot batch. Different documents or
/// mismatched protocol evidence reject the entire batch. No implicit upgrade,
/// reload, retry, or timestamp persistence; monotonic observation order maps
/// only to the existing local organizer sequence.
pub fn commit_protocol_usage_receipts(
    mut receipts: Vec<(ProtocolUsageTicket, ProtocolUsageEvidence, Instant)>,
) -> io::Result<usize> {
    if receipts.is_empty() {
        return Ok(0);
    }
    if receipts.len() > MAX_PROTOCOL_USAGE_BATCH {
        return Err(invalid());
    }
    let first = &receipts[0].0;
    if receipts
        .iter()
        .any(|(ticket, _, _)| ticket.path != first.path || ticket.doc != first.doc)
    {
        return Err(stale());
    }
    if receipts.iter().any(|(ticket, evidence, _)| {
        !ticket.doc.templates.contains(&ticket.row) || !ticket.accepts(*evidence)
    }) {
        return Err(invalid());
    }
    let mut store = ProtocolStore {
        path: first.path.clone(),
        doc: Some(Document::V2(first.doc.clone())),
    };
    let mut next = first.doc.clone();
    // Actual monotonic receipt order, deterministic row-ID tie break.
    // A repeated actual use of the same template naturally leaves its latest
    // sequence, preserving other organization metadata.
    receipts.sort_by(|(a, _, at), (b, _, bt)| at.cmp(bt).then(a.row.id.cmp(&b.row.id)));
    for (ticket, _, _) in &receipts {
        next.organizer.mark_connected(&metadata_key(&ticket.row))?;
    }
    store.commit(Document::V2(next))?;
    Ok(receipts.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    fn serial_fixture() -> SerialConfig {
        SerialConfig {
            port: if cfg!(windows) {
                "COM173".into()
            } else {
                "/dev/ttyNexaSyntheticFixture".into()
            },
            baud_rate: 115200,
            data_bits: DataBits::Seven,
            parity: Parity::Odd,
            stop_bits: StopBits::Two,
            flow_control: FlowControl::Hardware,
            backspace: SerialBackspace::Backspace,
        }
    }
    fn telnet_fixture() -> TelnetConfig {
        TelnetConfig::new(
            "[2001:db8::123]",
            2323,
            EnterMode::CrLf,
            BackspaceMode::CtrlH,
        )
        .unwrap()
    }
    fn rdp_runner() -> RunnerKind {
        if cfg!(windows) {
            RunnerKind::WindowsMstsc
        } else if cfg!(target_os = "macos") {
            RunnerKind::MacWindowsApp
        } else {
            RunnerKind::LinuxFreeRdpX11
        }
    }

    const STRICT_CA: &str = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
    fn strict_input(label: &str) -> ProtocolInput {
        ProtocolInput::strict_vnc(
            label,
            "192.0.2.7:5900",
            "vnc.example.invalid",
            STRICT_CA,
            StrictVncAccess::ViewOnly,
        )
        .unwrap()
    }

    #[test]
    fn strict_vnc_exact_canonical_metadata_only() {
        for (endpoint, san, hash) in [
            ("192.0.2.7:05900", "vnc.example.invalid", STRICT_CA),
            ("192.0.2.7:0", "vnc.example.invalid", STRICT_CA),
            ("0.0.0.0:5900", "vnc.example.invalid", STRICT_CA),
            ("224.0.0.1:5900", "vnc.example.invalid", STRICT_CA),
            ("255.255.255.255:5900", "vnc.example.invalid", STRICT_CA),
            ("[::ffff:192.0.2.7]:5900", "vnc.example.invalid", STRICT_CA),
            ("[fe80::1%3]:5900", "vnc.example.invalid", STRICT_CA),
            ("[2001:0db8::1]:5900", "vnc.example.invalid", STRICT_CA),
            ("host.invalid:5900", "host.invalid", STRICT_CA),
            ("192.0.2.7:5900", "192.0.2.8", STRICT_CA),
            ("192.0.2.7:5900", "VNC.example.invalid", STRICT_CA),
            ("192.0.2.7:5900", "vnc.example.invalid.", STRICT_CA),
            ("192.0.2.7:5900", "*.example.invalid", STRICT_CA),
            ("192.0.2.7:5900", "vnc.example.invalid", "BAD"),
        ] {
            assert!(
                ProtocolInput::strict_vnc(
                    "fixture",
                    endpoint,
                    san,
                    hash,
                    StrictVncAccess::ViewOnly
                )
                .is_err()
            );
        }
        assert!(
            ProtocolInput::strict_vnc(
                "fixture",
                "192.0.2.7:5900",
                "vnc.example.invalid",
                &STRICT_CA.to_ascii_uppercase(),
                StrictVncAccess::ViewOnly
            )
            .is_err()
        );
        assert!(
            ProtocolInput::strict_vnc(
                "fixture",
                "[2001:db8::1]:5900",
                "2001:db8::1",
                STRICT_CA,
                StrictVncAccess::Interactive
            )
            .is_ok()
        );
        assert!(
            ProtocolInput::strict_vnc(
                "fixture",
                "192.0.2.7:5900",
                "192.0.2.7",
                STRICT_CA,
                StrictVncAccess::ViewOnly
            )
            .is_ok()
        );
    }

    #[test]
    fn strict_vnc_explicit_upgrade_preserves_external_rows_and_organizer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let mut store = ProtocolStore::at(path.clone()).unwrap();
        let external = store
            .create(
                ProtocolInput::external("external", Protocol::Vnc, "192.0.2.7", 5900, None)
                    .unwrap(),
            )
            .unwrap();
        let v1 = fs::read(&path).unwrap();
        assert!(store.create(strict_input("strict")).is_err());
        assert_eq!(fs::read(&path).unwrap(), v1);
        assert!(store.replace(&external, strict_input("strict")).is_err());
        store.reload().unwrap();
        assert_eq!(fs::read(&path).unwrap(), v1);
        let group = store
            .save_group(None, None, "VNC group", "#123456")
            .unwrap();
        store.set_favorite(&external, false, true).unwrap();
        let v2 = fs::read(&path).unwrap();
        let doc2: serde_json::Value = serde_json::from_slice(&v2).unwrap();
        assert_eq!(doc2["version"], 2);
        assert!(store.create(strict_input("strict")).is_err());
        assert_eq!(fs::read(&path).unwrap(), v2);
        let stale_prepared = store.prepare(&external).unwrap();
        let mut stale_store = ProtocolStore::at(path.clone()).unwrap();
        store.migrate_strict_vnc_v3().unwrap();
        assert!(stale_prepared.confirm_current().is_err());
        assert!(stale_store.migrate_strict_vnc_v3().is_err());
        let v3 = fs::read(&path).unwrap();
        let doc3: serde_json::Value = serde_json::from_slice(&v3).unwrap();
        assert_eq!(doc3["version"], 3);
        for key in ["templates", "catalog_id", "organizer"] {
            assert_eq!(doc3[key], doc2[key]);
        }
        store.migrate_strict_vnc_v3().unwrap();
        assert_eq!(fs::read(&path).unwrap(), v3);
        let group_path = store.group_path(&group).unwrap();
        let row = store
            .create_in_group(strict_input("strict"), Some(&group_path))
            .unwrap();
        assert_eq!(row.kind(), ProtocolKind::StrictVnc);
        let (draft, ticket) = store.prepare(&row).unwrap().confirm_for_launch().unwrap();
        assert!(ticket.is_none());
        let ProtocolDraft::StrictVnc(draft) = draft else {
            panic!("strict route lost")
        };
        assert_eq!(draft.endpoint().to_string(), "192.0.2.7:5900");
        assert_eq!(draft.san(), "vnc.example.invalid");
        assert_eq!(draft.ca_sha256(), STRICT_CA);
        assert_eq!(draft.access(), StrictVncAccess::ViewOnly);
        assert!(matches!(external.preview(), Ok(ProtocolDraft::External(_))));
        assert_eq!(
            store.organization(&row).unwrap().group.as_ref(),
            Some(&group)
        );
        assert!(
            store
                .replace(
                    &row,
                    ProtocolInput::external("strict", Protocol::Vnc, "192.0.2.7", 5900, None)
                        .unwrap()
                )
                .is_err()
        );
        let old = store.prepare(&row).unwrap();
        assert!(old.verify_current().is_ok());
        assert!(old.verify_current().is_ok()); // borrowed, same retained snapshot
        let updated = store.replace(&row, strict_input("renamed")).unwrap();
        assert!(old.verify_current().is_err());
        let back = store.replace(&updated, strict_input("strict")).unwrap();
        assert!(row == back);
        assert!(old.verify_current().is_err());
        assert!(old.confirm_current().is_err());
        store.reload().unwrap();
        assert_eq!(store.templates().len(), 2);
        assert!(
            store
                .connection_search("strict tls")
                .iter()
                .any(|item| item.template == row)
        );
    }

    #[test]
    fn strict_vnc_v1_direct_migration_preserves_record_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let mut store = ProtocolStore::at(path.clone()).unwrap();
        let row = store
            .create(ProtocolInput::telnet("legacy", &telnet_fixture()).unwrap())
            .unwrap();
        let before = fs::read(&path).unwrap();
        let old: serde_json::Value = serde_json::from_slice(&before).unwrap();
        assert_eq!(old["version"], 1);
        let prepared = store.prepare(&row).unwrap();
        store.migrate_strict_vnc_v3().unwrap();
        let new: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(new["version"], 3);
        assert_eq!(old["templates"], new["templates"]);
        assert!(prepared.confirm_current().is_err());
        assert!(store.templates()[0] == row);
    }

    #[test]
    fn strict_vnc_old_or_malformed_wire_is_rejected_without_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let mut store = ProtocolStore::at(path.clone()).unwrap();
        store.migrate_strict_vnc_v3().unwrap();
        let row = store.create(strict_input("strict")).unwrap();
        let original: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let binding = &original["templates"][0]["spec"]["binding"];
        assert_eq!(binding.as_object().unwrap().len(), 5);
        for field in [
            "password",
            "credential_ref",
            "ca_path",
            "ca_der",
            "runner",
            "auto_connect",
            "auth_mode",
        ] {
            let mut doc = original.clone();
            doc["templates"][0]["spec"]["binding"][field] = "unsupported".into();
            let bytes = serde_json::to_vec(&doc).unwrap();
            fs::write(&path, &bytes).unwrap();
            assert!(ProtocolStore::at(path.clone()).is_err());
            assert!(store.remove(&row).is_err());
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
        for version in [1, 2, 5] {
            let mut doc = original.clone();
            doc["version"] = version.into();
            if version == 1 {
                let obj = doc.as_object_mut().unwrap();
                obj.remove("catalog_id");
                obj.remove("organizer");
            }
            let bytes = serde_json::to_vec(&doc).unwrap();
            fs::write(&path, &bytes).unwrap();
            assert!(ProtocolStore::at(path.clone()).is_err());
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
    }

    const STRICT_LEAF: &str = "1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef";
    fn strict_rdp_input(label: &str) -> ProtocolInput {
        ProtocolInput::strict_rdp(
            label,
            "192.0.2.8:3389",
            "rdp.example.invalid",
            STRICT_CA,
            STRICT_LEAF,
            StrictRdpAccess::ViewOnly,
            StrictRdpResolution::Hd,
        )
        .unwrap()
    }

    #[test]
    fn strict_desktop_usage_separate_exact_version_and_receipt() {
        use StrictDesktopUsageEvidence::*;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let mut store = ProtocolStore::at(path.clone()).unwrap();
        let external = store
            .create(
                ProtocolInput::external("external", Protocol::Rdp, "192.0.2.8", 3389, None)
                    .unwrap(),
            )
            .unwrap();
        let serial = store
            .create(ProtocolInput::serial("serial", &serial_fixture()).unwrap())
            .unwrap();
        let before = fs::read(&path).unwrap();
        assert!(
            store
                .prepare(&external)
                .unwrap()
                .prepare_strict_desktop_usage()
                .is_err()
        );
        assert!(
            store
                .prepare(&serial)
                .unwrap()
                .prepare_strict_desktop_usage()
                .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), before);

        let group = store.save_group(None, None, "fixture", "#123456").unwrap();
        store.migrate_strict_vnc_v3().unwrap();
        let vnc = store.create(strict_input("vnc")).unwrap();
        let before = fs::read(&path).unwrap();
        let prepared = store.prepare(&vnc).unwrap();
        let v3_ticket = prepared.prepare_strict_desktop_usage().unwrap();
        assert!(
            prepared
                .prepare_strict_desktop_usage()
                .unwrap()
                .commit_after_receipt(RdpAuthenticatedFirstFrameAdmitted)
                .is_err()
        );
        drop(prepared.prepare_strict_desktop_usage().unwrap());
        assert_eq!(fs::read(&path).unwrap(), before);
        assert!(store.organization(&vnc).unwrap().recent.is_none());
        assert!(
            store
                .prepare(&vnc)
                .unwrap()
                .confirm_for_launch()
                .unwrap()
                .1
                .is_none()
        );
        v3_ticket
            .commit_after_receipt(VncAuthenticatedFirstFrameAdmitted)
            .unwrap();
        store.reload().unwrap();
        assert!(store.strict_vnc_v3() && !store.strict_rdp_v4());
        assert!(store.organization(&vnc).unwrap().recent.is_some());
        let v3_ticket = store
            .prepare(&vnc)
            .unwrap()
            .prepare_strict_desktop_usage()
            .unwrap();
        store.migrate_strict_rdp_v4().unwrap();
        let before = fs::read(&path).unwrap();
        assert!(
            v3_ticket
                .commit_after_receipt(VncAuthenticatedFirstFrameAdmitted)
                .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), before);

        let group_path = store.group_path(&group).unwrap();
        let rdp = store
            .create_in_group(strict_rdp_input("rdp"), Some(&group_path))
            .unwrap();
        store.set_favorite(&rdp, false, true).unwrap();
        let before = fs::read(&path).unwrap();
        let prepared = store.prepare(&rdp).unwrap();
        assert!(
            prepared
                .prepare_strict_desktop_usage()
                .unwrap()
                .commit_after_receipt(VncAuthenticatedFirstFrameAdmitted)
                .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), before);
        let stale = prepared.prepare_strict_desktop_usage().unwrap();
        let edited = store.replace(&rdp, strict_rdp_input("renamed")).unwrap();
        let original = store.replace(&edited, strict_rdp_input("rdp")).unwrap();
        assert!(rdp == original);
        let before = fs::read(&path).unwrap();
        assert!(prepared.prepare_strict_desktop_usage().is_err());
        assert!(
            stale
                .commit_after_receipt(RdpAuthenticatedFirstFrameAdmitted)
                .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), before);

        let prepared = store.prepare(&rdp).unwrap();
        let first = prepared.prepare_strict_desktop_usage().unwrap();
        let duplicate = prepared.prepare_strict_desktop_usage().unwrap();
        assert!(store.organization(&rdp).unwrap().recent.is_none());
        first
            .commit_after_receipt(RdpAuthenticatedFirstFrameAdmitted)
            .unwrap();
        let after = fs::read(&path).unwrap();
        assert!(
            duplicate
                .commit_after_receipt(RdpAuthenticatedFirstFrameAdmitted)
                .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), after);
        store.reload().unwrap();
        assert!(store.organization(&rdp).unwrap().recent.is_some());
        assert!(store.organization(&rdp).unwrap().favorite);
        assert!(store.templates().contains(&rdp));
        assert!(store.organization(&external).unwrap().recent.is_none());
        assert!(store.organization(&serial).unwrap().recent.is_none());
        let vnc_ticket = store
            .prepare(&vnc)
            .unwrap()
            .prepare_strict_desktop_usage()
            .unwrap();
        vnc_ticket
            .commit_after_receipt(VncAuthenticatedFirstFrameAdmitted)
            .unwrap();
        store.reload().unwrap();
        assert!(store.organization(&vnc).unwrap().recent.is_some());
    }

    #[test]
    fn strict_rdp_v4_explicit_cas_preserves_vnc_and_external() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let mut store = ProtocolStore::at(path.clone()).unwrap();
        assert!(store.migrate_strict_rdp_v4().is_err());
        assert!(!path.exists());
        let external = store
            .create(
                ProtocolInput::external("external", Protocol::Rdp, "192.0.2.8", 3389, None)
                    .unwrap(),
            )
            .unwrap();
        let v1 = fs::read(&path).unwrap();
        assert!(store.migrate_strict_rdp_v4().is_err());
        assert!(store.create(strict_rdp_input("rdp")).is_err());
        store.reload().unwrap();
        assert_eq!(fs::read(&path).unwrap(), v1);
        let group = store.save_group(None, None, "fixture", "#123456").unwrap();
        let v2 = fs::read(&path).unwrap();
        assert!(store.migrate_strict_rdp_v4().is_err());
        store.reload().unwrap();
        assert_eq!(fs::read(&path).unwrap(), v2);
        store.migrate_strict_vnc_v3().unwrap();
        let vnc = store.create(strict_input("vnc")).unwrap();
        let path_group = store.group_path(&group).unwrap();
        store.assign_group(&vnc, None, Some(&path_group)).unwrap();
        store.set_favorite(&vnc, false, true).unwrap();
        let v3 = fs::read(&path).unwrap();
        let doc3: serde_json::Value = serde_json::from_slice(&v3).unwrap();
        let prepared = store.prepare(&vnc).unwrap();
        let mut stale_store = ProtocolStore::at(path.clone()).unwrap();
        assert!(store.create(strict_rdp_input("rdp")).is_err());
        assert_eq!(fs::read(&path).unwrap(), v3);
        store.migrate_strict_rdp_v4().unwrap();
        assert!(prepared.confirm_current().is_err());
        assert!(stale_store.migrate_strict_rdp_v4().is_err());
        assert!(stale_store.migrate_strict_vnc_v3().is_err());
        let v4 = fs::read(&path).unwrap();
        let doc4: serde_json::Value = serde_json::from_slice(&v4).unwrap();
        assert_eq!(doc4["version"], 4);
        for key in ["templates", "catalog_id", "organizer"] {
            assert_eq!(doc3[key], doc4[key]);
        }
        store.migrate_strict_vnc_v3().unwrap();
        store.migrate_strict_rdp_v4().unwrap();
        store.reload().unwrap();
        assert_eq!(fs::read(&path).unwrap(), v4);
        assert!(store.strict_vnc_v3() && store.strict_rdp_v4());
        assert!(matches!(external.preview(), Ok(ProtocolDraft::External(_))));
        assert!(store.organization(&vnc).unwrap().favorite);
        // V3 strict VNC authoring still works inside V4.
        let extra = store.create(strict_input("extra")).unwrap();
        let edited = store.replace(&extra, strict_input("edited")).unwrap();
        store
            .duplicate_in_group(&edited, None, edited.duplicate_input("copy").unwrap())
            .unwrap();
        let rdp = store
            .create_in_group(strict_rdp_input("rdp"), Some(&path_group))
            .unwrap();
        let (draft, ticket) = store.prepare(&rdp).unwrap().confirm_for_launch().unwrap();
        assert!(ticket.is_none());
        let ProtocolDraft::StrictRdp(draft) = draft else {
            panic!("inert kind lost")
        };
        assert_eq!(draft.endpoint().to_string(), "192.0.2.8:3389");
        assert_eq!(draft.san(), "rdp.example.invalid");
        assert_eq!(draft.ca_sha256(), STRICT_CA);
        assert_eq!(draft.leaf_sha256(), STRICT_LEAF);
        assert_eq!(draft.resolution().dimensions(), (1280, 720));
        assert_eq!(draft.access(), StrictRdpAccess::ViewOnly);
        assert!(
            store
                .replace(&external, strict_rdp_input("converted"))
                .is_err()
        );
        assert!(
            store
                .duplicate_in_group(&rdp, Some(&path_group), strict_input("converted"))
                .is_err()
        );
        assert!(store.create(strict_rdp_input("rdp")).is_err());
        let ticket = store.prepare(&rdp).unwrap();
        let changed = store.replace(&rdp, strict_rdp_input("new")).unwrap();
        let back = store.replace(&changed, strict_rdp_input("rdp")).unwrap();
        assert!(back == rdp);
        assert!(ticket.verify_current().is_err());
        store
            .duplicate_in_group(
                &back,
                Some(&path_group),
                back.duplicate_input("rdp copy").unwrap(),
            )
            .unwrap();
        assert!(
            store
                .connection_search("rdp strict")
                .iter()
                .any(|r| r.template == back)
        );
    }

    #[test]
    fn strict_rdp_rejects_unreviewable_wire_and_preserves_empty_v4() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let mut store = ProtocolStore::at(path.clone()).unwrap();
        store.migrate_strict_vnc_v3().unwrap();
        store.migrate_strict_rdp_v4().unwrap();
        let empty = fs::read(&path).unwrap();
        store.migrate_strict_vnc_v3().unwrap();
        assert_eq!(fs::read(&path).unwrap(), empty);
        let row = store.create(strict_rdp_input("rdp")).unwrap();
        let bytes = fs::read(&path).unwrap();
        let original: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let binding = &original["templates"][0]["spec"]["binding"];
        assert_eq!(binding.as_object().unwrap().len(), 7);
        for (field, value) in [
            ("endpoint", "[fe80::1]:3389"),
            ("endpoint", "[fe80::1%3]:3389"),
            ("endpoint", "[::ffff:192.0.2.8]:3389"),
            ("endpoint", "0.0.0.0:3389"),
            ("endpoint", "192.0.2.8:03389"),
            ("endpoint", "192.0.2.8:0"),
            ("endpoint", "255.255.255.255:3389"),
            ("endpoint", "224.0.0.1:3389"),
            ("endpoint", "server.invalid:3389"),
            ("san", "192.0.2.9"),
            ("san", "*.example.invalid"),
            ("san", "RDP.example.invalid"),
            ("san", "rdp.example.invalid."),
            ("ca_sha256", "BAD"),
            (
                "leaf_sha256",
                "0000000000000000000000000000000000000000000000000000000000000000",
            ),
            ("leaf_sha256", "BAD"),
            ("resolution", "800x600"),
            ("access", "unknown"),
            ("username", "unsupported"),
            ("domain", "unsupported"),
            ("password", "unsupported"),
            ("ca_path", "unsupported"),
            ("ca_der", "unsupported"),
            ("runner", "unsupported"),
            ("raw", "unsupported"),
            ("auto_connect", "unsupported"),
        ] {
            let mut doc = original.clone();
            doc["templates"][0]["spec"]["binding"][field] = value.into();
            let bad_bytes = serde_json::to_vec(&doc).unwrap();
            fs::write(&path, &bad_bytes).unwrap();
            assert!(ProtocolStore::at(path.clone()).is_err(), "{field}: {value}");
            assert!(store.remove(&row).is_err());
            assert_eq!(fs::read(&path).unwrap(), bad_bytes);
        }
        for version in [1, 2, 3, 5] {
            let mut doc = original.clone();
            doc["version"] = version.into();
            if version == 1 {
                doc.as_object_mut().unwrap().remove("catalog_id");
                doc.as_object_mut().unwrap().remove("organizer");
            }
            let bad_bytes = serde_json::to_vec(&doc).unwrap();
            fs::write(&path, &bad_bytes).unwrap();
            assert!(ProtocolStore::at(path.clone()).is_err());
            assert_eq!(fs::read(&path).unwrap(), bad_bytes);
        }
        fs::write(&path, bytes).unwrap();
        store.reload().unwrap();
        store.remove(&row).unwrap();
        store.migrate_strict_vnc_v3().unwrap();
        store.reload().unwrap();
        assert!(store.strict_rdp_v4() && store.templates().is_empty());
    }

    #[test]
    fn typed_protocol_roundtrip_never_opens_device_or_connects() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let mut store = ProtocolStore::at(path.clone()).unwrap();
        assert!(!path.exists());
        let telnet = telnet_fixture();
        let serial = serial_fixture();
        let t = store
            .create(ProtocolInput::telnet("telnet fixture", &telnet).unwrap())
            .unwrap();
        let s = store
            .create(ProtocolInput::serial("serial fixture", &serial).unwrap())
            .unwrap();
        let r = store
            .create(
                ProtocolInput::external(
                    "rdp fixture",
                    Protocol::Rdp,
                    "SERVER.invalid",
                    3389,
                    Some(rdp_runner()),
                )
                .unwrap(),
            )
            .unwrap();
        let v = store
            .create(
                ProtocolInput::external("vnc fixture", Protocol::Vnc, "192.0.2.1", 5901, None)
                    .unwrap(),
            )
            .unwrap();
        let bytes = fs::read(&path).unwrap();
        let store = ProtocolStore::at(path.clone()).unwrap();
        assert_eq!(store.templates().len(), 4);
        match store.prepare(&t).unwrap().confirm_current().unwrap() {
            ProtocolDraft::Telnet(config) => assert!(config == telnet),
            _ => panic!("wrong protocol"),
        }
        match store.prepare(&s).unwrap().confirm_current().unwrap() {
            ProtocolDraft::Serial(config) => assert_eq!(config, serial),
            _ => panic!("wrong protocol"),
        }
        match store.prepare(&r).unwrap().confirm_current().unwrap() {
            ProtocolDraft::External(d) => {
                assert_eq!(d.protocol(), Protocol::Rdp);
                assert_eq!(d.host(), "server.invalid");
                assert_eq!(d.port(), 3389);
                assert_eq!(d.desired_runner(), Some(rdp_runner()));
                assert!(d.accepts_runner(rdp_runner()));
                assert!(!d.accepts_runner(RunnerKind::TigerVnc));
            }
            _ => panic!("wrong protocol"),
        }
        match store.prepare(&v).unwrap().confirm_current().unwrap() {
            ProtocolDraft::External(d) => {
                assert_eq!(d.protocol(), Protocol::Vnc);
                assert_eq!(d.host(), "192.0.2.1");
                assert_eq!(d.port(), 5901);
                assert_eq!(d.desired_runner(), None);
                assert!(d.accepts_runner(RunnerKind::TigerVnc));
                assert!(!d.accepts_runner(rdp_runner()));
            }
            _ => panic!("wrong protocol"),
        }
        assert_eq!(fs::read(path).unwrap(), bytes);
    }

    #[test]
    fn endpoint_runner_and_exact_serial_validation_no_fallback() {
        for (host, port) in [
            ("https://host.invalid", 3389),
            ("u@host.invalid", 3389),
            ("host.invalid", 0),
            ("host.invalid\n", 3389),
            ("0127.0.0.1", 3389),
        ] {
            assert!(ProtocolInput::external("bad", Protocol::Rdp, host, port, None).is_err());
        }
        assert!(
            ProtocolInput::external(
                "bad",
                Protocol::Rdp,
                "host.invalid",
                3389,
                Some(RunnerKind::TigerVnc)
            )
            .is_err()
        );
        assert!(
            ProtocolInput::external(
                "bad",
                Protocol::Vnc,
                "host.invalid",
                5900,
                Some(rdp_runner())
            )
            .is_err()
        );
        assert!(
            ProtocolInput::external("bad", Protocol::Vnc, "[2001:db8::1]", 5900, None).is_err()
        );
        let foreign = if cfg!(windows) {
            RunnerKind::MacWindowsApp
        } else {
            RunnerKind::WindowsMstsc
        };
        assert!(
            ProtocolInput::external("bad", Protocol::Rdp, "host.invalid", 3389, Some(foreign))
                .is_err()
        );
        let mut serial = serial_fixture();
        serial.baud_rate = 0;
        assert!(ProtocolInput::serial("bad", &serial).is_err());
        serial.baud_rate = 9600;
        serial.port = if cfg!(windows) {
            "/dev/ttyFixture".into()
        } else {
            "COM7".into()
        };
        assert!(ProtocolInput::serial("bad", &serial).is_err());
    }

    #[test]
    fn exact_catalog_cas_duplicate_edit_delete_and_old_review_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let mut one = ProtocolStore::at(path.clone()).unwrap();
        let mut stale_writer = ProtocolStore::at(path.clone()).unwrap();
        let original = one
            .create(ProtocolInput::telnet("one", &telnet_fixture()).unwrap())
            .unwrap();
        let before = fs::read(&path).unwrap();
        assert_eq!(
            stale_writer
                .create(ProtocolInput::serial("two", &serial_fixture()).unwrap())
                .err()
                .unwrap()
                .kind(),
            ErrorKind::WouldBlock
        );
        assert_eq!(fs::read(&path).unwrap(), before);
        assert!(
            one.replace(
                &original,
                ProtocolInput::serial("one", &serial_fixture()).unwrap()
            )
            .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), before);
        let copy = one
            .create(original.duplicate_input("copy").unwrap())
            .unwrap();
        assert_ne!(copy.id(), original.id());
        let prepared = one.prepare(&copy).unwrap();
        stale_writer.reload().unwrap();
        let updated = stale_writer
            .replace(&copy, copy.duplicate_input("renamed").unwrap())
            .unwrap();
        assert_eq!(copy.id(), updated.id());
        assert_eq!(
            prepared.confirm_current().err().unwrap().kind(),
            ErrorKind::WouldBlock
        );
        assert_eq!(one.remove(&copy).unwrap_err().kind(), ErrorKind::WouldBlock);
        one.reload().unwrap();
        one.remove(&updated).unwrap();
        assert_eq!(one.templates().len(), 1);
        assert_eq!(one.templates()[0].id(), original.id());
    }

    #[test]
    fn incompatible_or_unknown_sensitive_fields_preserve_document() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let mut store = ProtocolStore::at(path.clone()).unwrap();
        let row = store
            .create(
                ProtocolInput::external("rdp", Protocol::Rdp, "host.invalid", 3389, None).unwrap(),
            )
            .unwrap();
        let original = fs::read(&path).unwrap();
        let original_doc: serde_json::Value = serde_json::from_slice(&original).unwrap();
        for field in [
            "password",
            "credential_ref",
            "runner_path",
            "raw_args",
            "embedded",
        ] {
            let mut doc = original_doc.clone();
            doc["templates"][0]["spec"]["binding"][field] = serde_json::json!("unsupported");
            let bad_bytes = serde_json::to_vec(&doc).unwrap();
            fs::write(&path, &bad_bytes).unwrap();
            assert!(ProtocolStore::at(path.clone()).is_err());
            assert!(store.remove(&row).is_err());
            assert_eq!(fs::read(&path).unwrap(), bad_bytes);
        }
        let mut doc = original_doc.clone();
        doc["version"] = 99.into();
        let bytes = serde_json::to_vec(&doc).unwrap();
        fs::write(&path, &bytes).unwrap();
        assert!(ProtocolStore::at(path.clone()).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        let mut doc = original_doc;
        doc["platform"] = serde_json::json!(if cfg!(windows) { "linux" } else { "windows" });
        let bytes = serde_json::to_vec(&doc).unwrap();
        fs::write(&path, &bytes).unwrap();
        assert!(ProtocolStore::at(path.clone()).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn duplicate_labels_capacity_and_oversize_fail_without_repair() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let mut store = ProtocolStore::at(path.clone()).unwrap();
        let row = store
            .create(ProtocolInput::serial("one", &serial_fixture()).unwrap())
            .unwrap();
        let before = fs::read(&path).unwrap();
        assert!(store.create(row.duplicate_input("one").unwrap()).is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
        let mut doc = store.doc.clone().unwrap();
        *doc.templates_mut() = (0..=MAX_TEMPLATES)
            .map(|i| {
                let mut value = row.clone();
                value.id = format!("{i:032x}");
                value.spec.label = format!("fixture-{i}");
                value
            })
            .collect();
        let bad_bytes = serde_json::to_vec(&doc).unwrap();
        fs::write(&path, &bad_bytes).unwrap();
        assert!(ProtocolStore::at(path.clone()).is_err());
        assert!(store.remove(&row).is_err());
        assert_eq!(fs::read(&path).unwrap(), bad_bytes);
        let oversized = vec![b' '; MAX_BYTES as usize + 1];
        fs::write(&path, &oversized).unwrap();
        assert!(ProtocolStore::at(path.clone()).is_err());
        assert_eq!(fs::read(path).unwrap(), oversized);
    }
    #[test]
    fn v1_read_no_write_and_explicit_upgrade_preserves_ids_and_stales_old_review() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let mut a = ProtocolStore::at(path.clone()).unwrap();
        let config = telnet_fixture();
        let row = a
            .create(ProtocolInput::telnet("One", &config).unwrap())
            .unwrap();
        let before = fs::read(&path).unwrap();
        let v1: serde_json::Value = serde_json::from_slice(&before).unwrap();
        assert_eq!(v1["version"], 1);
        assert!(v1.get("catalog_id").is_none());
        let mut b = ProtocolStore::at(path.clone()).unwrap();
        assert!(b.groups().is_empty());
        assert_eq!(b.organization(&row).unwrap(), Organization::default());
        assert!(b.projections().1.is_empty());
        assert!(b.set_favorite(&row, false, false).is_ok());
        assert_eq!(fs::read(&path).unwrap(), before);
        let old_guard = b.prepare(&row).unwrap();
        let saved = a
            .replace(&row, row.duplicate_input("One updated").unwrap())
            .unwrap();
        let v1_after: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(v1_after["version"], 1);
        b.reload().unwrap();
        let before_upgrade = b.prepare(&saved).unwrap();
        let group = a.save_group(None, None, "Lab", "#abc123").unwrap();
        assert!(old_guard.confirm_current().is_err());
        assert!(before_upgrade.confirm_current().is_err());
        assert_eq!(
            b.set_favorite(&saved, false, true).unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        let v2: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(v2["version"], 2);
        assert_eq!(v2["templates"], v1_after["templates"]);
        assert_eq!(saved.id(), row.id());
        b.reload().unwrap();
        assert_eq!(b.group_path(&group).unwrap()[0].name, "Lab");
        assert!(
            matches!(b.prepare(&saved).unwrap().confirm_current().unwrap(),ProtocolDraft::Telnet(ref c)if c==&config)
        );
        let stale_aba = b.prepare(&saved).unwrap();
        b.set_favorite(&saved, false, true).unwrap();
        b.set_favorite(&saved, true, false).unwrap();
        assert!(stale_aba.confirm_current().is_err());
        let bytes = fs::read(&path).unwrap();
        let _ = ProtocolStore::at(path.clone()).unwrap();
        assert_eq!(fs::read(path).unwrap(), bytes);
    }

    #[test]
    fn nested_group_assignment_duplicate_detach_and_foreign_namespaces() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let mut store = ProtocolStore::at(path.clone()).unwrap();
        let root = store
            .save_group(None, None, "Production", "#123456")
            .unwrap();
        let root_path = store.group_path(&root).unwrap();
        let child = store
            .save_group(None, Some(&root_path), "Core", "#654321")
            .unwrap();
        let child_path = store.group_path(&child).unwrap();
        assert!(
            store
                .save_group(None, Some(&root_path), "Core", "#eeeeee")
                .is_err()
        );
        assert!(
            store
                .save_group(Some(&root_path[0]), Some(&child_path), "Cycle", "#123456")
                .is_err()
        );
        let row = store
            .create_in_group(
                ProtocolInput::serial("Board", &serial_fixture()).unwrap(),
                Some(&child_path),
            )
            .unwrap();
        store.set_favorite(&row, false, true).unwrap();
        let dup = store
            .duplicate_in_group(
                &row,
                Some(&child_path),
                row.duplicate_input("Board copy").unwrap(),
            )
            .unwrap();
        assert_eq!(store.organization(&dup).unwrap().group, Some(child.clone()));
        assert!(!store.organization(&dup).unwrap().favorite);
        assert!(store.organization(&dup).unwrap().recent.is_none());
        let other = tempfile::tempdir().unwrap();
        let mut other = ProtocolStore::at(other.path().join(FILE)).unwrap();
        let foreign = other.save_group(None, None, "Foreign", "#123456").unwrap();
        let foreign_path = other.group_path(&foreign).unwrap();
        assert!(
            store
                .assign_group(&row, Some(&child), Some(&foreign_path))
                .is_err()
        );
        let stale_plan = store.group_delete_plan(&root).unwrap();
        store.assign_group(&dup, Some(&child), None).unwrap();
        assert!(store.delete_group(&stale_plan).is_err());
        let plan = store.group_delete_plan(&root).unwrap();
        assert_eq!(plan.members.len(), 1);
        store.delete_group(&plan).unwrap();
        assert_eq!(store.templates().len(), 2);
        assert!(store.groups().is_empty());
        assert_eq!(store.organization(&row).unwrap().group, None);
        assert!(store.organization(&row).unwrap().favorite);
        store.remove(&row).unwrap();
        let reopened = ProtocolStore::at(path).unwrap();
        assert_eq!(reopened.templates().len(), 1);
        assert!(reopened.projections().0.is_empty());
    }

    #[test]
    fn organized_corrupt_fields_foreign_links_and_cycles_preserve_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let mut store = ProtocolStore::at(path.clone()).unwrap();
        let root = store.save_group(None, None, "Root", "#123456").unwrap();
        let root_path = store.group_path(&root).unwrap();
        let child = store
            .save_group(None, Some(&root_path), "Child", "#123456")
            .unwrap();
        let row = store
            .create_in_group(
                ProtocolInput::telnet("Test", &telnet_fixture()).unwrap(),
                Some(&root_path),
            )
            .unwrap();
        let original: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        for variant in 0..7 {
            let mut doc = original.clone();
            match variant {
                0 => doc["version"] = 1.into(), // v1 must reject present organizer
                1 => doc["organizer"]["metadata"][0]["id"] = "foreign-key".into(),
                2 => doc["organizer"]["metadata"][0]["value"]["group"] = "foreign-group".into(),
                3 => {
                    let groups = doc["organizer"]["groups"].as_array_mut().unwrap();
                    let old = groups
                        .iter_mut()
                        .find(|g| g["id"] == root.as_str())
                        .unwrap();
                    old["parent"] = child.as_str().into();
                }
                4 => doc["organizer"]["password"] = "unsupported".into(),
                5 => doc["catalog_id"] = "invalid".into(),
                6 => {
                    let groups = doc["organizer"]["groups"].as_array_mut().unwrap();
                    groups.push(groups[0].clone());
                }
                _ => unreachable!(),
            }
            let bytes = serde_json::to_vec(&doc).unwrap();
            fs::write(&path, &bytes).unwrap();
            assert!(
                ProtocolStore::at(path.clone()).is_err(),
                "variant {variant}"
            );
            assert!(store.remove(&row).is_err());
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
    }

    #[test]
    fn protocol_search_rank_source_revision_and_secret_rejection_no_recent_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let mut store = ProtocolStore::at(path.clone()).unwrap();
        let group = store
            .save_group(None, None, "Network lab", "#123456")
            .unwrap();
        let group_path = store.group_path(&group).unwrap();
        let a = store
            .create_in_group(
                ProtocolInput::telnet("Web gateway", &telnet_fixture()).unwrap(),
                Some(&group_path),
            )
            .unwrap();
        let b = store
            .create_in_group(
                ProtocolInput::telnet("Backup web", &telnet_fixture()).unwrap(),
                Some(&group_path),
            )
            .unwrap();
        store.set_favorite(&b, false, true).unwrap();
        let rows = store.connection_search("web lab telnet");
        assert_eq!(rows.len(), 2);
        assert!(rows[0].template == a);
        assert!(rows[1].template == b);
        assert_eq!(rows[0].group_label(), "Network lab");
        for query in [
            "ssh://u:p@host.invalid",
            "rdp://user%3Asecret%40host",
            "user@host.invalid",
            "line\nfeed",
        ] {
            assert!(store.connection_search(query).is_empty());
        }
        assert!(store.connection_search(&"x".repeat(1025)).is_empty());
        assert!(store.connection_search("no-match").is_empty());
        let before = fs::read(&path).unwrap();
        assert!(
            store
                .prepare_search_entry(&rows[0])
                .unwrap()
                .confirm_current()
                .is_ok()
        );
        assert!(store.projections().1.is_empty());
        assert_eq!(fs::read(&path).unwrap(), before);
        store.set_favorite(&b, true, false).unwrap();
        store.set_favorite(&b, false, true).unwrap();
        let reopened = ProtocolStore::at(path).unwrap();
        assert!(reopened.prepare_search_entry(&rows[0]).is_err());
        assert!(!reopened.connection_search("web lab telnet")[0].same_source(&rows[0]));
    }
    #[test]
    fn usage_legacy_never_upgrades_and_v2_ticket_is_inert_until_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let mut store = ProtocolStore::at(path.clone()).unwrap();
        let row = store
            .create(ProtocolInput::telnet("fixture", &telnet_fixture()).unwrap())
            .unwrap();
        let bytes = fs::read(&path).unwrap();
        let (_, legacy) = store.prepare(&row).unwrap().confirm_for_launch().unwrap();
        assert!(legacy.is_none());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert!(store.projections().1.is_empty());
        store.set_favorite(&row, false, true).unwrap(); // explicit V2 mutation
        let before = fs::read(&path).unwrap();
        let (_, ticket) = store.prepare(&row).unwrap().confirm_for_launch().unwrap();
        drop(ticket);
        assert_eq!(fs::read(&path).unwrap(), before);
        let wrong = store
            .prepare(&row)
            .unwrap()
            .confirm_for_launch()
            .unwrap()
            .1
            .unwrap();
        assert!(
            wrong
                .commit_after_receipt(ProtocolUsageEvidence::SerialDeviceOpened, Instant::now())
                .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), before);
        let actual = store
            .prepare(&row)
            .unwrap()
            .confirm_for_launch()
            .unwrap()
            .1
            .unwrap();
        // Synthetic classification only; the test never opens a socket.
        actual
            .commit_after_receipt(ProtocolUsageEvidence::TelnetTcpConnected, Instant::now())
            .unwrap();
        let current = ProtocolStore::at(path).unwrap();
        assert!(current.organization(&row).unwrap().favorite);
        assert_eq!(current.projections().1[0].id(), row.id());
    }

    #[test]
    fn observed_usage_exact_catalog_cas_and_aba_no_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let mut store = ProtocolStore::at(path.clone()).unwrap();
        let row = store
            .create(ProtocolInput::serial("fixture", &serial_fixture()).unwrap())
            .unwrap();
        store.set_favorite(&row, false, true).unwrap();
        let stale_ticket = store
            .prepare(&row)
            .unwrap()
            .confirm_for_launch()
            .unwrap()
            .1
            .unwrap();
        let updated = store
            .replace(&row, row.duplicate_input("updated").unwrap())
            .unwrap();
        let reverted = store
            .replace(&updated, updated.duplicate_input(row.label()).unwrap())
            .unwrap();
        assert!(row == reverted);
        let bytes = fs::read(&path).unwrap();
        assert_eq!(
            stale_ticket
                .commit_after_receipt(ProtocolUsageEvidence::SerialDeviceOpened, Instant::now())
                .unwrap_err()
                .kind(),
            ErrorKind::WouldBlock
        );
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert!(store.projections().1.is_empty());
        let ticket = store
            .prepare(&row)
            .unwrap()
            .confirm_for_launch()
            .unwrap()
            .1
            .unwrap();
        store.remove(&row).unwrap();
        let bytes = fs::read(&path).unwrap();
        assert!(
            ticket
                .commit_after_receipt(ProtocolUsageEvidence::SerialDeviceOpened, Instant::now())
                .is_err()
        );
        assert_eq!(fs::read(path).unwrap(), bytes);
    }

    #[test]
    fn observed_same_snapshot_batch_sorts_receipts_and_refuses_mixed_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let mut store = ProtocolStore::at(path.clone()).unwrap();
        let group = store.save_group(None, None, "lab", "#123456").unwrap();
        let group_path = store.group_path(&group).unwrap();
        let a = store
            .create_in_group(
                ProtocolInput::telnet("A", &telnet_fixture()).unwrap(),
                Some(&group_path),
            )
            .unwrap();
        let b = store
            .create(ProtocolInput::serial("B", &serial_fixture()).unwrap())
            .unwrap();
        store.set_favorite(&a, false, true).unwrap();
        let ta = store
            .prepare(&a)
            .unwrap()
            .confirm_for_launch()
            .unwrap()
            .1
            .unwrap();
        let tb = store
            .prepare(&b)
            .unwrap()
            .confirm_for_launch()
            .unwrap()
            .1
            .unwrap();
        let before = Instant::now();
        let after = before + std::time::Duration::from_millis(1);
        assert_eq!(
            commit_protocol_usage_receipts(vec![
                (tb, ProtocolUsageEvidence::SerialDeviceOpened, after),
                (ta, ProtocolUsageEvidence::TelnetTcpConnected, before)
            ])
            .unwrap(),
            2
        );
        store.reload().unwrap();
        assert_eq!(
            store
                .projections()
                .1
                .iter()
                .map(|row| row.id())
                .collect::<Vec<_>>(),
            vec![b.id(), a.id()]
        );
        assert!(store.organization(&a).unwrap().favorite);
        assert_eq!(store.organization(&a).unwrap().group, Some(group));
        let old = store
            .prepare(&a)
            .unwrap()
            .confirm_for_launch()
            .unwrap()
            .1
            .unwrap();
        store.set_favorite(&a, true, false).unwrap();
        let fresh = store
            .prepare(&b)
            .unwrap()
            .confirm_for_launch()
            .unwrap()
            .1
            .unwrap();
        let bytes = fs::read(&path).unwrap();
        assert!(
            commit_protocol_usage_receipts(vec![
                (old, ProtocolUsageEvidence::TelnetTcpConnected, before),
                (fresh, ProtocolUsageEvidence::SerialDeviceOpened, after)
            ])
            .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), bytes);
        // No bounded batch may accidentally combine other paths, even if
        // another file contains byte-identical V2 data.
        let other = tempfile::tempdir().unwrap();
        let other_path = other.path().join(FILE);
        fs::write(&other_path, &bytes).unwrap();
        let other = ProtocolStore::at(other_path.clone()).unwrap();
        let a_from_other = other
            .prepare(&a)
            .unwrap()
            .confirm_for_launch()
            .unwrap()
            .1
            .unwrap();
        let b_from_here = store
            .prepare(&b)
            .unwrap()
            .confirm_for_launch()
            .unwrap()
            .1
            .unwrap();
        assert!(
            commit_protocol_usage_receipts(vec![
                (
                    a_from_other,
                    ProtocolUsageEvidence::TelnetTcpConnected,
                    before
                ),
                (
                    b_from_here,
                    ProtocolUsageEvidence::SerialDeviceOpened,
                    after
                )
            ])
            .is_err()
        );
        assert_eq!(fs::read(&other_path).unwrap(), bytes);
        let over = (0..=MAX_PROTOCOL_USAGE_BATCH)
            .map(|_| {
                (
                    store
                        .prepare(&a)
                        .unwrap()
                        .confirm_for_launch()
                        .unwrap()
                        .1
                        .unwrap(),
                    ProtocolUsageEvidence::TelnetTcpConnected,
                    before,
                )
            })
            .collect();
        assert!(commit_protocol_usage_receipts(over).is_err());
        assert_eq!(commit_protocol_usage_receipts(Vec::new()).unwrap(), 0);
        assert_eq!(fs::read(path).unwrap(), bytes);
    }

    #[test]
    fn observed_external_evidence_respects_runner_and_handoff_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let mut store = ProtocolStore::at(path.clone()).unwrap();
        let row = store
            .create(
                ProtocolInput::external(
                    "Vnc",
                    Protocol::Vnc,
                    "example.invalid",
                    5900,
                    Some(RunnerKind::TigerVnc),
                )
                .unwrap(),
            )
            .unwrap();
        store.set_favorite(&row, false, true).unwrap();
        let bytes = fs::read(&path).unwrap();
        for mismatched in [
            ProtocolUsageEvidence::ExternalHandoffSubmitted(RunnerKind::TigerVnc),
            ProtocolUsageEvidence::ExternalProcessRunning(rdp_runner()),
            ProtocolUsageEvidence::TelnetTcpConnected,
        ] {
            let ticket = store
                .prepare(&row)
                .unwrap()
                .confirm_for_launch()
                .unwrap()
                .1
                .unwrap();
            assert!(
                ticket
                    .commit_after_receipt(mismatched, Instant::now())
                    .is_err()
            );
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
        // No external program is started by this metadata test.
        let ticket = store
            .prepare(&row)
            .unwrap()
            .confirm_for_launch()
            .unwrap()
            .1
            .unwrap();
        ticket
            .commit_after_receipt(
                ProtocolUsageEvidence::ExternalProcessRunning(RunnerKind::TigerVnc),
                Instant::now(),
            )
            .unwrap();
        let current = ProtocolStore::at(path).unwrap();
        assert_eq!(current.projections().1[0].id(), row.id());
    }
}
