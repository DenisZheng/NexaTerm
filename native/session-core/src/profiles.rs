//! 原生预览的 SSH 配置。只保存认证方式或私钥路径，不保存认证材料。
use crate::{Fingerprint, Target, TargetAuth, ssh_advanced::AdvancedOptions};
use serde::{Deserialize, Serialize};
use std::{
    fs::{DirBuilder, File},
    io::{self, Error, ErrorKind, Read, Write},
    net::{Ipv4Addr, Ipv6Addr},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

const VERSION: u32 = 1;
const THEME_VERSION: u32 = 2;
const AUTH_VERSION: u32 = 3;
pub(crate) const MAX_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileAuth {
    #[default]
    PrivateKey,
    Password,
}

impl ProfileAuth {
    fn is_private_key(&self) -> bool {
        *self == Self::PrivateKey
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub label: String,
    pub address: String,
    pub user: String,
    #[serde(default, skip_serializing_if = "ProfileAuth::is_private_key")]
    pub auth: ProfileAuth,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<PathBuf>,
    pub host_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<Box<crate::proxy::ProxyRoute>>,
    /// Explicit saved single-hop SSH route. Never resolve by label or silently direct.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jump_profile_id: Option<Box<ProfileId>>,
    /// Exact native vault password reference; never a plaintext credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vault_password_ref: Option<Box<crate::vault::SecretRef>>,
    /// Explicit advanced SSH policy; absent preserves original runtime defaults.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_advanced"
    )]
    pub advanced: Option<Box<AdvancedOptions>>,
    /// 仅用于 SFTP 首次定位；None 由服务器解析 "."，不向交互终端发送命令。
    pub initial_dir: Option<String>,
}

fn present_advanced<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Box<AdvancedOptions>>, D::Error> {
    // A present null is not a valid explicit advanced policy.
    AdvancedOptions::deserialize(d).map(|value| Some(Box::new(value)))
}

fn invalid(message: &'static str) -> Error {
    Error::new(ErrorKind::InvalidInput, message)
}

