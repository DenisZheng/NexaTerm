//! Device-local non-SSH protocol templates. Loading is inert; only validates
//! a bounded document and pure typed fields. No credential, executable path,
//! arbitrary runner arguments, device enumeration/open, network or launch.
//! RDP/VNC remain external launcher modes, not embedded protocol clients.
use super::{lower_hex, ordinary_path, writer_lock};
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
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

const SCHEMA: &str = "nexaterm-native-protocol-templates";
const FILE: &str = "protocol-templates.json";
const VERSION: u32 = 1;
const MAX_BYTES: u64 = 1024 * 1024;
pub const MAX_TEMPLATES: usize = 128;
pub const MAX_LABEL_CHARS: usize = 96;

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
}
impl ProtocolKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Telnet => "Telnet（明文）",
            Self::Serial => "串口",
            Self::Rdp => "RDP（外部）",
            Self::Vnc => "VNC（外部）",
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
}

impl Binding {
    fn kind(&self) -> ProtocolKind {
        match self {
            Self::Telnet { .. } => ProtocolKind::Telnet,
            Self::Serial { .. } => ProtocolKind::Serial,
            Self::Rdp { .. } => ProtocolKind::Rdp,
            Self::Vnc { .. } => ProtocolKind::Vnc,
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

/// Inert typed values for separate, fresh protocol-specific launch review.
/// Telnet still requires plaintext and measured viewport approval; serial
/// still requires explicit current device selection; external desktop still
/// requires actual runner discovery, version and endpoint confirmation.
pub enum ProtocolDraft {
    Telnet(TelnetConfig),
    Serial(SerialConfig),
    External(ExternalDraft),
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
struct Document {
    schema: String,
    version: u32,
    platform: Platform,
    revision: String,
    templates: Vec<ProtocolTemplate>,
}
impl Document {
    fn new(templates: Vec<ProtocolTemplate>) -> io::Result<Self> {
        let document = Self {
            schema: SCHEMA.into(),
            version: VERSION,
            platform: Platform::current()?,
            revision: nonce(),
            templates,
        };
        document.validate().map_err(|_| invalid())?;
        Ok(document)
    }
    fn validate(&self) -> io::Result<()> {
        if self.schema != SCHEMA
            || self.version != VERSION
            || Platform::current().ok() != Some(self.platform)
            || !lower_hex(&self.revision, 32)
            || self.templates.len() > MAX_TEMPLATES
        {
            return Err(bad());
        }
        let mut ids = BTreeSet::new();
        let mut labels = BTreeSet::new();
        for row in &self.templates {
            row.validate().map_err(|_| bad())?;
            if !ids.insert(row.id()) || !labels.insert(row.label()) {
                return Err(bad());
            }
        }
        Ok(())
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
    let doc: Document = serde_json::from_slice(&bytes).map_err(|_| bad())?;
    doc.validate()?;
    Ok(Some(doc))
}

/// Separate local file, neither SSH organizer IDs nor portable backup/sync.
/// No grouping IDs are persisted until an atomic same-catalog scheme exists.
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
        self.doc
            .as_ref()
            .map_or(&[], |doc| doc.templates.as_slice())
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
    pub fn create(&mut self, input: ProtocolInput) -> io::Result<ProtocolTemplate> {
        let mut rows = self.templates().to_vec();
        if rows.len() >= MAX_TEMPLATES {
            return Err(invalid());
        }
        let row = ProtocolTemplate {
            id: nonce(),
            spec: input.0,
        };
        rows.push(row.clone());
        self.commit(rows)?;
        Ok(row)
    }
    pub fn replace(
        &mut self,
        expected: &ProtocolTemplate,
        input: ProtocolInput,
    ) -> io::Result<ProtocolTemplate> {
        let mut rows = self.templates().to_vec();
        let row = rows
            .iter_mut()
            .find(|row| *row == expected)
            .ok_or_else(stale)?;
        // Stable ID also identifies the protocol family. Explicitly create
        // a new template to switch route type; never relabel a live ID.
        if row.kind() != input.0.binding.kind() {
            return Err(invalid());
        }
        row.spec = input.0;
        let saved = row.clone();
        self.commit(rows)?;
        Ok(saved)
    }
    pub fn remove(&mut self, expected: &ProtocolTemplate) -> io::Result<()> {
        let mut rows = self.templates().to_vec();
        let index = rows
            .iter()
            .position(|row| row == expected)
            .ok_or_else(stale)?;
        rows.remove(index);
        self.commit(rows)
    }

    fn commit(&mut self, rows: Vec<ProtocolTemplate>) -> io::Result<()> {
        let next = Document::new(rows)?;
        let bytes = serde_json::to_vec_pretty(&next).map_err(|_| invalid())?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(invalid());
        }
        let _lock = writer_lock(&self.path)?;
        self.verify()?;
        if self.templates() == next.templates {
            return Ok(());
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
            draft,
        })
    }
}

/// Move-only catalog guard. Confirmation returns inert typed fields, not a
/// Reviewed Telnet or external runner launch ticket and not an open serial port.
pub struct PreparedProtocolTemplate {
    path: PathBuf,
    doc: Document,
    draft: ProtocolDraft,
}
impl PreparedProtocolTemplate {
    pub fn draft(&self) -> &ProtocolDraft {
        &self.draft
    }
    pub fn confirm_current(self) -> io::Result<ProtocolDraft> {
        if read(&self.path)?.as_ref() != Some(&self.doc) {
            return Err(stale());
        }
        Ok(self.draft)
    }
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
        doc.templates = (0..=MAX_TEMPLATES)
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
}
