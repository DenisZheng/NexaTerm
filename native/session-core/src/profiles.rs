//! 原生预览的 SSH 配置。只保存认证方式或私钥路径，不保存认证材料。
use crate::{Fingerprint, Target, TargetAuth};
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
    /// 仅用于 SFTP 首次定位；None 由服务器解析 "."，不向交互终端发送命令。
    pub initial_dir: Option<String>,
}

fn invalid(message: &'static str) -> Error {
    Error::new(ErrorKind::InvalidInput, message)
}

fn valid_address(address: &str) -> bool {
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

    pub fn target(&self) -> io::Result<Target> {
        Ok(Target {
            host_key: self.checked_pin()?,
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
struct Document {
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

fn read_profiles(path: &Path) -> io::Result<Document> {
    let mut bytes = Vec::new();
    match File::open(path) {
        Ok(file) => file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Ok(Document {
                version: VERSION,
                profiles: Vec::new(),
                theme: None,
            });
        }
        Err(e) => return Err(e),
    };
    let bad_data = || Error::new(ErrorKind::InvalidData, "原生连接配置无效，请检查配置文件。");
    if bytes.len() > MAX_BYTES {
        return Err(bad_data());
    }
    let mut doc: Document = serde_json::from_slice(&bytes).map_err(|_| bad_data())?;
    if !matches!(
        (doc.version, doc.theme),
        (VERSION, None) | (THEME_VERSION, Some(_)) | (AUTH_VERSION, _)
    ) || doc
        .profiles
        .iter()
        .any(|p| p.validate().is_err() || (doc.version < AUTH_VERSION && !p.auth.is_private_key()))
    {
        return Err(bad_data());
    }
    doc.profiles.sort_by(|a, b| a.label.cmp(&b.label));
    if doc.profiles.windows(2).any(|p| p[0].label == p[1].label) {
        return Err(bad_data());
    }
    Ok(doc)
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

pub struct ProfileStore {
    path: PathBuf,
    profiles: Vec<Profile>,
    theme: Option<PreviewTheme>,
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
        let Document {
            profiles, theme, ..
        } = read_profiles(&path)?;
        Ok(Self {
            path,
            profiles,
            theme,
        })
    }

    pub fn theme(&self) -> Option<PreviewTheme> {
        self.theme
    }

    /// 在同一原子保存中合并连接和主题，不替换旧连接或主题。
    pub fn apply_migration(&mut self, migration: crate::migration::Migration) -> io::Result<()> {
        let mut next = self.profiles.clone();
        for profile in migration.profiles {
            if !profile.auth.is_private_key() {
                return Err(invalid("旧配置迁移只接受私钥路径模式。"));
            }
            profile.validate()?;
            match next.binary_search_by(|entry| entry.label.cmp(&profile.label)) {
                Ok(_) => {
                    return Err(Error::new(
                        ErrorKind::AlreadyExists,
                        "原生连接列表已变化，请重新预览。",
                    ));
                }
                Err(index) => next.insert(index, profile),
            }
        }
        let theme = self.theme.or(migration.theme);
        if next == self.profiles && theme == self.theme {
            return Ok(());
        }
        self.commit(next, theme)
    }

    pub fn get(&self, label: &str) -> Option<&Profile> {
        self.profiles
            .binary_search_by(|p| p.label.as_str().cmp(label))
            .ok()
            .map(|index| &self.profiles[index])
    }

    pub fn search(&self, query: &str) -> Vec<&Profile> {
        let query = query.trim().to_lowercase();
        self.profiles
            .iter()
            .filter(|p| {
                query.is_empty()
                    || p.label.to_lowercase().contains(&query)
                    || format!("{}@{}", p.user, p.address)
                        .to_lowercase()
                        .contains(&query)
            })
            .collect()
    }

    /// 新建时使用，避免意外覆盖同名配置。
    pub fn insert(&mut self, profile: Profile) -> io::Result<()> {
        if self.get(&profile.label).is_some() {
            return Err(Error::new(ErrorKind::AlreadyExists, "已有同名连接。"));
        }
        self.save(profile)
    }

    /// 显式保存同名配置时替换旧值。已打开的会话仍持有创建时的 Target。
    pub fn save(&mut self, profile: Profile) -> io::Result<()> {
        profile.validate()?;
        let mut next = self.profiles.clone();
        match next.binary_search_by(|p| p.label.cmp(&profile.label)) {
            Ok(index) => next[index] = profile,
            Err(index) => next.insert(index, profile),
        }
        self.commit(next, self.theme)
    }

    pub fn remove(&mut self, label: &str) -> io::Result<()> {
        let mut next = self.profiles.clone();
        let index = next
            .binary_search_by(|p| p.label.as_str().cmp(label))
            .map_err(|_| Error::new(ErrorKind::NotFound, "连接不存在。"))?;
        next.remove(index);
        self.commit(next, self.theme)
    }

    fn commit(&mut self, profiles: Vec<Profile>, theme: Option<PreviewTheme>) -> io::Result<()> {
        let dir = self.path.parent().expect("绝对文件路径包含父目录");
        ordinary_path(dir, true)?;
        ordinary_path(&self.path, false)?;
        let mut builder = DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.recursive(true).create(dir)?;

        // 锁独立文件，避免替换目标文件导致不同进程持有不同的锁。
        let mut lock_path = self.path.as_os_str().to_owned();
        lock_path.push(".lock");
        ordinary_path(dir, true)?;
        ordinary_path(Path::new(&lock_path), false)?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(lock_path)?;
        lock.try_lock()?;
        ordinary_path(&self.path, false)?;
        let current = read_profiles(&self.path)?;
        if current.profiles != self.profiles || current.theme != self.theme {
            return Err(Error::new(
                ErrorKind::WouldBlock,
                "连接配置已在其他窗口修改，请重启预览程序后再编辑。",
            ));
        }
        let doc = Document {
            version: if profiles.iter().any(|p| !p.auth.is_private_key()) {
                AUTH_VERSION
            } else if theme.is_some() {
                THEME_VERSION
            } else {
                VERSION
            },
            profiles,
            theme,
        };
        let bytes = serde_json::to_vec_pretty(&doc).map_err(|_| invalid("连接配置编码失败。"))?;
        if bytes.len() > MAX_BYTES {
            return Err(invalid("连接配置不能超过 4 MiB。"));
        }
        // 同目录写入后替换（Windows 使用 MoveFileExW），从不先删除原文件。
        let mut file = NamedTempFile::new_in(dir)?;
        file.write_all(&bytes)?;
        file.as_file().sync_all()?;
        file.persist(&self.path).map_err(|e| e.error)?;
        self.profiles = doc.profiles;
        self.theme = doc.theme;
        Ok(())
    }
}

pub type SplitTargets = [(Target, Option<String>); 2];

/// Resolve a dual-pane draft against the current store before opening either pane.
pub fn split_targets<'a>(
    expected: &[Profile],
    lookup: impl Fn(&str) -> Option<&'a Profile>,
) -> Result<SplitTargets, String> {
    resolve_split(expected, lookup, "请选择两份不同的连接配置。")
}

pub type QuadTargets = [(Target, Option<String>); 4];

pub fn quad_targets<'a>(
    expected: &[Profile],
    lookup: impl Fn(&str) -> Option<&'a Profile>,
) -> Result<QuadTargets, String> {
    resolve_split(expected, lookup, "请选择四份不同的连接配置。")
}

fn resolve_split<'a, const N: usize>(
    expected: &[Profile],
    lookup: impl Fn(&str) -> Option<&'a Profile>,
    count_error: &str,
) -> Result<[(Target, Option<String>); N], String> {
    if expected.len() != N
        || expected
            .iter()
            .enumerate()
            .any(|(i, p)| expected[..i].iter().any(|q| q.label == p.label))
    {
        return Err(count_error.to_owned());
    }
    let mut targets = Vec::with_capacity(N);
    for selected in expected {
        let current = lookup(&selected.label)
            .filter(|current| *current == selected)
            .ok_or_else(|| "连接配置已更改或移除，请重新选择。".to_owned())?;
        let target = current.target().map_err(|error| error.to_string())?;
        targets.push((target, current.initial_dir.clone()));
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
            initial_dir: None,
        }
    }

    #[test]
    fn existing_key_profile_keeps_old_file_shape_and_password_mode_contains_no_secret() {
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
        assert_eq!(wire["version"], AUTH_VERSION);
        assert_eq!(wire["profiles"][0]["label"], "existing");
        assert!(wire["profiles"][0].get("auth").is_none());
        let password_row = wire["profiles"][1].as_object().unwrap();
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
        wire["version"] = AUTH_VERSION.into();
        wire["profiles"][1]["password"] = serde_json::Value::String("invented".into());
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
        store.save(saved.clone()).unwrap();
        assert_eq!(open_target.user, "Tester");
        assert_eq!(open_target.host_key, Fingerprint::Sha256([7; 32]));
        store.remove("Lab").unwrap();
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
        a.save(profile("A")).unwrap();
        let before = fs::read(&path).unwrap();
        assert_eq!(
            stale.save(profile("B")).unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        assert!(stale.search("").is_empty());
        assert!(a.save(profile("")).is_err());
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
            store.save(edited).unwrap_err().kind(),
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
                store.save(p.clone()).unwrap_err().kind(),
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

    fn profile(label: &str, port: u16, dir: &str) -> Profile {
        Profile {
            label: label.into(),
            address: format!("127.0.0.1:{port}"),
            user: "fixture".into(),
            auth: ProfileAuth::Password,
            identity: None,
            host_key: Fingerprint::Sha256([7; 32]).to_string(),
            initial_dir: Some(dir.into()),
        }
    }

    #[test]
    fn split_plan_keeps_each_files_start_with_its_target() {
        let current = [profile("one", 2221, "/a"), profile("two", 2222, "/b")];
        let lookup = |label: &str| current.iter().find(|p| p.label == label);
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
        current[1].initial_dir = Some("/changed".into());
        assert!(
            split_targets(&expected, |label| current.iter().find(|p| p.label == label)).is_err()
        );
        assert!(
            split_targets(&expected, |label| expected
                .first()
                .filter(|p| p.label == label))
            .is_err()
        );
        current[1].host_key = "bad pin".into();
        assert!(
            split_targets(&current, |label| current.iter().find(|p| p.label == label)).is_err()
        );
        assert!(
            split_targets(&[expected[0].clone(), expected[0].clone()], |label| {
                expected.iter().find(|p| p.label == label)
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
        let plan = quad_targets(&wanted, |label| wanted.iter().find(|p| p.label == label)).unwrap();
        for (out, expected) in plan.iter().zip(&wanted) {
            assert_eq!(out.0.address, expected.address);
            assert_eq!(out.1, expected.initial_dir);
        }
        assert!(
            quad_targets(&wanted, |label| wanted[..3]
                .iter()
                .find(|p| p.label == label))
            .is_err()
        );
        let mut changed = wanted.clone();
        changed[3].initial_dir = Some("/different".into());
        assert!(quad_targets(&wanted, |label| changed.iter().find(|p| p.label == label)).is_err());
        let duplicated = [
            wanted[0].clone(),
            wanted[1].clone(),
            wanted[2].clone(),
            wanted[0].clone(),
        ];
        assert!(
            quad_targets(&duplicated, |label| wanted
                .iter()
                .find(|p| p.label == label))
            .is_err()
        );
    }
}
