//! Explicit local AI provider metadata and saved conversations. No API keys,
//! automatic capture, network requests, or automatic history transfer/retry.
//! Exact recipient revision is retained in each historical conversation.
use super::{command_library::publish, lower_hex, ordinary_path, writer_lock};
use crate::ai_protocol::{ApiFormat, ContextBlock, Message, PreparedRequest, Provider, Role};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    io::{self, Error, ErrorKind, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

const FILE: &str = "native-ai-catalog.json";
const SCHEMA: &str = "nexaterm-native-ai-catalog";
const MAX_FILE: usize = super::MAX_BYTES;
const MAX_PROVIDERS: usize = 32;
const MAX_CONVERSATIONS: usize = 128;
const MAX_TURNS: usize = 32;
const MAX_HISTORY_BYTES: usize = 128 * 1024;
fn invalid() -> Error {
    Error::new(ErrorKind::InvalidInput, "AI 本地记录无效或超限。")
}
fn bad() -> Error {
    Error::new(ErrorKind::InvalidData, "AI 本地记录无法读取；保留原文件。")
}
fn stale() -> Error {
    Error::new(ErrorKind::WouldBlock, "AI 配置或会话已变化，须重新审核。")
}
fn id() -> String {
    format!("{:032x}", rand::random::<u128>())
}
fn valid_name(s: &str) -> bool {
    !s.trim().is_empty() && s.trim()==s && s.len()<=128
        && !s.chars().any(|c|c.is_control()||matches!(c,'\u{061c}'|'\u{200e}'|'\u{200f}'|'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
}
#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthMode {
    Anonymous,
    PromptEachRequest,
}
/// User-authored nonsecret provider metadata. No secret slot or API key hash.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderInput {
    pub name: String,
    pub format: ApiFormat,
    pub endpoint: String,
    pub model: String,
    pub auth: AuthMode,
}
impl ProviderInput {
    fn canonical(mut self) -> io::Result<Self> {
        if !valid_name(&self.name) {
            return Err(invalid());
        }
        let p = Provider::new(self.format, &self.endpoint, &self.model).map_err(|_| invalid())?;
        self.endpoint = p.endpoint().to_owned();
        Ok(self)
    }
}
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderRow {
    id: String,
    revision: u64,
    config: ProviderInput,
}
impl ProviderRow {
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn config(&self) -> &ProviderInput {
        &self.config
    }
    fn scope(&self) -> Recipient {
        Recipient {
            provider_id: self.id.clone(),
            provider_revision: self.revision,
            format: self.config.format,
            endpoint: self.config.endpoint.clone(),
            model: self.config.model.clone(),
            auth: self.config.auth,
        }
    }
    fn valid(&self) -> bool {
        lower_hex(&self.id, 32)
            && self.revision > 0
            && self
                .config
                .clone()
                .canonical()
                .is_ok_and(|c| c == self.config)
    }
}
/// A persisted history recipient is never resolved by friendly label. The
/// credential account is unknown for PromptEachRequest; history reuse always
/// needs explicit preview even when this metadata matches.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recipient {
    provider_id: String,
    provider_revision: u64,
    pub format: ApiFormat,
    pub endpoint: String,
    pub model: String,
    pub auth: AuthMode,
}
impl Recipient {
    pub fn provider_id(&self) -> &str {
        &self.provider_id
    }
    pub fn provider_revision(&self) -> u64 {
        self.provider_revision
    }
    fn valid(&self) -> bool {
        lower_hex(&self.provider_id, 32)
            && self.provider_revision > 0
            && Provider::new(self.format, &self.endpoint, &self.model)
                .is_ok_and(|p| p.endpoint() == self.endpoint)
    }
}
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Turn {
    pub user: String,
    pub assistant: String,
}
impl Turn {
    fn valid(&self) -> bool {
        Message::new(Role::User, self.user.clone()).is_ok()
            && Message::new(Role::Assistant, self.assistant.clone()).is_ok()
    }
}
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Conversation {
    id: String,
    revision: u64,
    pub title: String,
    pub recipient: Recipient,
    turns: Vec<Turn>,
}
impl Conversation {
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn turns(&self) -> &[Turn] {
        &self.turns
    }
    fn valid(&self) -> bool {
        lower_hex(&self.id, 32)
            && self.revision > 0
            && valid_name(&self.title)
            && self.recipient.valid()
            && !self.turns.is_empty()
            && self.turns.len() <= MAX_TURNS
            && self.turns.iter().all(Turn::valid)
            && self
                .turns
                .iter()
                .map(|t| t.user.len() + t.assistant.len())
                .sum::<usize>()
                <= MAX_HISTORY_BYTES
    }
}
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    schema: String,
    version: u32,
    id: String,
    revision: u64,
    providers: Vec<ProviderRow>,
    conversations: Vec<Conversation>,
}
impl Catalog {
    fn empty() -> Self {
        Self {
            schema: SCHEMA.into(),
            version: 1,
            id: id(),
            revision: 1,
            providers: vec![],
            conversations: vec![],
        }
    }
    fn validate(&self) -> io::Result<()> {
        if self.schema != SCHEMA
            || self.version != 1
            || !lower_hex(&self.id, 32)
            || self.revision == 0
            || self.providers.len() > MAX_PROVIDERS
            || self.conversations.len() > MAX_CONVERSATIONS
        {
            return Err(bad());
        }
        let mut ids = BTreeSet::new();
        let mut names = BTreeSet::new();
        if self.providers.iter().any(|p| {
            !p.valid()
                || p.revision > self.revision
                || !ids.insert(p.id.as_str())
                || !names.insert(p.config.name.to_lowercase())
        }) || self
            .conversations
            .iter()
            .any(|c| !c.valid() || c.revision > self.revision || !ids.insert(c.id.as_str()))
        {
            return Err(bad());
        }
        Ok(())
    }
    fn next(&self) -> io::Result<Self> {
        let mut doc = self.clone();
        doc.revision = doc.revision.checked_add(1).ok_or_else(invalid)?;
        Ok(doc)
    }
}
fn read(path: &Path) -> io::Result<Option<Catalog>> {
    ordinary_path(path.parent().ok_or_else(invalid)?, true)?;
    ordinary_path(path, false)?;
    match path.symlink_metadata() {
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    }
    let data = zeroize::Zeroizing::new(
        crate::sftp::read_local_regular_bounded(path, MAX_FILE as u64).map_err(|_| bad())?,
    );
    let doc: Catalog = serde_json::from_slice(&data).map_err(|_| bad())?;
    doc.validate()?;
    Ok(Some(doc))
}
/// User must explicitly include history; cross-recipient transfer is a
/// separate confirmation. No automatically constructed history payload.
pub struct HistoryReview {
    catalog_id: String,
    revision: u64,
    conversation: Conversation,
    destination: ProviderRow,
    transferred: bool,
}
impl HistoryReview {
    pub fn old(&self) -> &Conversation {
        &self.conversation
    }
    pub fn destination(&self) -> &ProviderRow {
        &self.destination
    }
    pub fn transfers_recipient(&self) -> bool {
        self.transferred
    }
}