pub(crate) fn valid_address(address: &str) -> bool {
    let Some((host, port)) = address.rsplit_once(':') else {
        return false;
    };
    if !port.bytes().all(|b| b.is_ascii_digit()) || !matches!(port.parse::<u16>(), Ok(1..)) {
        return false;
    }
    if let Some(ip) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return ip.parse::<Ipv6Addr>().is_ok();
    }
    if host.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return host.parse::<Ipv4Addr>().is_ok();
    }
    let host = host.strip_suffix('.').unwrap_or(host);
    host.len() <= 253
        && host.split('.').all(|part| {
            (1..=63).contains(&part.len())
                && !part.starts_with('-')
                && !part.ends_with('-')
                && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

fn valid_identity(path: &Path) -> bool {
    let Some(text) = path.to_str() else {
        return false;
    };
    // 永远不以启动目录解析相对路径；不在保存或枚举配置时读取私钥。
    if !path.is_absolute() || path.file_name().is_none() || text.chars().any(char::is_control) {
        return false;
    }
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        // 预览只接受本地盘符路径，不让配置指向 UNC、设备命名空间或备用数据流。
        let Some(Component::Prefix(prefix)) = path.components().next() else {
            return false;
        };
        if !matches!(prefix.kind(), Prefix::Disk(_)) || text[2..].contains(':') {
            return false;
        }
    }
    !text.contains("PRIVATE KEY-----")
}

impl Profile {
    fn checked_pin(&self) -> io::Result<Fingerprint> {
        if self.label.is_empty()
            || self.label.trim() != self.label
            || self.label.chars().any(char::is_control)
        {
            return Err(invalid("连接名称不能为空，也不能包含首尾空白或控制字符。"));
        }
        if !valid_address(&self.address) {
            return Err(invalid("请输入主机:端口或 [IPv6]:端口，端口范围 1–65535。"));
        }
        if self
            .proxy
            .as_ref()
            .is_some_and(|route| route.validate().is_err())
        {
            return Err(invalid("请输入有效的代理主机:端口或 [IPv6]:端口。"));
        }
        if self.advanced.is_some()
            && (self.jump_profile_id.is_some()
                || self.vault_password_ref.is_some()
                || self.proxy.as_ref().is_some_and(|route| {
                    route.auth_mode != crate::proxy::ProxyAuthMode::NoAuth
                        || crate::proxy::ProxyEndpoint::from_address(&self.address).is_err()
                }))
        {
            return Err(invalid(
                "SSH 高级设置只支持独立保存的直连或单个无认证代理；不支持认证代理、跳板或凭据库密码组合。",
            ));
        }
        if let Some(jump) = &self.jump_profile_id
            && (!workspace_snapshot::valid_id(jump)
                || self.proxy.is_some()
                || !self.auth.is_private_key())
        {
            return Err(invalid(
                "当前 SSH 跳板仅支持有效保存连接 ID、私钥节点和无代理路由。",
            ));
        }
        if let Some(reference) = &self.vault_password_ref
            && (reference.kind() != crate::vault::SecretKind::SshPassword
                || reference.revision() == 0
                || self.auth != ProfileAuth::Password
                || self.identity.is_some()
                || self.proxy.is_some()
                || self.jump_profile_id.is_some())
        {
            return Err(invalid("保存凭据库密码只支持直连 SSH 密码和有效引用。"));
        }
        if self.user.is_empty()
            || self.user.contains([':', '/'])
            || self
                .user
                .chars()
                .any(|c| c.is_control() || c.is_whitespace())
        {
            return Err(invalid("请单独填写 SSH 用户名，不要附带密码或空白字符。"));
        }
        match (self.auth, &self.identity) {
            (ProfileAuth::PrivateKey, Some(path)) if valid_identity(path) => {}
            (ProfileAuth::Password, None) => {}
            (ProfileAuth::PrivateKey, _) => {
                return Err(invalid("请填写本地私钥文件的绝对路径，不要粘贴私钥正文。"));
            }
            (ProfileAuth::Password, Some(_)) => {
                return Err(invalid("密码模式不能指定私钥。"));
            }
        }
        if let Some(dir) = &self.initial_dir
            && (!dir.starts_with('/')
                || dir.contains(['\u{fffd}', '\\'])
                || dir.chars().any(char::is_control))
        {
            return Err(invalid(
                "Files 首开目录须为远端绝对路径，留空使用服务器默认目录。",
            ));
        }
        self.host_key
            .parse::<Fingerprint>()
            .ok()
            .filter(|pin| pin.is_sha256())
            .ok_or_else(|| invalid("请填写从可信渠道核对的 SHA256 主机指纹。"))
    }

    pub fn validate(&self) -> io::Result<()> {
        self.checked_pin().map(|_| ())
    }

    /// Guards existing direct-only entry points, including pin-only discovery.
    pub fn require_no_jump(&self) -> io::Result<()> {
        if self.jump_profile_id.is_some() {
            Err(invalid(
                "此保存连接配置了 SSH 跳板；当前入口不支持该路由，已拒绝直连。",
            ))
        } else {
            Ok(())
        }
    }

    pub fn require_no_vault_password(&self) -> io::Result<()> {
        if self.vault_password_ref.is_some() {
            Err(invalid(
                "此连接绑定原生凭据库密码；必须经明确凭据库审核启动，不允许普通密码回退。",
            ))
        } else {
            Ok(())
        }
    }
    pub fn advanced_options(&self) -> Option<AdvancedOptions> {
        self.advanced.as_deref().copied()
    }

    pub fn require_no_advanced(&self) -> io::Result<()> {
        if self.advanced.is_some() {
            Err(invalid(
                "当前入口不支持保存的 SSH 高级设置；已拒绝按旧设置连接。",
            ))
        } else {
            Ok(())
        }
    }

    /// Explicit diagnostics admit an applied advanced direct policy without
    /// requiring a complete pin/auth draft for discovery. No target is
    /// exposed by this check, and unsupported routes never fall through.
    pub(crate) fn advanced_diagnostic_options(&self) -> io::Result<AdvancedOptions> {
        let options = self
            .advanced_options()
            .ok_or_else(|| invalid("未明确选择 SSH 高级设置。"))?;
        self.require_no_jump()?;
        self.require_no_vault_password()?;
        if self.proxy.is_some() || !valid_address(&self.address) {
            return Err(invalid("高级诊断仅支持有效的直连 SSH 地址。"));
        }
        Ok(options)
    }

    pub(crate) fn advanced_diagnostic_target(&self) -> io::Result<(Target, AdvancedOptions)> {
        let options = self.advanced_diagnostic_options()?;
        Ok((self.checked_target()?, options))
    }

    pub fn target(&self) -> io::Result<Target> {
        self.require_no_advanced()?;
        self.require_no_jump()?;
        self.require_no_vault_password()?;
        self.checked_target()
    }

    /// Only the explicit reviewed vault resolver calls this private path.
    fn vault_password_target(&self, reference: crate::vault::SecretRef) -> io::Result<Target> {
        self.require_no_advanced()?;
        self.require_no_jump()?;
        if self.auth != ProfileAuth::Password
            || self.proxy.is_some()
            || self.identity.is_some()
            || reference.kind() != crate::vault::SecretKind::SshPassword
            || reference.revision() == 0
            || self
                .vault_password_ref
                .as_deref()
                .is_some_and(|bound| *bound != reference)
        {
            return Err(invalid(
                "凭据库密码引用或直连认证设置不匹配，请明确重新审核。",
            ));
        }
        self.checked_target()
    }
    // Only the exact reviewed saved jump resolver may admit a routed target here.
    fn checked_target(&self) -> io::Result<Target> {
        Ok(Target {
            host_key: self.checked_pin()?,
            proxy: self.proxy.as_deref().cloned(),
            address: self.address.clone(),
            user: self.user.clone(),
            auth: match self.auth {
                ProfileAuth::PrivateKey => TargetAuth::PrivateKey(
                    self.identity
                        .clone()
                        .ok_or_else(|| invalid("缺少私钥路径。"))?,
                ),
                ProfileAuth::Password => TargetAuth::Password,
            },
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyDocument {
    version: u32,
    profiles: Vec<Profile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    theme: Option<PreviewTheme>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewTheme {
    Light,
    Dark,
    System,
}

const LEGACY_ID_VERSION: u32 = 4;
const ID_VERSION: u32 = 5;
const VAULT_ID_VERSION: u32 = 6;

pub mod ai_catalog;
mod batch_plan;
pub mod command_history;
pub mod command_library;
pub mod forward_rules;
pub mod key_jump_chain;
pub mod local_shell_templates;
pub mod mcp_export;
pub mod portable;
pub mod protocol_templates;
pub mod terminal_display;
pub mod ui_preferences;
pub mod workspace_snapshot;
#[cfg(target_os = "linux")]
pub mod x11_review;
pub use batch_plan::{GroupConnectPlan, MAX_BATCH_ACTIVE, MAX_BATCH_NEW};
mod temporary;
pub use temporary::TemporaryOrigin;
mod search;
pub use search::{SearchEntry, query_contains_password};
mod quick_connect;
pub use quick_connect::{QuickError, QuickTarget, offer_quick, parse_quick};
mod organizer;
use organizer::Organizer;
pub use organizer::{Group, GroupDeletePlan, GroupId, Organization, RECENT_LIMIT, RECENT_LIMITS};

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProfileId(String);

impl ProfileId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedProfile {
    pub id: ProfileId,
    pub profile: Profile,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyIdCatalog {
    version: u32,
    catalog_id: String,
    next_id: u64,
    profiles: Vec<SavedProfile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    theme: Option<PreviewTheme>,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    version: u32,
    catalog_id: String,
    next_id: u64,
    profiles: Vec<SavedProfile>,
    organizer: Organizer,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    theme: Option<PreviewTheme>,
    // Absent in pre-jump catalogs. Once used, advance for every cooperating
    // commit, even after detaching the last jump, to reject edit/revert ABA.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    jump_route_revision: Option<u64>,
    /// Required only in explicitly upgraded v6 catalogs; never reset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    catalog_revision: Option<u64>,
}

fn lower_hex(s: &str, n: usize) -> bool {
    s.len() == n
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl Catalog {
    fn empty() -> Self {
        Self {
            version: ID_VERSION,
            catalog_id: format!("{:032x}", rand::random::<u128>()),
            next_id: 1,
            profiles: Vec::new(),
            organizer: Organizer::empty(),
            theme: None,
            jump_route_revision: None,
            catalog_revision: None,
        }
    }

    fn from_legacy(old: LegacyDocument) -> io::Result<Self> {
        let mut doc = Self::empty();
        doc.theme = old.theme;
        for profile in old.profiles {
            if profile.jump_profile_id.is_some() {
                return Err(invalid("旧版本配置不支持保存跳板。"));
            }
            doc.add(profile)?;
        }
        Ok(doc)
    }

    fn from_legacy_id(old: LegacyIdCatalog) -> io::Result<Self> {
        if old.version != LEGACY_ID_VERSION
            || old
                .profiles
                .iter()
                .any(|row| row.profile.jump_profile_id.is_some())
        {
            return Err(Error::new(ErrorKind::InvalidData, "原生连接配置版本无效。"));
        }
        let mut doc = Self {
            version: ID_VERSION,
            catalog_id: old.catalog_id,
            next_id: old.next_id,
            profiles: old.profiles,
            organizer: Organizer::empty(),
            theme: old.theme,
            jump_route_revision: None,
            catalog_revision: None,
        };
        doc.validate()?;
        Ok(doc)
    }

    fn add(&mut self, profile: Profile) -> io::Result<ProfileId> {
        profile.require_no_vault_password()?;
        profile.validate()?;
        let index = match self
            .profiles
            .binary_search_by(|p| p.profile.label.cmp(&profile.label))
        {
            Ok(_) => return Err(Error::new(ErrorKind::AlreadyExists, "已有同名连接。")),
            Err(index) => index,
        };
        let seq = self.next_id;
        self.next_id = seq
            .checked_add(1)
            .ok_or_else(|| invalid("连接 ID 已耗尽。"))?;
        let id = ProfileId(format!(
            "{}-{seq:016x}-{:032x}",
            self.catalog_id,
            rand::random::<u128>()
        ));
        self.profiles.insert(
            index,
            SavedProfile {
                id: id.clone(),
                profile,
            },
        );
        Ok(id)
    }

    fn validate(&mut self) -> io::Result<()> {
        let bad_data = || Error::new(ErrorKind::InvalidData, "原生连接配置无效，请检查配置文件。");
        let revision_valid = match self.version {
            ID_VERSION => {
                self.catalog_revision.is_none()
                    && self
                        .profiles
                        .iter()
                        .all(|row| row.profile.vault_password_ref.is_none())
            }
            VAULT_ID_VERSION => self.catalog_revision.is_some_and(|revision| revision > 0),
            _ => false,
        };
        if !revision_valid
            || !lower_hex(&self.catalog_id, 32)
            || self.next_id == 0
            || self.jump_route_revision == Some(0)
            || (self.jump_route_revision.is_none()
                && self
                    .profiles
                    .iter()
                    .any(|row| row.profile.jump_profile_id.is_some()))
        {
            return Err(bad_data());
        }
        self.profiles
            .sort_by(|a, b| a.profile.label.cmp(&b.profile.label));
        if self
            .profiles
            .windows(2)
            .any(|pair| pair[0].profile.label == pair[1].profile.label)
        {
            return Err(bad_data());
        }
        let mut seen = std::collections::HashSet::new();
        let mut sequences = std::collections::HashSet::new();
        for row in &self.profiles {
            let Some((ns, tail)) = row.id.0.split_once('-') else {
                return Err(bad_data());
            };
            let Some((seq, nonce)) = tail.split_once('-') else {
                return Err(bad_data());
            };
            let valid = ns == self.catalog_id
                && lower_hex(seq, 16)
                && lower_hex(nonce, 32)
                && u64::from_str_radix(seq, 16).is_ok_and(|n| n > 0 && n < self.next_id);
            if !valid
                || !seen.insert(&row.id)
                || !sequences.insert(seq)
                || row.profile.validate().is_err()
            {
                return Err(bad_data());
            }
        }
        let by_id: std::collections::HashMap<_, _> =
            self.profiles.iter().map(|row| (&row.id, row)).collect();
        for row in &self.profiles {
            if let Some(id) = row.profile.jump_profile_id.as_deref() {
                let parent = by_id.get(id).ok_or_else(|| {
                    Error::new(ErrorKind::InvalidData, "保存 SSH 跳板不存在，拒绝直连。")
                })?;
                validate_jump_pair(parent, row).map_err(|_| {
                    Error::new(
                        ErrorKind::InvalidData,
                        "SSH 跳板路由无效：只支持不同的两个保存私钥节点、无代理、无多跳或环。",
                    )
                })?;
            }
        }
        self.organizer.validate(&self.catalog_id, &self.profiles)
    }
}

fn validate_jump_pair(parent: &SavedProfile, target: &SavedProfile) -> io::Result<()> {
    if target.profile.jump_profile_id.as_deref() != Some(&parent.id)
        || parent.id == target.id
        || parent
            .profile
            .address
            .eq_ignore_ascii_case(&target.profile.address)
        || parent.profile.advanced.is_some()
        || target.profile.advanced.is_some()
        || parent.profile.jump_profile_id.is_some()
        || parent.profile.proxy.is_some()
        || target.profile.proxy.is_some()
        || !parent.profile.auth.is_private_key()
        || !target.profile.auth.is_private_key()
    {
        return Err(invalid(
            "只支持明确挂靠的两个独立保存私钥节点；不支持自引用、环、多跳或代理。",
        ));
    }
    parent.profile.validate()?;
    target.profile.validate()
}

/// Non-secret, move-only review ticket. No public constructor or mutable route.
/// The full validated catalog is frozen, and both endpoint rows are available
/// for explicit caller review; runtime Targets never escape to direct owners.
pub struct ReviewedSavedAdvanced {
    path: PathBuf,
    catalog: Catalog,
    target: SavedProfile,
    options: AdvancedOptions,
}
impl ReviewedSavedAdvanced {
    pub fn target(&self) -> &SavedProfile {
        &self.target
    }
    pub fn options(&self) -> AdvancedOptions {
        self.options
    }

    /// An ordinary authenticated proxy row with a runtime-only policy.
    /// Only the dedicated ephemeral review constructor can produce this
    /// combination; it must never acquire persistent saved-origin semantics.
    pub fn is_ephemeral_proxy(&self) -> bool {
        self.target.profile.advanced_options().is_none()
    }

    pub(crate) fn ephemeral_catalog(&self) -> Option<EphemeralAdvancedProxyCatalog> {
        self.is_ephemeral_proxy()
            .then(|| EphemeralAdvancedProxyCatalog {
                path: self.path.clone(),
                catalog: self.catalog.clone(),
            })
    }
}

/// Move-only, nonsecret draft for a one-shot authenticated proxy policy.
/// V6 is required so even a cooperating edit/revert changes the catalog.
/// No method here can mutate the catalog or admit transport.
pub struct EphemeralAdvancedProxyDraft {
    path: PathBuf,
    catalog: Catalog,
    row: SavedProfile,
}
impl EphemeralAdvancedProxyDraft {
    pub fn row(&self) -> &SavedProfile {
        &self.row
    }

    pub fn catalog_revision(&self) -> u64 {
        self.catalog.catalog_revision.expect("V6 draft")
    }
}

#[derive(Clone, Eq, PartialEq)]
pub(crate) struct EphemeralAdvancedProxyCatalog {
    path: PathBuf,
    catalog: Catalog,
}

/// A reviewed mixed pair or quad. No connection target escapes; taking the
/// slots transfers each independent, inert saved identity exactly once.
pub struct MixedSavedLayout {
    panes: Vec<MixedSavedSlot>,
}
impl MixedSavedLayout {
    pub fn slots(&self) -> &[MixedSavedSlot] {
        &self.panes
    }
    pub fn into_slots(self) -> Vec<MixedSavedSlot> {
        self.panes
    }
}

/// Frozen selection metadata, not connection authorization or a credential.
pub struct MixedSavedSlot {
    path: PathBuf,
    catalog: std::sync::Arc<Catalog>,
    row: SavedProfile,
    layout_id: u128,
    slot: usize,
    count: usize,
}
impl MixedSavedSlot {
    pub fn row(&self) -> &SavedProfile {
        &self.row
    }
    pub fn layout_id(&self) -> u128 {
        self.layout_id
    }
    pub fn slot(&self) -> usize {
        self.slot
    }
    pub fn count(&self) -> usize {
        self.count
    }
}

/// Private single-use review, freshly created only after a selected pane's
/// owner establishes its active measured layout. No public target extraction.
pub(crate) struct ReviewedMixedSaved {
    path: PathBuf,
    catalog: Catalog,
    row: SavedProfile,
    layout_id: u128,
    slot: usize,
}

/// Non-secret, move-only exact saved single-hop ticket.
pub struct ReviewedKeyJump {
    path: PathBuf,
    catalog: Catalog,
    parent: SavedProfile,
    target: SavedProfile,
}
impl ReviewedKeyJump {
    pub fn parent(&self) -> &SavedProfile {
        &self.parent
    }
    pub fn target(&self) -> &SavedProfile {
        &self.target
    }
}

/// Exact one-shot review for a direct password profile and a native vault
/// metadata reference, without introducing a persistent profile field yet.
/// No secret in this ticket; only this transport may consume it.
pub(crate) struct ReviewedVaultPassword {
    path: PathBuf,
    catalog: Catalog,
    target: SavedProfile,
    reference: crate::vault::SecretRef,
}
impl ReviewedVaultPassword {
    pub fn profile(&self) -> &SavedProfile {
        &self.target
    }
    pub fn reference(&self) -> crate::vault::SecretRef {
        self.reference
    }
    pub(crate) fn guarded_target(&self) -> io::Result<(Target, WriterGuard)> {
        let guard = writer_lock(&self.path)?;
        let DiskDocument::Current(current) = read_profiles(&self.path)? else {
            return Err(invalid("原生连接配置已变化。"));
        };
        if current != self.catalog {
            return Err(invalid("原生连接配置已变化。"));
        }
        verify_exact_profile(&current, &self.target)?;
        let target = self.target.profile.vault_password_target(self.reference)?;
        if !matches!(target.auth, TargetAuth::Password) || target.proxy.is_some() {
            return Err(invalid("凭据库试验入口仅支持直连 SSH 密码。"));
        }
        Ok((target, guard))
    }
}

/// Metadata-only exact whole-catalog review for an explicit binding mutation.
/// No caller can supply an alternate profile/reference after review.
pub(crate) struct ReviewedVaultBinding {
    path: PathBuf,
    catalog: Catalog,
    target: SavedProfile,
    metadata: crate::vault::SecretMetadata,
}
impl ReviewedVaultBinding {
    pub fn profile(&self) -> &SavedProfile {
        &self.target
    }
    pub fn metadata(&self) -> &crate::vault::SecretMetadata {
        &self.metadata
    }
    pub fn catalog_revision(&self) -> u64 {
        self.catalog.catalog_revision.expect("review requires v6")
    }
    /// First cooperating writer lock in the metadata binding transaction.
    /// Held on the background worker, not the UI, through atomic persist.
    pub(crate) fn prepare(self) -> io::Result<PreparedVaultBinding> {
        let guard = writer_lock(&self.path)?;
        let DiskDocument::Current(current) = read_profiles(&self.path)? else {
            return Err(invalid("连接配置已变化。"));
        };
        if current != self.catalog {
            return Err(invalid("连接配置已变化。"));
        }
        verify_exact_profile(&current, &self.target)?;
        let mut next = current.clone();
        let row = next
            .profiles
            .iter_mut()
            .find(|row| row.id == self.target.id)
            .ok_or_else(|| invalid("保存连接已移除。"))?;
        row.profile.vault_password_ref = Some(Box::new(self.metadata.reference));
        row.profile.validate()?;
        let target = row.clone();
        advance_catalog_revisions(&current, &mut next)?;
        Ok(PreparedVaultBinding {
            path: self.path,
            next,
            target,
            metadata: self.metadata,
            _guard: guard,
        })
    }
}
pub(crate) struct PreparedVaultBinding {
    path: PathBuf,
    next: Catalog,
    target: SavedProfile,
    metadata: crate::vault::SecretMetadata,
    _guard: WriterGuard,
}
impl PreparedVaultBinding {
    pub(crate) fn metadata(&self) -> &crate::vault::SecretMetadata {
        &self.metadata
    }
    pub(crate) fn persist(self) -> io::Result<VaultBindingReceipt> {
        let doc = persist_catalog(&self.path, self.next)?;
        Ok(VaultBindingReceipt {
            path: self.path,
            catalog_id: doc.catalog_id,
            revision: doc.catalog_revision.expect("prepared v6"),
            profile: self.target,
        })
    }
}
/// Nonsecret verified mutation receipt. Fresh UI reload must still check it
/// against the persisted catalog, not treat a late receipt as current.
pub struct VaultBindingReceipt {
    path: PathBuf,
    catalog_id: String,
    revision: u64,
    profile: SavedProfile,
}
impl VaultBindingReceipt {
    pub fn profile(&self) -> &SavedProfile {
        &self.profile
    }
    pub fn catalog_revision(&self) -> u64 {
        self.revision
    }
}
/// Explicit opt-in v5→v6 migration review. No mutation before confirmation.
pub struct ReviewedVaultUpgrade {
    path: PathBuf,
    catalog: Catalog,
}
impl ReviewedVaultUpgrade {
    pub fn profile_count(&self) -> usize {
        self.catalog.profiles.len()
    }
}
/// Purpose-specific consent to make a persisted V5 catalog revision-bound
/// for portable metadata. This ticket grants no credential operation.
pub struct ReviewedPortableUpgrade {
    path: PathBuf,
    catalog: Catalog,
}
impl ReviewedPortableUpgrade {
    pub fn profile_count(&self) -> usize {
        self.catalog.profiles.len()
    }
}
/// Explicit locked/missing-vault unbind; no vault read or secret selection.
pub struct ReviewedVaultUnbind {
    path: PathBuf,
    catalog: Catalog,
    target: SavedProfile,
}
impl ReviewedVaultUnbind {
    pub fn profile(&self) -> &SavedProfile {
        &self.target
    }
    pub fn catalog_revision(&self) -> u64 {
        self.catalog.catalog_revision.expect("review requires v6")
    }
}

enum DiskDocument {
    Missing,
    Legacy(LegacyDocument),
    LegacyId(Catalog),
    Current(Catalog),
}

fn read_profiles(path: &Path) -> io::Result<DiskDocument> {
    let mut bytes = Vec::new();
    match File::open(path) {
        Ok(file) => file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(DiskDocument::Missing),
        Err(e) => return Err(e),
    };
    let bad_data = || Error::new(ErrorKind::InvalidData, "原生连接配置无效，请检查配置文件。");
    if bytes.len() > MAX_BYTES {
        return Err(bad_data());
    }
    #[derive(Deserialize)]
    struct VersionProbe {
        version: u32,
    }
    let version = serde_json::from_slice::<VersionProbe>(&bytes)
        .map_err(|_| bad_data())?
        .version;
    if matches!(version, ID_VERSION | VAULT_ID_VERSION) {
        if version == ID_VERSION {
            let old: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| bad_data())?;
            if old.get("catalog_revision").is_some()
                || old
                    .get("profiles")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|rows| {
                        rows.iter().any(|row| {
                            row.get("profile")
                                .is_some_and(|p| p.get("vault_password_ref").is_some())
                        })
                    })
            {
                return Err(bad_data());
            }
        }
        let mut doc: Catalog = serde_json::from_slice(&bytes).map_err(|_| bad_data())?;
        doc.validate()?;
        return Ok(DiskDocument::Current(doc));
    }
    // Preserve legacy strict field vocabulary: a newly introduced jump
    // field (even null) never belongs to versions 1–4.
    if matches!(
        version,
        VERSION | THEME_VERSION | AUTH_VERSION | LEGACY_ID_VERSION
    ) {
        let legacy: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| bad_data())?;
        if legacy
            .get("profiles")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|rows| {
                rows.iter().any(|row| {
                    let row = if version == LEGACY_ID_VERSION {
                        row.get("profile").unwrap_or(row)
                    } else {
                        row
                    };
                    row.get("jump_profile_id").is_some()
                        || row.get("vault_password_ref").is_some()
                        || row.get("advanced").is_some()
                })
            })
        {
            return Err(bad_data());
        }
    }
    if version == LEGACY_ID_VERSION {
        let doc: LegacyIdCatalog = serde_json::from_slice(&bytes).map_err(|_| bad_data())?;
        return Ok(DiskDocument::LegacyId(Catalog::from_legacy_id(doc)?));
    }
    let mut doc: LegacyDocument = serde_json::from_slice(&bytes).map_err(|_| bad_data())?;
    if !matches!(
        (doc.version, doc.theme),
        (VERSION, None) | (THEME_VERSION, Some(_)) | (AUTH_VERSION, _)
    ) || doc.profiles.iter().any(|p| {
        p.jump_profile_id.is_some()
            || p.validate().is_err()
            || (doc.version < AUTH_VERSION && !p.auth.is_private_key())
    }) {
        return Err(bad_data());
    }
    doc.profiles.sort_by(|a, b| a.label.cmp(&b.label));
    if doc.profiles.windows(2).any(|p| p[0].label == p[1].label) {
        return Err(bad_data());
    }
    Ok(DiskDocument::Legacy(doc))
}

// 不跟随原生目录、配置文件或锁文件上的符号链接/Windows junction。
pub(crate) fn ordinary_path(path: &Path, directory: bool) -> io::Result<()> {
    let metadata = match path.symlink_metadata() {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return Err(invalid("原生配置不支持 Windows 重解析点。"));
        }
    }
    if (directory && !metadata.is_dir()) || (!directory && !metadata.is_file()) {
        return Err(invalid("原生配置路径须为普通目录和文件。"));
    }
    Ok(())
}

// Explicit unlock at the end of the critical section, even if an OS
// subprocess temporarily inherits a duplicated descriptor before exec.
// Merely closing our descriptor can otherwise leave an advisory flock held
// by another open reference to the same file description.
pub(crate) struct WriterGuard(File);
impl Drop for WriterGuard {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn writer_lock(path: &Path) -> io::Result<WriterGuard> {
    let dir = path.parent().expect("绝对文件路径包含父目录");
    ordinary_path(dir, true)?;
    ordinary_path(path, false)?;
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.recursive(true).create(dir)?;
    let mut lock_path = path.as_os_str().to_owned();
    lock_path.push(".lock");
    ordinary_path(dir, true)?;
    ordinary_path(Path::new(&lock_path), false)?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_path)?;
    lock.try_lock()?;
    let guard = WriterGuard(lock);
    ordinary_path(path, false)?;
    Ok(guard)
}

// Call only with writer_lock held.
fn persist_catalog(path: &Path, mut doc: Catalog) -> io::Result<Catalog> {
    doc.validate()?;
    let dir = path.parent().expect("绝对文件路径包含父目录");
    let bytes = serde_json::to_vec_pretty(&doc).map_err(|_| invalid("连接配置编码失败。"))?;
    if bytes.len() > MAX_BYTES {
        return Err(invalid("连接配置不能超过 4 MiB。"));
    }
    let mut file = NamedTempFile::new_in(dir)?;
    file.write_all(&bytes)?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|e| e.error)?;
    Ok(doc)
}

pub struct ProfileStore {
    path: PathBuf,
    doc: Catalog,
    // Avoid silently recreating an externally removed v4 file, even if empty.
    persisted: bool,
}

impl ProfileStore {
    pub fn open() -> io::Result<Self> {
        let data =
            dirs::data_local_dir().ok_or_else(|| Error::other("找不到本机用户数据目录。"))?;
        Self::at(data.join("NexaTermNativePreview").join("profiles.json"))
    }

    pub fn at(path: PathBuf) -> io::Result<Self> {
        if !path.is_absolute() || path.file_name().is_none() {
            return Err(invalid("原生连接配置文件须使用绝对路径。"));
        }
        ordinary_path(path.parent().expect("绝对文件有父目录"), true)?;
        ordinary_path(&path, false)?;
        let (doc, persisted) = match read_profiles(&path)? {
            DiskDocument::Missing => (Catalog::empty(), false),
            DiskDocument::Current(doc) => (doc, true),
            DiskDocument::Legacy(_) | DiskDocument::LegacyId(_) => {
                let _lock = writer_lock(&path)?;
                // Never persist a pre-lock snapshot. The other writer could
                // have already assigned IDs, saved a newer document or removed it.
                match read_profiles(&path)? {
                    DiskDocument::Legacy(old) => {
                        (persist_catalog(&path, Catalog::from_legacy(old)?)?, true)
                    }
                    DiskDocument::LegacyId(doc) => (persist_catalog(&path, doc)?, true),
                    DiskDocument::Current(doc) => (doc, true),
                    DiskDocument::Missing => {
                        return Err(Error::new(
                            ErrorKind::WouldBlock,
                            "连接配置已变化，请重新打开。",
                        ));
                    }
                }
            }
        };
        Ok(Self {
            path,
            doc,
            persisted,
        })
    }

    /// Read a v6 revision without modifying v5 or legacy data.
    pub fn vault_catalog_revision(&self) -> Option<u64> {
        self.doc.catalog_revision
    }

    /// UI review only for an existing v5 catalog with at least one eligible
    /// direct SSH password profile; no casual empty/irrelevant migration.
    pub fn review_vault_upgrade(&self) -> io::Result<ReviewedVaultUpgrade> {
        let _guard = writer_lock(&self.path)?;
        let DiskDocument::Current(catalog) = read_profiles(&self.path)? else {
            return Err(invalid("需要先保存直连 SSH 密码配置。"));
        };
        if !self.persisted
            || catalog != self.doc
            || catalog.version != ID_VERSION
            || !catalog.profiles.iter().any(|row| {
                row.profile.auth == ProfileAuth::Password
                    && row.profile.proxy.is_none()
                    && row.profile.jump_profile_id.is_none()
            })
        {
            return Err(invalid(
                "需要当前 v5 配置和至少一个保存的直连 SSH 密码连接。",
            ));
        }
        Ok(ReviewedVaultUpgrade {
            path: self.path.clone(),
            catalog,
        })
    }
    pub fn enable_reviewed_vault_bindings(
        &mut self,
        review: ReviewedVaultUpgrade,
    ) -> io::Result<u64> {
        let _guard = writer_lock(&self.path)?;
        let DiskDocument::Current(current) = read_profiles(&self.path)? else {
            return Err(invalid("连接配置已变化。"));
        };
        if self.path != review.path
            || !self.persisted
            || current != self.doc
            || current != review.catalog
            || current.version != ID_VERSION
        {
            return Err(invalid("连接配置已变化，请重新审核升级。"));
        }
        let mut next = current;
        next.version = VAULT_ID_VERSION;
        next.catalog_revision = Some(1);
        self.doc = persist_catalog(&self.path, next)?;
        Ok(1)
    }

    /// Read-only UI availability hint; the review and commit recheck disk.
    pub fn portable_upgrade_available(&self) -> bool {
        self.persisted && self.doc.version == ID_VERSION
    }

    /// Portable metadata needs a revision-bound catalog even if there are
    /// no profiles eligible for saved Vault password binding. Never create
    /// a missing catalog or migrate a legacy document via this action.
    pub fn review_portable_upgrade(&self) -> io::Result<ReviewedPortableUpgrade> {
        if !self.portable_upgrade_available() {
            return Err(invalid("需要当前已保存的 V5 连接库。"));
        }
        let _guard = writer_lock(&self.path)?;
        let DiskDocument::Current(catalog) = read_profiles(&self.path)? else {
            return Err(invalid("连接配置已变化。"));
        };
        if catalog != self.doc || catalog.version != ID_VERSION {
            return Err(invalid("连接配置已变化，请重新打开。"));
        }
        Ok(ReviewedPortableUpgrade {
            path: self.path.clone(),
            catalog,
        })
    }

    pub fn enable_reviewed_portable_metadata(
        &mut self,
        review: ReviewedPortableUpgrade,
    ) -> io::Result<u64> {
        let _guard = writer_lock(&self.path)?;
        let DiskDocument::Current(current) = read_profiles(&self.path)? else {
            return Err(invalid("连接配置已变化。"));
        };
        if self.path != review.path
            || !self.portable_upgrade_available()
            || current != self.doc
            || current != review.catalog
            || current.version != ID_VERSION
        {
            return Err(invalid("连接配置已变化，请重新审核升级。"));
        }
        let mut next = current;
        next.version = VAULT_ID_VERSION;
        next.catalog_revision = Some(1);
        self.doc = persist_catalog(&self.path, next)?;
        Ok(1)
    }

    /// Test setup for core fixtures; release callers must consume the
    /// explicit ReviewedVaultUpgrade ticket above.
    #[cfg(test)]
    pub(crate) fn enable_vault_bindings(&mut self) -> io::Result<u64> {
        let _guard = writer_lock(&self.path)?;
        let DiskDocument::Current(current) = read_profiles(&self.path)? else {
            return Err(invalid("需要已保存的连接配置才能启用凭据关联。"));
        };
        if !self.persisted || current != self.doc {
            return Err(invalid("连接配置已变化，请重新打开。"));
        }
        if let Some(revision) = current.catalog_revision {
            return Ok(revision);
        }
        let mut next = current;
        next.version = VAULT_ID_VERSION;
        next.catalog_revision = Some(1);
        self.doc = persist_catalog(&self.path, next)?;
        Ok(1)
    }

    /// Review the exact v6 catalog and selected nonsecret metadata. The
    /// worker separately checks the metadata against the unlocked native
    /// vault and holds its writer guard through the profile commit.
    pub(crate) fn review_vault_binding(
        &self,
        expected: &SavedProfile,
        metadata: crate::vault::SecretMetadata,
    ) -> io::Result<ReviewedVaultBinding> {
        let _guard = writer_lock(&self.path)?;
        let DiskDocument::Current(catalog) = read_profiles(&self.path)? else {
            return Err(invalid("连接配置已变化。"));
        };
        if !self.persisted || catalog != self.doc || catalog.version != VAULT_ID_VERSION {
            return Err(invalid("请明确启用 v6 凭据关联并重新审核。"));
        }
        verify_exact_profile(&catalog, expected)?;
        if expected.profile.auth != ProfileAuth::Password
            || expected.profile.proxy.is_some()
            || expected.profile.jump_profile_id.is_some()
            || expected.profile.vault_password_ref.as_deref() == Some(&metadata.reference)
            || metadata.reference.kind() != crate::vault::SecretKind::SshPassword
            || metadata.reference.revision() == 0
        {
            return Err(invalid("只允许独立保存直连 SSH 密码关联或明确换绑。"));
        }
        let mut test = expected.profile.clone();
        test.vault_password_ref = Some(Box::new(metadata.reference));
        test.validate()?;
        Ok(ReviewedVaultBinding {
            path: self.path.clone(),
            catalog,
            target: expected.clone(),
            metadata,
        })
    }

    pub fn review_vault_unbind(&self, expected: &SavedProfile) -> io::Result<ReviewedVaultUnbind> {
        let _guard = writer_lock(&self.path)?;
        let DiskDocument::Current(catalog) = read_profiles(&self.path)? else {
            return Err(invalid("连接配置已变化。"));
        };
        if !self.persisted
            || catalog != self.doc
            || catalog.version != VAULT_ID_VERSION
            || expected.profile.vault_password_ref.is_none()
        {
            return Err(invalid("没有当前可明确解除的凭据关联。"));
        }
        verify_exact_profile(&catalog, expected)?;
        Ok(ReviewedVaultUnbind {
            path: self.path.clone(),
            catalog,
            target: expected.clone(),
        })
    }
    pub fn unbind_vault_password(
        &mut self,
        review: ReviewedVaultUnbind,
    ) -> io::Result<VaultBindingReceipt> {
        let _guard = writer_lock(&self.path)?;
        let DiskDocument::Current(current) = read_profiles(&self.path)? else {
            return Err(invalid("连接配置已变化。"));
        };
        if self.path != review.path
            || !self.persisted
            || current != review.catalog
            || current != self.doc
            || current.version != VAULT_ID_VERSION
        {
            return Err(invalid("连接配置已变化，请重新审核。"));
        }
        verify_exact_profile(&current, &review.target)?;
        let mut next = current.clone();
        let row = next
            .profiles
            .iter_mut()
            .find(|row| row.id == review.target.id)
            .ok_or_else(|| invalid("连接已移除。"))?;
        if row.profile.vault_password_ref.take().is_none() {
            return Err(invalid("凭据关联已解除。"));
        }
        let profile = row.clone();
        advance_catalog_revisions(&current, &mut next)?;
        self.doc = persist_catalog(&self.path, next)?;
        Ok(VaultBindingReceipt {
            path: self.path.clone(),
            catalog_id: self.doc.catalog_id.clone(),
            revision: self.doc.catalog_revision.expect("unbind v6"),
            profile,
        })
    }
    /// Background binding writes the disk without mutating the cached UI
    /// store. Accept only the exact receipt and current persisted revision.
    pub fn reload_verified_vault_binding(
        &mut self,
        receipt: &VaultBindingReceipt,
    ) -> io::Result<()> {
        let _guard = writer_lock(&self.path)?;
        let DiskDocument::Current(current) = read_profiles(&self.path)? else {
            return Err(invalid("连接配置已变化。"));
        };
        if self.path != receipt.path
            || self.doc.catalog_id != receipt.catalog_id
            || current.catalog_id != receipt.catalog_id
            || current.catalog_revision != Some(receipt.revision)
            || self
                .doc
                .catalog_revision
                .is_some_and(|rev| rev > receipt.revision)
        {
            return Err(invalid("凭据关联回执已过期，请重新读取配置。"));
        }
        verify_exact_profile(&current, &receipt.profile)?;
        self.doc = current;
        self.persisted = true;
        Ok(())
    }
    /// Explicit refresh after a retired/unknown receipt. No success inference,
    /// migration, creation, identity replacement or downgrade.
    pub fn reload_current_catalog(&mut self) -> io::Result<()> {
        let _guard = writer_lock(&self.path)?;
        let DiskDocument::Current(current) = read_profiles(&self.path)? else {
            return Err(invalid("无法读取当前连接配置。"));
        };
        if self.doc.catalog_id != current.catalog_id
            || current.version < self.doc.version
            || self
                .doc
                .catalog_revision
                .is_some_and(|rev| current.catalog_revision.is_none_or(|new| new < rev))
            || current.next_id < self.doc.next_id
        {
            return Err(invalid("连接配置身份或版本已变化。"));
        }
        self.doc = current;
        self.persisted = true;
        Ok(())
    }

    pub fn theme(&self) -> Option<PreviewTheme> {
        self.doc.theme
    }

    pub fn get_record(&self, label: &str) -> Option<&SavedProfile> {
        self.doc
            .profiles
            .binary_search_by(|p| p.profile.label.as_str().cmp(label))
            .ok()
            .map(|index| &self.doc.profiles[index])
    }

    pub fn get_by_id(&self, id: &ProfileId) -> Option<&SavedProfile> {
        self.doc.profiles.iter().find(|row| &row.id == id)
    }

    /// Recheck selected identities against a single atomic disk snapshot
    /// before launching sessions. An unrelated edit need not invalidate them.
    /// Actual runtime targets remain frozen at the verified selected data.
    pub fn verify_records(&self, selected: &[SavedProfile]) -> io::Result<()> {
        ordinary_path(self.path.parent().expect("absolute profile path"), true)?;
        ordinary_path(&self.path, false)?;
        let DiskDocument::Current(current) = read_profiles(&self.path)? else {
            return Err(Error::new(
                ErrorKind::WouldBlock,
                "连接配置已变化，请重新打开。",
            ));
        };
        if selected.iter().all(|row| current.profiles.contains(row)) {
            Ok(())
        } else {
            Err(Error::new(
                ErrorKind::WouldBlock,
                "连接配置已更改或移除，请重新选择。",
            ))
        }
    }

    /// Resolve a saved target's configured parent by stable ID from a fresh
    /// atomic catalog. The caller reviews both returned rows before admission.
    pub(crate) fn review_saved_vault_password(
        &self,
        expected: &SavedProfile,
        reference: crate::vault::SecretRef,
    ) -> io::Result<ReviewedVaultPassword> {
        let _guard = writer_lock(&self.path)?;
        let DiskDocument::Current(catalog) = read_profiles(&self.path)? else {
            return Err(invalid("原生连接配置已变化。"));
        };
        verify_exact_profile(&catalog, expected)?;
        let target = expected.profile.vault_password_target(reference)?;
        if !matches!(target.auth, TargetAuth::Password)
            || target.proxy.is_some()
            || reference.kind() != crate::vault::SecretKind::SshPassword
            || reference.revision() == 0
        {
            return Err(invalid("凭据库试验入口仅支持直连 SSH 密码。"));
        }
        Ok(ReviewedVaultPassword {
            path: self.path.clone(),
            catalog,
            target: expected.clone(),
            reference,
        })
    }

    /// Review every selected row together under the same catalog lock.
    /// Ordinary-only pair/quad keeps its established launch path. For now
    /// mixed layouts accept direct saved SSH only, no proxy, jump or vault.
    pub fn review_mixed_saved_layout(
        &self,
        expected: &[SavedProfile],
    ) -> io::Result<MixedSavedLayout> {
        if !matches!(expected.len(), 2 | 4)
            || !expected
                .iter()
                .any(|row| row.profile.advanced_options().is_some())
            || expected
                .iter()
                .enumerate()
                .any(|(i, row)| expected[..i].iter().any(|other| other.id == row.id))
        {
            return Err(invalid("请选择含 SSH 高级设置的两个或四个不同保存连接。"));
        }
        let _guard = writer_lock(&self.path)?;
        let DiskDocument::Current(current) = read_profiles(&self.path)? else {
            return Err(invalid("连接配置已变化，请重新审核。"));
        };
        if self.doc != current {
            return Err(Error::new(
                ErrorKind::WouldBlock,
                "连接配置已变化，请重新审核。",
            ));
        }
        for row in expected {
            verify_exact_profile(&current, row)?;
            row.profile.validate()?;
            if row.profile.proxy.is_some()
                || row.profile.jump_profile_id.is_some()
                || row.profile.vault_password_ref.is_some()
            {
                return Err(invalid("混合高级设置布局目前只支持独立保存的直连 SSH。"));
            }
        }
        let catalog = std::sync::Arc::new(current);
        let layout_id = rand::random::<u128>();
        Ok(MixedSavedLayout {
            panes: expected
                .iter()
                .enumerate()
                .map(|(slot, row)| MixedSavedSlot {
                    path: self.path.clone(),
                    catalog: catalog.clone(),
                    row: row.clone(),
                    layout_id,
                    slot,
                    count: expected.len(),
                })
                .collect(),
        })
    }

    pub(crate) fn review_mixed_saved_slot(
        &self,
        selected: &MixedSavedSlot,
        initial: bool,
    ) -> io::Result<ReviewedMixedSaved> {
        if selected.path != self.path {
            return Err(invalid("保存连接库已变化，请重新选择。"));
        }
        let _guard = writer_lock(&self.path)?;
        let DiskDocument::Current(current) = read_profiles(&self.path)? else {
            return Err(invalid("连接配置已变化，请重新审核。"));
        };
        // Before this slot's first attempt, even an edit/revert ABA of the
        // original selection retires it. After admission, retries may freshly
        // review the exact same row in the same catalog, as single-tab SSH.
        if current.catalog_id != selected.catalog.catalog_id
            || (initial && current != *selected.catalog)
        {
            return Err(Error::new(
                ErrorKind::WouldBlock,
                "保存连接布局已变化，请重新选择。",
            ));
        }
        verify_exact_profile(&current, &selected.row)?;
        Ok(ReviewedMixedSaved {
            path: self.path.clone(),
            catalog: current,
            row: selected.row.clone(),
            layout_id: selected.layout_id,
            slot: selected.slot,
        })
    }

    pub(crate) fn with_verified_mixed_saved<T>(
        &self,
        selected: &MixedSavedSlot,
        reviewed: ReviewedMixedSaved,
        launch: impl FnOnce(Target, Option<AdvancedOptions>) -> io::Result<T>,
    ) -> io::Result<T> {
        if reviewed.path != self.path
            || selected.path != self.path
            || reviewed.layout_id != selected.layout_id
            || reviewed.slot != selected.slot
            || reviewed.row != selected.row
        {
            return Err(invalid("混合窗格审核身份已变化，请重新审核。"));
        }
        let _guard = writer_lock(&self.path)?;
        let DiskDocument::Current(current) = read_profiles(&self.path)? else {
            return Err(invalid("连接配置已变化，请重新审核。"));
        };
        if current != reviewed.catalog {
            return Err(Error::new(
                ErrorKind::WouldBlock,
                "连接配置已变化，请重新审核。",
            ));
        }
        verify_exact_profile(&current, &reviewed.row)?;
        let options = reviewed.row.profile.advanced_options();
        let target = if options.is_some() {
            reviewed.row.profile.checked_target()?
        } else {
            reviewed.row.profile.target()?
        };
        launch(target, options)
    }

    pub fn review_saved_advanced(
        &self,
        expected: &SavedProfile,
    ) -> io::Result<ReviewedSavedAdvanced> {
        let _guard = writer_lock(&self.path)?;
        let DiskDocument::Current(current) = read_profiles(&self.path)? else {
            return Err(invalid("连接配置已变化，请重新打开。"));
        };
        verify_exact_profile(&current, expected)?;
        expected.profile.validate()?;
        let options = expected
            .profile
            .advanced_options()
            .ok_or_else(|| invalid("此保存连接未配置 SSH 高级设置。"))?;
        Ok(ReviewedSavedAdvanced {
            path: self.path.clone(),
            catalog: current,
            target: expected.clone(),
            options,
        })
    }

    /// Nonsecret availability hint. The draft constructor and final review
    /// also require the exact in-memory and on-disk V6 catalog.
    pub fn ephemeral_advanced_proxy_available(&self, expected: &SavedProfile) -> bool {
        self.doc.catalog_revision.is_some()
            && self.get_by_id(&expected.id) == Some(expected)
            && ephemeral_proxy_profile_valid(&expected.profile)
    }

    pub fn begin_ephemeral_advanced_proxy(
        &self,
        expected: &SavedProfile,
    ) -> io::Result<EphemeralAdvancedProxyDraft> {
        if !self.ephemeral_advanced_proxy_available(expected) {
            return Err(invalid(
                "单次高级认证代理需要已显式升级的 V6 普通保存连接。",
            ));
        }
        let _guard = writer_lock(&self.path)?;
        let DiskDocument::Current(current) = read_profiles(&self.path)? else {
            return Err(invalid("连接配置已变化，请重新打开。"));
        };
        if current != self.doc {
            return Err(invalid("V6 连接库版本已变化，请重新审核。"));
        }
        verify_exact_profile(&current, expected)?;
        Ok(EphemeralAdvancedProxyDraft {
            path: self.path.clone(),
            catalog: current,
            row: expected.clone(),
        })
    }

    /// Consume the original draft, preserving its exact revision through
    /// the choice of runtime options. No file writes or worker admission.
    pub fn confirm_ephemeral_advanced_proxy(
        &self,
        draft: EphemeralAdvancedProxyDraft,
        options: AdvancedOptions,
    ) -> io::Result<ReviewedSavedAdvanced> {
        let _guard = writer_lock(&self.path)?;
        let DiskDocument::Current(current) = read_profiles(&self.path)? else {
            return Err(invalid("连接配置已变化，请重新打开。"));
        };
        if draft.path != self.path
            || current != self.doc
            || current != draft.catalog
            || current.catalog_revision.is_none()
            || !ephemeral_proxy_profile_valid(&draft.row.profile)
            || !options.encoding().supported()
        {
            return Err(invalid("单次高级认证代理配置或目录版本已变化。"));
        }
        verify_exact_profile(&current, &draft.row)?;
        Ok(ReviewedSavedAdvanced {
            path: draft.path,
            catalog: current,
            target: draft.row,
            options,
        })
    }

    /// Fresh review of the exact V6 catalog and row. The pane holder also
    /// checks that the ticket matches its ORIGINAL reviewed catalog.
    pub fn review_ephemeral_advanced_proxy(
        &self,
        expected: &SavedProfile,
        options: AdvancedOptions,
    ) -> io::Result<ReviewedSavedAdvanced> {
        let draft = self.begin_ephemeral_advanced_proxy(expected)?;
        self.confirm_ephemeral_advanced_proxy(draft, options)
    }

    /// Validation of the still-frozen V6 ticket before installing a parked
    /// pane. This never consumes credentials or constructs a raw Target.
    pub fn verify_ephemeral_advanced_proxy_review(
        &self,
        review: &ReviewedSavedAdvanced,
    ) -> io::Result<()> {
        let Some(witness) = review.ephemeral_catalog() else {
            return Err(invalid("单次高级认证代理审核不存在。"));
        };
        self.verify_ephemeral_proxy_catalog(&witness, review.target())
    }

    pub(crate) fn verify_ephemeral_proxy_catalog(
        &self,
        witness: &EphemeralAdvancedProxyCatalog,
        row: &SavedProfile,
    ) -> io::Result<()> {
        let _guard = writer_lock(&self.path)?;
        let DiskDocument::Current(current) = read_profiles(&self.path)? else {
            return Err(invalid("连接配置已变化，请重新打开。"));
        };
        if witness.path != self.path
            || current != witness.catalog
            || current != self.doc
            || current.catalog_revision.is_none()
            || !ephemeral_proxy_profile_valid(&row.profile)
        {
            return Err(invalid("单次高级认证代理目录版本已变化，请重新审核。"));
        }
        verify_exact_profile(&current, row)
    }

    /// Consume the exact reviewed row under the writer guard. No socket is
    /// opened here; the dedicated PaneSession launch must use both
    /// target and options together. Other routes cannot use checked_target.
    pub(crate) fn with_verified_saved_advanced<T>(
        &self,
        review: ReviewedSavedAdvanced,
        launch: impl FnOnce(Target, AdvancedOptions) -> io::Result<T>,
    ) -> io::Result<T> {
        if self.path != review.path {
            return Err(invalid("连接配置已变化，请重新审核。"));
        }
        let _guard = writer_lock(&self.path)?;
        let DiskDocument::Current(current) = read_profiles(&self.path)? else {
            return Err(invalid("连接配置已变化，请重新审核。"));
        };
        if current != review.catalog {
            return Err(Error::new(
                ErrorKind::WouldBlock,
                "连接配置已变化，请重新审核。",
            ));
        }
        verify_exact_profile(&current, &review.target)?;
        let target = review.target.profile.checked_target()?;
        launch(target, review.options)
    }

    pub fn review_saved_key_jump(&self, expected: &SavedProfile) -> io::Result<ReviewedKeyJump> {
        let _lock = writer_lock(&self.path)?;
        let DiskDocument::Current(catalog) = read_profiles(&self.path)? else {
            return Err(Error::new(
                ErrorKind::WouldBlock,
                "连接配置已变化，请重新打开。",
            ));
        };
        verify_exact_profile(&catalog, expected)?;
        let parent_id = expected
            .profile
            .jump_profile_id
            .as_deref()
            .ok_or_else(|| invalid("此保存连接未配置 SSH 跳板。"))?;
        let parent = catalog
            .profiles
            .iter()
            .find(|row| &row.id == parent_id)
            .ok_or_else(|| invalid("保存 SSH 跳板不存在，拒绝直连。"))?
            .clone();
        validate_jump_pair(&parent, expected)?;
        Ok(ReviewedKeyJump {
            path: self.path.clone(),
            catalog,
            parent,
            target: expected.clone(),
        })
    }

    /// Hold the catalog writer lock across final whole-catalog CAS and worker
    /// admission. Frozen endpoints cannot be substituted after approval.
    pub(crate) fn with_verified_key_jump<T>(
        &self,
        review: ReviewedKeyJump,
        launch: impl FnOnce(Target, Target) -> io::Result<T>,
    ) -> io::Result<T> {
        let stale = || {
            Error::new(
                ErrorKind::WouldBlock,
                "跳板或连接配置已变化，请重新核对整个路由。",
            )
        };
        if self.path != review.path {
            return Err(stale());
        }
        let _lock = writer_lock(&self.path)?;
        let DiskDocument::Current(current) = read_profiles(&self.path)? else {
            return Err(stale());
        };
        if current != review.catalog {
            return Err(stale());
        }
        verify_exact_profile(&current, &review.parent)?;
        verify_exact_profile(&current, &review.target)?;
        validate_jump_pair(&review.parent, &review.target)?;
        let parent = review.parent.profile.target()?;
        let target = review.target.profile.checked_target()?;
        launch(parent, target)
    }

    pub fn search_records(&self, query: &str) -> Vec<&SavedProfile> {
        let query = query.trim().to_lowercase();
        self.doc
            .profiles
            .iter()
            .filter(|row| {
                let p = &row.profile;
                query.is_empty()
                    || p.label.to_lowercase().contains(&query)
                    || format!("{}@{}", p.user, p.address)
                        .to_lowercase()
                        .contains(&query)
            })
            .collect()
    }

    // Read-only compatibility for legacy migration filtering. Never use
    // these to capture a mutation or runtime chooser identity.
    pub fn get(&self, label: &str) -> Option<&Profile> {
        self.get_record(label).map(|row| &row.profile)
    }

    pub fn search(&self, query: &str) -> Vec<&Profile> {
        self.search_records(query)
            .into_iter()
            .map(|row| &row.profile)
            .collect()
    }

    pub fn insert_with_id(&mut self, profile: Profile) -> io::Result<ProfileId> {
        let mut next = self.doc.clone();
        let id = next.add(profile)?;
        self.commit(next)?;
        Ok(id)
    }

    pub fn insert(&mut self, profile: Profile) -> io::Result<()> {
        self.insert_with_id(profile).map(|_| ())
    }

    // Edit/rename must be bound to exact captured row, never label-only.
    pub fn save(&mut self, expected: &SavedProfile, profile: Profile) -> io::Result<()> {
        if expected.profile.advanced != profile.advanced {
            return Err(invalid(
                "普通编辑必须保留 SSH 高级设置；请通过明确高级设置编辑。",
            ));
        }
        self.save_with_advanced_options(expected, profile)
    }

    /// Explicit advanced policy change/reset, still bound to the exact old row.
    pub fn save_with_advanced_options(
        &mut self,
        expected: &SavedProfile,
        profile: Profile,
    ) -> io::Result<()> {
        profile.validate()?;
        if expected.profile.vault_password_ref != profile.vault_password_ref
            || (expected.profile.vault_password_ref.is_some()
                && (expected.profile.address != profile.address
                    || expected.profile.user != profile.user
                    || expected.profile.auth != profile.auth
                    || expected.profile.host_key != profile.host_key
                    || expected.profile.identity != profile.identity
                    || expected.profile.proxy != profile.proxy
                    || expected.profile.jump_profile_id != profile.jump_profile_id))
        {
            return Err(invalid(
                "绑定凭据库密码的连接必须先明确解绑，不能通过普通编辑更换引用或连接目标。",
            ));
        }
        let mut next = self.doc.clone();
        let index = next
            .profiles
            .iter()
            .position(|row| row == expected)
            .ok_or_else(|| {
                Error::new(ErrorKind::WouldBlock, "连接配置已更改或移除，请重新选择。")
            })?;
        if next
            .profiles
            .iter()
            .enumerate()
            .any(|(i, row)| i != index && row.profile.label == profile.label)
        {
            return Err(Error::new(ErrorKind::AlreadyExists, "已有同名连接。"));
        }
        next.profiles[index].profile = profile; // retain ID
        next.profiles
            .sort_by(|a, b| a.profile.label.cmp(&b.profile.label));
        self.commit(next)
    }

    pub fn remove(&mut self, expected: &SavedProfile) -> io::Result<()> {
        let mut next = self.doc.clone();
        let index = next
            .profiles
            .iter()
            .position(|row| row == expected)
            .ok_or_else(|| {
                Error::new(ErrorKind::WouldBlock, "连接配置已更改或移除，请重新选择。")
            })?;
        if next
            .profiles
            .iter()
            .any(|row| row.profile.jump_profile_id.as_deref() == Some(&expected.id))
        {
            return Err(invalid(
                "此连接仍被其他保存连接用作 SSH 跳板，请先明确解除引用。",
            ));
        }
        next.profiles.remove(index);
        next.organizer.remove_profile(&expected.id);
        self.commit(next)
    }

    pub fn groups(&self) -> &[Group] {
        self.doc.organizer.groups()
    }

    pub fn group_path(&self, id: &GroupId) -> io::Result<Vec<Group>> {
        self.doc.organizer.group_path(id)
    }

    pub fn organization(&self, id: &ProfileId) -> Organization {
        self.doc.organizer.organization(id)
    }

    pub fn recent_limit(&self) -> usize {
        self.doc.organizer.recent_limit()
    }

    pub fn set_recent_limit(&mut self, expected: usize, value: usize) -> io::Result<()> {
        let mut next = self.doc.clone();
        next.organizer.set_recent_limit(expected, value)?;
        self.commit(next)
    }

    pub fn projections(&self) -> (Vec<&SavedProfile>, Vec<&SavedProfile>) {
        self.doc.organizer.projections(&self.doc.profiles)
    }

    pub fn save_group(
        &mut self,
        expected: Option<&Group>,
        parent: Option<&[Group]>,
        name: &str,
        color: &str,
    ) -> io::Result<GroupId> {
        let mut next = self.doc.clone();
        let id = next
            .organizer
            .save_group(&next.catalog_id, expected, parent, name, color)?;
        self.commit(next)?;
        Ok(id)
    }

    pub fn group_delete_plan(&self, root: &GroupId) -> io::Result<GroupDeletePlan> {
        self.doc.organizer.delete_plan(root, &self.doc.profiles)
    }

    pub fn delete_group(&mut self, plan: &GroupDeletePlan) -> io::Result<()> {
        let mut next = self.doc.clone();
        next.organizer.delete_group(plan, &next.profiles)?;
        self.commit(next)
    }

    pub fn assign_group(
        &mut self,
        expected: &SavedProfile,
        old: Option<&GroupId>,
        parent: Option<&[Group]>,
    ) -> io::Result<()> {
        let mut next = self.doc.clone();
        verify_exact_profile(&next, expected)?;
        next.organizer.assign_group(&expected.id, old, parent)?;
        self.commit(next)
    }

    pub fn insert_in_group(
        &mut self,
        profile: Profile,
        parent: Option<&[Group]>,
    ) -> io::Result<ProfileId> {
        let mut next = self.doc.clone();
        let id = next.add(profile)?;
        next.organizer.assign_group(&id, None, parent)?;
        self.commit(next)?;
        Ok(id)
    }

    /// A duplicate is an independently saved record, not a retargeted edit.
    /// It retains only the source group; favorites and recency start empty.
    pub fn duplicate_in_group(
        &mut self,
        expected: &SavedProfile,
        expected_parent: Option<&[Group]>,
        profile: Profile,
    ) -> io::Result<ProfileId> {
        expected.profile.require_no_vault_password()?;
        if expected.profile.advanced != profile.advanced {
            return Err(invalid("复制连接必须保留 SSH 高级设置。"));
        }
        let mut next = self.doc.clone();
        verify_exact_profile(&next, expected)?;
        let group = expected_parent.and_then(|p| p.last()).map(|g| &g.id);
        if next.organizer.organization(&expected.id).group.as_ref() != group
            || expected_parent.is_some_and(|p| p.is_empty())
        {
            return Err(Error::new(
                ErrorKind::WouldBlock,
                "原连接的分组已变化，请重新选择。",
            ));
        }
        let id = next.add(profile)?;
        next.organizer.assign_group(&id, None, expected_parent)?;
        self.commit(next)?;
        Ok(id)
    }

    pub fn set_favorite(
        &mut self,
        expected: &SavedProfile,
        old: bool,
        new: bool,
    ) -> io::Result<()> {
        let mut next = self.doc.clone();
        verify_exact_profile(&next, expected)?;
        next.organizer.set_favorite(&expected.id, old, new)?;
        self.commit(next)
    }

    // Runtime must call only after a verified, real successful saved SSH
    // launch receipt. This store primitive itself never launches a session.
    pub fn mark_connected(&mut self, expected: &SavedProfile) -> io::Result<()> {
        let mut next = self.doc.clone();
        verify_exact_profile(&next, expected)?;
        next.organizer.mark_connected(&expected.id)?;
        self.commit(next)
    }

    pub fn apply_migration(&mut self, migration: crate::migration::Migration) -> io::Result<()> {
        let mut next = self.doc.clone();
        for profile in migration.profiles {
            if !profile.auth.is_private_key() || profile.jump_profile_id.is_some() {
                return Err(invalid("旧配置迁移只接受私钥路径模式，不接受保存跳板。"));
            }
            next.add(profile)?;
        }
        next.theme = next.theme.or(migration.theme);
        if next == self.doc {
            return Ok(());
        }
        self.commit(next)
    }

    fn commit(&mut self, mut next: Catalog) -> io::Result<()> {
        let _lock = writer_lock(&self.path)?;
        let matches = match read_profiles(&self.path)? {
            DiskDocument::Current(current) => self.persisted && current == self.doc,
            DiskDocument::Missing => !self.persisted,
            DiskDocument::Legacy(_) | DiskDocument::LegacyId(_) => false,
        };
        if !matches {
            return Err(Error::new(
                ErrorKind::WouldBlock,
                "连接配置已在其他窗口修改，请重启预览程序后再编辑。",
            ));
        }
        advance_catalog_revisions(&self.doc, &mut next)?;
        self.doc = persist_catalog(&self.path, next)?;
        self.persisted = true;
        Ok(())
    }
}

fn advance_catalog_revisions(current: &Catalog, next: &mut Catalog) -> io::Result<()> {
    if current.version != next.version || current.catalog_revision != next.catalog_revision {
        return Err(invalid("普通配置写入不能改变配置版本或修订号。"));
    }
    if current.version == VAULT_ID_VERSION {
        next.catalog_revision = Some(
            current
                .catalog_revision
                .ok_or_else(|| invalid("缺少配置修订号。"))?
                .checked_add(1)
                .ok_or_else(|| invalid("配置修订号已耗尽。"))?,
        );
    }
    if current.jump_route_revision.is_some()
        || next
            .profiles
            .iter()
            .any(|row| row.profile.jump_profile_id.is_some() || row.profile.advanced.is_some())
    {
        next.jump_route_revision = Some(
            current
                .jump_route_revision
                .unwrap_or(0)
                .checked_add(1)
                .ok_or_else(|| invalid("SSH 连接审核修订号已耗尽。"))?,
        );
    }
    Ok(())
}

fn ephemeral_proxy_profile_valid(profile: &Profile) -> bool {
    profile.validate().is_ok()
        && profile.advanced.is_none()
        && profile.jump_profile_id.is_none()
        && profile.vault_password_ref.is_none()
        && profile
            .proxy
            .as_ref()
            .is_some_and(|route| route.auth_mode == crate::proxy::ProxyAuthMode::UserPassword)
        && crate::proxy::ProxyEndpoint::from_address(&profile.address).is_ok()
}

fn verify_exact_profile(catalog: &Catalog, expected: &SavedProfile) -> io::Result<()> {
    if catalog.profiles.contains(expected) {
        Ok(())
    } else {
        Err(Error::new(
            ErrorKind::WouldBlock,
            "连接配置已更改或移除，请重新选择。",
        ))
    }
}

pub type SplitTargets = [(Target, Option<String>); 2];

/// Resolve a dual-pane draft against the current store before opening either pane.
pub fn split_targets<'a>(
    expected: &[SavedProfile],
    lookup: impl Fn(&ProfileId) -> Option<&'a SavedProfile>,
) -> Result<SplitTargets, String> {
    resolve_split(expected, lookup, "请选择两份不同的连接配置。")
}

pub type QuadTargets = [(Target, Option<String>); 4];

pub fn quad_targets<'a>(
    expected: &[SavedProfile],
    lookup: impl Fn(&ProfileId) -> Option<&'a SavedProfile>,
) -> Result<QuadTargets, String> {
    resolve_split(expected, lookup, "请选择四份不同的连接配置。")
}

