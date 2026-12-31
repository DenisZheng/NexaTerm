//! Local-only forward rule catalog. No credentials or automatic starts.
//! Same ordinary-path and cooperating-writer CAS pattern as workspace snapshots.
use super::{
    DiskDocument, ProfileId, ProfileStore, SavedProfile, lower_hex, ordinary_path, read_profiles,
    workspace_snapshot::{binding, valid_id},
    writer_lock,
};
use crate::local_forward::{DynamicForwardSpec, LocalForwardSpec, RemoteForwardSpec};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs::File,
    io::{self, Read, Write},
    path::PathBuf,
};
use tempfile::NamedTempFile;

const VERSION: u32 = 1;
const MAX_BYTES: usize = 256 * 1024;
const MAX_RULES: usize = 128;

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "本地转发规则文件或字段无效，保留原文件。",
    )
}
fn stale() -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        "转发规则或连接已变化，请重新读取并审核。",
    )
}
fn valid_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 128
        && label.trim() == label
        && !label.contains(char::is_control)
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ForwardRuleSpec {
    Local {
        listen: std::net::SocketAddr,
        remote_host: String,
        remote_port: u16,
    },
    Dynamic {
        listen: std::net::SocketAddr,
    },
    Remote {
        listen: std::net::SocketAddr,
        destination: std::net::SocketAddr,
    },
}
impl ForwardRuleSpec {
    pub fn listen(&self) -> std::net::SocketAddr {
        match self {
            Self::Local { listen, .. } | Self::Dynamic { listen } | Self::Remote { listen, .. } => {
                *listen
            }
        }
    }
    pub fn validate(&self) -> io::Result<()> {
        match self {
            Self::Local {
                listen,
                remote_host,
                remote_port,
            } => LocalForwardSpec {
                listen: *listen,
                remote_host: remote_host.clone(),
                remote_port: *remote_port,
            }
            .validate(),
            Self::Dynamic { listen } => DynamicForwardSpec { listen: *listen }.validate(),
            Self::Remote {
                listen,
                destination,
            } => RemoteForwardSpec {
                listen: *listen,
                destination: *destination,
            }
            .validate(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredRule {
    id: String,
    label: String,
    profile_id: ProfileId,
    binding: String,
    spec: ForwardRuleSpec,
}
impl StoredRule {
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn label(&self) -> &str {
        &self.label
    }
    pub fn spec(&self) -> io::Result<ForwardRuleSpec> {
        self.spec.validate()?;
        Ok(self.spec.clone())
    }
    fn validate(&self) -> io::Result<()> {
        if !lower_hex(&self.id, 32)
            || !valid_label(&self.label)
            || !valid_id(&self.profile_id)
            || !lower_hex(&self.binding, 64)
        {
            return Err(invalid());
        }
        self.spec().map(|_| ())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForwardRuleDocument {
    version: u32,
    revision: String,
    rules: Vec<StoredRule>,
}
impl ForwardRuleDocument {
    pub fn rules(&self) -> &[StoredRule] {
        &self.rules
    }
    fn validate(&self) -> io::Result<()> {
        if self.version != VERSION || !lower_hex(&self.revision, 32) || self.rules.len() > MAX_RULES
        {
            return Err(invalid());
        }
        let mut ids = BTreeSet::new();
        for r in &self.rules {
            r.validate()?;
            if !ids.insert(&r.id) {
                return Err(invalid());
            }
        }
        Ok(())
    }
}

pub struct ForwardRuleStore {
    path: PathBuf,
}
impl ForwardRuleStore {
    pub fn at(path: PathBuf) -> io::Result<Self> {
        if !path.is_absolute() || path.file_name().is_none() {
            return Err(invalid());
        }
        ordinary_path(path.parent().ok_or_else(invalid)?, true)?;
        ordinary_path(&path, false)?;
        Ok(Self { path })
    }
    pub fn load(&self) -> io::Result<Option<ForwardRuleDocument>> {
        ordinary_path(self.path.parent().ok_or_else(invalid)?, true)?;
        ordinary_path(&self.path, false)?;
        let file = match File::open(&self.path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let mut bytes = Vec::new();
        file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > MAX_BYTES {
            return Err(invalid());
        }
        let doc: ForwardRuleDocument = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        doc.validate()?;
        Ok(Some(doc))
    }
    pub fn verify_loaded(&self, expected: Option<&ForwardRuleDocument>) -> io::Result<()> {
        if self.load()?.as_ref() != expected {
            Err(stale())
        } else {
            Ok(())
        }
    }
    fn put(
        &self,
        expected: Option<&ForwardRuleDocument>,
        replace: Option<&str>,
        label: &str,
        profile: &SavedProfile,
        spec: &ForwardRuleSpec,
    ) -> io::Result<(ForwardRuleDocument, String)> {
        if !valid_label(label) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "规则名称为 1–128 字节，不含首尾空白或控制字符。",
            ));
        }
        spec.validate()?;
        let _lock = writer_lock(&self.path)?;
        let current = self.load()?;
        if current.as_ref() != expected {
            return Err(stale());
        }
        let mut rules = current
            .as_ref()
            .map(|d| d.rules.clone())
            .unwrap_or_default();
        let id = if let Some(id) = replace {
            if !rules.iter().any(|r| r.id == id) {
                return Err(stale());
            }
            id.to_owned()
        } else {
            if rules.len() >= MAX_RULES {
                return Err(invalid());
            }
            loop {
                let id = format!("{:032x}", rand::random::<u128>());
                if !rules.iter().any(|r| r.id == id) {
                    break id;
                }
            }
        };
        let row = StoredRule {
            id: id.clone(),
            label: label.into(),
            profile_id: profile.id.clone(),
            binding: binding(profile)?,
            spec: spec.clone(),
        };
        row.validate()?;
        if let Some(i) = rules.iter().position(|r| r.id == id) {
            rules[i] = row;
        } else {
            rules.push(row);
        }
        Ok((self.persist(current.as_ref(), rules)?, id))
    }
    pub fn remove(
        &self,
        expected: &ForwardRuleDocument,
        id: &str,
    ) -> io::Result<ForwardRuleDocument> {
        let _lock = writer_lock(&self.path)?;
        let current = self.load()?;
        if current.as_ref() != Some(expected) {
            return Err(stale());
        }
        let mut rules = expected.rules.clone();
        let i = rules.iter().position(|r| r.id == id).ok_or_else(stale)?;
        rules.remove(i);
        self.persist(current.as_ref(), rules)
    }
    fn persist(
        &self,
        old: Option<&ForwardRuleDocument>,
        rules: Vec<StoredRule>,
    ) -> io::Result<ForwardRuleDocument> {
        let revision = loop {
            let r = format!("{:032x}", rand::random::<u128>());
            if old.is_none_or(|old| old.revision != r) {
                break r;
            }
        };
        let doc = ForwardRuleDocument {
            version: VERSION,
            revision,
            rules,
        };
        doc.validate()?;
        let bytes = serde_json::to_vec_pretty(&doc).map_err(|_| invalid())?;
        if bytes.len() > MAX_BYTES {
            return Err(invalid());
        }
        let dir = self.path.parent().ok_or_else(invalid)?;
        let mut tmp = NamedTempFile::new_in(dir)?;
        tmp.write_all(&bytes)?;
        tmp.as_file().sync_all()?;
        ordinary_path(dir, true)?;
        ordinary_path(&self.path, false)?;
        tmp.persist(&self.path).map_err(|e| e.error)?;
        #[cfg(unix)]
        File::open(dir).and_then(|f| f.sync_all()).map_err(|_| {
            io::Error::other("转发规则可能已保存，但无法确认目录持久化；请重新读取。")
        })?;
        Ok(doc)
    }
}

impl ProfileStore {
    pub fn forward_rule_store(&self) -> io::Result<ForwardRuleStore> {
        ForwardRuleStore::at(self.path.with_file_name("forward-rules.json"))
    }
    pub fn save_forward_rule(
        &self,
        expected: Option<&ForwardRuleDocument>,
        replace: Option<&str>,
        label: &str,
        profile: &SavedProfile,
        spec: &ForwardRuleSpec,
    ) -> io::Result<(ForwardRuleDocument, String)> {
        self.verify_records(std::slice::from_ref(profile))?;
        self.forward_rule_store()?
            .put(expected, replace, label, profile, spec)
    }
    /// Always resolve against one fresh catalog. Renaming retains identity;
    /// target, pin, auth/key path or other bound changes require a new rule.
    pub fn resolve_forward_rule(&self, rule: &StoredRule) -> io::Result<SavedProfile> {
        rule.validate()?;
        ordinary_path(self.path.parent().ok_or_else(invalid)?, true)?;
        ordinary_path(&self.path, false)?;
        let DiskDocument::Current(current) = read_profiles(&self.path)? else {
            return Err(stale());
        };
        let row = current
            .profiles
            .into_iter()
            .find(|p| p.id == rule.profile_id)
            .ok_or_else(stale)?;
        if binding(&row)? != rule.binding {
            return Err(stale());
        }
        Ok(row)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Fingerprint,
        profiles::{Profile, ProfileAuth},
    };
    fn create(p: &mut ProfileStore) -> SavedProfile {
        let id = p
            .insert_with_id(Profile {
                label: "A".into(),
                address: "fixture.invalid:22".into(),
                user: "tester".into(),
                auth: ProfileAuth::Password,
                identity: None,
                host_key: Fingerprint::Sha256([7; 32]).to_string(),
                proxy: None,
                jump_profile_id: None,
                vault_password_ref: None,
                advanced: None,
                initial_dir: None,
            })
            .unwrap();
        p.get_by_id(&id).unwrap().clone()
    }
    fn spec() -> ForwardRuleSpec {
        ForwardRuleSpec::Local {
            listen: "127.0.0.1:8080".parse().unwrap(),
            remote_host: "127.0.0.1".into(),
            remote_port: 80,
        }
    }
    #[test]
    fn rules_cas_rename_target_change_and_clear_no_rebinding() {
        let tmp = tempfile::tempdir().unwrap();
        let mut p = ProfileStore::at(tmp.path().join("profiles.json")).unwrap();
        let a = create(&mut p);
        let store = p.forward_rule_store().unwrap();
        let (first, id) = p
            .save_forward_rule(None, None, "rule", &a, &spec())
            .unwrap();
        assert_eq!(store.load().unwrap(), Some(first.clone()));
        assert!(
            p.save_forward_rule(None, None, "other", &a, &spec())
                .is_err()
        );
        let rule = first.rules()[0].clone();
        assert_eq!(p.resolve_forward_rule(&rule).unwrap().id, a.id);
        let mut renamed = a.profile.clone();
        renamed.label = "renamed".into();
        p.save(&a, renamed).unwrap();
        let renamed = p.resolve_forward_rule(&rule).unwrap();
        let mut changed = renamed.profile.clone();
        changed.address = "new.invalid:22".into();
        p.save(&renamed, changed).unwrap();
        assert!(p.resolve_forward_rule(&rule).is_err());
        let current = p.get_by_id(&a.id).unwrap().clone();
        let (next, same) = p
            .save_forward_rule(Some(&first), Some(&id), "changed", &current, &spec())
            .unwrap();
        assert_eq!(same, id);
        assert_eq!(next.rules().len(), 1);
        assert!(store.remove(&first, &id).is_err());
        let deleted = store.remove(&next, &id).unwrap();
        assert!(deleted.rules().is_empty());
        assert!(
            p.save_forward_rule(None, None, "stale", &current, &spec())
                .is_err()
        );
        assert!(
            p.save_forward_rule(Some(&next), None, "stale", &current, &spec())
                .is_err()
        );
    }
    #[test]
    fn rule_store_rejects_unknown_invalid_and_no_secrets() {
        let tmp = tempfile::tempdir().unwrap();
        let mut p = ProfileStore::at(tmp.path().join("profiles.json")).unwrap();
        let a = create(&mut p);
        let mut bad = spec();
        if let ForwardRuleSpec::Local { listen, .. } = &mut bad {
            *listen = "0.0.0.0:8080".parse().unwrap();
        }
        assert!(p.save_forward_rule(None, None, "rule", &a, &bad).is_err());
        assert!(p.save_forward_rule(None, None, "\n", &a, &spec()).is_err());
        let (first, id) = p
            .save_forward_rule(None, None, "rule", &a, &spec())
            .unwrap();
        let path = tmp.path().join("forward-rules.json");
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(
            !saved.contains("password")
                && !saved.contains("fixture.invalid")
                && !saved.contains("tester")
        );
        let corrupt = saved.replace("\"version\": 1", "\"version\": 99");
        std::fs::write(&path, &corrupt).unwrap();
        assert!(p.forward_rule_store().unwrap().remove(&first, &id).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), corrupt);
    }
    #[test]
    fn dynamic_rule_roundtrip_and_variant_shape_reject() {
        let tmp = tempfile::tempdir().unwrap();
        let mut p = ProfileStore::at(tmp.path().join("profiles.json")).unwrap();
        let a = create(&mut p);
        let spec = ForwardRuleSpec::Dynamic {
            listen: "[::1]:1080".parse().unwrap(),
        };
        let (doc, id) = p
            .save_forward_rule(None, None, "SOCKS5", &a, &spec)
            .unwrap();
        assert_eq!(doc.rules()[0].spec().unwrap(), spec);
        let loaded = p.forward_rule_store().unwrap().load().unwrap().unwrap();
        assert_eq!(loaded, doc);
        assert_eq!(p.resolve_forward_rule(&loaded.rules()[0]).unwrap().id, a.id);
        let path = tmp.path().join("forward-rules.json");
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("remote_host") && !raw.contains("remote_port"));
        let tampered = raw.replace(
            "\"kind\": \"dynamic\"",
            "\"kind\": \"dynamic\", \"remote_port\": 80",
        );
        std::fs::write(&path, &tampered).unwrap();
        assert!(p.forward_rule_store().unwrap().remove(&doc, &id).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), tampered);
    }
    #[test]
    fn remote_rule_roundtrip_and_nonloopback_reject() {
        let tmp = tempfile::tempdir().unwrap();
        let mut p = ProfileStore::at(tmp.path().join("profiles.json")).unwrap();
        let a = create(&mut p);
        let spec = ForwardRuleSpec::Remote {
            listen: "[::1]:8080".parse().unwrap(),
            destination: "127.0.0.1:9000".parse().unwrap(),
        };
        let (doc, id) = p
            .save_forward_rule(None, None, "reverse", &a, &spec)
            .unwrap();
        let loaded = p.forward_rule_store().unwrap().load().unwrap().unwrap();
        assert_eq!(loaded, doc);
        assert_eq!(loaded.rules()[0].spec().unwrap(), spec);
        assert_eq!(p.resolve_forward_rule(&loaded.rules()[0]).unwrap().id, a.id);
        let path = tmp.path().join("forward-rules.json");
        let raw = std::fs::read_to_string(&path).unwrap();
        let changed = raw.replace("127.0.0.1:9000", "0.0.0.0:9000");
        assert_ne!(raw, changed);
        std::fs::write(&path, &changed).unwrap();
        assert!(p.forward_rule_store().unwrap().remove(&doc, &id).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), changed);
    }
}
