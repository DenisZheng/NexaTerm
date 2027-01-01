//! Local user-authored command snippets, deliberately independent of terminal
//! history, profile credentials, and the transport. Nothing here sends input.
//! Cooperative file CAS uses the same native lock and path checks as profiles.
use super::{lower_hex, ordinary_path, writer_lock};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    io::{self, Error, ErrorKind, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

const VERSION: u32 = 1;
const SCHEMA: &str = "nexaterm-native-command-snippets";
const MAX_FILE_BYTES: usize = super::MAX_BYTES;
pub const MAX_SNIPPETS: usize = 512;
pub const MAX_COMMAND_CHARS: usize = 4000;
pub const MAX_TITLE_CHARS: usize = 128;
pub const MAX_DESCRIPTION_CHARS: usize = 512;
pub const MAX_GROUP_CHARS: usize = 128;
pub const MAX_TAGS: usize = 16;
pub const MAX_TAG_CHARS: usize = 64;

fn invalid() -> Error {
    Error::new(ErrorKind::InvalidInput, "命令片段字段无效、为空或超限。")
}
fn bad_data() -> Error {
    Error::new(
        ErrorKind::InvalidData,
        "命令片段文件损坏、格式不受支持或超限；保留原文件。",
    )
}
fn stale() -> Error {
    Error::new(
        ErrorKind::WouldBlock,
        "命令片段或命令库已变化，请重新打开并核对。",
    )
}
fn capacity() -> Error {
    Error::new(ErrorKind::InvalidInput, "命令片段库已达到上限。")
}
fn namespace() -> String {
    format!("{:032x}", rand::random::<u128>())
}

/// Text explicitly supplied by the user to a Save action. This type is not
/// terminal history, does not hold runtime authority, and is not Debug.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnippetInput {
    pub title: String,
    pub command: String,
    pub description: Option<String>,
    /// Empty group is the root; "未分组" is Tauri's legacy root spelling.
    pub group: String,
    pub tags: Vec<String>,
    pub favorite: bool,
}

fn checked_text(value: &str, max: usize, multiline: bool, nonempty: bool) -> bool {
    if value.len() > max * 4 || (nonempty && value.trim().is_empty()) || value.chars().count() > max
    {
        return false;
    }
    // Preserve valid command bytes including CRLF, tabs, leading/trailing
    // spaces and multiple lines. Refuse bare CR, NUL, ESC, DEL and C1.
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        if !c.is_control() {
            continue;
        }
        if !multiline || !(matches!(c, '\n' | '\t') || c == '\r' && chars.peek() == Some(&'\n')) {
            return false;
        }
    }
    true
}

fn group_name(value: &str) -> io::Result<String> {
    if !checked_text(value, MAX_GROUP_CHARS, false, false) {
        return Err(invalid());
    }
    let value = value.trim();
    Ok(if value == "未分组" {
        String::new()
    } else {
        value.to_owned()
    })
}

impl SnippetInput {
    fn normalize(mut self) -> io::Result<Self> {
        if !checked_text(&self.title, MAX_TITLE_CHARS, false, true)
            || !checked_text(&self.command, MAX_COMMAND_CHARS, true, true)
            || self
                .description
                .as_ref()
                .is_some_and(|v| !checked_text(v, MAX_DESCRIPTION_CHARS, true, false))
            || self.tags.len() > MAX_TAGS
        {
            return Err(invalid());
        }
        self.title = self.title.trim().to_owned();
        self.description = self
            .description
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty());
        self.group = group_name(&self.group)?;
        let mut tags = Vec::with_capacity(self.tags.len());
        let mut seen = BTreeSet::new();
        for tag in self.tags {
            if !checked_text(&tag, MAX_TAG_CHARS, false, false) {
                return Err(invalid());
            }
            let tag = tag.trim();
            if !tag.is_empty() && seen.insert(tag.to_lowercase()) {
                tags.push(tag.to_owned());
            }
        }
        self.tags = tags;
        // Intentionally do not trim command, unlike the Tauri legacy parser.
        Ok(self)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SnippetId(String);

impl SnippetId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Stable identity and exact captured row for edit/delete/use CAS. The content
/// is not Debug; no raw command text in storage errors. Logical orders provide
/// monotonic recency even when the local clock goes backwards.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedSnippet {
    id: SnippetId,
    content: SnippetInput,
    created_order: u64,
    updated_order: u64,
    use_count: u32,
    last_used_order: Option<u64>,
}
impl SavedSnippet {
    pub fn id(&self) -> &SnippetId {
        &self.id
    }
    pub fn content(&self) -> &SnippetInput {
        &self.content
    }
    pub fn use_count(&self) -> u32 {
        self.use_count
    }
    pub fn created_order(&self) -> u64 {
        self.created_order
    }
    pub fn updated_order(&self) -> u64 {
        self.updated_order
    }
    pub fn last_used_order(&self) -> Option<u64> {
        self.last_used_order
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    schema: String,
    version: u32,
    catalog_id: String,
    revision: u64,
    rows: Vec<SavedSnippet>,
}

impl Catalog {
    fn empty() -> Self {
        Self {
            schema: SCHEMA.into(),
            version: VERSION,
            catalog_id: namespace(),
            revision: 0,
            rows: Vec::new(),
        }
    }