pub struct SaveTurn<'a> {
    pub opt_in: bool,
    pub completed: bool,
    pub provider: &'a ProviderRow,
    pub existing: Option<&'a Conversation>,
    pub title: String,
    pub turn: Turn,
}
pub struct AiCatalog {
    path: PathBuf,
    doc: Catalog,
    persisted: bool,
}
impl AiCatalog {
    pub fn open() -> io::Result<Self> {
        let d = dirs::data_local_dir().ok_or_else(invalid)?;
        Self::at(d.join("NexaTermNativePreview").join(FILE))
    }
    pub fn at(path: PathBuf) -> io::Result<Self> {
        if !path.is_absolute()
            || path.file_name().and_then(|s| s.to_str()) != Some(FILE)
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
    pub fn providers(&self) -> &[ProviderRow] {
        &self.doc.providers
    }
    pub fn conversations(&self) -> &[Conversation] {
        &self.doc.conversations
    }
    pub fn reload(&mut self) -> io::Result<()> {
        match read(&self.path)? {
            Some(doc) => {
                self.doc = doc;
                self.persisted = true;
                Ok(())
            }
            None if !self.persisted => Ok(()),
            None => Err(stale()),
        }
    }
    /// Fresh disk CAS before dispatch using a selected stored provider, even
    /// for an explicitly empty history. Read-only, no implicit reload.
    pub fn verify_provider(&self, expected: &ProviderRow) -> io::Result<()> {
        if !self.doc.providers.contains(expected) {
            return Err(stale());
        }
        self.verify_disk()
    }
    pub fn save_provider(
        &mut self,
        expected: Option<&ProviderRow>,
        config: ProviderInput,
    ) -> io::Result<ProviderRow> {
        let config = config.canonical()?;
        let mut next = self.doc.next()?;
        let row = if let Some(old) = expected {
            let index = next
                .providers
                .iter()
                .position(|p| p == old)
                .ok_or_else(stale)?;
            if next
                .providers
                .iter()
                .enumerate()
                .any(|(i, p)| i != index && p.config.name.eq_ignore_ascii_case(&config.name))
            {
                return Err(invalid());
            }
            if old.config == config {
                self.verify_disk()?;
                return Ok(old.clone());
            }
            let row = ProviderRow {
                id: old.id.clone(),
                revision: next.revision,
                config,
            };
            next.providers[index] = row.clone();
            row
        } else {
            if next.providers.len() >= MAX_PROVIDERS
                || next
                    .providers
                    .iter()
                    .any(|p| p.config.name.eq_ignore_ascii_case(&config.name))
            {
                return Err(invalid());
            }
            let row = ProviderRow {
                id: id(),
                revision: next.revision,
                config,
            };
            next.providers.push(row.clone());
            row
        };
        self.commit(next)?;
        Ok(row)
    }
    pub fn delete_provider(&mut self, expected: &ProviderRow) -> io::Result<()> {
        let mut next = self.doc.next()?;
        let index = next
            .providers
            .iter()
            .position(|p| p == expected)
            .ok_or_else(stale)?;
        next.providers.remove(index);
        // Historical conversation remains local; never retarget by name.
        self.commit(next)
    }
    /// Explicit after-completion save only. No opt-in or incomplete reply
    /// never writes this store. UI should not open it until explicitly needed. User/assistant text must be the exact
    /// consciously reviewed payload/response, not automatically collected.
    pub fn save_turn(&mut self, input: SaveTurn<'_>) -> io::Result<Option<Conversation>> {
        let SaveTurn {
            opt_in,
            completed,
            provider,
            existing,
            title,
            turn,
        } = input;
        if !opt_in || !completed {
            return Ok(None);
        }
        if !self.doc.providers.contains(provider) || !turn.valid() || !valid_name(&title) {
            return Err(invalid());
        }
        let mut next = self.doc.next()?;
        let row = if let Some(old) = existing {
            let index = next
                .conversations
                .iter()
                .position(|c| c == old)
                .ok_or_else(stale)?;
            if old.recipient != provider.scope() {
                return Err(stale());
            }
            let mut row = old.clone();
            row.revision = next.revision;
            row.title = title;
            row.turns.push(turn);
            if !row.valid() {
                return Err(invalid());
            }
            next.conversations[index] = row.clone();
            row
        } else {
            if next.conversations.len() >= MAX_CONVERSATIONS {
                return Err(invalid());
            }
            let row = Conversation {
                id: id(),
                revision: next.revision,
                title,
                recipient: provider.scope(),
                turns: vec![turn],
            };
            if !row.valid() {
                return Err(invalid());
            }
            next.conversations.push(row.clone());
            row
        };
        self.commit(next)?;
        Ok(Some(row))
    }
    pub fn delete_conversation(&mut self, expected: &Conversation) -> io::Result<()> {
        let mut next = self.doc.next()?;
        let index = next
            .conversations
            .iter()
            .position(|c| c == expected)
            .ok_or_else(stale)?;
        next.conversations.remove(index);
        self.commit(next)
    }
    pub fn review_history(
        &self,
        conversation: &Conversation,
        destination: &ProviderRow,
        include_history: bool,
        explicit_recipient_transfer: bool,
    ) -> io::Result<HistoryReview> {
        if !include_history
            || !self.doc.conversations.contains(conversation)
            || !self.doc.providers.contains(destination)
        {
            return Err(stale());
        }
        self.verify_disk()?;
        let transferred = conversation.recipient != destination.scope();
        if transferred && !explicit_recipient_transfer {
            return Err(stale());
        }
        Ok(HistoryReview {
            catalog_id: self.doc.id.clone(),
            revision: self.doc.revision,
            conversation: conversation.clone(),
            destination: destination.clone(),
            transferred,
        })
    }
    /// Caller must display complete canonical outbound JSON + recipient, then
    /// separately consume its own fresh UI review and single-use credential.
    /// No network dispatch is provided by the catalog.
    pub fn prepare_history_request(
        &self,
        review: HistoryReview,
        question: String,
        contexts: Vec<ContextBlock>,
        reviewed_context: bool,
    ) -> io::Result<PreparedRequest> {
        self.verify_disk()?;
        if review.catalog_id != self.doc.id
            || review.revision != self.doc.revision
            || !self.doc.conversations.contains(&review.conversation)
            || !self.doc.providers.contains(&review.destination)
        {
            return Err(stale());
        }
        let mut history = Vec::new();
        for turn in review.conversation.turns {
            history.push(Message::new(Role::User, turn.user).map_err(|_| invalid())?);
            history.push(Message::new(Role::Assistant, turn.assistant).map_err(|_| invalid())?);
        }
        let config = &review.destination.config;
        let provider =
            Provider::new(config.format, &config.endpoint, &config.model).map_err(|_| invalid())?;
        PreparedRequest::prepare(provider, history, question, contexts, reviewed_context)
            .map_err(|_| invalid())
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
        publish(tmp, &self.path, self.persisted)?;
        #[cfg(unix)]
        std::fs::File::open(dir)
            .and_then(|f| f.sync_all())
            .map_err(|_| Error::other("AI 本地记录可能已保存；请重新读取。"))?;
        self.doc = next;
        self.persisted = true;
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn config(name: &str, endpoint: &str) -> ProviderInput {
        ProviderInput {
            name: name.into(),
            format: ApiFormat::OpenaiCompatible,
            endpoint: endpoint.into(),
            model: "fixture".into(),
            auth: AuthMode::PromptEachRequest,
        }
    }
    fn store() -> (tempfile::TempDir, PathBuf, AiCatalog) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let s = AiCatalog::at(path.clone()).unwrap();
        (dir, path, s)
    }
    fn turn() -> Turn {
        Turn {
            user: "exact synthetic terminal marker A".into(),
            assistant: "answer".into(),
        }
    }
    #[test]
    fn no_opt_in_incomplete_or_invalid_endpoint_never_writes() {
        let (_d, path, mut s) = store();
        assert!(
            s.save_provider(None, config("A", "https://api.example.org/?key=PRIVATE"))
                .is_err()
        );
        assert!(!path.exists());
        let a = s
            .save_provider(None, config("A", "http://127.0.0.1:8081"))
            .unwrap();
        let before = std::fs::read(&path).unwrap();
        assert!(
            s.save_turn(SaveTurn {
                opt_in: false,
                completed: true,
                provider: &a,
                existing: None,
                title: "chat".into(),
                turn: turn()
            })
            .unwrap()
            .is_none()
        );
        assert!(
            s.save_turn(SaveTurn {
                opt_in: true,
                completed: false,
                provider: &a,
                existing: None,
                title: "chat".into(),
                turn: turn()
            })
            .unwrap()
            .is_none()
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
    #[test]
    fn distinct_provider_and_same_id_origin_change_never_implicitly_transfer_history() {
        let (_d, _path, mut s) = store();
        let a = s
            .save_provider(None, config("A", "http://127.0.0.1:8081"))
            .unwrap();
        let b = s
            .save_provider(None, config("B", "http://127.0.0.1:8082"))
            .unwrap();
        let c = s
            .save_turn(SaveTurn {
                opt_in: true,
                completed: true,
                provider: &a,
                existing: None,
                title: "chat".into(),
                turn: turn(),
            })
            .unwrap()
            .unwrap();
        assert!(s.review_history(&c, &a, false, false).is_err());
        assert!(s.review_history(&c, &b, true, false).is_err());
        let a2 = s
            .save_provider(Some(&a), config("A", "http://127.0.0.1:8083"))
            .unwrap();
        assert_eq!(a.id(), a2.id());
        assert!(a2.revision() > a.revision());
        assert!(s.review_history(&c, &a2, true, false).is_err());
        let review = s.review_history(&c, &b, true, true).unwrap();
        assert!(review.transfers_recipient());
        let req = s
            .prepare_history_request(review, "new question".into(), vec![], false)
            .unwrap();
        assert_eq!(
            req.provider().endpoint(),
            "http://127.0.0.1:8082/v1/chat/completions"
        );
        assert!(
            std::str::from_utf8(req.body())
                .unwrap()
                .contains("synthetic terminal marker A")
        );
    }
    #[test]
    fn stale_history_review_and_external_writer_never_retarget_or_overwrite() {
        let (_d, p, mut s) = store();
        let a = s
            .save_provider(None, config("A", "http://127.0.0.1:8081"))
            .unwrap();
        let c = s
            .save_turn(SaveTurn {
                opt_in: true,
                completed: true,
                provider: &a,
                existing: None,
                title: "chat".into(),
                turn: turn(),
            })
            .unwrap()
            .unwrap();
        let review = s.review_history(&c, &a, true, false).unwrap();
        let mut other = AiCatalog::at(p.clone()).unwrap();
        let changed = other
            .save_provider(Some(&a), config("A", "http://127.0.0.1:8082"))
            .unwrap();
        assert!(
            s.prepare_history_request(review, "question".into(), vec![], false)
                .is_err()
        );
        assert!(s.delete_conversation(&c).is_err());
        s.reload().unwrap();
        assert!(s.review_history(&c, &changed, true, false).is_err());
        s.delete_provider(&changed).unwrap();
        assert_eq!(s.conversations().len(), 1);
        let replacement = s
            .save_provider(None, config("A", "http://127.0.0.1:8081"))
            .unwrap();
        assert_ne!(replacement.id(), a.id());
        assert!(s.review_history(&c, &replacement, true, false).is_err());
    }
    #[test]
    fn reject_corrupt_unknown_field_and_preserve_exact_file() {
        let (_d, p, mut s) = store();
        s.save_provider(None, config("A", "http://127.0.0.1:8081"))
            .unwrap();
        let mut v: serde_json::Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
        v["providers"][0]["api_key"] = serde_json::json!("PRIVATE");
        let raw = serde_json::to_vec(&v).unwrap();
        std::fs::write(&p, &raw).unwrap();
        assert!(AiCatalog::at(p.clone()).is_err());
        assert_eq!(std::fs::read(&p).unwrap(), raw);
    }
}