fn resolve_split<'a, const N: usize>(
    expected: &[SavedProfile],
    lookup: impl Fn(&ProfileId) -> Option<&'a SavedProfile>,
    count_error: &str,
) -> Result<[(Target, Option<String>); N], String> {
    if expected.len() != N
        || expected
            .iter()
            .enumerate()
            .any(|(i, p)| expected[..i].iter().any(|q| q.id == p.id))
    {
        return Err(count_error.to_owned());
    }
    let mut targets = Vec::with_capacity(N);
    for selected in expected {
        let current = lookup(&selected.id)
            .filter(|current| *current == selected)
            .ok_or_else(|| "连接配置已更改或移除，请重新选择。".to_owned())?;
        let target = current
            .profile
            .target()
            .map_err(|error| error.to_string())?;
        targets.push((target, current.profile.initial_dir.clone()));
    }
    targets.try_into().map_err(|_| count_error.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn profile(label: &str) -> Profile {
        Profile {
            label: label.into(),
            address: "dev.example.invalid:2222".into(),
            user: "Tester".into(),
            auth: ProfileAuth::PrivateKey,
            identity: Some(std::env::temp_dir().join("虚拟测试密钥")),
            host_key: Fingerprint::Sha256([7; 32]).to_string(),
            proxy: None,
            jump_profile_id: None,
            vault_password_ref: None,
            advanced: None,
            initial_dir: None,
        }
    }

    #[test]
    fn mixed_saved_layout_exact_rows_slots_and_fresh_review_no_raw_fallback() {
        use crate::{AttemptInputs, PaneSession, PaneStatus, terminal_encoding::TerminalEncoding};
        use terminal_runtime::Viewport;
        let dir = tempfile::tempdir().unwrap();
        let mut store = ProfileStore::at(dir.path().join("profiles.json")).unwrap();
        let mut rows = Vec::new();
        for i in 0..4 {
            let mut candidate = profile(&format!("fixture-{i}"));
            if i == 1 || i == 3 {
                candidate.advanced = Some(Box::new(
                    AdvancedOptions::new(31_000, 41_000, 21_000, TerminalEncoding::Gbk).unwrap(),
                ));
            }
            let id = store.insert_with_id(candidate).unwrap();
            rows.push(store.get_by_id(&id).unwrap().clone());
        }
        assert!(
            store
                .review_mixed_saved_layout(&[rows[0].clone(), rows[2].clone()])
                .is_err()
        );
        assert!(
            store
                .review_mixed_saved_layout(&[rows[1].clone(), rows[1].clone()])
                .is_err()
        );
        assert!(store.review_mixed_saved_layout(&rows[..3]).is_err());
        let quad = store.review_mixed_saved_layout(&rows).unwrap();
        assert_eq!(quad.slots().len(), 4);
        assert!(
            quad.slots()
                .iter()
                .enumerate()
                .all(|(i, slot)| slot.slot() == i
                    && slot.count() == 4
                    && slot.layout_id() == quad.slots()[0].layout_id()
                    && slot.row() == &rows[i])
        );
        let reviewed = store.review_mixed_saved_layout(&rows[..2]).unwrap();
        let mut slots = reviewed.into_slots().into_iter();
        let mut a = PaneSession::new_parked_mixed_saved(slots.next().unwrap()).unwrap();
        let mut b = PaneSession::new_parked_mixed_saved(slots.next().unwrap()).unwrap();
        let size = Viewport::new(80, 24);
        let other_size = Viewport::new(81, 24);
        let a_id = a.mixed_saved_review_id().unwrap();
        let b_id = b.mixed_saved_review_id().unwrap();
        assert_ne!(a_id, b_id);
        assert!(a.is_ssh() && b.is_ssh());
        assert!(!a.is_saved_advanced() && b.is_saved_advanced());
        assert_eq!(a.status(), &PaneStatus::Closed(None));
        assert_eq!(b.status(), &PaneStatus::Closed(None));
        assert!(!a.poll(Some(size)) && !b.poll(Some(size)));
        assert!(!a.reconnect() && !b.reconnect());
        assert!(!a.admit_restored(0, crate::batch_launch::BatchLaunch::new(), Some(size)));
        assert!(!b.reconnect_saved_advanced(
            0,
            b.saved_advanced_review_id().unwrap(),
            &store,
            store.review_saved_advanced(&rows[1]).unwrap(),
            Some(size)
        ));
        assert!(
            b.begin_mixed_saved_review(0, a_id, &store, Some(size))
                .is_none()
        );
        assert!(b.begin_mixed_saved_review(0, b_id, &store, None).is_none());
        let b_fresh = b
            .begin_mixed_saved_review(0, b_id, &store, Some(size))
            .unwrap();
        assert_ne!(b_id, b_fresh);
        assert!(!a.pending_mixed_saved_review());
        assert!(!a.admit_mixed_saved(0, b_fresh, &store, Some(size), AttemptInputs::new()));
        assert!(!b.admit_mixed_saved(1, b_fresh, &store, Some(size), AttemptInputs::new()));
        assert!(b.pending_mixed_saved_review());
        assert!(!b.admit_mixed_saved(0, b_fresh, &store, Some(other_size), AttemptInputs::new()));
        assert!(!b.pending_mixed_saved_review());
        assert!(!b.admit_mixed_saved(0, b_fresh, &store, Some(size), AttemptInputs::new()));
        let b_new = b
            .begin_mixed_saved_review(0, b_fresh, &store, Some(size))
            .unwrap();
        assert!(b.cancel_mixed_saved_review());
        assert!(!b.admit_mixed_saved(0, b_new, &store, Some(size), AttemptInputs::new()));
        assert!(b.mixed_saved_slot().is_some());
        assert!(!a.poll(Some(size)) && !b.poll(Some(size)));
        let a_review = a
            .begin_mixed_saved_review(0, a_id, &store, Some(size))
            .unwrap();
        // Exact-row ABA advances the existing catalog review revision.
        let mut modified = rows[1].profile.clone();
        modified.label = "changed-fixture".into();
        store.save(&rows[1], modified).unwrap();
        let changed = store.get_by_id(&rows[1].id).unwrap().clone();
        store.save(&changed, rows[1].profile.clone()).unwrap();
        assert!(!a.admit_mixed_saved(0, a_review, &store, Some(size), AttemptInputs::new()));
        assert!(
            b.begin_mixed_saved_review(0, b_new, &store, Some(size))
                .is_none()
        );
        assert_eq!(a.generation(), 0);
        assert_eq!(b.generation(), 0);
        assert!(store.review_mixed_saved_layout(&rows[..2]).is_ok());
    }

    #[test]
    fn advanced_saved_policy_roundtrip_legacy_cas_and_no_fallback() {
        use crate::terminal_encoding::TerminalEncoding;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut store = ProfileStore::at(path.clone()).unwrap();
        let old = profile("old");
        let old_json = serde_json::to_value(&old).unwrap();
        assert!(old_json.get("advanced").is_none());
        assert!(old.target().is_ok());
        let id = store.insert_with_id(old.clone()).unwrap();
        let before = store.get_by_id(&id).unwrap().clone();
        let options = AdvancedOptions::new(30000, 45000, 20000, TerminalEncoding::Gbk).unwrap();
        let mut advanced = old;
        advanced.advanced = Some(Box::new(options));
        assert!(advanced.validate().is_ok());
        assert!(advanced.target().is_err());
        assert!(store.save(&before, advanced.clone()).is_err());
        store
            .save_with_advanced_options(&before, advanced.clone())
            .unwrap();
        let row = store.get_by_id(&id).unwrap().clone();
        let reopened = ProfileStore::at(path.clone()).unwrap();
        assert!(reopened.get_by_id(&id) == Some(&row));
        assert_eq!(row.profile.advanced_options(), Some(options));
        assert!(!workspace_snapshot::supports_snapshot_target(&row));
        let review = reopened.review_saved_advanced(&row).unwrap();
        assert_eq!(review.options(), options);
        reopened
            .with_verified_saved_advanced(review, |target, actual| {
                assert_eq!(target.address, advanced.address);
                assert_eq!(actual, options);
                Ok(())
            })
            .unwrap();
        let review = reopened.review_saved_advanced(&row).unwrap();
        let mut changed = advanced.clone();
        changed.label = "renamed".into();
        store.save(&row, changed.clone()).unwrap();
        let mut launched = false;
        assert!(
            reopened
                .with_verified_saved_advanced(review, |_, _| {
                    launched = true;
                    Ok(())
                })
                .is_err()
        );
        assert!(!launched);
        let row = store.get_by_id(&id).unwrap().clone();
        let mut stripped = changed;
        stripped.advanced = None;
        assert!(store.save(&row, stripped.clone()).is_err());
        stripped.label = "duplicate".into();
        assert!(
            store
                .duplicate_in_group(&row, None, stripped.clone())
                .is_err()
        );
        stripped.advanced = Some(Box::new(options));
        let copy = store.duplicate_in_group(&row, None, stripped).unwrap();
        assert_eq!(
            store.get_by_id(&copy).unwrap().profile.advanced_options(),
            Some(options)
        );
        let encoded = serde_json::to_value(&advanced).unwrap();
        assert_eq!(
            encoded["advanced"],
            serde_json::json!({
                "connect_timeout_ms": 30000, "auth_timeout_ms": 45000,
                "keepalive_interval_ms": 20000, "terminal_encoding": "gbk"
            })
        );
        for bad in [
            serde_json::Value::Null,
            serde_json::json!({}),
            serde_json::json!({"connect_timeout_ms": 999,"auth_timeout_ms":45000,"keepalive_interval_ms":20000,"terminal_encoding":"gbk"}),
            serde_json::json!({"connect_timeout_ms":30000,"auth_timeout_ms":45000,"keepalive_interval_ms":20000,"terminal_encoding":"GBK"}),
            serde_json::json!({"connect_timeout_ms":30000,"auth_timeout_ms":45000,"keepalive_interval_ms":20000,"terminal_encoding":"iso-2022-jp"}),
            serde_json::json!({"connect_timeout_ms":30000,"auth_timeout_ms":45000,"keepalive_interval_ms":20000,"terminal_encoding":"GBK","unexpected":true}),
        ] {
            let mut value = encoded.clone();
            value["advanced"] = bad;
            assert!(serde_json::from_value::<Profile>(value).is_err());
        }
        let mut legacy = old_json;
        legacy["advanced"] = serde_json::Value::Null;
        let legacy_path = dir.path().join("legacy.json");
        let bytes =
            serde_json::to_vec(&serde_json::json!({"version":1,"profiles":[legacy]})).unwrap();
        fs::write(&legacy_path, &bytes).unwrap();
        assert!(ProfileStore::at(legacy_path.clone()).is_err());
        assert_eq!(fs::read(legacy_path).unwrap(), bytes);

        let mut jump = advanced.clone();
        jump.jump_profile_id = Some(Box::new(row.id.clone()));
        assert!(jump.validate().is_err());
        let mut proxied = advanced;
        proxied.proxy = Some(Box::new(crate::proxy::ProxyRoute {
            kind: crate::proxy::ProxyKind::Socks5,
            address: "proxy.example.invalid:1080".into(),
            auth_mode: crate::proxy::ProxyAuthMode::default(),
        }));
        assert!(proxied.validate().is_ok());
        assert!(proxied.target().is_err());
        assert!(proxied.advanced_diagnostic_target().is_err());
        proxied.proxy.as_mut().unwrap().auth_mode = crate::proxy::ProxyAuthMode::UserPassword;
        assert!(proxied.validate().is_err());
    }

    #[test]
    fn reviewed_vault_upgrade_requires_eligible_saved_row_and_exact_catalog() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("profiles.json");
        let mut store = ProfileStore::at(path.clone()).unwrap();
        assert!(store.review_vault_upgrade().is_err());
        assert!(!path.exists());
        store.insert(profile("key-only")).unwrap();
        assert!(store.review_vault_upgrade().is_err());
        let mut row = profile("password");
        row.auth = ProfileAuth::Password;
        row.identity = None;
        store.insert(row).unwrap();
        let review = store.review_vault_upgrade().unwrap();
        assert_eq!(review.profile_count(), 2);
        let before = fs::read(&path).unwrap();
        assert_eq!(store.vault_catalog_revision(), None);
        assert_eq!(fs::read(&path).unwrap(), before);
        let saved = store.get_record("password").unwrap().clone();
        store.set_favorite(&saved, false, true).unwrap();
        assert!(store.enable_reviewed_vault_bindings(review).is_err());
        assert_eq!(store.vault_catalog_revision(), None);
        let review = store.review_vault_upgrade().unwrap();
        assert_eq!(store.enable_reviewed_vault_bindings(review).unwrap(), 1);
        assert_eq!(store.vault_catalog_revision(), Some(1));
        assert!(store.review_vault_upgrade().is_err());
    }
    #[test]
    fn portable_upgrade_is_explicit_for_key_proxy_and_persisted_empty() {
        for mode in ["key", "proxy", "empty"] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("profiles.json");
            let mut store = ProfileStore::at(path.clone()).unwrap();
            assert!(!store.portable_upgrade_available());
            assert!(store.review_portable_upgrade().is_err());
            assert!(!path.exists());
            let mut row = profile("metadata");
            if mode == "proxy" {
                row.auth = ProfileAuth::Password;
                row.identity = None;
                row.proxy = Some(Box::new(crate::proxy::ProxyRoute {
                    kind: crate::proxy::ProxyKind::Socks5,
                    address: "proxy.example:1080".into(),
                    auth_mode: crate::proxy::ProxyAuthMode::NoAuth,
                }));
            }
            store.insert(row).unwrap();
            if mode == "empty" {
                store
                    .remove(&store.get_record("metadata").unwrap().clone())
                    .unwrap();
            }
            assert!(store.portable_upgrade_available());
            assert!(store.review_vault_upgrade().is_err());
            let before = fs::read(&path).unwrap();
            let previous = store.doc.clone();
            // Cancellation drops the ticket, without touching the catalog.
            drop(store.review_portable_upgrade().unwrap());
            assert_eq!(fs::read(&path).unwrap(), before);
            let review = store.review_portable_upgrade().unwrap();
            assert_eq!(review.profile_count(), previous.profiles.len());
            assert_eq!(store.enable_reviewed_portable_metadata(review).unwrap(), 1);
            let mut expected = previous;
            expected.version = VAULT_ID_VERSION;
            expected.catalog_revision = Some(1);
            assert!(store.doc == expected);
            let after = fs::read(&path).unwrap();
            assert!(!store.portable_upgrade_available());
            assert!(store.review_portable_upgrade().is_err());
            assert!(ProfileStore::at(path.clone()).unwrap().doc == expected);
            assert_eq!(fs::read(&path).unwrap(), after);
        }
    }

    #[test]
    fn portable_upgrade_refuses_stale_or_replaced_catalog() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("profiles.json");
        let mut store = ProfileStore::at(path.clone()).unwrap();
        store.insert(profile("key")).unwrap();
        let review = store.review_portable_upgrade().unwrap();
        let row = store.get_record("key").unwrap().clone();
        store.set_favorite(&row, false, true).unwrap();
        let edited = fs::read(&path).unwrap();
        assert!(store.enable_reviewed_portable_metadata(review).is_err());
        assert_eq!(fs::read(&path).unwrap(), edited);
        let review = store.review_portable_upgrade().unwrap();
        let legacy = serde_json::to_vec(&serde_json::json!({
            "version": VERSION,
            "profiles": [profile("legacy")]
        }))
        .unwrap();
        fs::write(&path, &legacy).unwrap();
        assert!(store.review_portable_upgrade().is_err());
        assert!(store.enable_reviewed_portable_metadata(review).is_err());
        assert_eq!(fs::read(&path).unwrap(), legacy);
        fs::remove_file(&path).unwrap();
        assert!(store.review_portable_upgrade().is_err());
        assert!(!path.exists());
    }
    #[test]
    fn explicit_v6_upgrade_preserves_ids_organizer_and_legacy_snapshot_binding() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut store = ProfileStore::at(path.clone()).unwrap();
        let group = store.save_group(None, None, "Group", "#123456").unwrap();
        let group_path = store.group_path(&group).unwrap();
        let id = store
            .insert_in_group(profile("legacy row"), Some(&group_path))
            .unwrap();
        let row = store.get_by_id(&id).unwrap().clone();
        store.set_favorite(&row, false, true).unwrap();
        store.mark_connected(&row).unwrap();
        let binding = workspace_snapshot::binding(&row).unwrap();
        let before = store.doc.clone();
        let wire: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(wire["version"], ID_VERSION);
        assert!(wire.get("catalog_revision").is_none());
        assert!(
            wire["profiles"][0]["profile"]
                .get("vault_password_ref")
                .is_none()
        );
        assert_eq!(store.enable_vault_bindings().unwrap(), 1);
        assert_eq!(store.enable_vault_bindings().unwrap(), 1);
        assert!(
            store.doc.catalog_id == before.catalog_id
                && store.doc.next_id == before.next_id
                && store.doc.profiles == before.profiles
                && store.doc.organizer == before.organizer
                && store.doc.theme == before.theme
                && store.doc.jump_route_revision == before.jump_route_revision
        );
        assert_eq!(
            workspace_snapshot::binding(store.get_by_id(&id).unwrap()).unwrap(),
            binding
        );
        store.set_favorite(&row, true, false).unwrap();
        assert_eq!(store.vault_catalog_revision(), Some(2));
        store.mark_connected(&row).unwrap();
        assert_eq!(store.vault_catalog_revision(), Some(3));
        assert_eq!(
            ProfileStore::at(path).unwrap().vault_catalog_revision(),
            Some(3)
        );
    }
    #[test]
    fn strict_v5_new_field_and_v6_revision_validation_no_repair() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut store = ProfileStore::at(path.clone()).unwrap();
        store.insert(profile("row")).unwrap();
        let original = fs::read(&path).unwrap();
        let v5: serde_json::Value = serde_json::from_slice(&original).unwrap();
        for bad in ["field", "revision"] {
            let mut wire = v5.clone();
            if bad == "field" {
                wire["profiles"][0]["profile"]["vault_password_ref"] = serde_json::Value::Null;
            } else {
                wire["catalog_revision"] = serde_json::Value::Null;
            }
            let bytes = serde_json::to_vec(&wire).unwrap();
            fs::write(&path, &bytes).unwrap();
            assert!(ProfileStore::at(path.clone()).is_err());
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
        fs::write(&path, &original).unwrap();
        store.enable_vault_bindings().unwrap();
        let wire: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        for revision in [serde_json::Value::Null, serde_json::json!(0)] {
            let mut bad = wire.clone();
            bad["catalog_revision"] = revision;
            let bytes = serde_json::to_vec(&bad).unwrap();
            fs::write(&path, &bytes).unwrap();
            assert!(ProfileStore::at(path.clone()).is_err());
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
        let mut max = wire;
        max["catalog_revision"] = serde_json::json!(u64::MAX);
        let bytes = serde_json::to_vec(&max).unwrap();
        fs::write(&path, &bytes).unwrap();
        let mut exhausted = ProfileStore::at(path.clone()).unwrap();
        let row = exhausted.get_record("row").unwrap().clone();
        assert!(exhausted.mark_connected(&row).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
    #[test]
    fn writer_guard_releases_even_with_duplicated_descriptor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let guard = writer_lock(&path).unwrap();
        let duplicated = guard.0.try_clone().unwrap();
        assert!(writer_lock(&path).is_err());
        drop(guard);
        // Duplicated descriptor lives across the next admission; explicit
        // unlock belongs to the guard, not the descriptor's final close.
        let fresh = writer_lock(&path).unwrap();
        drop(fresh);
        drop(duplicated);
    }

    #[test]
    fn proxy_route_roundtrips_without_credentials_and_rejects_invalid_shape() {
        use crate::proxy::{ProxyKind, ProxyRoute};
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("profiles.json");
        let mut store = ProfileStore::at(path.clone()).unwrap();
        let mut p = profile("proxy");
        let old_json = serde_json::to_value(&p).unwrap();
        assert!(old_json.get("proxy").is_none());
        assert!(
            serde_json::from_value::<Profile>(old_json)
                .unwrap()
                .proxy
                .is_none()
        );
        p.proxy = Some(Box::new(ProxyRoute {
            kind: ProxyKind::Socks5,
            address: "[::1]:1080".into(),
            auth_mode: crate::proxy::ProxyAuthMode::NoAuth,
        }));
        let id = store.insert_with_id(p.clone()).unwrap();
        let stored = ProfileStore::at(path).unwrap();
        assert!(stored.get_by_id(&id).unwrap().profile == p);
        assert_eq!(p.target().unwrap().proxy.as_ref(), p.proxy.as_deref());
        let legacy = serde_json::to_value(&p).unwrap();
        assert!(legacy["proxy"].get("auth_mode").is_none());
        assert_eq!(
            serde_json::from_value::<Profile>(legacy)
                .unwrap()
                .proxy
                .unwrap()
                .auth_mode,
            crate::proxy::ProxyAuthMode::NoAuth
        );
        let mut authenticated = p.clone();
        authenticated.proxy.as_mut().unwrap().auth_mode = crate::proxy::ProxyAuthMode::UserPassword;
        let reviewed = store.get_by_id(&id).unwrap().clone();
        store.save(&reviewed, authenticated.clone()).unwrap();
        let saved = store.get_by_id(&id).unwrap();
        assert!(saved.profile == authenticated);
        let new_json = serde_json::to_value(&saved.profile).unwrap();
        assert_eq!(new_json["proxy"]["auth_mode"], "user_password");
        assert!(
            new_json["proxy"].get("password").is_none()
                && new_json["proxy"].get("username").is_none()
        );
        assert_eq!(
            serde_json::from_value::<Profile>(new_json)
                .unwrap()
                .proxy
                .unwrap()
                .auth_mode,
            crate::proxy::ProxyAuthMode::UserPassword
        );
        for invalid in [
            "user:password@proxy:1080",
            "proxy:0",
            "http://proxy:80",
            "proxy:65536",
            "proxy:80\n",
            "::1:1080",
        ] {
            let mut bad = p.clone();
            bad.proxy.as_mut().unwrap().address = invalid.into();
            assert!(bad.validate().is_err(), "{invalid:?}");
        }
        let mut unknown = serde_json::to_value(&p).unwrap();
        unknown["proxy"]["password"] = "must reject".into();
        assert!(serde_json::from_value::<Profile>(unknown).is_err());
    }

    #[test]
    fn group_connect_review_scopes_descendants_and_refuses_changed_members_or_disk() {
        use std::collections::BTreeSet;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("profiles.json");
        let mut store = ProfileStore::at(path.clone()).unwrap();
        let root = store.save_group(None, None, "Root", "#112233").unwrap();
        let root_path = store.group_path(&root).unwrap();
        let child = store
            .save_group(None, Some(&root_path), "Child", "#223344")
            .unwrap();
        let child_path = store.group_path(&child).unwrap();
        let a = store
            .insert_in_group(profile("A"), Some(&root_path))
            .unwrap();
        let b = store
            .insert_in_group(profile("B"), Some(&child_path))
            .unwrap();
        let outside = store.insert_with_id(profile("C")).unwrap();
        let direct = store.group_connect_plan(&root, false).unwrap();
        let both = store.group_connect_plan(&root, true).unwrap();
        assert_eq!(direct.members.len(), 1);
        assert_eq!(both.members.len(), 2);
        assert_eq!(&both.members[0].0.id, &a);
        assert_eq!(&both.members[1].0.id, &b);
        assert!(both.selected(&[], &BTreeSet::new()).is_err());
        assert!(
            both.selected(&[a.clone(), a.clone()], &BTreeSet::new())
                .is_err()
        );
        assert!(both.selected(&[outside], &BTreeSet::new()).is_err());
        assert!(
            both.selected(std::slice::from_ref(&a), &BTreeSet::from([a.clone()]))
                .is_err()
        );
        let rows = both
            .selected(&[b.clone(), a.clone()], &BTreeSet::new())
            .unwrap();
        assert_eq!(&rows[0].id, &a); // reviewed DFS, not arbitrary selection order
        let row = store.get_by_id(&a).unwrap().clone();
        store.set_favorite(&row, false, true).unwrap();
        store.mark_connected(&row).unwrap();
        store.verify_group_connect_plan(&both).unwrap();
        store
            .insert_in_group(profile("D"), Some(&child_path))
            .unwrap();
        store.verify_group_connect_plan(&direct).unwrap();
        assert!(store.verify_group_connect_plan(&both).is_err());
        let fresh = store.group_connect_plan(&root, true).unwrap();
        let mut external = ProfileStore::at(path).unwrap();
        let mut changed = row.profile.clone();
        changed.address = "other.example.invalid:22".into();
        external.save(&row, changed).unwrap();
        assert!(store.verify_group_connect_plan(&fresh).is_err());
    }

    #[test]
    fn v4_catalog_migrates_to_strict_v5_without_regenerating_profile_ids() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut store = ProfileStore::at(path.clone()).unwrap();
        store.insert(profile("A")).unwrap();
        let original = store.get_record("A").unwrap().clone();
        let legacy = LegacyIdCatalog {
            version: LEGACY_ID_VERSION,
            catalog_id: store.doc.catalog_id.clone(),
            next_id: store.doc.next_id,
            profiles: store.doc.profiles.clone(),
            theme: Some(PreviewTheme::Dark),
        };
        fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let migrated = ProfileStore::at(path.clone()).unwrap();
        assert!(migrated.get_by_id(&original.id) == Some(&original));
        assert!(migrated.theme() == Some(PreviewTheme::Dark));
        assert!(migrated.groups().is_empty());
        let wire = fs::read(path).unwrap();
        assert!(serde_json::from_slice::<LegacyIdCatalog>(&wire).is_err());
        let wire: serde_json::Value = serde_json::from_slice(&wire).unwrap();
        assert_eq!(wire["version"], ID_VERSION);
        assert!(wire.get("organizer").is_some());
    }

    #[test]
    fn nested_groups_cycle_sibling_names_stale_plans_and_subtree_deletion_preserve_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut store = ProfileStore::at(path.clone()).unwrap();
        let root = store.save_group(None, None, "Root", "#123456").unwrap();
        let root_path = store.group_path(&root).unwrap();
        let child = store
            .save_group(None, Some(&root_path), "Child", "#ABCDEF")
            .unwrap();
        let child_path = store.group_path(&child).unwrap();
        let other = store.save_group(None, None, "Other", "#123456").unwrap();
        let other_path = store.group_path(&other).unwrap();
        let same_name_other = store
            .save_group(None, Some(&other_path), "Child", "#123456")
            .unwrap();
        assert!(
            store
                .save_group(None, Some(&root_path), "Child", "#123456")
                .is_err()
        );
        let root_row = root_path.last().unwrap().clone();
        assert!(
            store
                .save_group(Some(&root_row), Some(&child_path), "Root", "#123456")
                .is_err()
        );
        let a = store
            .insert_in_group(profile("A"), Some(&child_path))
            .unwrap();
        let a_record = store.get_by_id(&a).unwrap().clone();
        store.set_favorite(&a_record, false, true).unwrap();
        store.mark_connected(&a_record).unwrap();
        let old = store.group_delete_plan(&root).unwrap();
        store
            .save_group(None, Some(&root_path), "New", "#123456")
            .unwrap();
        let before = fs::read(&path).unwrap();
        assert!(store.delete_group(&old).is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
        let plan = store.group_delete_plan(&root).unwrap();
        assert_eq!(plan.groups.len(), 3);
        assert_eq!(plan.members.len(), 1);
        store.delete_group(&plan).unwrap();
        assert!(store.get_by_id(&a) == Some(&a_record));
        let org = store.organization(&a);
        assert!(org.group.is_none());
        assert!(org.favorite);
        assert!(org.recent.is_some());
        assert!(
            store
                .groups()
                .iter()
                .any(|group| group.id == same_name_other)
        );
        assert!(!store.groups().iter().any(|group| group.id == root));
        assert_eq!(store.projections().0.len(), 1);
        assert_eq!(store.projections().1.len(), 1);
        let reopened = ProfileStore::at(path).unwrap();
        assert!(reopened.get_by_id(&a) == Some(&a_record));
        assert_eq!(reopened.organization(&a), org);
    }

    #[test]
    fn group_rename_move_assignment_and_favorites_require_exact_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut store = ProfileStore::at(path.clone()).unwrap();
        let a = store.save_group(None, None, "A", "#123456").unwrap();
        let b = store.save_group(None, None, "B", "#123456").unwrap();
        let old_a = store.group_path(&a).unwrap();
        let target_b = store.group_path(&b).unwrap();
        let id = store.insert_with_id(profile("Saved")).unwrap();
        let record = store.get_by_id(&id).unwrap().clone();
        let renamed = store
            .save_group(
                Some(old_a.last().unwrap()),
                Some(&target_b),
                "A2",
                "#ffffff",
            )
            .unwrap();
        assert_eq!(a, renamed);
        assert!(store.assign_group(&record, None, Some(&old_a)).is_err());
        let new_a = store.group_path(&a).unwrap();
        store.assign_group(&record, None, Some(&new_a)).unwrap();
        assert!(store.assign_group(&record, None, Some(&target_b)).is_err());
        store.assign_group(&record, Some(&a), None).unwrap();
        store.set_favorite(&record, false, true).unwrap();
        assert!(store.set_favorite(&record, false, true).is_err());
        assert!(store.verify_records(std::slice::from_ref(&record)).is_ok());
        let mut other = ProfileStore::at(path.clone()).unwrap();
        other.save_group(None, None, "Other", "#123456").unwrap();
        let before = fs::read(&path).unwrap();
        assert_eq!(
            store.set_favorite(&record, true, false).unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        assert_eq!(fs::read(&path).unwrap(), before);
        assert!(store.organization(&id).favorite);
    }

    #[test]
    fn recent_projection_is_monotonic_bounded_and_profile_remove_clears_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut store = ProfileStore::at(path.clone()).unwrap();
        let mut ids = Vec::new();
        for index in 0..7 {
            let id = store
                .insert_with_id(profile(&format!("Profile{index}")))
                .unwrap();
            let row = store.get_by_id(&id).unwrap().clone();
            store.mark_connected(&row).unwrap();
            ids.push(id);
        }
        assert_eq!(store.projections().1.len(), RECENT_LIMIT);
        assert_eq!(store.projections().1[0].id, ids[6]);
        let first = store.get_by_id(&ids[0]).unwrap().clone();
        store.set_favorite(&first, false, true).unwrap();
        store.mark_connected(&first).unwrap();
        assert_eq!(store.projections().1[0].id, ids[0]);
        assert_eq!(store.projections().0[0].id, ids[0]);
        store.remove(&first).unwrap();
        assert_eq!(store.organization(&ids[0]), Organization::default());
        assert!(store.projections().0.is_empty());
        assert!(store.projections().1.iter().all(|row| row.id != ids[0]));
        let reopened = ProfileStore::at(path).unwrap();
        assert_eq!(reopened.projections().1.len(), RECENT_LIMIT);
    }

    #[test]
    fn duplicate_new_id_preserves_group_but_not_favorite_recent_or_saved_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut store = ProfileStore::at(path.clone()).unwrap();
        let group = store.save_group(None, None, "Root", "#123456").unwrap();
        let parent = store.group_path(&group).unwrap();
        let source = store.insert_in_group(profile("A"), Some(&parent)).unwrap();
        let snapshot = store.get_by_id(&source).unwrap().clone();
        store.set_favorite(&snapshot, false, true).unwrap();
        store.mark_connected(&snapshot).unwrap();
        let mut edited = snapshot.profile.clone();
        edited.label = "A copy".into();
        let id = store
            .duplicate_in_group(&snapshot, Some(&parent), edited.clone())
            .unwrap();
        assert_ne!(id, source);
        assert!(store.get_by_id(&source) == Some(&snapshot));
        assert_eq!(
            store.organization(&id),
            Organization {
                group: Some(group.clone()),
                ..Default::default()
            }
        );
        assert!(
            store.organization(&source).favorite && store.organization(&source).recent.is_some()
        );
        store.assign_group(&snapshot, Some(&group), None).unwrap();
        let before = fs::read(&path).unwrap();
        edited.label = "old group".into();
        assert!(
            store
                .duplicate_in_group(&snapshot, Some(&parent), edited.clone())
                .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), before);
        store.remove(&snapshot).unwrap();
        store.insert(profile("A")).unwrap();
        let before = fs::read(&path).unwrap();
        assert!(store.duplicate_in_group(&snapshot, None, edited).is_err());
        assert_eq!(fs::read(path).unwrap(), before);
    }

    #[test]
    fn recent_limits_match_tauri_and_resize_projection_without_forgetting_successes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut store = ProfileStore::at(path.clone()).unwrap();
        for i in 0..12 {
            let id = store
                .insert_with_id(profile(&format!("Session{i}")))
                .unwrap();
            let saved = store.get_by_id(&id).unwrap().clone();
            store.mark_connected(&saved).unwrap();
        }
        assert_eq!(store.recent_limit(), RECENT_LIMIT);
        assert_eq!(store.projections().1.len(), 5);
        store.set_recent_limit(5, 10).unwrap();
        assert_eq!(store.projections().1.len(), 10);
        let before = fs::read(&path).unwrap();
        assert!(store.set_recent_limit(5, 50).is_err());
        assert!(store.set_recent_limit(10, 7).is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
        store.set_recent_limit(10, 5).unwrap();
        assert_eq!(store.projections().1.len(), 5);
        store.set_recent_limit(5, 50).unwrap();
        assert_eq!(ProfileStore::at(path).unwrap().projections().1.len(), 12);
    }

    #[test]
    fn malformed_organizer_rejects_duplicate_metadata_orphan_cycle_and_unknown_field() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut store = ProfileStore::at(path.clone()).unwrap();
        let group = store.save_group(None, None, "A", "#123456").unwrap();
        let group_path = store.group_path(&group).unwrap();
        let id = store
            .insert_in_group(profile("P"), Some(&group_path))
            .unwrap();
        let record = store.get_by_id(&id).unwrap().clone();
        store.set_favorite(&record, false, true).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let mut dup = value.clone();
        let first = dup["organizer"]["metadata"][0].clone();
        dup["organizer"]["metadata"]
            .as_array_mut()
            .unwrap()
            .push(first);
        let mut cycle = value.clone();
        cycle["organizer"]["groups"][0]["parent"] = cycle["organizer"]["groups"][0]["id"].clone();
        let mut orphan = value.clone();
        orphan["organizer"]["groups"] = serde_json::json!([]);
        let mut unknown = value.clone();
        unknown["organizer"]["metadata"][0]["secret"] = "forbidden".into();
        for bad in [dup, cycle, orphan, unknown] {
            let bytes = serde_json::to_vec(&bad).unwrap();
            fs::write(&path, &bytes).unwrap();
            assert!(ProfileStore::at(path.clone()).is_err());
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
    }

    #[test]
    fn migrates_each_legacy_version_once_with_stable_ids_and_no_material_read() {
        for (version, theme, password) in [
            (VERSION, None, false),
            (THEME_VERSION, Some(PreviewTheme::Dark), false),
            (AUTH_VERSION, Some(PreviewTheme::Light), true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("profiles.json");
            let mut p = profile("A");
            if password {
                p.auth = ProfileAuth::Password;
                p.identity = None;
            } else {
                // An absent private-key file is allowed in saved metadata.
                p.identity = Some(dir.path().join("not-present"));
            }
            fs::write(
                &path,
                serde_json::to_vec(&LegacyDocument {
                    version,
                    profiles: vec![p.clone()],
                    theme,
                })
                .unwrap(),
            )
            .unwrap();
            let opened = ProfileStore::at(path.clone()).unwrap();
            let row = opened.get_record("A").unwrap().clone();
            assert!(row.profile == p);
            assert!(opened.theme() == theme);
            let bytes = fs::read(&path).unwrap();
            let reopened = ProfileStore::at(path.clone()).unwrap();
            assert!(reopened.get_by_id(&row.id) == Some(&row));
            assert_eq!(fs::read(&path).unwrap(), bytes);
            assert!(serde_json::from_slice::<LegacyDocument>(&bytes).is_err());
        }
    }

    #[test]
    fn rename_and_delete_recreate_keep_exact_snapshot_not_label_binding() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut store = ProfileStore::at(path.clone()).unwrap();
        let original = store.insert_with_id(profile("A")).unwrap();
        store.insert(profile("B")).unwrap();
        let before = store.get_by_id(&original).unwrap().clone();
        let open_target = before.profile.target().unwrap();
        let mut edit = before.profile.clone();
        edit.label = "Renamed".into();
        store.save(&before, edit.clone()).unwrap();
        let renamed = store.get_by_id(&original).unwrap().clone();
        assert_eq!(renamed.profile.label, "Renamed");
        assert!(store.remove(&before).is_err());
        assert!(store.save(&before, before.profile.clone()).is_err());
        assert_eq!(open_target.user, before.profile.user);
        let mut conflicting = edit.clone();
        conflicting.label = "B".into();
        assert_eq!(
            store.save(&renamed, conflicting).unwrap_err().kind(),
            ErrorKind::AlreadyExists
        );
        let expected = [renamed.clone(), store.get_record("B").unwrap().clone()];
        store.remove(&renamed).unwrap();
        let new = store.insert_with_id(edit).unwrap();
        assert_ne!(original, new);
        assert!(store.get_by_id(&original).is_none());
        assert!(split_targets(&expected, |id| store.get_by_id(id)).is_err());
        let reopened = ProfileStore::at(path).unwrap();
        assert!(reopened.get_by_id(&new).is_some());
    }

    #[test]
    fn restored_counter_does_not_reuse_new_record_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut store = ProfileStore::at(path.clone()).unwrap();
        store.insert(profile("A")).unwrap();
        let backup = fs::read(&path).unwrap();
        let first = store.insert_with_id(profile("B")).unwrap();
        fs::write(&path, backup).unwrap();
        let mut restored = ProfileStore::at(path.clone()).unwrap();
        let second = restored.insert_with_id(profile("B")).unwrap();
        // Namespace and sequence match, independent record nonce differs.
        assert_eq!(first.0[..49], second.0[..49]);
        assert_ne!(first, second);
        assert!(restored.get_by_id(&first).is_none());
    }

    #[test]
    fn legacy_at_size_limit_is_preserved_if_v4_cannot_fit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut p = profile("A");
        p.initial_dir = Some("/".into());
        let mut doc = LegacyDocument {
            version: VERSION,
            profiles: vec![p],
            theme: None,
        };
        let base = serde_json::to_vec(&doc).unwrap().len();
        doc.profiles[0].initial_dir = Some(format!("/{}", "x".repeat(MAX_BYTES - base)));
        let bytes = serde_json::to_vec(&doc).unwrap();
        assert_eq!(bytes.len(), MAX_BYTES);
        fs::write(&path, &bytes).unwrap();
        assert!(ProfileStore::at(path.clone()).is_err());
        assert_eq!(fs::read(path).unwrap(), bytes);
    }

    #[cfg(unix)]
    #[test]
    fn writer_guard_unlocks_even_with_inherited_file_description() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let guard = writer_lock(&path).unwrap();
        // Simulate a concurrently forked child retaining the same open file
        // description until exec; the lock must remain while the guard lives.
        let inherited = guard.0.try_clone().unwrap();
        assert_eq!(
            writer_lock(&path).err().unwrap().kind(),
            ErrorKind::WouldBlock
        );
        drop(guard);
        let next = writer_lock(&path).unwrap();
        drop(inherited);
        assert_eq!(
            writer_lock(&path).err().unwrap().kind(),
            ErrorKind::WouldBlock
        );
        drop(next);
        assert!(writer_lock(&path).is_ok());
    }

    #[test]
    fn migration_lock_contention_retains_original_legacy_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let bytes = serde_json::to_vec(&LegacyDocument {
            version: VERSION,
            profiles: vec![profile("A")],
            theme: None,
        })
        .unwrap();
        fs::write(&path, &bytes).unwrap();
        let lock = writer_lock(&path).unwrap();
        assert!(ProfileStore::at(path.clone()).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        drop(lock);
        let migrated = ProfileStore::at(path.clone()).unwrap();
        assert!(migrated.get_record("A").is_some());
        assert_ne!(fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn malformed_v4_ids_and_unknown_fields_never_rewrite_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut store = ProfileStore::at(path.clone()).unwrap();
        store.insert(profile("A")).unwrap();
        store.insert(profile("B")).unwrap();
        let original: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let mut duplicate = original.clone();
        duplicate["profiles"][1]["id"] = duplicate["profiles"][0]["id"].clone();
        let mut duplicate_sequence = original.clone();
        let first = original["profiles"][0]["id"].as_str().unwrap();
        let second = original["profiles"][1]["id"].as_str().unwrap();
        duplicate_sequence["profiles"][1]["id"] =
            format!("{}-{}", &first[..49], &second[50..]).into();
        let mut foreign = original.clone();
        foreign["catalog_id"] = "00000000000000000000000000000000".into();
        let mut counter = original.clone();
        counter["next_id"] = 1.into();
        let mut extra = original.clone();
        extra["profiles"][0]["secret"] = "forbidden".into();
        let mut duplicate_label = original.clone();
        duplicate_label["profiles"][1]["profile"]["label"] = "A".into();
        let mut malformed = original;
        malformed["profiles"][1]["id"] = "invalid".into();
        for bad in [
            duplicate,
            duplicate_sequence,
            foreign,
            counter,
            extra,
            duplicate_label,
            malformed,
        ] {
            let bytes = serde_json::to_vec(&bad).unwrap();
            fs::write(&path, &bytes).unwrap();
            assert!(ProfileStore::at(path.clone()).is_err());
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
    }

    #[test]
    fn launch_recheck_reads_one_disk_snapshot_and_rejects_deleted_recreated_identity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut first = ProfileStore::at(path.clone()).unwrap();
        first.insert(profile("A")).unwrap();
        first.insert(profile("B")).unwrap();
        let wanted = first.get_record("A").unwrap().clone();
        let mut other = ProfileStore::at(path).unwrap();
        let old_b = other.get_record("B").unwrap().clone();
        let mut new_b = old_b.profile.clone();
        new_b.label = "B2".into();
        other.save(&old_b, new_b).unwrap();
        assert!(first.verify_records(std::slice::from_ref(&wanted)).is_ok());
        other.remove(&wanted).unwrap();
        other.insert(wanted.profile.clone()).unwrap();
        assert!(first.verify_records(std::slice::from_ref(&wanted)).is_err());
    }

    #[test]
    fn removed_persisted_empty_catalog_is_not_recreated_by_stale_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut store = ProfileStore::at(path.clone()).unwrap();
        store.insert(profile("A")).unwrap();
        store
            .remove(&store.get_record("A").unwrap().clone())
            .unwrap();
        fs::remove_file(&path).unwrap();
        assert_eq!(
            store.insert(profile("B")).unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        assert!(!path.exists());
    }

    #[test]
    fn existing_key_profile_migrates_and_password_mode_contains_no_secret() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let key = profile("existing");
        let old = serde_json::to_vec(&serde_json::json!({
            "version": VERSION,
            "profiles": [key]
        }))
        .unwrap();
        fs::write(&path, old).unwrap();

        let mut store = ProfileStore::at(path.clone()).unwrap();
        assert!(matches!(
            store.get("existing").unwrap().target().unwrap().auth,
            TargetAuth::PrivateKey(_)
        ));
        let mut password_profile = profile("password");
        password_profile.auth = ProfileAuth::Password;
        assert!(password_profile.validate().is_err()); // password plus key disallowed
        password_profile.identity = None;
        store.insert(password_profile).unwrap();

        let mut wire: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(wire["version"], ID_VERSION);
        assert_eq!(wire["profiles"][0]["profile"]["label"], "existing");
        assert!(wire["profiles"][0]["profile"].get("auth").is_none());
        let password_row = wire["profiles"][1]["profile"].as_object().unwrap();
        assert_eq!(password_row["auth"], "password");
        assert!(!password_row.contains_key("identity") && !password_row.contains_key("password"));
        let recovered = ProfileStore::at(path.clone()).unwrap();
        assert!(matches!(
            recovered.get("password").unwrap().target().unwrap().auth,
            TargetAuth::Password
        ));

        wire["version"] = VERSION.into();
        fs::write(&path, serde_json::to_vec(&wire).unwrap()).unwrap();
        assert!(ProfileStore::at(path.clone()).is_err());
        wire["version"] = ID_VERSION.into();
        wire["profiles"][1]["profile"]["password"] = serde_json::Value::String("invented".into());
        fs::write(&path, serde_json::to_vec(&wire).unwrap()).unwrap();
        assert!(ProfileStore::at(path).is_err());
    }

    #[test]
    fn round_trip_search_edit_and_delete_preserve_open_targets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preview").join("profiles.json");
        let mut store = ProfileStore::at(path.clone()).unwrap();
        assert!(!path.exists());
        let mut saved = profile("研发");
        let key = dir.path().join("测试密钥");
        fs::write(&key, "key-content-marker").unwrap();
        saved.identity = Some(key);
        saved.initial_dir = Some("/mnt/localhome/工作 目录".into());
        store.insert(saved.clone()).unwrap();
        assert_eq!(
            store.insert(saved.clone()).unwrap_err().kind(),
            ErrorKind::AlreadyExists
        );
        let mut other = profile("Lab");
        other.address = "[::1]:22".into();
        store.insert(other).unwrap();
        assert!(
            !fs::read_to_string(&path)
                .unwrap()
                .contains("key-content-marker")
        );

        let mut store = ProfileStore::at(path.clone()).unwrap();
        assert!(store.get("研发") == Some(&saved));
        assert_eq!(store.search("  ").len(), 2);
        assert_eq!(store.search("laB")[0].address, "[::1]:22");
        assert_eq!(store.search("tester@DEV")[0].label, "研发");
        assert_eq!(store.search("发").len(), 1);
        assert!(store.search("测试密钥").is_empty());

        let open_target = store.get("研发").unwrap().target().unwrap();
        saved.user = "edited".into();
        let expected = store.get_record("研发").unwrap().clone();
        store.save(&expected, saved.clone()).unwrap();
        assert_eq!(open_target.user, "Tester");
        assert_eq!(open_target.host_key, Fingerprint::Sha256([7; 32]));
        let lab = store.get_record("Lab").unwrap().clone();
        store.remove(&lab).unwrap();
        let restored = ProfileStore::at(path).unwrap();
        assert!(restored.get("研发") == Some(&saved));
        assert!(restored.get("Lab").is_none());
    }

    #[test]
    fn validates_literal_endpoint_identity_and_pin_before_save_or_launch() {
        for host in [
            "[::1]:1",
            "127.0.0.1:22",
            "host:65535",
            "vpn.example.invalid.:2022",
        ] {
            let mut p = profile("A");
            p.address = host.into();
            assert!(p.target().is_ok());
        }
        for host in [
            "host",
            "host:0",
            "host:+22",
            "host:65536",
            "a..b:22",
            "ssh://me:pw@host:22",
            "host:22 ",
            "999.0.0.1:22",
            "::1:22",
            "[host]:22",
        ] {
            let mut p = profile("A");
            p.address = host.into();
            assert!(p.target().is_err());
        }
        let p = profile("A");
        for bad in [
            profile(" "),
            profile("A\nB"),
            Profile {
                user: "alice:password".into(),
                ..p.clone()
            },
            Profile {
                identity: Some(PathBuf::from("relative")),
                ..p.clone()
            },
            Profile {
                host_key: Fingerprint::Sha512([9; 64]).to_string(),
                ..p.clone()
            },
            Profile {
                host_key: "SHA256:bad".into(),
                ..p.clone()
            },
            Profile {
                initial_dir: Some(r"/windows\path".into()),
                ..p.clone()
            },
            Profile {
                initial_dir: Some("/lossy-\u{fffd}".into()),
                ..p.clone()
            },
            Profile {
                initial_dir: Some("~".into()),
                ..p.clone()
            },
            Profile {
                initial_dir: Some("/mnt/x\n".into()),
                ..p.clone()
            },
        ] {
            assert!(bad.validate().is_err());
            assert!(bad.target().is_err());
        }
        #[cfg(windows)]
        for key in [r"\\server\share\key", r"C:\key:stream", r"\\.\disk\key"] {
            assert!(!valid_identity(Path::new(key)));
        }
    }

    #[test]
    fn concurrent_writer_and_validation_failure_do_not_clobber_disk_or_memory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut a = ProfileStore::at(path.clone()).unwrap();
        let mut stale = ProfileStore::at(path.clone()).unwrap();
        a.insert(profile("A")).unwrap();
        let before = fs::read(&path).unwrap();
        assert_eq!(
            stale.insert(profile("B")).unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        assert!(stale.search("").is_empty());
        assert!(a.insert(profile("")).is_err());
        assert!(a.get("A").is_some());
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn failed_replacement_never_discards_existing_file_or_cached_target() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut store = ProfileStore::at(path.clone()).unwrap();
        let mut edited = profile("existing");
        store.insert(edited.clone()).unwrap();
        let before = fs::read(&path).unwrap();
        edited.initial_dir = Some(format!("/{}", "x".repeat(MAX_BYTES)));
        assert_eq!(
            store
                .save(&store.get_record("existing").unwrap().clone(), edited)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );
        assert!(store.get("existing").unwrap().initial_dir.is_none());
        assert_eq!(fs::read(path).unwrap(), before);
    }

    #[test]
    fn rejects_unknown_secrets_duplicates_and_unreadable_documents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut store = ProfileStore::at(path.clone()).unwrap();
        let p = profile("A");
        let mut injected = serde_json::to_value(&p).unwrap();
        injected["password"] = "marker".into();
        for data in [
            serde_json::json!({"version": 1, "profiles": [injected]}),
            serde_json::json!({"version": 1, "profiles": [&p, &p]}),
            serde_json::json!({"version": 1, "profiles": [profile("")]}),
            serde_json::json!({"version": 2, "profiles": []}),
            serde_json::Value::Null,
        ] {
            let bytes = serde_json::to_vec(&data).unwrap();
            fs::write(&path, &bytes).unwrap();
            assert!(ProfileStore::at(path.clone()).is_err());
            assert_eq!(
                store.insert(p.clone()).unwrap_err().kind(),
                ErrorKind::InvalidData
            );
            assert!(store.get("A").is_none());
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
    }
}

