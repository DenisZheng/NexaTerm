//! 独立的可移植连接元数据、显式导出/导入审阅及单目录 CAS。此处**不**读 Vault、私钥、
//! 命令/终端历史、其他设置文件，不连接任何服务，不将真实元数据发送到 WebDAV。
//! 元数据含内部主机/用户名等隐私，序列化缓冲只为未来独立加密层准备。
use super::{
    Catalog, DiskDocument, Fingerprint, GroupId, ID_VERSION, MAX_BYTES, PreviewTheme, Profile,
    ProfileAuth, ProfileId, ProfileStore, RECENT_LIMIT, RECENT_LIMITS, SavedProfile,
    VAULT_ID_VERSION, advance_catalog_revisions, invalid, lower_hex, ordinary_path,
    present_advanced, read_profiles, valid_address, writer_lock,
};
use crate::ssh_advanced::AdvancedOptions;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt,
    io::{self, ErrorKind, Write},
    net::Ipv6Addr,
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;
use zeroize::{Zeroize, Zeroizing};

pub mod encrypted;
pub mod local_file;

const FORMAT: &str = "nexaterm-native-portable-metadata";
const VERSION: u16 = 1;
const ADVANCED_VERSION: u16 = 2;
const MAX_ROWS: usize = 10_000;
const MAX_GROUPS: usize = 1024;
const MAX_GROUP_DEPTH: usize = 32;
const MAX_TEXT: usize = 256;
const MAX_GROUP_TEXT: usize = 128;
const MAX_DIRECTORY: usize = 4096;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PortableError {
    NeedV6,
    StaleCatalog,
    InvalidSelection,
    UnsafeProfile(ProfileId),
    AdvancedProfile(ProfileId),
    UnsafeGroup(GroupId),
    InvalidDocument,
    UnsupportedVersion,
    Limit,
    Conflict(u32),
    TrustRequired(u32),
    AuthRequired(u32),
    GroupConflict,
    PreferenceConflict,
    ExplicitNewCatalogRequired,
    NothingSelected,
    Store(io::ErrorKind),
}
impl fmt::Display for PortableError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Portable metadata: {self:?}")
    }
}
impl Error for PortableError {}
fn store_error(error: io::Error) -> PortableError {
    match error.kind() {
        ErrorKind::WouldBlock => PortableError::StaleCatalog,
        ErrorKind::AlreadyExists => PortableError::StaleCatalog,
        kind => PortableError::Store(kind),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthHint {
    PromptPassword,
    PrivateKeyNeedsLocalSelection,
    VaultBoundNeedsManualRebind,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteHint {
    Direct,
    ProxyBlocked,
    JumpBlocked,
}

/// 文档内序号绝非 native stable ID；结构只含显式允许的元数据。
/// 不派生 Debug，避免在诊断中暴露用户的连接名称/主机/用户名。
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortableRow {
    pub row: u32,
    pub label: String,
    pub address: String,
    pub user: String,
    pub host_key: String,
    pub auth: AuthHint,
    pub route: RouteHint,
    pub group: Option<u32>,
    pub favorite: bool,
    pub remote_initial_dir: Option<String>,
    /// V2 only. Null is not an explicit validated advanced policy.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_advanced"
    )]
    pub advanced: Option<Box<AdvancedOptions>>,
}
impl PortableRow {
    pub fn advanced_options(&self) -> Option<AdvancedOptions> {
        self.advanced.as_deref().copied()
    }
}
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortableGroup {
    pub group: u32,
    pub parent: Option<u32>,
    pub name: String,
    pub color: String,
}
#[derive(Clone, Copy, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortablePreferences {
    pub theme: Option<PreviewTheme>,
    pub recent_limit: Option<usize>,
}
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    format: String,
    version: u16,
    capture: String,
    source_revision: u64,
    rows: Vec<PortableRow>,
    groups: Vec<PortableGroup>,
    preferences: PortablePreferences,
}
// Metadata is not a credential value, but can disclose infrastructure. Best-effort wipe
// the owned DTO strings as well as the bounded serializer/decrypt buffers.
impl Drop for Wire {
    fn drop(&mut self) {
        self.format.zeroize();
        self.capture.zeroize();
        for row in &mut self.rows {
            row.label.zeroize();
            row.address.zeroize();
            row.user.zeroize();
            row.host_key.zeroize();
            row.remote_initial_dir.zeroize();
        }
        for group in &mut self.groups {
            group.name.zeroize();
            group.color.zeroize();
        }
    }
}
/// 完整严格校验的可移植审阅对象；不是 Profile、可连接配置、权限或已认证文件。
/// 公开只读视图，无 serde/Debug 直接整对象导出。
pub struct PortableDocument(Wire);
/// 仅供后续独立封装/加密的明文缓冲；不得直接写入日志、远端或持久文件。
pub struct PlaintextForSealing(Zeroizing<Vec<u8>>);
impl PlaintextForSealing {
    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_slice()
    }
}
impl PortableDocument {
    pub fn version(&self) -> u16 {
        self.0.version
    }
    pub fn capture(&self) -> &str {
        &self.0.capture
    }
    pub fn source_revision(&self) -> u64 {
        self.0.source_revision
    }
    pub fn rows(&self) -> &[PortableRow] {
        &self.0.rows
    }
    pub fn groups(&self) -> &[PortableGroup] {
        &self.0.groups
    }
    pub fn preferences(&self) -> PortablePreferences {
        self.0.preferences
    }
    /// 当前只提供 in-memory 受限序列化。不得将这个含私密基础设施元数据的
    /// 明文用于 `opaque-nonsecret`、日志或实际远端发布；后续需独立认证加密封装。
    pub fn encode_for_sealing(self) -> Result<PlaintextForSealing, PortableError> {
        self.encode_bounded(MAX_BYTES)
    }
    // A fixed preallocated buffer avoids leaving serialized private metadata in old
    // heap allocations if Vec grows. The cursor cannot extend the buffer.
    fn encode_bounded(self, limit: usize) -> Result<PlaintextForSealing, PortableError> {
        let mut bytes = Zeroizing::new(Vec::new());
        bytes
            .try_reserve_exact(limit)
            .map_err(|_| PortableError::Limit)?;
        bytes.resize(limit, 0);
        let mut writer = io::Cursor::new(bytes.as_mut_slice());
        serde_json::to_writer(&mut writer, &self.0).map_err(|err| {
            if err.is_io() {
                PortableError::Limit
            } else {
                PortableError::InvalidDocument
            }
        })?;
        let written = writer.position() as usize;
        bytes.truncate(written);
        Ok(PlaintextForSealing(bytes))
    }
    /// 只验证格式，不证明来源可信。未来加密层应在认证解密后再调用；不写任何本地数据。
    pub fn parse_untrusted_metadata(bytes: &[u8]) -> Result<Self, PortableError> {
        if bytes.is_empty() || bytes.len() > MAX_BYTES {
            return Err(PortableError::Limit);
        }
        let wire =
            serde_json::from_slice::<Wire>(bytes).map_err(|_| PortableError::InvalidDocument)?;
        wire.validate()?;
        Ok(Self(wire))
    }
}
fn safe_text(value: &str, max: usize) -> bool {
    !value.is_empty()&&value.len()<=max&&value.trim()==value&&!value.chars().any(|c|c.is_control()||matches!(c,'\u{fffd}'|'\u{feff}'|'\u{061c}'|'\u{200e}'|'\u{200f}'|'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
        && !value.contains("PRIVATE KEY-----")&&!value.contains("PuTTY-User-Key-File-")&&!(value.contains(':')&&value.contains('@'))
}
fn canonical_address(address: &str) -> Option<String> {
    if !valid_address(address) {
        return None;
    }
    let (host, port) = address.rsplit_once(':')?;
    let port = port.parse::<u16>().ok()?;
    if let Some(ip) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return Some(format!("[{}]:{port}", ip.parse::<Ipv6Addr>().ok()?));
    }
    Some(format!("{}:{port}", host.to_ascii_lowercase()))
}
fn canonical_pin(pin: &str) -> Option<String> {
    pin.parse::<Fingerprint>()
        .ok()
        .filter(|f| f.is_sha256())
        .map(|f| f.to_string())
}
fn valid_remote_dir(dir: &str) -> bool {
    dir.starts_with('/') && !dir.contains('\\') && safe_text(dir, MAX_DIRECTORY)
}
fn valid_color(color: &str) -> bool {
    color.strip_prefix('#').is_some_and(|s| lower_hex(s, 6))
}
fn row_valid(row: &PortableRow) -> bool {
    safe_text(&row.label, MAX_TEXT)
        && safe_text(&row.user, MAX_TEXT)
        && !row.user.contains([':', '/'])
        && !row.user.chars().any(char::is_whitespace)
        && canonical_address(&row.address).as_deref() == Some(row.address.as_str())
        && canonical_pin(&row.host_key).as_deref() == Some(row.host_key.as_str())
        && row
            .remote_initial_dir
            .as_deref()
            .is_none_or(valid_remote_dir)
        && (row.advanced.is_none()
            || (row.route == RouteHint::Direct
                && row.auth != AuthHint::VaultBoundNeedsManualRebind))
        && !(row.auth == AuthHint::VaultBoundNeedsManualRebind && row.route != RouteHint::Direct)
        && !(row.route == RouteHint::JumpBlocked
            && row.auth != AuthHint::PrivateKeyNeedsLocalSelection)
}
impl Wire {
    fn validate(&self) -> Result<(), PortableError> {
        if self.format != FORMAT || !matches!(self.version, VERSION | ADVANCED_VERSION) {
            return Err(PortableError::UnsupportedVersion);
        }
        let has_advanced = self.rows.iter().any(|row| row.advanced.is_some());
        if self.version == VERSION && has_advanced {
            return Err(PortableError::UnsupportedVersion);
        }
        if self.version == ADVANCED_VERSION && !has_advanced {
            return Err(PortableError::InvalidDocument);
        }
        if !lower_hex(&self.capture, 32) || self.source_revision == 0 {
            return Err(PortableError::InvalidDocument);
        }
        if self.rows.len() > MAX_ROWS || self.groups.len() > MAX_GROUPS {
            return Err(PortableError::Limit);
        }
        if self
            .preferences
            .recent_limit
            .is_some_and(|limit| !RECENT_LIMITS.contains(&limit))
        {
            return Err(PortableError::InvalidDocument);
        }
        let mut sibling_names = BTreeSet::new();
        let mut depths = Vec::with_capacity(self.groups.len());
        for (index, group) in self.groups.iter().enumerate() {
            let expected = (index + 1) as u32;
            if group.group != expected
                || !safe_text(&group.name, MAX_GROUP_TEXT)
                || !valid_color(&group.color)
                || !sibling_names.insert((group.parent, group.name.as_str()))
            {
                return Err(PortableError::InvalidDocument);
            }
            let depth = match group.parent {
                None => 1,
                Some(parent) if parent > 0 && parent < expected => {
                    depths[(parent - 1) as usize] + 1
                }
                _ => return Err(PortableError::InvalidDocument),
            };
            if depth > MAX_GROUP_DEPTH {
                return Err(PortableError::Limit);
            }
            depths.push(depth);
        }
        let mut labels = BTreeSet::new();
        for (index, row) in self.rows.iter().enumerate() {
            if row.row != (index + 1) as u32
                || !row_valid(row)
                || !labels.insert(row.label.as_str())
                || row
                    .group
                    .is_some_and(|g| g == 0 || g as usize > self.groups.len())
            {
                return Err(PortableError::InvalidDocument);
            }
        }
        Ok(())
    }
}

/// 只备份明确勾选的连接、组及单独选择的偏好；被选连接的祖先组也进入审阅。
pub struct ExportSelection {
    pub profiles: Vec<ProfileId>,
    pub groups: Vec<GroupId>,
    pub include_remote_dirs: bool,
    pub include_theme: bool,
    pub include_recent_limit: bool,
}
/// 这个内部票据包含完整本地 catalog 用于 CAS，但从不序列化、Debug 或返回原 catalog。
pub struct ExportReview {
    path: PathBuf,
    catalog: Catalog,
    document: PortableDocument,
}
impl ExportReview {
    pub fn document(&self) -> &PortableDocument {
        &self.document
    }
}
fn exact_v6(store: &ProfileStore) -> Result<Catalog, PortableError> {
    if !store.persisted || store.doc.version != VAULT_ID_VERSION {
        return Err(PortableError::NeedV6);
    }
    let _guard = writer_lock(&store.path).map_err(store_error)?;
    let DiskDocument::Current(current) = read_profiles(&store.path).map_err(store_error)? else {
        return Err(PortableError::StaleCatalog);
    };
    if current != store.doc || current.version != VAULT_ID_VERSION {
        return Err(PortableError::StaleCatalog);
    }
    Ok(current)
}
impl ProfileStore {
    pub fn review_portable_export(
        &self,
        selection: ExportSelection,
    ) -> Result<ExportReview, PortableError> {
        self.review_portable_export_impl(selection, true)
    }

    /// Explicit compatibility request for a V1-only reader. Selected
    /// advanced settings must not be stripped to create a V1 document.
    pub fn review_portable_export_v1(
        &self,
        selection: ExportSelection,
    ) -> Result<ExportReview, PortableError> {
        self.review_portable_export_impl(selection, false)
    }

    fn review_portable_export_impl(
        &self,
        selection: ExportSelection,
        allow_advanced: bool,
    ) -> Result<ExportReview, PortableError> {
        let catalog = exact_v6(self)?;
        let profile_ids: BTreeSet<_> = selection.profiles.iter().collect();
        let explicit_groups: BTreeSet<_> = selection.groups.iter().collect();
        if profile_ids.len() != selection.profiles.len()
            || explicit_groups.len() != selection.groups.len()
            || profile_ids.len() > MAX_ROWS
            || explicit_groups.len() > MAX_GROUPS
        {
            return Err(PortableError::InvalidSelection);
        }
        let profiles: Vec<_> = catalog
            .profiles
            .iter()
            .filter(|row| profile_ids.contains(&row.id))
            .collect();
        if profiles.len() != profile_ids.len() {
            return Err(PortableError::InvalidSelection);
        }
        // Portable v1 cannot represent the exact advanced policy. Refuse
        // the entire explicit selection before encoding/sealing/upload.
        if !allow_advanced
            && let Some(row) = profiles.iter().find(|row| row.profile.advanced.is_some())
        {
            return Err(PortableError::AdvancedProfile(row.id.clone()));
        }
        let version = if profiles.iter().any(|row| row.profile.advanced.is_some()) {
            ADVANCED_VERSION
        } else {
            VERSION
        };
        let mut group_ids: BTreeSet<GroupId> = BTreeSet::new();
        for id in explicit_groups.into_iter().cloned().chain(
            profiles
                .iter()
                .filter_map(|row| catalog.organizer.organization(&row.id).group),
        ) {
            let path = catalog
                .organizer
                .group_path(&id)
                .map_err(|_| PortableError::InvalidSelection)?;
            for group in path {
                group_ids.insert(group.id);
            }
        }
        if group_ids.len() > MAX_GROUPS {
            return Err(PortableError::Limit);
        }
        // 审阅实际组树的副本，保持同父已有 order；序号仅在此次文档内有效。
        let mut ordered: Vec<_> = catalog
            .organizer
            .groups()
            .iter()
            .filter(|g| group_ids.contains(&g.id))
            .cloned()
            .collect();
        let mut depths = BTreeMap::new();
        for group in &ordered {
            depths.insert(
                group.id.clone(),
                catalog
                    .organizer
                    .group_path(&group.id)
                    .map_err(|_| PortableError::InvalidSelection)?
                    .len(),
            );
        }
        ordered.sort_by(|a, b| {
            (depths[&a.id], &a.parent, a.order, &a.id).cmp(&(
                depths[&b.id],
                &b.parent,
                b.order,
                &b.id,
            ))
        });
        let mut mapping = BTreeMap::new();
        let mut groups = Vec::new();
        for group in &ordered {
            if !safe_text(&group.name, MAX_GROUP_TEXT) || !valid_color(&group.color) {
                return Err(PortableError::UnsafeGroup(group.id.clone()));
            }
            let alias = (groups.len() + 1) as u32;
            let parent = match &group.parent {
                None => None,
                Some(id) => Some(*mapping.get(id).ok_or(PortableError::InvalidSelection)?),
            };
            groups.push(PortableGroup {
                group: alias,
                parent,
                name: group.name.clone(),
                color: group.color.clone(),
            });
            mapping.insert(group.id.clone(), alias);
        }
        let mut rows = Vec::new();
        for saved in profiles {
            let profile = &saved.profile;
            let organization = catalog.organizer.organization(&saved.id);
            let auth = if profile.vault_password_ref.is_some() {
                AuthHint::VaultBoundNeedsManualRebind
            } else {
                match profile.auth {
                    ProfileAuth::PrivateKey => AuthHint::PrivateKeyNeedsLocalSelection,
                    ProfileAuth::Password => AuthHint::PromptPassword,
                }
            };
            let route = if profile.jump_profile_id.is_some() {
                RouteHint::JumpBlocked
            } else if profile.proxy.is_some() {
                RouteHint::ProxyBlocked
            } else {
                RouteHint::Direct
            };
            let row = PortableRow {
                row: (rows.len() + 1) as u32,
                label: profile.label.clone(),
                address: canonical_address(&profile.address)
                    .ok_or_else(|| PortableError::UnsafeProfile(saved.id.clone()))?,
                user: profile.user.clone(),
                host_key: canonical_pin(&profile.host_key)
                    .ok_or_else(|| PortableError::UnsafeProfile(saved.id.clone()))?,
                auth,
                route,
                group: organization
                    .group
                    .as_ref()
                    .map(|id| {
                        mapping
                            .get(id)
                            .copied()
                            .ok_or(PortableError::InvalidSelection)
                    })
                    .transpose()?,
                favorite: organization.favorite,
                remote_initial_dir: selection
                    .include_remote_dirs
                    .then(|| profile.initial_dir.clone())
                    .flatten(),
                advanced: profile.advanced.clone(),
            };
            if !row_valid(&row) {
                return Err(PortableError::UnsafeProfile(saved.id.clone()));
            }
            rows.push(row);
        }
        let preferences = PortablePreferences {
            theme: if selection.include_theme {
                catalog.theme
            } else {
                None
            },
            recent_limit: selection
                .include_recent_limit
                .then(|| catalog.organizer.recent_limit()),
        };
        if rows.is_empty() && groups.is_empty() && preferences == PortablePreferences::default() {
            return Err(PortableError::NothingSelected);
        }
        let wire = Wire {
            format: FORMAT.into(),
            version,
            capture: format!("{:032x}", rand::random::<u128>()),
            source_revision: catalog.catalog_revision.ok_or(PortableError::NeedV6)?,
            rows,
            groups,
            preferences,
        };
        wire.validate()?;
        // 检查真实序列化预算，但只保留经过审阅的DTO及完整本地CAS票据。
        let size =
            Zeroizing::new(serde_json::to_vec(&wire).map_err(|_| PortableError::InvalidDocument)?)
                .len();
        if size > MAX_BYTES {
            return Err(PortableError::Limit);
        }
        Ok(ExportReview {
            path: self.path.clone(),
            catalog,
            document: PortableDocument(wire),
        })
    }
    /// 用户确认后复核准确源 catalog/revision（含 ABA），返回本次历史快照，不持锁等待网络。
    pub fn confirm_portable_export(
        &self,
        review: ExportReview,
    ) -> Result<PortableDocument, PortableError> {
        if self.path != review.path || self.doc != review.catalog {
            return Err(PortableError::StaleCatalog);
        }
        let current = exact_v6(self)?;
        if current != review.catalog {
            return Err(PortableError::StaleCatalog);
        }
        Ok(review.document)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum Conflict {
    RouteBlocked,
    VaultBound,
    ExistingExact,
    SameName,
    SameTarget,
    ProtectedTarget,
    AdvancedPolicyConflict,
    HostPinConflict,
    SourceTargetDuplicate,
    SourcePinConflict,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RowReview {
    pub row: u32,
    pub conflicts: Vec<Conflict>,
    pub local_key_required: bool,
}
impl RowReview {
    pub fn blocked(&self) -> bool {
        self.conflicts.iter().any(|c| {
            matches!(
                c,
                Conflict::RouteBlocked
                    | Conflict::VaultBound
                    | Conflict::ExistingExact
                    | Conflict::ProtectedTarget
                    | Conflict::AdvancedPolicyConflict
                    | Conflict::HostPinConflict
                    | Conflict::SourcePinConflict
            )
        })
    }
    pub fn duplicate_target(&self) -> bool {
        self.conflicts
            .iter()
            .any(|c| matches!(c, Conflict::SameTarget | Conflict::SourceTargetDuplicate))
    }
}
/// 不含任何写入操作的本地目标审阅；新建备份导入不会引用源 stable ID。
pub struct ImportReview {
    path: PathBuf,
    catalog: Catalog,
    persisted: bool,
    document: PortableDocument,
    rows: Vec<RowReview>,
}
impl ImportReview {
    pub fn document(&self) -> &PortableDocument {
        &self.document
    }
    pub fn rows(&self) -> &[RowReview] {
        &self.rows
    }
    pub fn target_revision(&self) -> Option<u64> {
        self.catalog.catalog_revision
    }
    pub fn target_empty(&self) -> bool {
        self.catalog.profiles.is_empty() && self.catalog.organizer.groups().is_empty()
    }
    pub fn target_missing(&self) -> bool {
        !self.persisted
    }
}
fn review_rows(wire: &Wire, catalog: &Catalog) -> Vec<RowReview> {
    let mut existing_hosts: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut existing_targets: BTreeMap<(String, String), Vec<&SavedProfile>> = BTreeMap::new();
    let existing_names: BTreeSet<_> = catalog
        .profiles
        .iter()
        .map(|r| r.profile.label.to_lowercase())
        .collect();
    for saved in &catalog.profiles {
        if let (Some(address), Some(pin)) = (
            canonical_address(&saved.profile.address),
            canonical_pin(&saved.profile.host_key),
        ) {
            existing_hosts
                .entry(address.clone())
                .or_default()
                .insert(pin);
            existing_targets
                .entry((address, saved.profile.user.clone()))
                .or_default()
                .push(saved);
        }
    }
    let mut source_hosts: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    let mut source_targets: BTreeMap<(&str, &str), usize> = BTreeMap::new();
    let mut source_advanced: BTreeMap<(&str, &str), Option<AdvancedOptions>> = BTreeMap::new();
    let mut source_advanced_conflict = BTreeSet::new();
    for row in &wire.rows {
        source_hosts
            .entry(&row.address)
            .or_default()
            .insert(&row.host_key);
        *source_targets.entry((&row.address, &row.user)).or_default() += 1;
        let key = (row.address.as_str(), row.user.as_str());
        if let Some(previous) = source_advanced.insert(key, row.advanced_options())
            && previous != row.advanced_options()
        {
            source_advanced_conflict.insert(key);
        }
    }
    wire.rows
        .iter()
        .map(|row| {
            let mut conflicts = Vec::new();
            if row.route != RouteHint::Direct {
                conflicts.push(Conflict::RouteBlocked);
            }
            if row.auth == AuthHint::VaultBoundNeedsManualRebind {
                conflicts.push(Conflict::VaultBound);
            }
            if existing_names.contains(&row.label.to_lowercase()) {
                conflicts.push(Conflict::SameName);
            }
            if existing_hosts
                .get(&row.address)
                .is_some_and(|pins| pins.iter().any(|pin| pin != &row.host_key))
            {
                conflicts.push(Conflict::HostPinConflict);
            }
            if let Some(targets) = existing_targets.get(&(row.address.clone(), row.user.clone())) {
                conflicts.push(Conflict::SameTarget);
                if targets.iter().any(|saved| {
                    (saved.profile.advanced.is_some() && row.advanced.is_none())
                        || saved.profile.vault_password_ref.is_some()
                        || saved.profile.proxy.is_some()
                        || saved.profile.jump_profile_id.is_some()
                }) {
                    conflicts.push(Conflict::ProtectedTarget);
                }
                if targets
                    .iter()
                    .any(|saved| saved.profile.advanced_options() != row.advanced_options())
                {
                    conflicts.push(Conflict::AdvancedPolicyConflict);
                }
                if targets.iter().any(|saved| {
                    saved.profile.advanced_options() == row.advanced_options()
                        && (row.advanced.is_none()
                            || matches!(
                                (saved.profile.auth, row.auth),
                                (ProfileAuth::Password, AuthHint::PromptPassword)
                                    | (
                                        ProfileAuth::PrivateKey,
                                        AuthHint::PrivateKeyNeedsLocalSelection
                                    )
                            ))
                        && saved.profile.label == row.label
                        && canonical_pin(&saved.profile.host_key).as_deref()
                            == Some(row.host_key.as_str())
                }) {
                    conflicts.push(Conflict::ExistingExact);
                }
            }
            if source_hosts
                .get(row.address.as_str())
                .is_some_and(|pins| pins.len() > 1)
            {
                conflicts.push(Conflict::SourcePinConflict);
            }
            if source_advanced_conflict.contains(&(row.address.as_str(), row.user.as_str()))
                && !conflicts.contains(&Conflict::AdvancedPolicyConflict)
            {
                conflicts.push(Conflict::AdvancedPolicyConflict);
            }
            if source_targets
                .get(&(row.address.as_str(), row.user.as_str()))
                .is_some_and(|count| *count > 1)
            {
                conflicts.push(Conflict::SourceTargetDuplicate);
            }
            RowReview {
                row: row.row,
                conflicts,
                local_key_required: row.auth == AuthHint::PrivateKeyNeedsLocalSelection,
            }
        })
        .collect()
}
impl ProfileStore {
    pub fn review_portable_import(
        &self,
        document: PortableDocument,
    ) -> Result<ImportReview, PortableError> {
        document.0.validate()?;
        let catalog = if self.persisted {
            exact_v6(self)?
        } else {
            // Not a V5 migration path: freshly missing destination only.
            let _guard = writer_lock(&self.path).map_err(store_error)?;
            if !matches!(
                read_profiles(&self.path).map_err(store_error)?,
                DiskDocument::Missing
            ) || self.doc.version != ID_VERSION
                || !self.doc.profiles.is_empty()
                || !self.doc.organizer.groups().is_empty()
            {
                return Err(PortableError::StaleCatalog);
            }
            self.doc.clone()
        };
        let rows = review_rows(&document.0, &catalog);
        Ok(ImportReview {
            path: self.path.clone(),
            catalog,
            persisted: self.persisted,
            document,
            rows,
        })
    }
}

/// 每条决定只针对本次 portable 序号，认可准确独立信任 pin；私钥须目标本机重新选择。
pub struct RowDecision {
    pub row: u32,
    pub new_label: String,
    pub trusted_pin: String,
    pub local_identity: Option<PathBuf>,
    pub accept_duplicate_target: bool,
    pub preserve_favorite: bool,
}
/// 非空库只准新建明确的独立根组或不分组；不按源名称自动合并已有分组。
pub enum GroupPlacement {
    Ungrouped,
    RestoreTreeIntoEmpty,
    NewRoot { name: String, color: String },
}
pub struct ImportSelection {
    pub rows: Vec<RowDecision>,
    pub placement: GroupPlacement,
    pub apply_theme: bool,
    pub apply_recent_limit: bool,
    pub initialize_missing_catalog: bool,
}
/// 完整构造的下一个本地 catalog。不可 clone/Debug，也不在准备期写文件。
pub struct ImportPlan {
    path: PathBuf,
    expected: Catalog,
    persisted: bool,
    next: Catalog,
    rows: Vec<(u32, ProfileId)>,
    groups: Vec<(u32, GroupId)>,
}
pub struct ImportReceipt {
    pub profiles: Vec<(u32, ProfileId)>,
    pub groups: Vec<(u32, GroupId)>,
    pub catalog_revision: Option<u64>,
}

impl ImportReview {
    pub fn prepare(self, selection: ImportSelection) -> Result<ImportPlan, PortableError> {
        if !self.persisted && !selection.initialize_missing_catalog {
            return Err(PortableError::ExplicitNewCatalogRequired);
        }
        if self.persisted && selection.initialize_missing_catalog {
            return Err(PortableError::InvalidSelection);
        }
        let mut row_ids = BTreeSet::new();
        let mut names: BTreeSet<String> = self
            .catalog
            .profiles
            .iter()
            .map(|r| r.profile.label.to_lowercase())
            .collect();
        // Validate everything against the captured source/target before any group or ID allocation.
        let mut profiles = Vec::new();
        for decision in selection.rows {
            let index = decision
                .row
                .checked_sub(1)
                .ok_or(PortableError::InvalidSelection)? as usize;
            if !row_ids.insert(decision.row) {
                return Err(PortableError::InvalidSelection);
            }
            let row = self
                .document
                .0
                .rows
                .get(index)
                .ok_or(PortableError::InvalidSelection)?;
            let review = self
                .rows
                .get(index)
                .ok_or(PortableError::InvalidSelection)?;
            if review.blocked()
                || review.duplicate_target() && !decision.accept_duplicate_target
                || !safe_text(&decision.new_label, MAX_TEXT)
                || !names.insert(decision.new_label.to_lowercase())
            {
                return Err(PortableError::Conflict(row.row));
            }
            if decision.trusted_pin != row.host_key {
                return Err(PortableError::TrustRequired(row.row));
            }
            let (auth, identity) = match (row.auth, decision.local_identity) {
                (AuthHint::PromptPassword, None) => (ProfileAuth::Password, None),
                (AuthHint::PrivateKeyNeedsLocalSelection, Some(path)) => {
                    (ProfileAuth::PrivateKey, Some(path))
                }
                _ => return Err(PortableError::AuthRequired(row.row)),
            };
            let profile = Profile {
                label: decision.new_label,
                address: row.address.clone(),
                user: row.user.clone(),
                auth,
                identity,
                host_key: decision.trusted_pin,
                proxy: None,
                jump_profile_id: None,
                vault_password_ref: None,
                advanced: row.advanced.clone(),
                initial_dir: row.remote_initial_dir.clone(),
            };
            if profile.validate().is_err() {
                return Err(PortableError::AuthRequired(row.row));
            }
            profiles.push((
                row.row,
                row.group,
                decision.preserve_favorite && row.favorite,
                profile,
            ));
        }
        let mut next = self.catalog.clone();
        let mut mapped = BTreeMap::new();
        let mut groups = Vec::new();
        let (restore_tree, root) = match selection.placement {
            GroupPlacement::Ungrouped => (false, None),
            GroupPlacement::RestoreTreeIntoEmpty => {
                if !self.target_empty() {
                    return Err(PortableError::GroupConflict);
                }
                (true, None)
            }
            GroupPlacement::NewRoot { name, color } => {
                if !safe_text(&name, MAX_GROUP_TEXT) || !valid_color(&color) {
                    return Err(PortableError::GroupConflict);
                }
                if self.document.0.groups.is_empty() && profiles.is_empty() {
                    return Err(PortableError::NothingSelected);
                }
                let root = next
                    .organizer
                    .save_group(&next.catalog_id, None, None, &name, &color)
                    .map_err(|_| PortableError::GroupConflict)?;
                (true, Some(root))
            }
        };
        if restore_tree {
            for group in &self.document.0.groups {
                let parent = match group.parent {
                    Some(alias) => Some(mapped.get(&alias).ok_or(PortableError::InvalidDocument)?),
                    None => root.as_ref(),
                };
                let path = parent
                    .map(|id| next.organizer.group_path(id))
                    .transpose()
                    .map_err(|_| PortableError::GroupConflict)?;
                let id = next
                    .organizer
                    .save_group(
                        &next.catalog_id,
                        None,
                        path.as_deref(),
                        &group.name,
                        &group.color,
                    )
                    .map_err(|_| PortableError::GroupConflict)?;
                mapped.insert(group.group, id.clone());
                groups.push((group.group, id));
            }
        }
        let mut rows = Vec::new();
        for (row, group, favorite, profile) in profiles {
            let group = if restore_tree {
                match group {
                    Some(alias) => Some(mapped.get(&alias).ok_or(PortableError::InvalidDocument)?),
                    None => root.as_ref(),
                }
            } else {
                None
            };
            let path = group
                .map(|id| next.organizer.group_path(id))
                .transpose()
                .map_err(|_| PortableError::GroupConflict)?;
            let id = next.add(profile).map_err(store_error)?;
            next.organizer
                .assign_group(&id, None, path.as_deref())
                .map_err(store_error)?;
            if favorite {
                next.organizer
                    .set_favorite(&id, false, true)
                    .map_err(store_error)?;
            }
            rows.push((row, id));
        }
        if selection.apply_theme {
            let theme = self
                .document
                .0
                .preferences
                .theme
                .ok_or(PortableError::PreferenceConflict)?;
            if self.catalog.theme.is_some() {
                return Err(PortableError::PreferenceConflict);
            }
            next.theme = Some(theme);
        }
        if selection.apply_recent_limit {
            let limit = self
                .document
                .0
                .preferences
                .recent_limit
                .ok_or(PortableError::PreferenceConflict)?;
            if !self.target_empty() || self.catalog.organizer.recent_limit() != RECENT_LIMIT {
                return Err(PortableError::PreferenceConflict);
            }
            next.organizer
                .set_recent_limit(RECENT_LIMIT, limit)
                .map_err(|_| PortableError::PreferenceConflict)?;
        }
        if next == self.catalog {
            return Err(PortableError::NothingSelected);
        }
        // Full native validation and serialization budget before user can apply.
        next.validate().map_err(store_error)?;
        if Zeroizing::new(
            serde_json::to_vec_pretty(&next).map_err(|_| PortableError::InvalidDocument)?,
        )
        .len()
            > MAX_BYTES
        {
            return Err(PortableError::Limit);
        }
        Ok(ImportPlan {
            path: self.path,
            expected: self.catalog,
            persisted: self.persisted,
            next,
            rows,
            groups,
        })
    }
}
impl ProfileStore {
    /// Single exact catalog CAS; no per-row writes, no overwrite of source IDs or existing rows.
    pub fn apply_portable_import(
        &mut self,
        plan: ImportPlan,
    ) -> Result<ImportReceipt, PortableError> {
        if self.path != plan.path || self.doc != plan.expected || self.persisted != plan.persisted {
            return Err(PortableError::StaleCatalog);
        }
        let ImportPlan {
            mut next,
            rows,
            groups,
            persisted,
            ..
        } = plan;
        if persisted {
            if self.doc.version != VAULT_ID_VERSION {
                return Err(PortableError::NeedV6);
            }
            self.commit(next).map_err(store_error)?;
        } else {
            // 明确的新目录初始化：无旧文件可覆盖。保留 V5，V6 升级仍须用户独立明确启用。
            if self.doc.version != ID_VERSION || next.version != ID_VERSION {
                return Err(PortableError::InvalidSelection);
            }
            let _guard = writer_lock(&self.path).map_err(store_error)?;
            if !matches!(
                read_profiles(&self.path).map_err(store_error)?,
                DiskDocument::Missing
            ) {
                return Err(PortableError::StaleCatalog);
            }
            advance_catalog_revisions(&self.doc, &mut next).map_err(store_error)?;
            self.doc = persist_new_catalog(&self.path, next).map_err(store_error)?;
            self.persisted = true;
        }
        Ok(ImportReceipt {
            profiles: rows,
            groups,
            catalog_revision: self.doc.catalog_revision,
        })
    }
}
/// Only while the ordinary writer lock is held. Non-cooperating first creator
/// also cannot be clobbered; no default path search or existing file replacement.
fn persist_new_catalog(path: &Path, mut catalog: Catalog) -> io::Result<Catalog> {
    catalog.validate()?;
    let bytes = Zeroizing::new(
        serde_json::to_vec_pretty(&catalog).map_err(|_| invalid("连接配置编码失败。"))?,
    );
    if bytes.len() > MAX_BYTES {
        return Err(invalid("连接配置超出限制。"));
    }
    let dir = path.parent().ok_or_else(|| invalid("连接配置路径无效。"))?;
    ordinary_path(dir, true)?;
    ordinary_path(path, false)?;
    let mut file = NamedTempFile::new_in(dir)?;
    file.write_all(&bytes)?;
    file.as_file().sync_all()?;
    file.persist_noclobber(path).map_err(|e| e.error)?;
    Ok(catalog)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        proxy::{ProxyAuthMode, ProxyKind, ProxyRoute},
        vault::SecretRef,
    };
    use std::fs;

    const PIN: &str = "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    const OTHER_PIN: &str = "SHA256:BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBA";
    fn prompt(label: &str, address: &str, user: &str) -> Profile {
        Profile {
            label: label.into(),
            address: address.into(),
            user: user.into(),
            auth: ProfileAuth::Password,
            identity: None,
            host_key: PIN.into(),
            proxy: None,
            jump_profile_id: None,
            vault_password_ref: None,
            advanced: None,
            initial_dir: None,
        }
    }
    fn key(label: &str, address: &str, path: PathBuf) -> Profile {
        let mut p = prompt(label, address, "ops");
        p.auth = ProfileAuth::PrivateKey;
        p.identity = Some(path);
        p
    }
    fn store(dir: &tempfile::TempDir, name: &str) -> ProfileStore {
        ProfileStore::at(dir.path().join(name)).unwrap()
    }
    fn get_row(store: &ProfileStore, id: &ProfileId) -> SavedProfile {
        store.get_by_id(id).unwrap().clone()
    }
    fn bind_synthetic(store: &mut ProfileStore, id: &ProfileId) {
        // Test-only typed nonsecret reference; no vault file/password, no credential reading.
        let reference: SecretRef = serde_json::from_value(
            serde_json::json!({"id":vec![171u8;16],"revision":7,"kind":"SshPassword"}),
        )
        .unwrap();
        let mut next = store.doc.clone();
        next.profiles
            .iter_mut()
            .find(|r| r.id == *id)
            .unwrap()
            .profile
            .vault_password_ref = Some(Box::new(reference));
        store.commit(next).unwrap();
    }
    fn set_theme_fixture(store: &mut ProfileStore, theme: PreviewTheme) {
        let mut next = store.doc.clone();
        next.theme = Some(theme);
        store.commit(next).unwrap();
    }
    fn all(store: &ProfileStore) -> ExportSelection {
        ExportSelection {
            profiles: store
                .search_records("")
                .iter()
                .map(|r| r.id.clone())
                .collect(),
            groups: store.groups().iter().map(|g| g.id.clone()).collect(),
            include_remote_dirs: true,
            include_theme: true,
            include_recent_limit: true,
        }
    }
    #[test]
    fn portable_v1_refuses_selected_advanced_and_protects_existing_target() {
        use crate::{ssh_advanced::AdvancedOptions, terminal_encoding::TerminalEncoding};
        let dir = tempfile::tempdir().unwrap();
        let mut source = store(&dir, "source.json");
        source
            .insert(prompt("same", "example.invalid:22", "ops"))
            .unwrap();
        source.enable_vault_bindings().unwrap();
        let document = exported(&source);
        let mut target = store(&dir, "target.json");
        let mut profile = prompt("same", "example.invalid:22", "ops");
        profile.advanced = Some(Box::new(
            AdvancedOptions::new(30000, 45000, 20000, TerminalEncoding::Gbk).unwrap(),
        ));
        let id = target.insert_with_id(profile).unwrap();
        target.enable_vault_bindings().unwrap();
        assert!(
            matches!(target.review_portable_export_v1(all(&target)), Err(PortableError::AdvancedProfile(found)) if found == id)
        );
        let rows = review_rows(&document.0, &target.doc);
        assert!(rows[0].conflicts.contains(&Conflict::ProtectedTarget));
        assert!(
            rows[0]
                .conflicts
                .contains(&Conflict::AdvancedPolicyConflict)
        );
        assert!(!rows[0].conflicts.contains(&Conflict::ExistingExact));
    }
    fn exported(store: &ProfileStore) -> PortableDocument {
        store
            .confirm_portable_export(store.review_portable_export(all(store)).unwrap())
            .unwrap()
    }
    fn encoded(store: &ProfileStore) -> PlaintextForSealing {
        exported(store).encode_for_sealing().unwrap()
    }
    fn imported(bytes: &PlaintextForSealing) -> PortableDocument {
        PortableDocument::parse_untrusted_metadata(bytes.as_bytes()).unwrap()
    }
    fn decision(row: &PortableRow, new_label: &str, identity: Option<PathBuf>) -> RowDecision {
        RowDecision {
            row: row.row,
            new_label: new_label.into(),
            trusted_pin: row.host_key.clone(),
            local_identity: identity,
            accept_duplicate_target: false,
            preserve_favorite: true,
        }
    }
    fn selection(rows: Vec<RowDecision>) -> ImportSelection {
        ImportSelection {
            rows,
            placement: GroupPlacement::Ungrouped,
            apply_theme: false,
            apply_recent_limit: false,
            initialize_missing_catalog: false,
        }
    }
    fn by_label<'a>(review: &'a ImportReview, label: &str) -> (&'a PortableRow, &'a RowReview) {
        let row = review
            .document
            .rows()
            .iter()
            .find(|r| r.label == label)
            .unwrap();
        (row, &review.rows()[(row.row - 1) as usize])
    }

    #[test]
    fn portable_v2_exact_advanced_roundtrip_encrypted_and_missing_catalog() {
        use crate::terminal_encoding::TerminalEncoding;
        use encrypted::{BackupPassword, SealedPortableMetadata, UntrustedPortableEnvelope};
        let dir = tempfile::tempdir().unwrap();
        let mut source = store(&dir, "source-v2.json");
        let ordinary_id = source
            .insert_with_id(prompt("Ordinary", "ordinary.example:22", "ops"))
            .unwrap();
        let policy = AdvancedOptions::new(12000, 34000, 25000, TerminalEncoding::Big5).unwrap();
        let mut advanced = key(
            "Advanced",
            "advanced.example:2200",
            dir.path().join("SYNTHETIC-LOCAL-KEY-NOT-EXPORTED"),
        );
        advanced.advanced = Some(Box::new(policy));
        advanced.initial_dir = Some("/fixture".into());
        let advanced_id = source.insert_with_id(advanced).unwrap();
        source.enable_vault_bindings().unwrap();
        let ordinary = source
            .confirm_portable_export(
                source
                    .review_portable_export(ExportSelection {
                        profiles: vec![ordinary_id],
                        groups: vec![],
                        include_remote_dirs: false,
                        include_theme: false,
                        include_recent_limit: false,
                    })
                    .unwrap(),
            )
            .unwrap();
        assert_eq!(ordinary.version(), VERSION);
        let v1 = ordinary.encode_for_sealing().unwrap();
        let v1_json: serde_json::Value = serde_json::from_slice(v1.as_bytes()).unwrap();
        assert!(v1_json["rows"][0].get("advanced").is_none());
        assert!(
            !std::str::from_utf8(v1.as_bytes())
                .unwrap()
                .contains("advanced")
        );
        assert_eq!(imported(&v1).version(), VERSION);

        let document = exported(&source);
        assert_eq!(document.version(), ADVANCED_VERSION);
        let row = document
            .rows()
            .iter()
            .find(|row| row.label == "Advanced")
            .unwrap();
        assert_eq!(row.advanced_options(), Some(policy));
        assert_eq!(row.remote_initial_dir.as_deref(), Some("/fixture"));
        let wire = document.encode_for_sealing().unwrap();
        let wire_json: serde_json::Value = serde_json::from_slice(wire.as_bytes()).unwrap();
        assert_eq!(
            wire_json["rows"][0]["advanced"],
            serde_json::json!({
                "connect_timeout_ms":12000,"auth_timeout_ms":34000,"keepalive_interval_ms":25000,"terminal_encoding":"big5"
            })
        );
        assert!(wire_json["rows"][1].get("advanced").is_none());
        let text = std::str::from_utf8(wire.as_bytes()).unwrap();
        assert!(!text.contains("SYNTHETIC-LOCAL-KEY-NOT-EXPORTED"));
        assert!(!text.contains(advanced_id.as_str()));
        assert_eq!(imported(&wire).rows()[0].advanced_options(), Some(policy));

        let password =
            || BackupPassword::from_string("synthetic fixture encryption only".into()).unwrap();
        let sealed = SealedPortableMetadata::seal(imported(&wire), password()).unwrap();
        assert!(
            !sealed
                .as_bytes()
                .windows(b"advanced.example".len())
                .any(|v| v == b"advanced.example")
        );
        let unlocked = UntrustedPortableEnvelope::from_untrusted_bytes(sealed.as_bytes())
            .unwrap()
            .unlock(password())
            .unwrap();
        assert_eq!(unlocked.version(), ADVANCED_VERSION);
        assert_eq!(unlocked.rows()[0].advanced_options(), Some(policy));

        let mut target = store(&dir, "missing-v2.json");
        let review = target.review_portable_import(unlocked).unwrap();
        let (row, info) = by_label(&review, "Advanced");
        assert!(!info.blocked() && info.local_key_required);
        assert_eq!(row.advanced_options(), Some(policy));
        let path = dir.path().join("independently-selected-key");
        let mut chosen = selection(vec![decision(row, "Advanced copy", Some(path.clone()))]);
        chosen.initialize_missing_catalog = true;
        let plan = review.prepare(chosen).unwrap();
        assert!(!target.path.exists());
        let receipt = target.apply_portable_import(plan).unwrap();
        let id = &receipt.profiles[0].1;
        assert_ne!(id, &advanced_id);
        let reopened = ProfileStore::at(target.path.clone()).unwrap();
        let row = reopened.get_by_id(id).unwrap();
        assert_eq!(row.profile.advanced_options(), Some(policy));
        assert!(row.profile.target().is_err());
        assert_eq!(row.profile.identity.as_ref(), Some(&path));
        assert_eq!(reopened.doc.jump_route_revision, Some(1));
        assert_eq!(
            reopened.review_saved_advanced(row).unwrap().options(),
            policy
        );
        assert!(!path.exists());
    }

    #[test]
    fn portable_v2_strict_version_fields_and_unsupported_route_refuse() {
        use crate::terminal_encoding::TerminalEncoding;
        let dir = tempfile::tempdir().unwrap();
        let mut source = store(&dir, "source-v2-strict.json");
        let mut profile = prompt("A", "a.example:22", "ops");
        profile.advanced = Some(Box::new(
            AdvancedOptions::new(30000, 45000, 20000, TerminalEncoding::Gbk).unwrap(),
        ));
        source.insert(profile).unwrap();
        source.enable_vault_bindings().unwrap();
        let bytes = encoded(&source);
        let base: serde_json::Value = serde_json::from_slice(bytes.as_bytes()).unwrap();
        let invalid = |value: &serde_json::Value| {
            assert!(
                PortableDocument::parse_untrusted_metadata(&serde_json::to_vec(value).unwrap())
                    .is_err()
            );
        };
        let mut wrong = base.clone();
        wrong["version"] = serde_json::json!(1);
        assert!(matches!(
            PortableDocument::parse_untrusted_metadata(&serde_json::to_vec(&wrong).unwrap()),
            Err(PortableError::UnsupportedVersion)
        ));
        wrong["rows"][0]["advanced"] = serde_json::Value::Null;
        invalid(&wrong); // even explicit null prohibited in V1
        wrong["version"] = serde_json::json!(2);
        invalid(&wrong); // V2 null also not an explicit policy
        wrong["rows"][0].as_object_mut().unwrap().remove("advanced");
        invalid(&wrong); // V2 only if some explicit advanced row
        for (field, value) in [
            ("connect_timeout_ms", serde_json::json!(999)),
            ("auth_timeout_ms", serde_json::json!(300001)),
            ("keepalive_interval_ms", serde_json::json!(4999)),
            ("terminal_encoding", serde_json::json!("GBK")),
            ("terminal_encoding", serde_json::json!("iso-2022-jp")),
            ("secret", serde_json::json!("not-allowed")),
        ] {
            let mut bad = base.clone();
            bad["rows"][0]["advanced"][field] = value;
            invalid(&bad);
        }
        let mut missing = base.clone();
        missing["rows"][0]["advanced"]
            .as_object_mut()
            .unwrap()
            .remove("auth_timeout_ms");
        invalid(&missing);
        for (field, value) in [
            ("route", serde_json::json!("proxy_blocked")),
            ("route", serde_json::json!("jump_blocked")),
            ("auth", serde_json::json!("vault_bound_needs_manual_rebind")),
            ("unknown", serde_json::json!(true)),
        ] {
            let mut bad = base.clone();
            bad["rows"][0][field] = value;
            invalid(&bad);
        }
    }

    #[test]
    fn portable_v2_different_advanced_policy_conflict_and_exact_cas() {
        use crate::terminal_encoding::TerminalEncoding;
        let dir = tempfile::tempdir().unwrap();
        let one = AdvancedOptions::new(30000, 45000, 20000, TerminalEncoding::Gbk).unwrap();
        let two = AdvancedOptions::new(30000, 45000, 20000, TerminalEncoding::Utf8).unwrap();
        let mut source = store(&dir, "source-policy.json");
        let mut profile = prompt("Same", "same.example:22", "ops");
        profile.advanced = Some(Box::new(one));
        let id = source.insert_with_id(profile.clone()).unwrap();
        source.enable_vault_bindings().unwrap();
        let bytes = encoded(&source);
        let stale_export = source.review_portable_export(all(&source)).unwrap();
        let old = get_row(&source, &id);
        let mut changed = old.profile.clone();
        changed.advanced = Some(Box::new(two));
        source.save_with_advanced_options(&old, changed).unwrap();
        source
            .save_with_advanced_options(&get_row(&source, &id), old.profile)
            .unwrap();
        assert!(matches!(
            source.confirm_portable_export(stale_export),
            Err(PortableError::StaleCatalog)
        ));

        let mut target = store(&dir, "target-policy.json");
        profile.advanced = Some(Box::new(two));
        let target_id = target.insert_with_id(profile.clone()).unwrap();
        target.enable_vault_bindings().unwrap();
        let before = fs::read(&target.path).unwrap();
        let review = target.review_portable_import(imported(&bytes)).unwrap();
        let row = &review.document().rows()[0];
        assert!(
            review.rows()[0]
                .conflicts
                .contains(&Conflict::AdvancedPolicyConflict)
        );
        assert!(
            !review.rows()[0]
                .conflicts
                .contains(&Conflict::ExistingExact)
        );
        let mut alias = decision(row, "Alias", None);
        alias.accept_duplicate_target = true;
        assert!(matches!(
            review.prepare(selection(vec![alias])),
            Err(PortableError::Conflict(_))
        ));
        assert_eq!(fs::read(&target.path).unwrap(), before);
        assert_eq!(
            get_row(&target, &target_id).profile.advanced_options(),
            Some(two)
        );

        profile.advanced = Some(Box::new(one));
        target
            .save_with_advanced_options(&get_row(&target, &target_id), profile)
            .unwrap();
        let review = target.review_portable_import(imported(&bytes)).unwrap();
        assert!(
            review.rows()[0]
                .conflicts
                .contains(&Conflict::ExistingExact)
        );
        assert!(
            !review.rows()[0]
                .conflicts
                .contains(&Conflict::AdvancedPolicyConflict)
        );

        // Same exact policy with different label can be a separately accepted alias.
        let mut renamed = get_row(&target, &target_id).profile.clone();
        renamed.label = "Renamed".into();
        target.save(&get_row(&target, &target_id), renamed).unwrap();
        let review = target.review_portable_import(imported(&bytes)).unwrap();
        assert!(!review.rows()[0].blocked() && review.rows()[0].duplicate_target());
        let mut alias = decision(&review.document().rows()[0], "Alias", None);
        alias.accept_duplicate_target = true;
        let plan = review.prepare(selection(vec![alias])).unwrap();
        target
            .set_favorite(&get_row(&target, &target_id), false, true)
            .unwrap();
        let before = fs::read(&target.path).unwrap();
        assert!(matches!(
            target.apply_portable_import(plan),
            Err(PortableError::StaleCatalog)
        ));
        assert_eq!(fs::read(&target.path).unwrap(), before);

        let review = target.review_portable_import(imported(&bytes)).unwrap();
        let mut alias = decision(&review.document().rows()[0], "Alias", None);
        alias.accept_duplicate_target = true;
        let receipt = target
            .apply_portable_import(review.prepare(selection(vec![alias])).unwrap())
            .unwrap();
        assert_eq!(
            get_row(&target, &receipt.profiles[0].1)
                .profile
                .advanced_options(),
            Some(one)
        );

        // A V2 document containing different policies for one target cannot
        // be silently reduced to either policy on an empty target.
        let mut duplicate = prompt("Different", "same.example:22", "ops");
        duplicate.advanced = Some(Box::new(two));
        source.insert(duplicate).unwrap();
        let mixed = exported(&source);
        let fresh = store(&dir, "empty-for-conflict.json");
        let review = fresh.review_portable_import(mixed).unwrap();
        assert!(
            review
                .rows()
                .iter()
                .all(|row| row.blocked()
                    && row.conflicts.contains(&Conflict::AdvancedPolicyConflict))
        );
    }

    #[test]
    fn portable_export_allowlist_group_aliases_and_source_aba() {
        let dir = tempfile::tempdir().unwrap();
        let mut source = store(&dir, "source.json");
        let mut first = prompt("Password", "Host.example:22", "ops");
        first.initial_dir = Some("/remote/work".into());
        let password = source.insert_with_id(first).unwrap();
        let key_path = dir.path().join("SYNTHETIC-PRIVATE-KEY-PATH-NOT-EXPORTED");
        let key_id = source
            .insert_with_id(key("PrivateKey", "key.example:2222", key_path))
            .unwrap();
        let bound = source
            .insert_with_id(prompt("Bound", "bound.example:22", "ops"))
            .unwrap();
        let mut proxy = prompt("Proxy", "proxied.example:22", "ops");
        proxy.proxy = Some(Box::new(ProxyRoute {
            kind: ProxyKind::Socks5,
            address: "hidden.proxy.example:1080".into(),
            auth_mode: ProxyAuthMode::UserPassword,
        }));
        source.insert(proxy).unwrap();
        let mut jump = key(
            "Jump",
            "jump.example:22",
            dir.path().join("OTHER-KEY-PATH-NOT-EXPORTED"),
        );
        jump.jump_profile_id = Some(Box::new(key_id.clone()));
        source.insert(jump).unwrap();
        source.enable_vault_bindings().unwrap();
        bind_synthetic(&mut source, &bound);
        let root = source.save_group(None, None, "Lab", "#112233").unwrap();
        let path = source.group_path(&root).unwrap();
        let child = source
            .save_group(None, Some(&path), "Nested", "#445566")
            .unwrap();
        let child_path = source.group_path(&child).unwrap();
        source
            .assign_group(&get_row(&source, &password), None, Some(&child_path))
            .unwrap();
        source
            .set_favorite(&get_row(&source, &password), false, true)
            .unwrap();
        source.mark_connected(&get_row(&source, &password)).unwrap();
        source.set_recent_limit(RECENT_LIMIT, 10).unwrap();
        set_theme_fixture(&mut source, PreviewTheme::Dark);
        let stale = source.review_portable_export(all(&source)).unwrap();
        let before = source.vault_catalog_revision().unwrap();
        let old = get_row(&source, &bound);
        let mut renamed = old.profile.clone();
        renamed.label = "Bound renamed".into();
        source.save(&old, renamed).unwrap();
        source.save(&get_row(&source, &bound), old.profile).unwrap();
        assert_eq!(source.vault_catalog_revision(), Some(before + 2));
        assert!(matches!(
            source.confirm_portable_export(stale),
            Err(PortableError::StaleCatalog)
        ));
        let bytes = encoded(&source);
        let text = std::str::from_utf8(bytes.as_bytes()).unwrap();
        for forbidden in [
            "SYNTHETIC-PRIVATE-KEY-PATH-NOT-EXPORTED",
            "OTHER-KEY-PATH-NOT-EXPORTED",
            "hidden.proxy.example",
            "vault_password_ref",
            "identity",
            "jump_profile_id",
            "catalog_id",
            "next_id",
            "next_group",
            "next_recent",
            "revision\":7",
            source.doc.catalog_id.as_str(),
            password.as_str(),
            bound.as_str(),
            key_id.as_str(),
            root.as_str(),
            child.as_str(),
        ] {
            assert!(
                !text.contains(forbidden),
                "portable wire contains forbidden local field {forbidden}"
            );
        }
        let doc = imported(&bytes);
        assert_eq!(doc.rows().len(), 5);
        assert_eq!(doc.groups().len(), 2);
        assert_eq!(doc.groups()[0].parent, None);
        assert_eq!(doc.groups()[1].parent, Some(1));
        assert_eq!(doc.preferences().recent_limit, Some(10));
        assert!(doc.preferences().theme == Some(PreviewTheme::Dark));
        let pwd = doc.rows().iter().find(|r| r.label == "Password").unwrap();
        assert_eq!(pwd.group, Some(2));
        assert_eq!(pwd.address, "host.example:22");
        assert!(pwd.favorite);
        assert_eq!(pwd.remote_initial_dir.as_deref(), Some("/remote/work"));
        assert_eq!(
            doc.rows().iter().find(|r| r.label == "Bound").unwrap().auth,
            AuthHint::VaultBoundNeedsManualRebind
        );
        assert_eq!(
            doc.rows()
                .iter()
                .find(|r| r.label == "Proxy")
                .unwrap()
                .route,
            RouteHint::ProxyBlocked
        );
        assert_eq!(
            doc.rows().iter().find(|r| r.label == "Jump").unwrap().route,
            RouteHint::JumpBlocked
        );
        // User did not select remote paths or all profiles; only selected ancestors are included.
        let review = source
            .review_portable_export(ExportSelection {
                profiles: vec![password],
                groups: vec![],
                include_remote_dirs: false,
                include_theme: false,
                include_recent_limit: false,
            })
            .unwrap();
        assert_eq!(review.document().rows().len(), 1);
        assert_eq!(review.document().groups().len(), 2);
        assert!(review.document().rows()[0].remote_initial_dir.is_none());
        assert!(review.document().preferences() == PortablePreferences::default());
    }
    #[test]
    fn portable_strict_wire_rejects_paths_credentials_invalid_tree_pin_and_duplicate_rows() {
        let dir = tempfile::tempdir().unwrap();
        let mut source = store(&dir, "source.json");
        let id = source
            .insert_with_id(prompt("One", "one.example:22", "ops"))
            .unwrap();
        source.enable_vault_bindings().unwrap();
        let root = source.save_group(None, None, "Group", "#123456").unwrap();
        source
            .assign_group(
                &get_row(&source, &id),
                None,
                Some(&source.group_path(&root).unwrap()),
            )
            .unwrap();
        let bytes = encoded(&source);
        let baseline: serde_json::Value = serde_json::from_slice(bytes.as_bytes()).unwrap();
        for (key, value) in [
            ("identity", serde_json::json!("/fake/key")),
            ("vault_password_ref", serde_json::json!({"id":"fake"})),
            ("jump_profile_id", serde_json::json!("source-id")),
            ("proxy", serde_json::json!({"password":"fake"})),
            ("password", serde_json::json!("fake")),
            ("host_key", serde_json::json!("not-sha256")),
            ("address", serde_json::json!("ops:secret@host:22")),
            ("group", serde_json::json!(999)),
            ("label", serde_json::json!("ops:secret@host")),
            ("row", serde_json::json!(0)),
        ] {
            let mut bad = baseline.clone();
            bad["rows"][0][key] = value;
            assert!(
                PortableDocument::parse_untrusted_metadata(&serde_json::to_vec(&bad).unwrap())
                    .is_err()
            );
        }
        for (key, value) in [
            ("parent", serde_json::json!(1)),
            ("group", serde_json::json!(0)),
            ("name", serde_json::json!("\u{202e}hidden")),
            ("color", serde_json::json!("blue")),
        ] {
            let mut bad = baseline.clone();
            bad["groups"][0][key] = value;
            assert!(
                PortableDocument::parse_untrusted_metadata(&serde_json::to_vec(&bad).unwrap())
                    .is_err()
            );
        }
        let mut duplicate = baseline.clone();
        let mut row = duplicate["rows"][0].clone();
        row["row"] = serde_json::json!(2);
        duplicate["rows"].as_array_mut().unwrap().push(row);
        assert!(
            PortableDocument::parse_untrusted_metadata(&serde_json::to_vec(&duplicate).unwrap())
                .is_err()
        );
        let mut foreign = baseline.clone();
        foreign["format"] = serde_json::json!("mxterm-sync");
        assert!(matches!(
            PortableDocument::parse_untrusted_metadata(&serde_json::to_vec(&foreign).unwrap()),
            Err(PortableError::UnsupportedVersion)
        ));
        assert!(PortableDocument::parse_untrusted_metadata(&vec![b' '; MAX_BYTES + 1]).is_err());
    }
    #[test]
    fn portable_selected_import_preserves_bound_targets_and_commits_groups_rows_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut source = store(&dir, "source.json");
        let one = source
            .insert_with_id(prompt("New password", "new.example:22", "ops"))
            .unwrap();
        let key_id = source
            .insert_with_id(key(
                "New key",
                "newkey.example:22",
                dir.path().join("SOURCE-KEY-NEVER-USED"),
            ))
            .unwrap();
        source
            .insert(prompt("Protected target", "protected.example:22", "ops"))
            .unwrap();
        source
            .insert(prompt("Routed target", "routed.example:22", "ops"))
            .unwrap();
        source
            .insert(prompt("Pin collision", "pin.example:22", "other"))
            .unwrap();
        source
            .insert(prompt("Same name", "source-name.example:22", "ops"))
            .unwrap();
        source
            .insert(prompt("Same target", "common.example:22", "ops"))
            .unwrap();
        source
            .insert(prompt("Exact", "exact.example:22", "ops"))
            .unwrap();
        let bound = source
            .insert_with_id(prompt("Source bound", "bound.example:22", "ops"))
            .unwrap();
        source.enable_vault_bindings().unwrap();
        bind_synthetic(&mut source, &bound);
        let group = source
            .save_group(None, None, "SourceGroup", "#123456")
            .unwrap();
        let group_path = source.group_path(&group).unwrap();
        source
            .assign_group(&get_row(&source, &one), None, Some(&group_path))
            .unwrap();
        source
            .assign_group(&get_row(&source, &key_id), None, Some(&group_path))
            .unwrap();
        source
            .set_favorite(&get_row(&source, &one), false, true)
            .unwrap();
        let bytes = encoded(&source);
        let mut target = store(&dir, "target.json");
        let protected = target
            .insert_with_id(prompt("Existing protected", "protected.example:22", "ops"))
            .unwrap();
        let mut routed = prompt("Existing route", "routed.example:22", "ops");
        routed.proxy = Some(Box::new(ProxyRoute {
            kind: ProxyKind::Socks5,
            address: "proxy.example:1080".into(),
            auth_mode: ProxyAuthMode::NoAuth,
        }));
        target.insert(routed).unwrap();
        let mut conflicting = prompt("Pin existing", "pin.example:22", "someone");
        conflicting.host_key = OTHER_PIN.into();
        target.insert(conflicting).unwrap();
        target
            .insert(prompt("Same name", "existing-name.example:22", "ops"))
            .unwrap();
        target
            .insert(prompt("Common existing", "common.example:22", "ops"))
            .unwrap();
        target
            .insert(prompt("Exact", "exact.example:22", "ops"))
            .unwrap();
        target.enable_vault_bindings().unwrap();
        bind_synthetic(&mut target, &protected);
        let before = target.doc.clone();
        let disk = fs::read(&target.path).unwrap();
        let review = target.review_portable_import(imported(&bytes)).unwrap();
        for (label, reason) in [
            ("Protected target", Conflict::ProtectedTarget),
            ("Routed target", Conflict::ProtectedTarget),
            ("Pin collision", Conflict::HostPinConflict),
            ("Exact", Conflict::ExistingExact),
            ("Source bound", Conflict::VaultBound),
        ] {
            let (_, r) = by_label(&review, label);
            assert!(r.blocked() && r.conflicts.contains(&reason));
        }
        assert!(
            by_label(&review, "Same name")
                .1
                .conflicts
                .contains(&Conflict::SameName)
        );
        assert!(by_label(&review, "Same target").1.duplicate_target());
        // All validation occurs before I/O: wrong pin, missing local key, protected target, collision, same target without explicit acceptance.
        for label in ["New key", "Protected target", "Same name", "Same target"] {
            let current = target.review_portable_import(imported(&bytes)).unwrap();
            let (row, _) = by_label(&current, label);
            let choice = decision(row, row.label.as_str(), None);
            assert!(current.prepare(selection(vec![choice])).is_err());
            assert_eq!(fs::read(&target.path).unwrap(), disk);
        }
        let current = target.review_portable_import(imported(&bytes)).unwrap();
        let (row, _) = by_label(&current, "New password");
        let mut wrong = decision(row, "New password", None);
        wrong.trusted_pin = OTHER_PIN.into();
        assert!(matches!(
            current.prepare(selection(vec![wrong])),
            Err(PortableError::TrustRequired(_))
        ));
        let (a, _) = by_label(&review, "New password");
        let (b, _) = by_label(&review, "New key");
        let (c, _) = by_label(&review, "Same name");
        let (d, _) = by_label(&review, "Same target");
        let mut duplicate = decision(d, "Explicit independent duplicate", None);
        duplicate.accept_duplicate_target = true;
        let new_key_path = dir.path().join("DESTINATION-EXPLICIT-KEY");
        let mut chosen = selection(vec![
            decision(a, "New password", None),
            decision(b, "New key", Some(new_key_path.clone())),
            decision(c, "Renamed new connection", None),
            duplicate,
        ]);
        chosen.placement = GroupPlacement::NewRoot {
            name: "Imported".into(),
            color: "#abcdef".into(),
        };
        let plan = review.prepare(chosen).unwrap();
        assert_eq!(fs::read(&target.path).unwrap(), disk);
        let receipt = target.apply_portable_import(plan).unwrap();
        assert_eq!(
            receipt.catalog_revision,
            Some(before.catalog_revision.unwrap() + 1)
        );
        assert_eq!(receipt.profiles.len(), 4);
        assert_eq!(receipt.groups.len(), 1);
        let persisted = ProfileStore::at(target.path.clone()).unwrap();
        assert!(persisted.doc == target.doc);
        for old in &before.profiles {
            assert!(persisted.get_by_id(&old.id) == Some(old));
        }
        assert_eq!(
            persisted.get("New key").unwrap().identity.as_ref(),
            Some(&new_key_path)
        );
        assert!(
            persisted
                .get("New key")
                .unwrap()
                .vault_password_ref
                .is_none()
        );
        let new_password = persisted.get_record("New password").unwrap();
        assert_ne!(new_password.id, one);
        assert!(persisted.organization(&new_password.id).favorite);
        assert!(persisted.organization(&new_password.id).recent.is_none());
        let new_group = receipt.groups[0].1.clone();
        assert_ne!(new_group, group);
        let hierarchy = persisted.group_path(&new_group).unwrap();
        assert_eq!(
            hierarchy
                .iter()
                .map(|g| g.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Imported", "SourceGroup"]
        );
    }
    #[test]
    fn portable_target_revision_aba_rejects_batch_and_preserves_disk() {
        let dir = tempfile::tempdir().unwrap();
        let mut source = store(&dir, "source.json");
        source
            .insert(prompt("Incoming", "incoming.example:22", "ops"))
            .unwrap();
        source.enable_vault_bindings().unwrap();
        let bytes = encoded(&source);
        let mut target = store(&dir, "target.json");
        let existing = target
            .insert_with_id(prompt("Existing", "existing.example:22", "ops"))
            .unwrap();
        target.enable_vault_bindings().unwrap();
        let review = target.review_portable_import(imported(&bytes)).unwrap();
        let row = &review.document.rows()[0];
        let selected = decision(row, "Incoming", None);
        let plan = review.prepare(selection(vec![selected])).unwrap();
        let old_revision = target.vault_catalog_revision().unwrap();
        let mut competitor = ProfileStore::at(target.path.clone()).unwrap();
        let saved = get_row(&competitor, &existing);
        competitor.set_favorite(&saved, false, true).unwrap();
        competitor.set_favorite(&saved, true, false).unwrap();
        assert_eq!(competitor.vault_catalog_revision(), Some(old_revision + 2));
        assert!(matches!(
            target.apply_portable_import(plan),
            Err(PortableError::StaleCatalog)
        ));
        let fresh = ProfileStore::at(target.path.clone()).unwrap();
        assert!(fresh.doc == competitor.doc);
        assert!(fresh.get("Incoming").is_none());
    }
    #[test]
    fn portable_verified_empty_v6_restore_tree_and_explicit_catalog_preferences() {
        let dir = tempfile::tempdir().unwrap();
        let mut source = store(&dir, "source.json");
        let id = source
            .insert_with_id(prompt("Restored", "restored.example:22", "ops"))
            .unwrap();
        source.enable_vault_bindings().unwrap();
        set_theme_fixture(&mut source, PreviewTheme::Light);
        source.set_recent_limit(RECENT_LIMIT, 20).unwrap();
        let group = source.save_group(None, None, "Root", "#123456").unwrap();
        let child = source
            .save_group(
                None,
                Some(&source.group_path(&group).unwrap()),
                "Child",
                "#654321",
            )
            .unwrap();
        source
            .assign_group(
                &get_row(&source, &id),
                None,
                Some(&source.group_path(&child).unwrap()),
            )
            .unwrap();
        let bytes = encoded(&source);
        let mut target = store(&dir, "target.json");
        let deleted = target
            .insert_with_id(prompt("Deleted", "deleted.example:22", "ops"))
            .unwrap();
        target.enable_vault_bindings().unwrap();
        target.remove(&get_row(&target, &deleted)).unwrap();
        let namespace = target.doc.catalog_id.clone();
        let next_id = target.doc.next_id;
        let revision = target.vault_catalog_revision().unwrap();
        let review = target.review_portable_import(imported(&bytes)).unwrap();
        assert!(review.target_empty());
        let row = &review.document.rows()[0];
        let mut chosen = selection(vec![decision(row, "Restored", None)]);
        chosen.placement = GroupPlacement::RestoreTreeIntoEmpty;
        chosen.apply_theme = true;
        chosen.apply_recent_limit = true;
        let plan = review.prepare(chosen).unwrap();
        let receipt = target.apply_portable_import(plan).unwrap();
        assert_eq!(receipt.catalog_revision, Some(revision + 1));
        assert_eq!(target.doc.catalog_id, namespace);
        assert_eq!(target.doc.next_id, next_id + 1);
        assert!(target.theme() == Some(PreviewTheme::Light));
        assert_eq!(target.recent_limit(), 20);
        assert_eq!(receipt.groups.len(), 2);
        assert_ne!(receipt.profiles[0].1, id);
        assert_ne!(receipt.profiles[0].1, deleted);
        assert_eq!(
            target
                .group_path(&receipt.groups[1].1)
                .unwrap()
                .iter()
                .map(|g| g.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Root", "Child"]
        );
    }
    #[test]
    fn portable_key_only_upgrade_requires_fresh_export_and_import_review() {
        let dir = tempfile::tempdir().unwrap();
        let mut source = store(&dir, "source.json");
        source
            .insert(key(
                "Key",
                "key.example:22",
                dir.path().join("synthetic-key"),
            ))
            .unwrap();
        assert!(source.review_vault_upgrade().is_err());
        assert!(matches!(
            source.review_portable_export(all(&source)),
            Err(PortableError::NeedV6)
        ));
        let before = fs::read(&source.path).unwrap();
        drop(source.review_portable_upgrade().unwrap());
        assert_eq!(fs::read(&source.path).unwrap(), before);
        let review = source.review_portable_upgrade().unwrap();
        source.enable_reviewed_portable_metadata(review).unwrap();
        let upgraded = fs::read(&source.path).unwrap();
        let bytes = encoded(&source);
        assert_eq!(fs::read(&source.path).unwrap(), upgraded);

        let mut target = store(&dir, "target.json");
        target
            .insert(key(
                "Other",
                "other.example:22",
                dir.path().join("other-key"),
            ))
            .unwrap();
        assert!(matches!(
            target.review_portable_import(imported(&bytes)),
            Err(PortableError::NeedV6)
        ));
        let review = target.review_portable_upgrade().unwrap();
        target.enable_reviewed_portable_metadata(review).unwrap();
        assert!(target.review_portable_import(imported(&bytes)).is_ok());
    }
    #[test]
    fn portable_missing_catalog_requires_consent_noclobber_and_v5_explicit_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        let mut source = store(&dir, "source.json");
        source
            .insert(prompt("Incoming", "incoming.example:22", "ops"))
            .unwrap();
        source.enable_vault_bindings().unwrap();
        let bytes = encoded(&source);
        let mut target = store(&dir, "missing.json");
        assert!(!target.path.exists());
        let review = target.review_portable_import(imported(&bytes)).unwrap();
        assert!(review.target_missing());
        let row = &review.document.rows()[0];
        let chosen = selection(vec![decision(row, "Incoming", None)]);
        assert!(matches!(
            review.prepare(chosen),
            Err(PortableError::ExplicitNewCatalogRequired)
        ));
        assert!(!target.path.exists());
        let review = target.review_portable_import(imported(&bytes)).unwrap();
        let row = &review.document.rows()[0];
        let mut chosen = selection(vec![decision(row, "Incoming", None)]);
        chosen.initialize_missing_catalog = true;
        let plan = review.prepare(chosen).unwrap();
        let mut other = ProfileStore::at(target.path.clone()).unwrap();
        other
            .insert(prompt("Other", "other.example:22", "ops"))
            .unwrap();
        let disk = fs::read(&target.path).unwrap();
        assert!(matches!(
            target.apply_portable_import(plan),
            Err(PortableError::StaleCatalog)
        ));
        assert_eq!(fs::read(&target.path).unwrap(), disk);
        let mut fresh = store(&dir, "new.json");
        let review = fresh.review_portable_import(imported(&bytes)).unwrap();
        let row = &review.document.rows()[0];
        let mut chosen = selection(vec![decision(row, "Incoming", None)]);
        chosen.initialize_missing_catalog = true;
        let receipt = fresh
            .apply_portable_import(review.prepare(chosen).unwrap())
            .unwrap();
        assert_eq!(receipt.catalog_revision, None);
        assert_eq!(fresh.doc.version, ID_VERSION);
        assert!(fresh.get("Incoming").is_some());
        assert!(matches!(
            fresh.review_portable_import(imported(&bytes)),
            Err(PortableError::NeedV6)
        ));
        let upgrade = fresh.review_portable_upgrade().unwrap();
        assert_eq!(fresh.enable_reviewed_portable_metadata(upgrade).unwrap(), 1);
        assert!(fresh.review_portable_import(imported(&bytes)).is_ok());
        // Fresh export review works too; no prior review or file operation is resumed.
        assert!(fresh.review_portable_export(all(&fresh)).is_ok());
    }
    #[test]
    fn portable_entire_selection_validated_before_any_write_and_source_unsafe_metadata_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut source = store(&dir, "source.json");
        let p = source
            .insert_with_id(prompt("Good", "good.example:22", "ops"))
            .unwrap();
        source
            .insert(key(
                "Missing local key",
                "key.example:22",
                dir.path().join("fake-source-key"),
            ))
            .unwrap();
        let unsafe_id = source
            .insert_with_id(prompt("ops:secret@host", "unsafe.example:22", "ops"))
            .unwrap();
        source.enable_vault_bindings().unwrap();
        assert!(
            matches!(source.review_portable_export(all(&source)),Err(PortableError::UnsafeProfile(id)) if id==unsafe_id)
        );
        source.remove(&get_row(&source, &unsafe_id)).unwrap();
        assert!(matches!(
            source.review_portable_export(ExportSelection {
                profiles: vec![p.clone(), p],
                groups: vec![],
                include_remote_dirs: false,
                include_theme: false,
                include_recent_limit: false
            }),
            Err(PortableError::InvalidSelection)
        ));
        let bytes = encoded(&source);
        let mut target = store(&dir, "target.json");
        target
            .insert(prompt("Existing", "existing.example:22", "ops"))
            .unwrap();
        target.enable_vault_bindings().unwrap();
        let disk = fs::read(&target.path).unwrap();
        let review = target.review_portable_import(imported(&bytes)).unwrap();
        let (a, _) = by_label(&review, "Good");
        let (b, _) = by_label(&review, "Missing local key");
        let mut chosen = selection(vec![
            decision(a, "Good", None),
            decision(b, "Missing local key", None),
        ]);
        chosen.placement = GroupPlacement::NewRoot {
            name: "Must not exist".into(),
            color: "#123456".into(),
        };
        assert!(matches!(
            review.prepare(chosen),
            Err(PortableError::AuthRequired(_))
        ));
        assert_eq!(fs::read(&target.path).unwrap(), disk);
        assert!(target.groups().is_empty());
        assert!(target.get("Good").is_none());
    }
}
