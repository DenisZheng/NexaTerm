//! Restart-applied native terminal display settings, independent of profiles,
//! vault and terminal content. Explicit cooperative CAS and non-clobber first
//! publication. A corrupt/unknown version is never silently overwritten.
use super::{lower_hex, ordinary_path, writer_lock};
use serde::{Deserialize, Serialize};
use std::{
    io::{self, Error, ErrorKind, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;
use terminal_runtime::display::{CursorMode, DisplayConfig, Scheme};

const VERSION: u32 = 1;
const SCHEMA: &str = "nexaterm-native-terminal-display";
const FILE: &str = "terminal-display.json";
const MAX_BYTES: u64 = 4096;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CursorSetting {
    Block,
    Bar,
    Underline,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SchemeSetting {
    Native,
    NexaTerm,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DisplaySettings {
    pub font_size: u8,
    pub cursor: CursorSetting,
    #[serde(default, skip_serializing_if = "is_false")]
    pub cursor_blink: bool,
    pub scheme: SchemeSetting,
}
fn is_false(value: &bool) -> bool {
    !*value
}
impl Default for DisplaySettings {
    fn default() -> Self {
        Self {
            font_size: 16,
            cursor: CursorSetting::Block,
            cursor_blink: false,
            scheme: SchemeSetting::Native,
        }
    }
}
impl DisplaySettings {
    pub fn runtime(self) -> io::Result<DisplayConfig> {
        DisplayConfig::new(
            self.font_size,
            match self.cursor {
                CursorSetting::Block => CursorMode::Block,
                CursorSetting::Bar => CursorMode::Bar,
                CursorSetting::Underline => CursorMode::Underline,
            },
            match self.scheme {
                SchemeSetting::Native => Scheme::Native,
                SchemeSetting::NexaTerm => Scheme::NexaTerm,
            },
        )
        .map(|config| config.with_cursor_blink(self.cursor_blink))
        .ok_or_else(invalid)
    }
}
fn invalid() -> Error {
    Error::new(ErrorKind::InvalidInput, "终端显示设置无效。")
}
fn bad() -> Error {
    Error::new(
        ErrorKind::InvalidData,
        "终端显示设置损坏、未知版本或超限；保留原文件。",
    )
}
fn stale() -> Error {
    Error::new(
        ErrorKind::WouldBlock,
        "终端显示设置已变化，请重新读取并核对。",
    )
}
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    schema: String,
    version: u32,
    revision: String,
    settings: DisplaySettings,
}
impl Document {
    fn new(settings: DisplaySettings) -> Self {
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
            || self.settings.runtime().is_err()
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
    let doc: Document = serde_json::from_slice(&bytes).map_err(|_| bad())?;
    doc.validate()?;
    Ok(Some(doc))
}
fn publish(tmp: NamedTempFile, path: &Path, existed: bool) -> io::Result<()> {
    let result = if existed {
        tmp.persist(path)
    } else {
        tmp.persist_noclobber(path)
    };
    result.map(|_| ()).map_err(|e| e.error)
}

pub struct DisplayStore {
    path: PathBuf,
    doc: Option<Document>,
}
impl DisplayStore {
    pub fn open() -> io::Result<Self> {
        let dir = dirs::data_local_dir().ok_or_else(|| Error::other("找不到本机用户数据目录。"))?;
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
            if !matches!(path.components().next(),Some(Component::Prefix(p)) if matches!(p.kind(),Prefix::Disk(_)|Prefix::VerbatimDisk(_)))
                ||path.components().any(|c|matches!(c,Component::Normal(part)if part.to_str().is_none_or(|p|p.contains(':')))){return Err(invalid());}
        }
        let doc = read(&path)?;
        Ok(Self { path, doc })
    }
    pub fn settings(&self) -> DisplaySettings {
        self.doc
            .as_ref()
            .map_or_else(DisplaySettings::default, |d| d.settings)
    }
    pub fn reload(&mut self) -> io::Result<()> {
        let next = Self::at(self.path.clone())?;
        *self = next;
        Ok(())
    }
    fn verify(&self) -> io::Result<()> {
        if read(&self.path)? != self.doc {
            return Err(stale());
        }
        Ok(())
    }
    pub fn save(&mut self, settings: DisplaySettings) -> io::Result<()> {
        settings.runtime()?;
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
            .is_some_and(|doc| doc.settings == settings)
        {
            return Ok(());
        }
        let dir = self.path.parent().ok_or_else(invalid)?;
        let mut tmp = NamedTempFile::new_in(dir)?;
        tmp.write_all(&bytes)?;
        tmp.as_file().sync_all()?;
        ordinary_path(dir, true)?;
        ordinary_path(&self.path, false)?;
        self.verify()?;
        publish(tmp, &self.path, self.doc.is_some())?;
        #[cfg(unix)]
        std::fs::File::open(dir)
            .and_then(|file| file.sync_all())
            .map_err(|_| Error::other("设置可能已保存，但目录持久化未确认；请重新读取。"))?;
        self.doc = Some(next);
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn old_settings_without_blink_are_static_and_explicit_true_round_trips() {
        let old: DisplaySettings =
            serde_json::from_str(r#"{"font_size":16,"cursor":"block","scheme":"native"}"#).unwrap();
        assert!(!old.cursor_blink);
        assert!(!old.runtime().unwrap().cursor_blink);
        let serialized = serde_json::to_value(old).unwrap();
        assert!(serialized.get("cursor_blink").is_none());
        let enabled = DisplaySettings {
            cursor_blink: true,
            ..old
        };
        let reread: DisplaySettings =
            serde_json::from_value(serde_json::to_value(enabled).unwrap()).unwrap();
        assert_eq!(reread, enabled);
        assert!(reread.runtime().unwrap().cursor_blink);
    }
    #[test]
    fn restart_settings_round_trip_default_and_stale_writer() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(FILE);
        let mut first = DisplayStore::at(path.clone()).unwrap();
        let mut stale = DisplayStore::at(path.clone()).unwrap();
        assert_eq!(first.settings(), DisplaySettings::default());
        assert!(!path.exists());
        let edited = DisplaySettings {
            font_size: 12,
            cursor: CursorSetting::Bar,
            cursor_blink: true,
            scheme: SchemeSetting::NexaTerm,
        };
        first.save(edited).unwrap();
        assert_eq!(DisplayStore::at(path.clone()).unwrap().settings(), edited);
        assert_eq!(
            edited.runtime().unwrap().metrics(),
            terminal_runtime::display::Metrics {
                width: 7,
                height: 18
            }
        );
        assert_eq!(
            stale.save(DisplaySettings::default()).unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        stale.reload().unwrap();
        stale.save(DisplaySettings::default()).unwrap();
        assert_eq!(
            DisplayStore::at(path).unwrap().settings(),
            DisplaySettings::default()
        );
        assert_eq!(
            first.save(edited).unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
    }
    #[test]
    fn corrupt_future_unknown_oversize_and_bad_values_preserve_original_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(FILE);
        let valid = serde_json::to_value(Document::new(DisplaySettings::default())).unwrap();
        let mut future = valid.clone();
        future["version"] = serde_json::json!(2);
        let mut unknown = valid.clone();
        unknown["unexpected"] = serde_json::json!(true);
        let mut invalid = valid;
        invalid["settings"]["font_size"] = serde_json::json!(80);
        for bytes in [
            b"{garbage".to_vec(),
            serde_json::to_vec(&future).unwrap(),
            serde_json::to_vec(&unknown).unwrap(),
            serde_json::to_vec(&invalid).unwrap(),
            vec![b'x'; 4097],
        ] {
            std::fs::write(&path, &bytes).unwrap();
            assert!(DisplayStore::at(path.clone()).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
        std::fs::remove_file(&path).unwrap();
        let mut store = DisplayStore::at(path.clone()).unwrap();
        assert!(
            store
                .save(DisplaySettings {
                    font_size: 11,
                    ..DisplaySettings::default()
                })
                .is_err()
        );
        assert!(!path.exists());
        store.save(DisplaySettings::default()).unwrap();
        let original = std::fs::read(&path).unwrap();
        assert!(
            store
                .save(DisplaySettings {
                    font_size: 17,
                    ..DisplaySettings::default()
                })
                .is_err()
        );
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }
    #[test]
    fn deterministic_initial_late_creator_is_not_clobbered() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(FILE);
        let tmp = NamedTempFile::new_in(temp.path()).unwrap();
        std::fs::write(&path, b"outside").unwrap();
        assert!(publish(tmp, &path, false).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"outside");
    }
    #[cfg(unix)]
    #[test]
    fn no_follow_symlink_and_profile_file_unchanged() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(FILE);
        let profiles = temp.path().join("profiles.json");
        std::fs::write(&profiles, b"existing profiles").unwrap();
        std::os::unix::fs::symlink(&profiles, &path).unwrap();
        assert!(DisplayStore::at(path.clone()).is_err());
        std::fs::remove_file(&path).unwrap();
        let mut store = DisplayStore::at(path).unwrap();
        store.save(DisplaySettings::default()).unwrap();
        assert_eq!(std::fs::read(&profiles).unwrap(), b"existing profiles");
    }
}