#[cfg(test)]
mod split_tests {
    use super::*;

    fn profile(label: &str, port: u16, dir: &str) -> SavedProfile {
        let p = Profile {
            label: label.into(),
            address: format!("127.0.0.1:{port}"),
            user: "fixture".into(),
            auth: ProfileAuth::Password,
            identity: None,
            host_key: Fingerprint::Sha256([7; 32]).to_string(),
            proxy: None,
            jump_profile_id: None,
            vault_password_ref: None,
            advanced: None,
            initial_dir: Some(dir.into()),
        };
        let mut catalog = Catalog::empty();
        let id = catalog.add(p).unwrap();
        catalog
            .profiles
            .into_iter()
            .find(|row| row.id == id)
            .unwrap()
    }

    #[test]
    fn split_plan_keeps_each_files_start_with_its_target() {
        let current = [profile("one", 2221, "/a"), profile("two", 2222, "/b")];
        let lookup = |id: &ProfileId| current.iter().find(|p| &p.id == id);
        let expected = [current[1].clone(), current[0].clone()];
        let [(a, da), (b, db)] = split_targets(&expected, lookup).unwrap();
        assert_eq!(
            (a.address.as_str(), da.as_deref()),
            ("127.0.0.1:2222", Some("/b"))
        );
        assert_eq!(
            (b.address.as_str(), db.as_deref()),
            ("127.0.0.1:2221", Some("/a"))
        );
    }

