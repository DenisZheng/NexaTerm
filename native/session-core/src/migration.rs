//! 将用户明确选中的旧版备份迁移 JSON 转为可审核的原生连接。
use crate::profiles::{MAX_BYTES, PreviewTheme, Profile, ProfileAuth, ProfileStore, ordinary_path};
use russh::keys::{HashAlg, ssh_key::PublicKey};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, ErrorKind, Read},
    path::{Path, PathBuf},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Export {
    format: String,
    version: u32,
    theme: Option<PreviewTheme>,
    skipped: usize,
    connections: Vec<LegacyConnection>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyConnection {
    label: String,
    host: String,
    port: u16,
    user: String,
    identity: PathBuf,
    key: LegacyKey,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyKey {
    algorithm: String,
    fingerprint: String,
    public_key: String,
}

/// 本次读取的不可变快照；确认时不重新读取导出文件。
pub struct Migration {
    pub(crate) profiles: Vec<Profile>,
    pub(crate) theme: Option<PreviewTheme>,
    skipped: usize,
}

impl Migration {
    pub fn from_file(path: &Path) -> io::Result<Self> {
        ordinary_path(path, false)?;
        let mut bytes = Vec::new();
        File::open(path)?
            .take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        Self::parse(&bytes)
    }

    fn parse(bytes: &[u8]) -> io::Result<Self> {
        let bad = || io::Error::new(ErrorKind::InvalidData, "迁移文件无效或版本不受支持。");
        if bytes.len() > MAX_BYTES {
            return Err(bad());
        }
        let export: Export = serde_json::from_slice(bytes).map_err(|_| bad())?;
        if export.format != "nexaterm-native-migration"
            || export.version != 1
            || export.skipped.saturating_add(export.connections.len()) > 10_000
        {
            return Err(bad());
        }
        let mut labels = BTreeMap::new();
        for item in &export.connections {
            *labels.entry(item.label.clone()).or_insert(0_usize) += 1;
        }
        let total = export.connections.len() + export.skipped;
        let mut profiles: Vec<_> = export
            .connections
            .into_iter()
            .filter(|item| labels[&item.label] == 1)
            .filter_map(LegacyConnection::into_profile)
            .collect();
        let mut pins = BTreeMap::new();
        for profile in &profiles {
            let pin = pins
                .entry(profile.address.to_ascii_lowercase())
                .or_insert_with(|| Some(profile.host_key.clone()));
            if pin.as_deref() != Some(profile.host_key.as_str()) {
                *pin = None;
            }
        }
        profiles.retain(|p| pins[&p.address.to_ascii_lowercase()].is_some());
        Ok(Self {
            skipped: total - profiles.len(),
            profiles,
            theme: export.theme,
        })
    }

    pub fn without_existing(mut self, store: &ProfileStore) -> Self {
        let before = self.profiles.len();
        let mut existing_pins = BTreeMap::new();
        for profile in store.search("") {
            let pin = existing_pins
                .entry(profile.address.to_ascii_lowercase())
                .or_insert(Some(profile.host_key.as_str()));
            if *pin != Some(profile.host_key.as_str()) {
                *pin = None;
            }
        }
        self.profiles.retain(|p| {
            store.get(&p.label).is_none()
                && existing_pins
                    .get(&p.address.to_ascii_lowercase())
                    .is_none_or(|pin| *pin == Some(p.host_key.as_str()))
        });
        self.skipped += before - self.profiles.len();
        if store.theme().is_some() {
            self.theme = None;
        }
        self
    }

    pub fn profiles(&self) -> &[Profile] {
        &self.profiles
    }

    pub fn skipped(&self) -> usize {
        self.skipped
    }

    pub fn theme(&self) -> Option<PreviewTheme> {
        self.theme
    }
}

impl LegacyConnection {
    fn into_profile(self) -> Option<Profile> {
        let pubkey = PublicKey::from_openssh(&self.key.public_key).ok()?;
        if pubkey.algorithm().as_str() != self.key.algorithm
            || pubkey.fingerprint(HashAlg::Sha256).to_string() != self.key.fingerprint
        {
            return None;
        }
        // 裸 IPv6 加方括号；不接受带 port/zone-id 的 host 别名。
        let address = if let Ok(ip) = self.host.parse::<std::net::Ipv6Addr>() {
            format!("[{ip}]:{}", self.port)
        } else {
            if self.host.contains(':') {
                return None;
            }
            format!("{}:{}", self.host.to_ascii_lowercase(), self.port)
        };
        let entry = Profile {
            label: self.label,
            address,
            user: self.user,
            auth: ProfileAuth::PrivateKey,
            identity: Some(self.identity),
            host_key: self.key.fingerprint,
            proxy: None,
            jump_profile_id: None,
            vault_password_ref: None,
            advanced: None,
            initial_dir: None,
        };
        entry.validate().ok()?;
        Some(entry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::fs;

    const KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAABAgMEBQYHCAkKCwwNDg8QERITFBUWFxgZGhscHR4f";

    fn entry(label: &str) -> Value {
        json!({
            "label": label, "host": "fd00::12", "port": 2222, "user": "test",
            "identity": std::env::temp_dir().join("fake-key"),
            "key": {
                "algorithm": "ssh-ed25519", "public_key": KEY,
                "fingerprint": PublicKey::from_openssh(KEY).unwrap().fingerprint(HashAlg::Sha256).to_string()
            }
        })
    }

    fn doc(rows: Vec<Value>) -> Value {
        json!({"format": "nexaterm-native-migration", "version": 1, "theme": "dark",
            "skipped": 2, "connections": rows})
    }

    fn parse(value: Value) -> io::Result<Migration> {
        Migration::parse(&serde_json::to_vec(&value).unwrap())
    }

    #[test]
    fn preview_pins_public_key_and_rejects_ambiguous_or_unsupported_rows() {
        let mut bad_hash = entry("bad-hash");
        bad_hash["key"]["fingerprint"] = json!("SHA256:fake");
        let mut bad_alg = entry("bad-alg");
        bad_alg["key"]["algorithm"] = json!("ssh-rsa");
        let mut relative = entry("relative");
        relative["identity"] = json!("secrets");
        let plan = parse(doc(vec![
            entry("ok"),
            entry("dup"),
            entry("dup"),
            bad_hash,
            bad_alg,
            relative,
        ]))
        .unwrap();
        assert_eq!(plan.profiles().len(), 1);
        assert_eq!(plan.skipped(), 7);
        assert_eq!(plan.profiles()[0].address, "[fd00::12]:2222");
        assert!(matches!(
            plan.profiles()[0].target().unwrap().auth,
            crate::TargetAuth::PrivateKey(_)
        ));
        assert!(matches!(plan.theme(), Some(PreviewTheme::Dark)));
    }

    #[test]
    fn conflicting_pins_for_the_same_imported_endpoint_are_withheld() {
        let mut changed = entry("two");
        let other =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIB8eHRwbGhkYFxYVFBMSERAPDg0MCwoJCAcGBQQDAgEA";
        changed["key"]["public_key"] = json!(other);
        changed["key"]["fingerprint"] = json!(
            PublicKey::from_openssh(other)
                .unwrap()
                .fingerprint(HashAlg::Sha256)
                .to_string()
        );
        changed["host"] = json!("FD00:0:0:0::12");
        let plan = parse(doc(vec![entry("one"), changed.clone()])).unwrap();
        assert_eq!(plan.profiles().len(), 0);
        assert_eq!(plan.skipped(), 4);
        let dir = tempfile::tempdir().unwrap();
        let mut store = ProfileStore::at(dir.path().join("profiles.json")).unwrap();
        store
            .apply_migration(parse(doc(vec![entry("one")])).unwrap())
            .unwrap();
        let plan = parse(doc(vec![changed])).unwrap().without_existing(&store);
        assert!(plan.profiles().is_empty());
    }

    #[test]
    fn rejects_unknown_fields_version_and_oversize() {
        let mut unknown = doc(vec![entry("one")]);
        unknown["connections"][0]["password"] = json!("synthetic");
        assert!(parse(unknown).is_err());
        let mut password_mode = doc(vec![entry("one")]);
        password_mode["connections"][0]["auth"] = json!("password");
        assert!(parse(password_mode).is_err());
        let mut wrong = doc(vec![]);
        wrong["version"] = json!(2);
        assert!(parse(wrong).is_err());
        assert!(Migration::parse(&vec![b' '; MAX_BYTES + 1]).is_err());
    }

    #[test]
    fn import_is_a_snapshot_preserves_existing_rows_and_reopens() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("backed-up.json");
        let legacy = dir.path().join("com.nexaterm.app");
        fs::create_dir(&legacy).unwrap();
        fs::write(legacy.join("mxterm.db"), b"old-db").unwrap();
        fs::write(legacy.join("secrets.enc"), b"vault-sentinel").unwrap();
        let destination = dir
            .path()
            .join("NexaTermNativePreview")
            .join("profiles.json");
        let mut store = ProfileStore::at(destination.clone()).unwrap();
        store
            .insert(parse(doc(vec![entry("保留")])).unwrap().profiles.remove(0))
            .unwrap();
        let input = doc(vec![entry("保留"), entry("新连接")]).to_string();
        fs::write(&source, &input).unwrap();
        let plan = Migration::from_file(&source)
            .unwrap()
            .without_existing(&store);
        assert_eq!(fs::read_to_string(&source).unwrap(), input);
        fs::write(&source, doc(vec![entry("未确认")]).to_string()).unwrap();
        store.apply_migration(plan).unwrap();

        let mut store = ProfileStore::at(destination.clone()).unwrap();
        assert!(store.get("保留").is_some());
        assert!(store.get("新连接").is_some());
        assert!(store.get("未确认").is_none());
        assert!(matches!(store.theme(), Some(PreviewTheme::Dark)));
        let before = fs::read(&destination).unwrap();
        let mut new_theme = doc(vec![entry("新连接")]);
        new_theme["theme"] = json!("light");
        let repeat = parse(new_theme).unwrap().without_existing(&store);
        store.apply_migration(repeat).unwrap();
        assert_eq!(fs::read(&destination).unwrap(), before);
        assert_eq!(fs::read(legacy.join("mxterm.db")).unwrap(), b"old-db");
        assert_eq!(
            fs::read(legacy.join("secrets.enc")).unwrap(),
            b"vault-sentinel"
        );
    }

    #[test]
    fn refuses_concurrent_destination_changes() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("profiles.json");
        let mut one = ProfileStore::at(destination.clone()).unwrap();
        let mut two = ProfileStore::at(destination.clone()).unwrap();
        let plan = parse(doc(vec![entry("one")]))
            .unwrap()
            .without_existing(&one);
        let competing = parse(doc(vec![entry("two")]))
            .unwrap()
            .without_existing(&two);
        two.apply_migration(competing).unwrap();
        assert_eq!(
            one.apply_migration(plan).unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        assert!(ProfileStore::at(destination).unwrap().get("two").is_some());
    }

    #[test]
    #[ignore = "requires Python with SQLite JSON support; run in the P4 Windows workflow"]
    fn legacy_sqlite_export_to_native_profile() {
        let target = tempfile::tempdir().unwrap();
        let output = target.path().join("generated.json");
        let tools = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tools");
        let python = std::env::var_os("NEXATERM_TEST_PYTHON").unwrap_or_else(|| "python3".into());
        let status = std::process::Command::new(python)
            .current_dir(tools)
            .args(["-B", "-c", r#"
import sqlite3
import sys
from contextlib import closing
from pathlib import Path
from test_export_legacy import ExportTest, export
target = Path(sys.argv[1])
fixture = ExportTest()
fixture.setUp()
try:
    with closing(sqlite3.connect(fixture.backup)) as db:
        db.execute("UPDATE credentials SET private_key_path=?", (str(target.parent / 'saved-test-key'),))
        db.execute("UPDATE connections SET inline_private_key_path=? WHERE id='inline'", (str(target.parent / 'inline-test-key'),))
        db.commit()
    target.write_bytes(export(fixture.backup, 'system'))
finally:
    fixture.doCleanups()
"#])
            .arg(&output)
            .status()
            .unwrap();
        assert!(status.success());
        let mut store = ProfileStore::at(target.path().join("profiles.json")).unwrap();
        let plan = Migration::from_file(&output)
            .unwrap()
            .without_existing(&store);
        assert_eq!(plan.profiles().len(), 2);
        assert_eq!(plan.skipped(), 12);
        store.apply_migration(plan).unwrap();
        assert!(matches!(store.theme(), Some(PreviewTheme::System)));
        let saved = store.get("saved").unwrap();
        assert_eq!(
            saved.identity.as_deref(),
            Some(target.path().join("saved-test-key").as_path())
        );
        assert_eq!(saved.address, "host.example:2222");
        assert!(!saved.identity.as_ref().unwrap().exists());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_redirected_preview_directory_or_lock() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old");
        fs::create_dir(&old).unwrap();
        let dest = dir.path().join("NexaTermNativePreview");
        symlink(&old, &dest).unwrap();
        assert!(ProfileStore::at(dest.join("profiles.json")).is_err());
        assert_eq!(fs::read_dir(&old).unwrap().count(), 0);
        fs::remove_file(&dest).unwrap();
        fs::create_dir(&dest).unwrap();
        symlink(old.join("mxterm.db"), dest.join("profiles.json.lock")).unwrap();
        let mut store = ProfileStore::at(dest.join("profiles.json")).unwrap();
        assert!(
            store
                .apply_migration(parse(doc(vec![entry("one")])).unwrap())
                .is_err()
        );
        assert_eq!(fs::read_dir(&old).unwrap().count(), 0);
    }
}
