//! Native language and shortcut metadata, separate from transport/profile
//! schemas and GPUI. Reads never create/repair; explicit exact CAS saves.
pub mod shortcuts;
use super::{lower_hex, ordinary_path, writer_lock};
use serde::{Deserialize, Serialize};
use shortcuts::Overrides;
use std::{
    io::{self, Error, ErrorKind, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

const FILE: &str = "ui-preferences.json";
const SCHEMA: &str = "nexaterm-native-ui-preferences";
const VERSION: u32 = 1;
const MAX_BYTES: u64 = 16 * 1024;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum LocalePreference {
    #[default]
    #[serde(rename = "system")]
    System,
    #[serde(rename = "en")]
    English,
    #[serde(rename = "zh-CN")]
    SimplifiedChinese,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Locale {
    English,
    SimplifiedChinese,
}
impl Locale {
    pub const fn tag(self) -> &'static str {
        match self {
            Self::English => "en",
            Self::SimplifiedChinese => "zh-CN",
        }
    }
}
fn normalize(tag: &str) -> Locale {
    // Tauri has only English and Simplified Chinese. All Chinese language
    // variants map to zh-CN; unsupported or invalid preferred tags map to en.
    if tag.len() > 128 || !tag.is_ascii() || tag.chars().any(char::is_control) {
        return Locale::English;
    }
    let primary = tag.trim().split(['-', '_', '.', '@']).next().unwrap_or("");
    if primary.eq_ignore_ascii_case("zh") {
        Locale::SimplifiedChinese
    } else {
        Locale::English
    }
}
impl LocalePreference {
    /// Caller supplies the first actual system preference, not user content.
    pub fn resolve(self, preferred: Option<&str>) -> Locale {
        match self {
            Self::English => Locale::English,
            Self::SimplifiedChinese => Locale::SimplifiedChinese,
            Self::System => preferred.map_or(Locale::English, normalize),
        }
    }
}
/// Linux effective message preference. Keep environment acquisition in the
/// desktop; pure tests avoid mutating global environment. C/POSIX explicitly
/// disables translated messages; first LANGUAGE after that wins.
pub fn linux_preferred_language<'a>(
    language: Option<&'a str>,
    lc_all: Option<&'a str>,
    lc_messages: Option<&'a str>,
    lang: Option<&'a str>,
) -> Option<&'a str> {
    let effective = [lc_all, lc_messages, lang]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|s| !s.is_empty());
    if matches!(effective, Some("C" | "POSIX")) {
        return effective;
    }
    language
        .into_iter()
        .flat_map(|list| list.split(':'))
        .map(str::trim)
        .find(|s| !s.is_empty())
        .or(effective)
}
/// Bounded, persisted global transfer dispatch limit. The default preserves
/// older documents and the existing queue's three-slot policy.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
pub struct TransferConcurrency(u8);
impl TransferConcurrency {
    pub const MIN: u8 = 1;
    pub const MAX: u8 = 10;
    pub const fn get(self) -> u8 {
        self.0
    }
    pub const fn is_default(&self) -> bool {
        self.0 == 3
    }
}
impl Default for TransferConcurrency {
    fn default() -> Self {
        Self(3)
    }
}
impl TryFrom<u8> for TransferConcurrency {
    type Error = &'static str;
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        if (Self::MIN..=Self::MAX).contains(&value) {
            Ok(Self(value))
        } else {
            Err("transfer concurrency must be between 1 and 10")
        }
    }
}
impl From<TransferConcurrency> for u8 {
    fn from(value: TransferConcurrency) -> Self {
        value.0
    }
}
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiPreferences {
    pub locale: LocalePreference,
    pub shortcuts: Overrides,
    #[serde(default, skip_serializing_if = "TransferConcurrency::is_default")]
    pub transfer_concurrency: TransferConcurrency,
}
impl UiPreferences {
    fn validate(&self) -> io::Result<()> {
        self.shortcuts.validate().map_err(|_| invalid())
    }
}
fn invalid() -> Error {
    Error::new(ErrorKind::InvalidInput, "invalid native UI preferences")
}
fn bad() -> Error {
    Error::new(
        ErrorKind::InvalidData,
        "invalid or unsupported native UI preferences; original retained",
    )
}
fn stale() -> Error {
    Error::new(
        ErrorKind::WouldBlock,
        "native UI preferences changed; reload and review",
    )
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    schema: String,
    version: u32,
    revision: String,
    settings: UiPreferences,
}
impl Document {
    fn new(settings: UiPreferences) -> Self {
        Self {
            schema: SCHEMA.into(),
            version: VERSION,
            revision: format!("{:032x}", rand::random::<u128>()),
            settings,
        }
    }
    fn validate(&self) -> io::Result<()> {
        if self.schema != SCHEMA
            || self.version != VERSION
            || !lower_hex(&self.revision, 32)
            || self.settings.validate().is_err()
        {
            return Err(bad());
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
    let document: Document = serde_json::from_slice(&bytes).map_err(|_| bad())?;
    document.validate()?;
    Ok(Some(document))
}
pub struct UiPreferencesStore {
    path: PathBuf,
    doc: Option<Document>,
}
impl UiPreferencesStore {
    pub fn open() -> io::Result<Self> {
        let dir = dirs::data_local_dir()
            .ok_or_else(|| Error::other("native data directory unavailable"))?;
        Self::at(dir.join("NexaTermNativePreview").join(FILE))
    }
    pub fn at(path: PathBuf) -> io::Result<Self> {
        if !path.is_absolute()
            || path.file_name().and_then(|n| n.to_str()) != Some(FILE)
            || path
                .components()
                .any(|c| c == std::path::Component::ParentDir)
            || path
                .to_str()
                .is_none_or(|s| s.chars().any(char::is_control))
        {
            return Err(invalid());
        }
        #[cfg(windows)]
        {
            use std::path::{Component, Prefix};
            if !matches!(path.components().next(),Some(Component::Prefix(p)) if matches!(p.kind(),Prefix::Disk(_)|Prefix::VerbatimDisk(_)))||
              path.components().any(|c|matches!(c,Component::Normal(part) if part.to_str().is_none_or(|p|p.contains(':')))){return Err(invalid());}
        }
        let doc = read(&path)?;
        Ok(Self { path, doc })
    }
    pub fn settings(&self) -> UiPreferences {
        self.doc
            .as_ref()
            .map_or_else(UiPreferences::default, |d| d.settings.clone())
    }
    pub fn revision(&self) -> Option<&str> {
        self.doc.as_ref().map(|d| d.revision.as_str())
    }
    pub fn reload(&mut self) -> io::Result<()> {
        *self = Self::at(self.path.clone())?;
        Ok(())
    }
    fn verify(&self) -> io::Result<()> {
        if read(&self.path)? == self.doc {
            Ok(())
        } else {
            Err(stale())
        }
    }
    /// Exact cooperating catalog CAS. A first creator cannot be overwritten;
    /// externally replaced or removed source is never silently repaired.
    pub fn save(&mut self, settings: UiPreferences) -> io::Result<()> {
        settings.validate()?;
        let next = Document::new(settings);
        let bytes = serde_json::to_vec_pretty(&next).map_err(|_| bad())?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(invalid());
        }
        let _lock = writer_lock(&self.path)?;
        self.verify()?;
        if self
            .doc
            .as_ref()
            .is_some_and(|doc| doc.settings == next.settings)
        {
            return Ok(());
        }
        let dir = self.path.parent().ok_or_else(invalid)?;
        let mut temp = NamedTempFile::new_in(dir)?;
        temp.write_all(&bytes)?;
        temp.as_file().sync_all()?;
        ordinary_path(dir, true)?;
        ordinary_path(&self.path, false)?;
        self.verify()?;
        if self.doc.is_some() {
            temp.persist(&self.path)
        } else {
            temp.persist_noclobber(&self.path)
        }
        .map_err(|e| e.error)?;
        #[cfg(unix)]
        std::fs::File::open(dir)
            .and_then(|f| f.sync_all())
            .map_err(|_| {
                Error::other(
                    "preferences may have been saved, directory durability unknown; reload",
                )
            })?;
        self.doc = Some(next);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shortcuts::{ActionId, Chord};
    fn path(dir: &tempfile::TempDir) -> PathBuf {
        dir.path().canonicalize().unwrap().join(FILE)
    }
    #[test]
    fn first_effective_system_locale_and_explicit_choices() {
        for zh in ["zh", "zh_CN.UTF-8", "ZH-hans", "zh-Hant-TW", "zh-HK"] {
            assert_eq!(
                LocalePreference::System.resolve(Some(zh)),
                Locale::SimplifiedChinese
            );
        }
        for other in ["C", "POSIX", "en-US", "ja-JP", "zhgarbage", "", "zh\n"] {
            assert_eq!(
                LocalePreference::System.resolve(Some(other)),
                Locale::English
            );
        }
        assert_eq!(
            LocalePreference::English.resolve(Some("zh-CN")),
            Locale::English
        );
        assert_eq!(
            LocalePreference::SimplifiedChinese.resolve(None).tag(),
            "zh-CN"
        );
        assert_eq!(
            linux_preferred_language(Some("zh:en"), Some("C"), Some("zh"), Some("zh")),
            Some("C")
        );
        assert_eq!(
            linux_preferred_language(Some("ja:zh"), None, Some("en"), None),
            Some("ja")
        );
        assert_eq!(
            linux_preferred_language(None, Some(""), Some("zh_CN.UTF-8"), Some("en")),
            Some("zh_CN.UTF-8")
        );
        assert_eq!(linux_preferred_language(None, None, None, None), None);
    }
    #[test]
    fn no_read_write_first_creator_cas_and_edit_revert() {
        let tmp = tempfile::tempdir().unwrap();
        let path = path(&tmp);
        let mut a = UiPreferencesStore::at(path.clone()).unwrap();
        let mut b = UiPreferencesStore::at(path.clone()).unwrap();
        assert_eq!(a.settings(), UiPreferences::default());
        assert_eq!(a.revision(), None);
        assert!(!path.exists());
        let mut settings = a.settings();
        settings.locale = LocalePreference::English;
        settings
            .shortcuts
            .edit(
                ActionId::QuickOpen,
                Some(Chord::parse("Ctrl+Shift+Q").unwrap()),
                &[ActionId::QuickOpen],
            )
            .unwrap();
        a.save(settings.clone()).unwrap();
        let first = a.revision().unwrap().to_owned();
        assert_eq!(
            b.save(UiPreferences::default()).unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        b.reload().unwrap();
        assert_eq!(b.settings(), settings);
        a.save(settings.clone()).unwrap();
        assert_eq!(a.revision(), Some(first.as_str()));
        let mut changed = settings.clone();
        changed.locale = LocalePreference::SimplifiedChinese;
        a.save(changed).unwrap();
        a.save(settings.clone()).unwrap();
        assert_ne!(a.revision(), Some(first.as_str()));
        assert_eq!(
            b.save(settings.clone()).unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        assert_eq!(
            UiPreferencesStore::at(path.clone()).unwrap().settings(),
            settings
        );
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            a.save(UiPreferences::default()).unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        assert!(!path.exists());
    }
    #[test]
    fn transfer_concurrency_legacy_default_exact_cas_and_invalid_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let path = path(&tmp);
        let legacy = br#"{"schema":"nexaterm-native-ui-preferences","version":1,"revision":"0123456789abcdef0123456789abcdef","settings":{"locale":"en","shortcuts":{}}}"#;
        std::fs::write(&path, legacy).unwrap();
        let mut a = UiPreferencesStore::at(path.clone()).unwrap();
        let mut b = UiPreferencesStore::at(path.clone()).unwrap();
        assert_eq!(a.settings().transfer_concurrency.get(), 3);
        assert_eq!(std::fs::read(&path).unwrap(), legacy);
        let mut settings = a.settings();
        settings.transfer_concurrency = TransferConcurrency::try_from(10).unwrap();
        a.save(settings.clone()).unwrap();
        assert_eq!(
            UiPreferencesStore::at(path.clone()).unwrap().settings(),
            settings
        );
        let saved = std::fs::read(&path).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&saved).unwrap()["settings"]["transfer_concurrency"],
            10
        );
        assert_eq!(
            b.save(b.settings()).unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        b.reload().unwrap();
        let mut reset = b.settings();
        reset.transfer_concurrency = TransferConcurrency::default();
        b.save(reset).unwrap();
        assert!(!serde_json::from_slice::<serde_json::Value>(&std::fs::read(&path).unwrap()).unwrap()["settings"].as_object().unwrap().contains_key("transfer_concurrency"));
        assert_eq!(
            UiPreferencesStore::at(path.clone())
                .unwrap()
                .settings()
                .locale,
            LocalePreference::English
        );
        for invalid_value in ["0", "11", "-1", "3.5", r#""3""#, "null"] {
            let mut invalid = serde_json::from_slice::<serde_json::Value>(legacy).unwrap();
            invalid["settings"]["transfer_concurrency"] =
                serde_json::from_str(invalid_value).unwrap();
            let bytes = serde_json::to_vec(&invalid).unwrap();
            std::fs::write(&path, &bytes).unwrap();
            assert!(UiPreferencesStore::at(path.clone()).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
    }
    #[test]
    fn malformed_unknown_oversize_never_repaired() {
        let tmp = tempfile::tempdir().unwrap();
        let path = path(&tmp);
        for bytes in [
            b"broken".to_vec(),
            br#"{"schema":"nexaterm-native-ui-preferences","version":2,"revision":"0123456789abcdef0123456789abcdef","settings":{"locale":"en","shortcuts":{}}}"#.to_vec(),
            br#"{"schema":"nexaterm-native-ui-preferences","version":1,"revision":"0123456789abcdef0123456789abcdef","settings":{"locale":"en","locale":"zh-CN","shortcuts":{}}}"#.to_vec(),
            br#"{"schema":"nexaterm-native-ui-preferences","version":1,"revision":"0123456789abcdef0123456789abcdef","settings":{"locale":"en","shortcuts":{"connection.quickOpen":null,"connection.quickOpen":"Ctrl+Shift+Q"}}}"#.to_vec(),
            vec![b' ';MAX_BYTES as usize+1],
        ]{
            std::fs::write(&path,&bytes).unwrap();
            assert!(UiPreferencesStore::at(path.clone()).is_err());
            assert_eq!(std::fs::read(&path).unwrap(),bytes);
        }
    }
    #[cfg(unix)]
    #[test]
    fn symlink_and_fifo_are_refused_without_touching_target() {
        use std::os::unix::fs::{FileTypeExt, symlink};
        let tmp = tempfile::tempdir().unwrap();
        let path = path(&tmp);
        let other = path.with_file_name("target.json");
        std::fs::write(&other, b"untouched").unwrap();
        symlink(&other, &path).unwrap();
        assert!(UiPreferencesStore::at(path.clone()).is_err());
        assert_eq!(std::fs::read(other).unwrap(), b"untouched");
        std::fs::remove_file(&path).unwrap();
        // Use the POSIX utility rather than Apple-unavailable rustix::mknodat.
        // Test-only absolute executable, no shell or user-controlled arguments.
        let status = std::process::Command::new("/usr/bin/mkfifo")
            .args(["-m", "600"])
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success());
        assert!(path.symlink_metadata().unwrap().file_type().is_fifo());
        assert!(UiPreferencesStore::at(path).is_err());
    }
}