    #[test]
    fn split_plan_refuses_changed_deleted_invalid_or_duplicate_profile() {
        let expected = [profile("one", 2221, "/a"), profile("two", 2222, "/b")];
        let mut current = expected.clone();
        current[1].profile.initial_dir = Some("/changed".into());
        assert!(split_targets(&expected, |id| current.iter().find(|p| &p.id == id)).is_err());
        assert!(split_targets(&expected, |id| expected.first().filter(|p| &p.id == id)).is_err());
        current[1].profile.host_key = "bad pin".into();
        assert!(split_targets(&current, |id| current.iter().find(|p| &p.id == id)).is_err());
        assert!(
            split_targets(&[expected[0].clone(), expected[0].clone()], |id| {
                expected.iter().find(|p| &p.id == id)
            })
            .is_err()
        );
    }
    #[test]
    fn quad_plan_is_atomic_and_preserves_each_target_directory() {
        let a = profile("a", 2221, "/a");
        let b = profile("b", 2222, "/b");
        let c = profile("c", 2223, "/c");
        let d = profile("d", 2224, "/d");
        let wanted = [d, b, a, c];
        let plan = quad_targets(&wanted, |id| wanted.iter().find(|p| &p.id == id)).unwrap();
        for (out, expected) in plan.iter().zip(&wanted) {
            assert_eq!(out.0.address, expected.profile.address);
            assert_eq!(out.1, expected.profile.initial_dir);
        }
        assert!(quad_targets(&wanted, |id| wanted[..3].iter().find(|p| &p.id == id)).is_err());
        let mut changed = wanted.clone();
        changed[3].profile.initial_dir = Some("/different".into());
        assert!(quad_targets(&wanted, |id| changed.iter().find(|p| &p.id == id)).is_err());
        let duplicated = [
            wanted[0].clone(),
            wanted[1].clone(),
            wanted[2].clone(),
            wanted[0].clone(),
        ];
        assert!(quad_targets(&duplicated, |id| wanted.iter().find(|p| &p.id == id)).is_err());
    }
}