    fn next(&self) -> io::Result<Self> {
        let mut doc = self.clone();
        doc.revision = doc.revision.checked_add(1).ok_or_else(capacity)?;
        Ok(doc)
    }

    fn validate(&self) -> io::Result<()> {
        if self.schema != SCHEMA
            || self.version != VERSION
            || !lower_hex(&self.catalog_id, 32)
            || self.revision == 0
            || self.rows.len() > MAX_SNIPPETS
        {
            return Err(bad_data());
        }
        let mut previous = 0;
        for row in &self.rows {
            let mut id = row.id.0.split('-');
            let seq = id
                .next()
                .filter(|v| *v == self.catalog_id)
                .and_then(|_| id.next())
                .filter(|seq| lower_hex(seq, 16))
                .and_then(|seq| u64::from_str_radix(seq, 16).ok());
            if seq != Some(row.created_order)
                || !id.next().is_some_and(|nonce| lower_hex(nonce, 32))
                || id.next().is_some()
                || row.created_order <= previous
                || row.updated_order < row.created_order
                || row.updated_order > self.revision
                || (row.use_count == 0) != row.last_used_order.is_none()
                || row
                    .last_used_order
                    .is_some_and(|used| used <= row.created_order || used > row.updated_order)
                || row.content.clone().normalize().ok().as_ref() != Some(&row.content)
            {
                return Err(bad_data());
            }
            previous = row.created_order;
        }
        Ok(())
    }
}

fn read_catalog(path: &Path) -> io::Result<Option<Catalog>> {
    ordinary_path(path.parent().ok_or_else(invalid)?, true)?;
    ordinary_path(path, false)?;
    match path.symlink_metadata() {
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    }
    // Reuse the no-follow, nonblocking ordinary file opener and revalidation
    // logic. Missing after metadata isn't an empty catalog; refuse the edit.
    let bytes = crate::sftp::read_local_regular_bounded(path, MAX_FILE_BYTES as u64)
        .map_err(|_| bad_data())?;
    let catalog: Catalog = serde_json::from_slice(&bytes).map_err(|_| bad_data())?;
    catalog.validate()?;
    Ok(Some(catalog))
}

// Publish an already synced complete file. For the initial creation, an
// uncooperative writer that appears after the CAS read must not be overwritten.
pub(super) fn publish(tmp: NamedTempFile, path: &Path, existed: bool) -> io::Result<()> {
    let result = if existed {
        tmp.persist(path)
    } else {
        tmp.persist_noclobber(path)
    };
    result.map(|_| ()).map_err(|e| e.error)
}

/// A captured nonempty group. Renaming/deleting requires this exact plan,
/// including members and revision, so stale confirmation cannot affect new rows.
#[derive(Clone, Eq, PartialEq)]
pub struct SnippetGroupPlan {
    catalog_id: String,
    revision: u64,
    name: String,
    members: Vec<SavedSnippet>,
}
impl SnippetGroupPlan {
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn members(&self) -> &[SavedSnippet] {
        &self.members
    }
}

pub struct CommandLibrary {
    path: PathBuf,
    doc: Catalog,
    persisted: bool,
}

impl CommandLibrary {
    pub fn open() -> io::Result<Self> {
        let dir = dirs::data_local_dir().ok_or_else(|| Error::other("找不到本机用户数据目录。"))?;
        Self::at(
            dir.join("NexaTermNativePreview")
                .join("command-snippets.json"),
        )
    }
    pub fn at(path: PathBuf) -> io::Result<Self> {
        if !path.is_absolute()
            || path.file_name().and_then(|name| name.to_str()) != Some("command-snippets.json")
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
            if !matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
                || path.components().any(|c| matches!(c, Component::Normal(part) if part.to_str().is_none_or(|p| p.contains(':'))))
            {
                return Err(invalid());
            }
        }
        let loaded = read_catalog(&path)?;
        let persisted = loaded.is_some();
        Ok(Self {
            path,
            doc: loaded.unwrap_or_else(Catalog::empty),
            persisted,
        })
    }
    /// Reload only on explicit caller request; failed/unknown writes never
    /// silently overwrite a newer disk catalog.
    pub fn reload(&mut self) -> io::Result<()> {
        let next = Self::at(self.path.clone())?;
        *self = next;
        Ok(())
    }
    pub fn get(&self, id: &SnippetId) -> Option<&SavedSnippet> {
        self.doc.rows.iter().find(|r| &r.id == id)
    }
    pub fn groups(&self) -> Vec<&str> {
        self.doc
            .rows
            .iter()
            .map(|r| r.content.group.as_str())
            .filter(|g| !g.is_empty())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }
    /// Group None means all; Some("") is root. Search all the same fields as
    /// the baseline panel, case-insensitive. This is only a local read.
    pub fn search(
        &self,
        query: &str,
        group: Option<&str>,
        favorites_only: bool,
    ) -> io::Result<Vec<&SavedSnippet>> {
        if !checked_text(query, MAX_COMMAND_CHARS, true, false) {
            return Err(invalid());
        }
        let query = query.trim().to_lowercase();
        let group = group.map(group_name).transpose()?;
        let mut found: Vec<_> = self
            .doc
            .rows
            .iter()
            .filter(|row| {
                let c = &row.content;
                if favorites_only && !c.favorite || group.as_ref().is_some_and(|g| g != &c.group) {
                    return false;
                }
                query.is_empty()
                    || [
                        c.title.as_str(),
                        c.command.as_str(),
                        c.description.as_deref().unwrap_or(""),
                        c.group.as_str(),
                    ]
                    .into_iter()
                    .chain(c.tags.iter().map(String::as_str))
                    .any(|v| v.to_lowercase().contains(&query))
            })
            .collect();
        found.sort_by(|a, b| {
            a.content
                .group
                .cmp(&b.content.group)
                .then_with(|| b.content.favorite.cmp(&a.content.favorite))
                .then_with(|| {
                    b.last_used_order
                        .unwrap_or(b.updated_order)
                        .cmp(&a.last_used_order.unwrap_or(a.updated_order))
                })
                .then_with(|| b.updated_order.cmp(&a.updated_order))
                .then_with(|| a.content.title.cmp(&b.content.title))
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(found)
    }

    /// The AI-origin draft uses stricter local text admission than ordinary
    /// user-authored snippets. It is still untrusted shell text, and creating
    /// it gives no terminal authority. Check again at the storage boundary.
    pub fn ai_draft_eligible(text: &str) -> bool {
        checked_text(text, MAX_COMMAND_CHARS, true, true)
            && crate::ai_suggestions::eligible_draft_text(text)
    }
    pub fn create_ai_reviewed(&mut self, input: SnippetInput) -> io::Result<SavedSnippet> {
        if !Self::ai_draft_eligible(&input.command) {
            return Err(invalid());
        }
        self.create(input)
    }

    pub fn create(&mut self, input: SnippetInput) -> io::Result<SavedSnippet> {
        if self.doc.rows.len() >= MAX_SNIPPETS {
            return Err(capacity());
        }
        let content = input.normalize()?;
        let mut next = self.doc.next()?;
        let row = SavedSnippet {
            id: SnippetId(format!(
                "{}-{:016x}-{}",
                next.catalog_id,
                next.revision,
                namespace()
            )),
            content,
            created_order: next.revision,
            updated_order: next.revision,
            use_count: 0,
            last_used_order: None,
        };
        next.rows.push(row.clone());
        self.commit(next)?;
        Ok(row)
    }
    fn row_index(&self, expected: &SavedSnippet) -> io::Result<usize> {
        self.doc
            .rows
            .iter()
            .position(|row| row == expected)
            .ok_or_else(stale)
    }
    pub fn update(
        &mut self,
        expected: &SavedSnippet,
        input: SnippetInput,
    ) -> io::Result<SavedSnippet> {
        let index = self.row_index(expected)?;
        let content = input.normalize()?;
        if expected.content == content {
            self.verify()?;
            return Ok(expected.clone());
        }
        let mut next = self.doc.next()?;
        next.rows[index].content = content;
        next.rows[index].updated_order = next.revision;
        let row = next.rows[index].clone();
        self.commit(next)?;
        Ok(row)
    }
    pub fn delete(&mut self, expected: &SavedSnippet) -> io::Result<()> {
        let index = self.row_index(expected)?;
        let mut next = self.doc.next()?;
        next.rows.remove(index);
        // Last deletion persists an empty catalog and new revision, not
        // unlink/recreate, so an old missing-file writer cannot resurrect it.
        self.commit(next)
    }
    /// Future UI may call once only after explicit successful queue admission;
    /// this stores metadata on an existing snippet, never captures terminal
    /// text or implies remote command execution.
    pub fn mark_used(&mut self, expected: &SavedSnippet) -> io::Result<SavedSnippet> {
        let index = self.row_index(expected)?;
        let mut next = self.doc.next()?;
        let row = &mut next.rows[index];
        row.use_count = row.use_count.checked_add(1).ok_or_else(capacity)?;
        row.last_used_order = Some(next.revision);
        row.updated_order = next.revision;
        let row = row.clone();
        self.commit(next)?;
        Ok(row)
    }

    pub fn plan_group(&self, name: &str) -> io::Result<SnippetGroupPlan> {
        let name = group_name(name)?;
        // No group-level destructive action for root or nonexistent group.
        if name.is_empty() {
            return Err(invalid());
        }
        let members: Vec<_> = self
            .doc
            .rows
            .iter()
            .filter(|row| row.content.group == name)
            .cloned()
            .collect();
        if members.is_empty() {
            return Err(stale());
        }
        Ok(SnippetGroupPlan {
            catalog_id: self.doc.catalog_id.clone(),
            revision: self.doc.revision,
            name,
            members,
        })
    }
    fn verify_plan(&self, plan: &SnippetGroupPlan) -> io::Result<()> {
        if self.plan_group(&plan.name).ok().as_ref() != Some(plan) {
            return Err(stale());
        }
        Ok(())
    }
    pub fn rename_group(&mut self, plan: &SnippetGroupPlan, new_name: &str) -> io::Result<()> {
        self.verify_plan(plan)?;
        let name = group_name(new_name)?;
        if name.is_empty() {
            return Err(invalid());
        }
        if name == plan.name {
            return self.verify();
        }
        if self.doc.rows.iter().any(|r| r.content.group == name) {
            return Err(Error::new(ErrorKind::AlreadyExists, "已有同名命令片段组。"));
        }
        let mut next = self.doc.next()?;
        for row in &mut next.rows {
            if row.content.group == plan.name {
                row.content.group = name.clone();
                row.updated_order = next.revision;
            }
        }
        self.commit(next)
    }
    /// Delete only the exact reviewed entire non-root group. UI must present
    /// a confirmation (including member count and actual rows) before calling.
    pub fn delete_group(&mut self, plan: &SnippetGroupPlan) -> io::Result<()> {
        self.verify_plan(plan)?;
        let mut next = self.doc.next()?;
        next.rows.retain(|r| r.content.group != plan.name);
        self.commit(next)
    }

    fn verify_disk(&self) -> io::Result<()> {
        match read_catalog(&self.path)? {
            Some(current) if self.persisted && current == self.doc => Ok(()),
            None if !self.persisted => Ok(()),
            _ => Err(stale()),
        }
    }
    fn verify(&self) -> io::Result<()> {
        let _lock = writer_lock(&self.path)?;
        self.verify_disk()
    }
    fn commit(&mut self, next: Catalog) -> io::Result<()> {
        next.validate()?;
        let bytes =
            zeroize::Zeroizing::new(serde_json::to_vec_pretty(&next).map_err(|_| bad_data())?);
        if bytes.len() > MAX_FILE_BYTES {
            return Err(capacity());
        }
        let _lock = writer_lock(&self.path)?;
        self.verify_disk()?;
        let dir = self.path.parent().ok_or_else(invalid)?;
        let mut tmp = NamedTempFile::new_in(dir)?;
        tmp.write_all(&bytes)?;
        tmp.as_file().sync_all()?;
        // Preserve uncooperative edits detected during serialization/write;
        // actual CAS coordination is advisory and uses the same native lock.
        ordinary_path(dir, true)?;
        ordinary_path(&self.path, false)?;
        self.verify_disk()?;
        publish(tmp, &self.path, self.persisted)?;
        #[cfg(unix)]
        std::fs::File::open(dir)
            .and_then(|file| file.sync_all())
            .map_err(|_| Error::other("命令片段可能已保存，但无法确认目录持久化；请重新读取。"))?;
        self.doc = next;
        self.persisted = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn path(temp: &tempfile::TempDir) -> PathBuf {
        temp.path().join("command-snippets.json")
    }

    fn draft(title: &str, command: &str, group: &str) -> SnippetInput {
        SnippetInput {
            title: title.into(),
            command: command.into(),
            description: None,
            group: group.into(),
            tags: vec![],
            favorite: false,
        }
    }

    #[test]
    fn ai_reviewed_creation_rechecks_edited_text_before_any_write() {
        let temp = tempfile::tempdir().unwrap();
        let dest = path(&temp);
        let mut lib = CommandLibrary::at(dest.clone()).unwrap();
        let candidate = "echo '雪'";
        assert!(CommandLibrary::ai_draft_eligible(candidate));
        assert!(!dest.exists());
        for denied in [
            "echo a\necho b",
            "echo a\r",
            " echo a",
            "sudo ls",
            "curl -H 'Authorization: Bearer fixture'",
        ] {
            assert!(!CommandLibrary::ai_draft_eligible(denied), "{denied}");
            assert!(
                lib.create_ai_reviewed(draft("synthetic", denied, ""))
                    .is_err()
            );
            assert!(!dest.exists());
        }
        assert!(lib.create_ai_reviewed(draft("", candidate, "")).is_err());
        assert!(!dest.exists());
        let saved = lib
            .create_ai_reviewed(draft("synthetic", candidate, ""))
            .unwrap();
        assert_eq!(saved.content().command, candidate);
        assert_eq!(saved.content().group, "");
        assert!(saved.content().tags.is_empty());
        assert!(saved.content().description.is_none());
        assert_eq!(saved.use_count(), 0);
        assert!(!saved.content().favorite);
        let reopened = CommandLibrary::at(dest).unwrap();
        assert!(reopened.get(saved.id()) == Some(&saved));
    }

    #[test]
    fn ai_reviewed_create_is_whole_catalog_cas_and_never_overwrites() {
        let temp = tempfile::tempdir().unwrap();
        let dest = path(&temp);
        let mut lib = CommandLibrary::at(dest.clone()).unwrap();
        let ordinary = lib
            .create(draft("same title", "echo a\necho b", ""))
            .unwrap();
        let mut external = CommandLibrary::at(dest.clone()).unwrap();
        let elsewhere = external.create(draft("elsewhere", "ls", "")).unwrap();
        let before = fs::read(&dest).unwrap();
        assert!(
            lib.create_ai_reviewed(draft("same title", "echo test", ""))
                .is_err()
        );
        assert_eq!(fs::read(&dest).unwrap(), before);
        lib.reload().unwrap();
        let added = lib
            .create_ai_reviewed(draft("same title", "echo test", ""))
            .unwrap();
        assert_ne!(added.id(), ordinary.id());
        assert!(lib.get(ordinary.id()) == Some(&ordinary));
        assert!(lib.get(elsewhere.id()) == Some(&elsewhere));
        assert_eq!(added.use_count(), 0);
    }

    #[test]
    fn exact_text_crlf_tags_search_and_group_order_survive_reopen() {
        let temp = tempfile::tempdir().unwrap();
        let path = path(&temp);
        let mut store = CommandLibrary::at(path.clone()).unwrap();
        assert!(
            !path.exists(),
            "opening an empty library must not create storage"
        );
        assert!(store.search("", None, false).unwrap().is_empty());
        let mut input = draft(
            "  检查磁盘  ",
            "  printf 'a'\r\n\tprintf '雪'\n  ",
            "  巡检  ",
        );
        input.tags = vec![" Linux ".into(), "linux".into(), "运维".into(), " ".into()];
        input.description = Some("  说明  ".into());
        input.favorite = true;
        let saved = store.create(input).unwrap();
        assert_eq!(saved.content().title, "检查磁盘");
        assert_eq!(saved.content().command, "  printf 'a'\r\n\tprintf '雪'\n  ");
        assert_eq!(saved.content().description.as_deref(), Some("说明"));
        assert_eq!(saved.content().tags, ["Linux", "运维"]);
        let root = store.create(draft("根命令", "echo", "未分组")).unwrap();
        assert!(root.content().group.is_empty());
        let duplicate = store.create(draft("检查磁盘", "a", "巡检")).unwrap();
        assert_ne!(duplicate.id(), saved.id());
        let store = CommandLibrary::at(path).unwrap();
        assert_eq!(store.groups(), ["巡检"]);
        assert!(store.get(saved.id()).is_some_and(|row| row == &saved));
        for search in ["检查", "雪", "说明", "巡检", "LINUX", "运维"] {
            assert!(
                store
                    .search(search, None, true)
                    .unwrap()
                    .iter()
                    .any(|r| r.id() == saved.id())
            );
        }
        assert_eq!(
            store.search("", Some(""), false).unwrap()[0].id(),
            root.id()
        );
        let rows = store.search("", Some("巡检"), false).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].id(), saved.id(), "favorite precedes newer row");
        assert!(store.search("unknown", None, false).unwrap().is_empty());
    }

    #[test]
    fn stable_id_usage_no_capture_edit_delete_and_no_aba() {
        let temp = tempfile::tempdir().unwrap();
        let path = path(&temp);
        let mut missing = CommandLibrary::at(path.clone()).unwrap();
        let mut store = CommandLibrary::at(path.clone()).unwrap();
        let row = store.create(draft("one", "one", "group")).unwrap();
        let second = store.create(draft("two", "two", "group")).unwrap();
        let used = store.mark_used(&row).unwrap();
        assert_eq!(used.use_count(), 1);
        assert!(used.last_used_order().is_some());
        assert_eq!(store.search("", None, false).unwrap()[0].id(), row.id());
        assert_eq!(
            store.mark_used(&row).err().unwrap().kind(),
            ErrorKind::WouldBlock
        );
        let edited = store.update(&used, draft("new", "  two\n", "")).unwrap();
        assert_eq!(edited.id(), row.id());
        assert_eq!(edited.created_order(), row.created_order());
        assert_eq!(edited.use_count(), 1);
        assert_eq!(edited.last_used_order(), used.last_used_order());
        assert!(store.update(&row, draft("old", "wrong", "")).is_err());
        assert!(store.delete(&used).is_err());
        store.delete(&edited).unwrap();
        store.delete(&second).unwrap();
        let bytes = fs::read(&path).unwrap();
        assert!(
            CommandLibrary::at(path.clone())
                .unwrap()
                .search("", None, false)
                .unwrap()
                .is_empty()
        );
        assert!(missing.create(draft("stale", "stale", "")).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        missing.reload().unwrap();
        let newer = missing.create(draft("one", "one", "")).unwrap();
        assert_ne!(newer.id(), row.id());
        assert!(newer.created_order() > row.created_order());
        assert!(missing.delete(&row).is_err());
    }

    #[test]
    fn stale_writers_and_noop_edits_cannot_overwrite_other_window() {
        let temp = tempfile::tempdir().unwrap();
        let path = path(&temp);
        let mut a = CommandLibrary::at(path.clone()).unwrap();
        let row = a.create(draft("a", "a", "")).unwrap();
        let mut b = CommandLibrary::at(path.clone()).unwrap();
        let newer = a.update(&row, draft("new", "new", "")).unwrap();
        let bytes = fs::read(&path).unwrap();
        assert_eq!(
            b.update(&row, row.content().clone()).err().unwrap().kind(),
            ErrorKind::WouldBlock
        );
        assert_eq!(b.delete(&row).err().unwrap().kind(), ErrorKind::WouldBlock);
        assert_eq!(
            b.create(draft("b", "b", "")).err().unwrap().kind(),
            ErrorKind::WouldBlock
        );
        assert_eq!(fs::read(&path).unwrap(), bytes);
        b.reload().unwrap();
        assert!(b.get(row.id()).is_some_and(|r| r == &newer));
        let held = writer_lock(&path).unwrap();
        assert!(b.create(draft("blocked", "blocked", "")).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        drop(held);
        assert!(b.create(draft("allowed", "allowed", "")).is_ok());
        fs::remove_file(&path).unwrap();
        assert_eq!(
            b.create(draft("cannot restore", "bad", ""))
                .err()
                .unwrap()
                .kind(),
            ErrorKind::WouldBlock
        );
        assert!(!path.exists());
    }

    #[test]
    fn entire_group_plan_is_exact_atomic_and_does_not_touch_root_or_other_group() {
        let temp = tempfile::tempdir().unwrap();
        let path = path(&temp);
        let mut a = CommandLibrary::at(path.clone()).unwrap();
        let first = a.create(draft("a", "x", "old")).unwrap();
        let second = a.create(draft("b", "y", "old")).unwrap();
        let root = a.create(draft("root", "root", "")).unwrap();
        let other = a.create(draft("other", "other", "other")).unwrap();
        assert!(a.plan_group("").is_err());
        let initial = a.plan_group("old").unwrap();
        assert_eq!(initial.members().len(), 2);
        assert_eq!(
            a.rename_group(&initial, "other").err().unwrap().kind(),
            ErrorKind::AlreadyExists
        );
        let mut b = CommandLibrary::at(path.clone()).unwrap();
        let extra = b.create(draft("later", "later", "old")).unwrap();
        assert!(a.delete_group(&initial).is_err());
        a.reload().unwrap();
        assert!(a.rename_group(&initial, "renamed").is_err());
        let revised = a.plan_group("old").unwrap();
        assert_eq!(revised.members().len(), 3);
        a.rename_group(&revised, "renamed").unwrap();
        for row in [&first, &second, &extra] {
            let current = a.get(row.id()).unwrap();
            assert_eq!(current.content().group, "renamed");
            assert_eq!(current.content().command, row.content().command);
            assert_eq!(current.created_order(), row.created_order());
        }
        assert!(a.delete_group(&revised).is_err());
        let plan = a.plan_group("renamed").unwrap();
        a.delete_group(&plan).unwrap();
        let reopened = CommandLibrary::at(path).unwrap();
        assert!(reopened.get(first.id()).is_none());
        assert!(reopened.get(second.id()).is_none());
        assert!(reopened.get(extra.id()).is_none());
        assert!(reopened.get(root.id()).is_some_and(|r| r == &root));
        assert!(reopened.get(other.id()).is_some_and(|r| r == &other));
    }

    #[test]
    fn bad_input_and_bounds_have_no_write() {
        let temp = tempfile::tempdir().unwrap();
        let path = path(&temp);
        let mut store = CommandLibrary::at(path.clone()).unwrap();
        for value in [
            "",
            " \n\t ",
            "echo\x00secret",
            "evil\x1b[31m",
            "evil\rnewline",
            "evil\u{009b}0m",
            "evil\x7f",
        ] {
            assert!(store.create(draft("title", value, "")).is_err());
        }
        assert!(store.create(draft("bad\nlabel", "echo", "")).is_err());
        assert!(store.create(draft("title", "echo", "bad\tgroup")).is_err());
        let mut tags = draft("title", "echo", "");
        tags.tags = vec!["tag".into(); MAX_TAGS + 1];
        assert!(store.create(tags).is_err());
        assert!(
            store
                .create(draft("title", &"雪".repeat(MAX_COMMAND_CHARS + 1), ""))
                .is_err()
        );
        assert!(!path.exists());
        let value = "雪".repeat(MAX_COMMAND_CHARS);
        let row = store.create(draft("title", &value, "")).unwrap();
        assert_eq!(row.content().command, value);
    }

    #[test]
    fn corrupt_future_legacy_and_external_change_files_preserved() {
        let temp = tempfile::tempdir().unwrap();
        let path = path(&temp);
        let mut store = CommandLibrary::at(path.clone()).unwrap();
        store.create(draft("title", "text", "")).unwrap();
        let valid = fs::read(&path).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&valid).unwrap();
        let mut variants = vec![
            vec![],
            b"{broken".to_vec(),
            b"{\"version\":5,\"profiles\":[]}".to_vec(),
            vec![b'x'; MAX_FILE_BYTES + 1],
        ];
        for field in ["version", "schema", "unexpected", "revision"] {
            let mut altered = value.clone();
            altered[field] = serde_json::json!("future");
            variants.push(serde_json::to_vec(&altered).unwrap());
        }
        let mut duplicate = value.clone();
        let again = duplicate["rows"][0].clone();
        duplicate["rows"].as_array_mut().unwrap().push(again);
        variants.push(serde_json::to_vec(&duplicate).unwrap());
        let mut invalid_count = value.clone();
        invalid_count["rows"][0]["use_count"] = serde_json::json!(1);
        variants.push(serde_json::to_vec(&invalid_count).unwrap());
        let mut invalid_text = value;
        invalid_text["rows"][0]["content"]["command"] = serde_json::json!("\u{1b}");
        variants.push(serde_json::to_vec(&invalid_text).unwrap());
        for bytes in variants {
            fs::write(&path, &bytes).unwrap();
            assert!(CommandLibrary::at(path.clone()).is_err());
            assert!(store.create(draft("new", "new", "")).is_err());
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
        fs::write(&path, &valid).unwrap();
        assert_eq!(store.search("", None, false).unwrap().len(), 1);
        assert!(CommandLibrary::at(path.clone()).is_ok());
        assert!(CommandLibrary::at(temp.path().join("profiles.json")).is_err());
        assert!(CommandLibrary::at(temp.path().join("..").join("command-snippets.json")).is_err());
    }

    #[test]
    fn record_and_serialized_budget_precede_any_write() {
        let temp = tempfile::tempdir().unwrap();
        let path = path(&temp);
        let mut store = CommandLibrary::at(path.clone()).unwrap();
        let mut large = store.doc.clone();
        for _ in 0..MAX_SNIPPETS {
            large = large.next().unwrap();
            large.rows.push(SavedSnippet {
                id: SnippetId(format!(
                    "{}-{:016x}-{}",
                    large.catalog_id,
                    large.revision,
                    namespace()
                )),
                created_order: large.revision,
                updated_order: large.revision,
                use_count: 0,
                last_used_order: None,
                content: draft("title", &"雪".repeat(MAX_COMMAND_CHARS), ""),
            });
        }
        assert!(store.commit(large.clone()).is_err(), "4MiB serialized cap");
        assert!(!path.exists());
        store.doc = large;
        assert!(store.create(draft("extra", "echo", "")).is_err());
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_special_leaf_and_lock_rejected_without_touching_other_files() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let path = path(&temp);
        let other = temp.path().join("other");
        fs::write(&other, b"sentinel").unwrap();
        symlink(&other, &path).unwrap();
        assert!(CommandLibrary::at(path.clone()).is_err());
        assert_eq!(fs::read(&other).unwrap(), b"sentinel");
        fs::remove_file(&path).unwrap();
        let mut store = CommandLibrary::at(path.clone()).unwrap();
        let lock = temp.path().join("command-snippets.json.lock");
        symlink(&other, &lock).unwrap();
        assert!(store.create(draft("title", "cmd", "")).is_err());
        assert!(!path.exists());
        assert_eq!(fs::read(&other).unwrap(), b"sentinel");
        fs::remove_file(&lock).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(CommandLibrary::at(path.clone()).is_err());
        assert!(store.create(draft("title", "cmd", "")).is_err());
        assert!(path.is_dir());
        fs::remove_dir(&path).unwrap();
        {
            use std::os::unix::fs::FileTypeExt;
            // The POSIX utility is available on Linux and macOS; rustix
            // does not expose mkfifoat on Apple targets. No shell is involved.
            let status = std::process::Command::new("/usr/bin/mkfifo")
                .args(["-m", "600"])
                .arg(&path)
                .status()
                .unwrap();
            assert!(status.success());
            assert!(path.symlink_metadata().unwrap().file_type().is_fifo());
            assert!(CommandLibrary::at(path.clone()).is_err());
            assert!(store.create(draft("title", "cmd", "")).is_err());
            assert!(path.symlink_metadata().is_ok());
            fs::remove_file(&path).unwrap();
        }
        let actual = temp.path().join("real");
        fs::create_dir(&actual).unwrap();
        let link = temp.path().join("link");
        symlink(&actual, &link).unwrap();
        assert!(CommandLibrary::at(link.join("command-snippets.json")).is_err());
    }

    #[test]
    fn concurrent_missing_catalog_creators_have_one_winner() {
        use std::sync::{Arc, Barrier};
        let temp = tempfile::tempdir().unwrap();
        let path = path(&temp);
        let gate = Arc::new(Barrier::new(2));
        let results = std::thread::scope(|scope| {
            let a = scope.spawn(|| {
                let mut store = CommandLibrary::at(path.clone()).unwrap();
                gate.wait();
                store.create(draft("a", "one", ""))
            });
            let b = scope.spawn(|| {
                let mut store = CommandLibrary::at(path.clone()).unwrap();
                gate.wait();
                store.create(draft("b", "two", ""))
            });
            [a.join().unwrap(), b.join().unwrap()]
        });
        assert_eq!(results.iter().filter(|v| v.is_ok()).count(), 1);
        let winner = results.iter().find_map(|v| v.as_ref().ok()).unwrap();
        let store = CommandLibrary::at(path).unwrap();
        assert_eq!(store.search("", None, false).unwrap().len(), 1);
        assert!(store.get(winner.id()).is_some_and(|row| row == winner));
    }

    #[test]
    fn initial_publish_refuses_file_created_after_verification() {
        let temp = tempfile::tempdir().unwrap();
        let path = path(&temp);
        let mut staged = NamedTempFile::new_in(temp.path()).unwrap();
        staged.write_all(b"our complete file").unwrap();
        staged.as_file().sync_all().unwrap();
        // Deterministic interposition between the preceding missing-file
        // verification and publication, without a timing-dependent race.
        assert!(read_catalog(&path).unwrap().is_none());
        fs::write(&path, b"external original").unwrap();
        assert!(publish(staged, &path, false).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"external original");
        fs::remove_file(&path).unwrap();
        let mut staged = NamedTempFile::new_in(temp.path()).unwrap();
        staged.write_all(b"our complete file").unwrap();
        staged.as_file().sync_all().unwrap();
        publish(staged, &path, false).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"our complete file");
    }

    #[test]
    fn snippets_never_read_or_modify_profile_or_history_files() {
        let temp = tempfile::tempdir().unwrap();
        let path = path(&temp);
        let profile = temp.path().join("profiles.json");
        let history = temp.path().join("command-history.json");
        fs::write(&profile, b"synthetic profile sentinel").unwrap();
        fs::write(&history, b"synthetic history sentinel").unwrap();
        let mut store = CommandLibrary::at(path).unwrap();
        assert!(store.search("", None, false).unwrap().is_empty());
        let row = store
            .create(draft("manual", "manually entered", ""))
            .unwrap();
        store.delete(&row).unwrap();
        assert_eq!(fs::read(profile).unwrap(), b"synthetic profile sentinel");
        assert_eq!(fs::read(history).unwrap(), b"synthetic history sentinel");
    }
}
