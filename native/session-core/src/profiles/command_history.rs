//! Explicit opt-in local command-sender history. Independent of snippets,
//! PTY history, ordinary typing, authentication and SSH credentials. A
//! QueueReceipt proves admission only, never remote writing/execution.
use super::{ProfileId, lower_hex, ordinary_path, workspace_snapshot::valid_id, writer_lock};
use crate::multi_exec::{CommandText, MAX_TARGETS, QueueReceipt};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    io::{self, Error, ErrorKind, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

const SCHEMA: &str = "nexaterm-native-explicit-command-history";
const VERSION: u32 = 1;
const MAX_ROWS: usize = 512;
const MAX_FILE: usize = super::MAX_BYTES;
fn invalid() -> Error {
    Error::new(ErrorKind::InvalidInput, "命令历史输入无效或超限。")
}
fn bad() -> Error {
    Error::new(ErrorKind::InvalidData, "命令历史文件无效，保留原文件。")
}
fn stale() -> Error {
    Error::new(ErrorKind::WouldBlock, "命令历史已变化，请重新读取。")
}
fn random_id() -> String {
    format!("{:032x}", rand::random::<u128>())
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    ExplicitSender,
    LibrarySnippet,
}
/// Nonsecret, unique app/window session identity. It cannot authorize a
/// future send; UI must review a newly selected exact live pane.
#[derive(Clone, Eq, PartialEq)]
pub struct SessionStamp(String);
impl SessionStamp {
    pub fn new() -> Self {
        Self(random_id())
    }
}
impl Default for SessionStamp {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    session: String,
    pub tab: u64,
    pub pane: u64,
    pub generation: u64,
    pub saved_profile: Option<ProfileId>,
}
impl Target {
    pub fn new(
        stamp: &SessionStamp,
        tab: u64,
        pane: u64,
        generation: u64,
        saved_profile: Option<ProfileId>,
    ) -> io::Result<Self> {
        let value = Self {
            session: stamp.0.clone(),
            tab,
            pane,
            generation,
            saved_profile,
        };
        if !value.valid() {
            return Err(invalid());
        }
        Ok(value)
    }
    fn valid(&self) -> bool {
        lower_hex(&self.session, 32) && self.saved_profile.as_ref().is_none_or(valid_id)
    }
    fn instance(&self) -> (&str, u64, u64, u64) {
        (&self.session, self.tab, self.pane, self.generation)
    }
}
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    id: String,
    order: u64,
    pub source: Source,
    pub command: String,
    pub append_enter: bool,
    pub admitted: Vec<Target>,
}
impl Entry {
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn order(&self) -> u64 {
        self.order
    }
}
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    schema: String,
    version: u32,
    id: String,
    revision: u64,
    entries: Vec<Entry>,
}
impl Catalog {
    fn empty() -> Self {
        Self {
            schema: SCHEMA.into(),
            version: VERSION,
            id: random_id(),
            revision: 0,
            entries: Vec::new(),
        }
    }
    fn next(&self) -> io::Result<Self> {
        let mut next = self.clone();
        next.revision = next.revision.checked_add(1).ok_or_else(invalid)?;
        Ok(next)
    }
    fn validate(&self) -> io::Result<()> {
        if self.schema != SCHEMA
            || self.version != VERSION
            || !lower_hex(&self.id, 32)
            || self.revision == 0
            || self.entries.len() > MAX_ROWS
        {
            return Err(bad());
        }
        let mut previous = 0;
        for row in &self.entries {
            let mut id = row.id.split('-');
            let order = id
                .next()
                .filter(|v| *v == self.id)
                .and_then(|_| id.next())
                .filter(|v| lower_hex(v, 16))
                .and_then(|v| u64::from_str_radix(v, 16).ok());
            if order != Some(row.order)
                || !id.next().is_some_and(|v| lower_hex(v, 32))
                || id.next().is_some()
                || row.order <= previous
                || row.order > self.revision
                || CommandText::new(&row.command, row.append_enter).is_none()
                || !valid_targets(&row.admitted)
            {
                return Err(bad());
            }
            previous = row.order;
        }
        Ok(())
    }
}
fn valid_targets(targets: &[Target]) -> bool {
    let mut seen = BTreeSet::new();
    !targets.is_empty()
        && targets.len() <= MAX_TARGETS
        && targets
            .iter()
            .all(|t| t.valid() && seen.insert(t.instance()))
}
fn read(path: &Path) -> io::Result<Option<Catalog>> {
    ordinary_path(path.parent().ok_or_else(invalid)?, true)?;
    ordinary_path(path, false)?;
    match path.symlink_metadata() {
        Ok(_) => (),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    }
    let bytes =
        crate::sftp::read_local_regular_bounded(path, MAX_FILE as u64).map_err(|_| bad())?;
    let catalog: Catalog = serde_json::from_slice(&bytes).map_err(|_| bad())?;
    catalog.validate()?;
    Ok(Some(catalog))
}
/// Whole-catalog explicit erase review; does not expose command text to logs.
#[derive(Clone, Eq, PartialEq)]
pub struct ClearReview {
    catalog_id: String,
    revision: u64,
    count: usize,
}
impl ClearReview {
    pub fn count(&self) -> usize {
        self.count
    }
}
pub struct HistoryStore {
    path: PathBuf,
    doc: Catalog,
    persisted: bool,
}
impl HistoryStore {
    pub fn open() -> io::Result<Self> {
        let dir = dirs::data_local_dir().ok_or_else(invalid)?;
        Self::at(
            dir.join("NexaTermNativePreview")
                .join("explicit-command-history.json"),
        )
    }
    pub fn at(path: PathBuf) -> io::Result<Self> {
        if !path.is_absolute()
            || path.file_name().and_then(|n| n.to_str()) != Some("explicit-command-history.json")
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
            if !matches!(path.components().next(),Some(Component::Prefix(p)) if matches!(p.kind(),Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
                ||path.components().any(|c|matches!(c,Component::Normal(p) if p.to_str().is_none_or(|s|s.contains(':')))){return Err(invalid());}
        }
        let found = read(&path)?;
        let persisted = found.is_some();
        Ok(Self {
            path,
            doc: found.unwrap_or_else(Catalog::empty),
            persisted,
        })
    }
    pub fn reload(&mut self) -> io::Result<()> {
        let found = read(&self.path)?;
        match found {
            Some(doc) => {
                self.doc = doc;
                self.persisted = true;
                Ok(())
            }
            None if !self.persisted => Ok(()),
            None => Err(stale()),
        }
    }
    pub fn recent(&self, limit: usize) -> impl Iterator<Item = &Entry> {
        self.doc.entries.iter().rev().take(limit.min(200))
    }
    /// Only call after the actual reviewed queue results, with the explicit
    /// user's record-this-attempt option. False or zero Queued does not write
    /// or create a history file. One row per actual attempt, no cross-source
    /// deduplication which would erase historical target identity.
    pub fn record(
        &mut self,
        opt_in: bool,
        source: Source,
        command: String,
        append_enter: bool,
        results: Vec<(Target, QueueReceipt)>,
    ) -> io::Result<Option<Entry>> {
        if !opt_in {
            return Ok(None);
        }
        if CommandText::new(&command, append_enter).is_none() || results.len() > MAX_TARGETS {
            return Err(invalid());
        }
        let targets: Vec<_> = results.iter().map(|(t, _)| t.clone()).collect();
        if !targets.is_empty() && !valid_targets(&targets) {
            return Err(invalid());
        }
        let admitted: Vec<_> = results
            .into_iter()
            .filter_map(|(target, receipt)| (receipt == QueueReceipt::Queued).then_some(target))
            .collect();
        if admitted.is_empty() {
            return Ok(None);
        }
        if self.doc.entries.len() >= MAX_ROWS {
            return Err(invalid());
        }
        let mut next = self.doc.next()?;
        let order = next.revision;
        let row = Entry {
            id: format!("{}-{order:016x}-{}", next.id, random_id()),
            order,
            source,
            command,
            append_enter,
            admitted,
        };
        next.entries.push(row.clone());
        self.commit(next)?;
        Ok(Some(row))
    }
    pub fn delete(&mut self, expected: &Entry) -> io::Result<()> {
        let Some(index) = self.doc.entries.iter().position(|row| row == expected) else {
            return Err(stale());
        };
        let mut next = self.doc.next()?;
        next.entries.remove(index);
        self.commit(next)
    }
    pub fn review_clear(&self) -> ClearReview {
        ClearReview {
            catalog_id: self.doc.id.clone(),
            revision: self.doc.revision,
            count: self.doc.entries.len(),
        }
    }
    pub fn clear(&mut self, expected: &ClearReview) -> io::Result<()> {
        if &self.review_clear() != expected {
            return Err(stale());
        }
        if expected.count == 0 {
            let _lock = writer_lock(&self.path)?;
            return self.verify_disk();
        }
        let mut next = self.doc.next()?;
        next.entries.clear();
        self.commit(next)
    }
    fn verify_disk(&self) -> io::Result<()> {
        match read(&self.path)? {
            Some(current) if self.persisted && current == self.doc => Ok(()),
            None if !self.persisted => Ok(()),
            _ => Err(stale()),
        }
    }
    fn commit(&mut self, next: Catalog) -> io::Result<()> {
        next.validate()?;
        let bytes = zeroize::Zeroizing::new(serde_json::to_vec_pretty(&next).map_err(|_| bad())?);
        if bytes.len() > MAX_FILE {
            return Err(invalid());
        }
        let _lock = writer_lock(&self.path)?;
        self.verify_disk()?;
        let dir = self.path.parent().ok_or_else(invalid)?;
        let mut tmp = NamedTempFile::new_in(dir)?;
        tmp.write_all(&bytes)?;
        tmp.as_file().sync_all()?;
        ordinary_path(dir, true)?;
        ordinary_path(&self.path, false)?;
        self.verify_disk()?;
        super::command_library::publish(tmp, &self.path, self.persisted)?;
        // Same commit point as command snippets: no overwrite on first create,
        // and no recreation of removed saved history. Directory sync failure
        // means the publish may have succeeded; do not retry an admission.
        #[cfg(unix)]
        std::fs::File::open(dir)
            .and_then(|f| f.sync_all())
            .map_err(|_| Error::other("命令历史可能已保存；请重新读取。"))?;
        self.doc = next;
        self.persisted = true;
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn setup() -> (tempfile::TempDir, PathBuf, HistoryStore) {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("explicit-command-history.json");
        let s = HistoryStore::at(p.clone()).unwrap();
        (dir, p, s)
    }
    fn target(stamp: &SessionStamp, pane: u64) -> Target {
        Target::new(stamp, 1, pane, 4, None).unwrap()
    }
    #[test]
    fn no_opt_in_or_no_queued_targets_never_creates_file() {
        let (_dir, p, mut store) = setup();
        let stamp = SessionStamp::new();
        assert!(
            store
                .record(
                    false,
                    Source::ExplicitSender,
                    "synthetic".into(),
                    true,
                    vec![(target(&stamp, 1), QueueReceipt::Queued)]
                )
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .record(
                    true,
                    Source::ExplicitSender,
                    "synthetic".into(),
                    false,
                    vec![(target(&stamp, 1), QueueReceipt::Full)]
                )
                .unwrap()
                .is_none()
        );
        assert!(!p.exists());
    }
    #[test]
    fn separate_exact_attempts_keep_only_real_admitted_instances() {
        let (_dir, p, mut store) = setup();
        let stamp = SessionStamp::new();
        let a = store
            .record(
                true,
                Source::ExplicitSender,
                "  echo fixture  ".into(),
                true,
                vec![
                    (target(&stamp, 1), QueueReceipt::Queued),
                    (target(&stamp, 2), QueueReceipt::Closed),
                ],
            )
            .unwrap()
            .unwrap();
        let b = store
            .record(
                true,
                Source::LibrarySnippet,
                "  echo fixture  ".into(),
                false,
                vec![(target(&stamp, 3), QueueReceipt::Queued)],
            )
            .unwrap()
            .unwrap();
        assert_eq!(a.admitted.len(), 1);
        assert_eq!(a.admitted[0].pane, 1);
        assert_eq!(b.admitted[0].pane, 3);
        assert_ne!(a.id(), b.id());
        assert!(b.order() > a.order());
        let reopened = HistoryStore::at(p).unwrap();
        assert_eq!(
            reopened.recent(2).map(|x| x.id()).collect::<Vec<_>>(),
            vec![b.id(), a.id()]
        );
        assert_eq!(a.command, "  echo fixture  ");
    }
    #[test]
    fn stale_delete_clear_and_duplicate_recipients_refuse_without_replay() {
        let (_dir, p, mut a) = setup();
        let stamp = SessionStamp::new();
        assert!(
            a.record(
                true,
                Source::ExplicitSender,
                "fixture".into(),
                false,
                vec![
                    (target(&stamp, 1), QueueReceipt::Queued),
                    (target(&stamp, 1), QueueReceipt::Queued)
                ]
            )
            .is_err()
        );
        assert!(
            a.record(
                true,
                Source::ExplicitSender,
                "bad\ncommand".into(),
                false,
                vec![(target(&stamp, 1), QueueReceipt::Queued)]
            )
            .is_err()
        );
        let row = a
            .record(
                true,
                Source::ExplicitSender,
                "fixture".into(),
                false,
                vec![(target(&stamp, 1), QueueReceipt::Queued)],
            )
            .unwrap()
            .unwrap();
        let old_clear = a.review_clear();
        let mut b = HistoryStore::at(p.clone()).unwrap();
        b.record(
            true,
            Source::ExplicitSender,
            "another".into(),
            true,
            vec![(target(&stamp, 1), QueueReceipt::Queued)],
        )
        .unwrap();
        assert!(a.delete(&row).is_err());
        assert!(a.clear(&old_clear).is_err());
        a.reload().unwrap();
        assert!(a.clear(&old_clear).is_err());
        let fresh = a.review_clear();
        assert_eq!(fresh.count(), 2);
        a.clear(&fresh).unwrap();
        assert!(HistoryStore::at(p).unwrap().recent(10).next().is_none());
    }
    #[test]
    fn corrupt_history_and_old_empty_clear_preserve_disk() {
        let (_dir, p, mut a) = setup();
        let clear = a.review_clear();
        let stamp = SessionStamp::new();
        let mut b = HistoryStore::at(p.clone()).unwrap();
        b.record(
            true,
            Source::ExplicitSender,
            "fixture".into(),
            false,
            vec![(target(&stamp, 1), QueueReceipt::Queued)],
        )
        .unwrap();
        assert!(a.clear(&clear).is_err());
        assert_eq!(HistoryStore::at(p.clone()).unwrap().recent(10).count(), 1);
        std::fs::write(&p, b"not json").unwrap();
        assert!(a.reload().is_err());
        assert!(HistoryStore::at(p.clone()).is_err());
        assert_eq!(std::fs::read(p).unwrap(), b"not json");
    }
}