#[cfg(test)]
mod saved_jump_tests {
    use super::*;
    use crate::Connection;
    use crate::profiles::forward_rules::ForwardRuleSpec;
    use crate::profiles::workspace_snapshot::StoredPane;
    use crate::proxy::{ProxyAuthMode, ProxyKind, ProxyRoute};
    use std::fs;

    fn key(label: &str, port: u16) -> Profile {
        Profile {
            label: label.into(),
            address: format!("127.0.0.1:{port}"),
            user: "fixture".into(),
            auth: ProfileAuth::PrivateKey,
            identity: Some(std::env::temp_dir().join("synthetic-never-read")),
            host_key: Fingerprint::Sha256([7; 32]).to_string(),
            proxy: None,
            jump_profile_id: None,
            vault_password_ref: None,
            advanced: None,
            initial_dir: None,
        }
    }
    fn fixture() -> (tempfile::TempDir, ProfileStore, SavedProfile, SavedProfile) {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = ProfileStore::at(tmp.path().join("profiles.json")).unwrap();
        let p = store.insert_with_id(key("parent", 2221)).unwrap();
        let t = store.insert_with_id(key("target", 2222)).unwrap();
        let parent = store.get_by_id(&p).unwrap().clone();
        let target = store.get_by_id(&t).unwrap().clone();
        (tmp, store, parent, target)
    }
    fn attach(
        store: &mut ProfileStore,
        parent: &SavedProfile,
        target: &SavedProfile,
    ) -> SavedProfile {
        let mut p = target.profile.clone();
        p.jump_profile_id = Some(Box::new(parent.id.clone()));
        store.save(target, p).unwrap();
        store.get_by_id(&target.id).unwrap().clone()
    }
    fn proxy() -> Box<ProxyRoute> {
        Box::new(ProxyRoute {
            kind: ProxyKind::Socks5,
            address: "127.0.0.1:1080".into(),
            auth_mode: ProxyAuthMode::NoAuth,
        })
    }
    #[test]
    fn saved_jump_metadata_roundtrip_without_legacy_direct_changes_and_admits_exact_pair() {
        let (tmp, mut store, parent, target) = fixture();
        let direct_json = serde_json::to_value(&target.profile).unwrap();
        assert!(direct_json.get("jump_profile_id").is_none());
        let prior_binding = workspace_snapshot::binding(&target).unwrap();
        let wire: serde_json::Value =
            serde_json::from_slice(&fs::read(tmp.path().join("profiles.json")).unwrap()).unwrap();
        assert!(wire.get("jump_route_revision").is_none());
        let mut legacy = direct_json.clone();
        legacy.as_object_mut().unwrap().remove("jump_profile_id");
        assert!(serde_json::from_value::<Profile>(legacy).unwrap() == target.profile);
        let routed = attach(&mut store, &parent, &target);
        let reopened = ProfileStore::at(tmp.path().join("profiles.json")).unwrap();
        assert!(reopened.get_by_id(&routed.id) == Some(&routed));
        assert!(reopened.get_by_id(&parent.id) == Some(&parent));
        let wire: serde_json::Value =
            serde_json::from_slice(&fs::read(tmp.path().join("profiles.json")).unwrap()).unwrap();
        assert_eq!(wire["jump_route_revision"], 1);
        assert!(
            wire["profiles"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["profile"]["jump_profile_id"] == parent.id.as_str())
        );
        assert!(routed.profile.target().is_err());
        assert!(workspace_snapshot::binding(&routed).is_err());
        assert!(reopened.review_saved_key_jump(&target).is_err());
        let reviewed = reopened.review_saved_key_jump(&routed).unwrap();
        assert!(reviewed.parent() == &parent && reviewed.target() == &routed);
        let (addr_p, addr_t) = reopened
            .with_verified_key_jump(reviewed, |p, t| Ok((p.address, t.address)))
            .unwrap();
        assert_eq!(addr_p, parent.profile.address);
        assert_eq!(addr_t, target.profile.address);
        // After explicit detachment direct row binding retains its legacy value.
        store.save(&routed, target.profile.clone()).unwrap();
        let detached = store.get_by_id(&target.id).unwrap();
        assert_eq!(
            workspace_snapshot::binding(detached).unwrap(),
            prior_binding
        );
        assert!(store.doc.jump_route_revision.is_some());
    }
    #[test]
    fn invalid_edges_and_parent_mutations_are_atomic() {
        let (tmp, mut store, parent, target) = fixture();
        let path = tmp.path().join("profiles.json");
        let before = fs::read(&path).unwrap();
        let mut bad = target.profile.clone();
        bad.jump_profile_id = Some(Box::new(target.id.clone()));
        assert!(store.save(&target, bad).is_err());
        let mut bad = target.profile.clone();
        bad.jump_profile_id = Some(Box::new(parent.id.clone()));
        bad.auth = ProfileAuth::Password;
        bad.identity = None;
        assert!(store.save(&target, bad).is_err());
        let mut bad = target.profile.clone();
        bad.jump_profile_id = Some(Box::new(parent.id.clone()));
        bad.proxy = Some(proxy());
        assert!(store.save(&target, bad).is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
        let target = attach(&mut store, &parent, &target);
        let before = fs::read(&path).unwrap();
        let mut unsupported = parent.profile.clone();
        unsupported.proxy = Some(proxy());
        assert!(store.save(&parent, unsupported).is_err());
        let mut unsupported = parent.profile.clone();
        unsupported.auth = ProfileAuth::Password;
        unsupported.identity = None;
        assert!(store.save(&parent, unsupported).is_err());
        let mut cycle = parent.profile.clone();
        cycle.jump_profile_id = Some(Box::new(target.id.clone()));
        assert!(store.save(&parent, cycle).is_err());
        let mut nested = key("third", 2223);
        nested.jump_profile_id = Some(Box::new(target.id.clone()));
        assert!(store.insert(nested).is_err());
        let mut same_endpoint = target.profile.clone();
        same_endpoint.address = parent.profile.address.clone();
        assert!(store.save(&target, same_endpoint).is_err());
        assert!(store.remove(&parent).is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
        assert!(store.get_by_id(&parent.id) == Some(&parent));
        // Detach explicitly then remove. A recreated parent label has a distinct ID.
        let mut direct = target.profile.clone();
        direct.jump_profile_id = None;
        store.save(&target, direct).unwrap();
        store.remove(&parent).unwrap();
        let new_id = store.insert_with_id(parent.profile.clone()).unwrap();
        assert_ne!(new_id, parent.id);
        let current = store.get_by_id(&target.id).unwrap().clone();
        let before = fs::read(&path).unwrap();
        assert!(store.save(&current, target.profile.clone()).is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
    }
    #[test]
    fn review_rejects_target_parent_unrelated_edits_aba_and_other_store() {
        let (tmp, mut store, parent, target) = fixture();
        let target = attach(&mut store, &parent, &target);
        let reviewed = store.review_saved_key_jump(&target).unwrap();
        let mut other = ProfileStore::at(tmp.path().join("profiles.json")).unwrap();
        let mut p = parent.profile.clone();
        p.user = "changed".into();
        other.save(&parent, p).unwrap();
        assert!(
            store
                .with_verified_key_jump::<()>(reviewed, |_, _| panic!("stale route admitted"))
                .is_err()
        );
        assert!(store.review_saved_key_jump(&target).is_ok()); // fresh parent visible in a fresh review
        let changed = other.get_by_id(&parent.id).unwrap().clone();
        let reviewed = other.review_saved_key_jump(&target).unwrap();
        other.save(&changed, parent.profile.clone()).unwrap();
        let restored = other.get_by_id(&parent.id).unwrap().clone();
        other.save(&restored, changed.profile.clone()).unwrap();
        assert!(
            other
                .with_verified_key_jump::<()>(reviewed, |_, _| panic!("ABA admitted"))
                .is_err()
        );
        let reviewed = other.review_saved_key_jump(&target).unwrap();
        let mut t = target.profile.clone();
        t.host_key = Fingerprint::Sha256([8; 32]).to_string();
        other.save(&target, t).unwrap();
        assert!(
            other
                .with_verified_key_jump::<()>(reviewed, |_, _| panic!("target edit admitted"))
                .is_err()
        );
        let current = other.get_by_id(&target.id).unwrap().clone();
        let reviewed = other.review_saved_key_jump(&current).unwrap();
        other.insert(key("unrelated", 3333)).unwrap();
        assert!(
            other
                .with_verified_key_jump::<()>(reviewed, |_, _| panic!("catalog edited"))
                .is_err()
        );
        let reviewed = other.review_saved_key_jump(&current).unwrap();
        let elsewhere = ProfileStore::at(tmp.path().join("elsewhere.json")).unwrap();
        assert!(
            elsewhere
                .with_verified_key_jump::<()>(reviewed, |_, _| panic!("other store admitted"))
                .is_err()
        );
    }
    #[test]
    fn unsupported_existing_owners_and_stale_binding_fail_closed() {
        use terminal_runtime::Viewport;
        let (_tmp, mut store, parent, target) = fixture();
        let pane = StoredPane::from_saved(&target, 0, None).unwrap();
        let spec = ForwardRuleSpec::Dynamic {
            listen: "127.0.0.1:1080".parse().unwrap(),
        };
        let (rule_doc, _) = store
            .save_forward_rule(None, None, "fixture", &target, &spec)
            .unwrap();
        let rule = &rule_doc.rules()[0];
        let routed = attach(&mut store, &parent, &target);
        assert!(routed.profile.target().is_err());
        assert!(TemporaryOrigin::new(routed.profile.clone()).is_err());
        assert!(
            split_targets(&[parent.clone(), routed.clone()], |id| store.get_by_id(id)).is_err()
        );
        assert!(
            Connection::start_key_jump(&store, &parent, &routed, Viewport::new(80, 24)).is_err()
        );
        assert!(StoredPane::from_saved(&routed, 0, None).is_err());
        assert!(!pane.matches_saved_target(&routed).unwrap());
        assert!(store.resolve_forward_rule(rule).is_err());
        assert!(
            store
                .save_forward_rule(Some(&rule_doc), None, "other", &routed, &spec)
                .is_err()
        );
        let group = store.save_group(None, None, "fixture", "#112233").unwrap();
        let path = store.group_path(&group).unwrap();
        store.assign_group(&routed, None, Some(&path)).unwrap();
        let plan = store.group_connect_plan(&group, false).unwrap();
        assert!(
            plan.selected(
                std::slice::from_ref(&routed.id),
                &std::collections::BTreeSet::new()
            )
            .is_err()
        );
    }

    #[test]
    fn legacy_schema_refuses_jump_field_even_null_without_rewrite() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("profiles.json");
        let mut p = serde_json::to_value(key("legacy", 2221)).unwrap();
        p["jump_profile_id"] = serde_json::Value::Null;
        let bytes =
            serde_json::to_vec(&serde_json::json!({"version": 3, "profiles": [p]})).unwrap();
        fs::write(&file, &bytes).unwrap();
        assert!(ProfileStore::at(file.clone()).is_err());
        assert_eq!(fs::read(&file).unwrap(), bytes);
        // Legacy v4 carried stable IDs but not a jump relationship.
        let (_tmp, store, _, target) = fixture();
        let mut row = serde_json::to_value(target).unwrap();
        row["profile"]["jump_profile_id"] = serde_json::Value::Null;
        let bytes = serde_json::to_vec(
            &serde_json::json!({"version":4,"catalog_id":store.doc.catalog_id,
            "next_id":store.doc.next_id,"profiles":[row]}),
        )
        .unwrap();
        fs::write(&file, &bytes).unwrap();
        assert!(ProfileStore::at(file.clone()).is_err());
        assert_eq!(fs::read(&file).unwrap(), bytes);
    }
}
