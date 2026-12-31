//! Local workspace snapshots. Only stable saved-profile identity + a
//! non-secret binding digest, bounded grid geometry, and optional validated
//! SFTP directory are persisted. No session IDs/credentials/runtime work.
pub mod startup_policy;

use super::{
    DiskDocument, ProfileId, ProfileStore, SavedProfile, lower_hex, ordinary_path, read_profiles,
    writer_lock,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::fs::File;
use std::{
    collections::BTreeSet,
    io::{self, Error, ErrorKind, Write},
    path::PathBuf,
};
use tempfile::NamedTempFile;

const VERSION: u32 = 1;
const MAX_BYTES: usize = 512 * 1024;
pub const MAX_TABS: usize = 100;
pub const MAX_PANES: usize = 100;
pub const MAX_REVIEW_PANES: usize = 20;
const MAX_DIRECTORY: usize = 4096;

fn invalid() -> Error {
    Error::new(
        ErrorKind::InvalidData,
        "工作区快照无效或不受支持，原文件未被替换。",
    )
}
fn stale() -> Error {
    Error::new(
        ErrorKind::WouldBlock,
        "工作区或连接配置已变化，请重新读取并审核。",
    )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capture {
    Checkpoint,
    CleanExit,
}

/// Values in units of 1/10000, checked 0.2..=0.8. Never serialize f32/NaN.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Ratio(u16);
impl Ratio {
    pub fn from_view(value: f32) -> io::Result<Self> {
        if !value.is_finite() || !(0.2..=0.8).contains(&value) {
            return Err(invalid());
        }
        Ok(Self((value * 10000.0).round() as u16))
    }
    pub fn view(self) -> f32 {
        f32::from(self.0) / 10000.0
    }
    fn valid(self) -> bool {
        (2000..=8000).contains(&self.0)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Layout {
    Single,
    Dual {
        stacked: bool,
        ratio: Ratio,
        /// Original A/B/C/D labels after 3->2 promotion; order is view order.
        promoted_slots: Option<[u8; 2]>,
    },
    Quad {
        /// root (horizontal), left stacked, right stacked.
        ratios: [Ratio; 3],
        /// 3-pane layout has one absent slot in row-major A/B/C/D.
        absent_slot: Option<u8>,
    },
}
impl Layout {
    pub fn slots(&self) -> io::Result<Vec<u8>> {
        match self {
            Self::Single => Ok(vec![0]),
            Self::Dual {
                ratio,
                promoted_slots,
                ..
            } if ratio.valid() => {
                let slots = promoted_slots.unwrap_or([0, 1]);
                if slots[0] >= 4 || slots[1] >= 4 || slots[0] == slots[1] {
                    return Err(invalid());
                }
                Ok(slots.to_vec())
            }
            Self::Quad {
                ratios,
                absent_slot,
            } if ratios.iter().all(|r| r.valid()) && absent_slot.is_none_or(|slot| slot < 4) => {
                Ok((0..4).filter(|slot| Some(*slot) != *absent_slot).collect())
            }
            _ => Err(invalid()),
        }
    }
}

/// Current snapshot schema represents only ordinary saved SSH targets,
/// including reviewed proxy metadata, not vault or jump routes.
pub fn supports_snapshot_target(row: &SavedProfile) -> bool {
    row.profile.advanced.is_none()
        && row.profile.jump_profile_id.is_none()
        && row.profile.vault_password_ref.is_none()
}

/// Binding detects target changes while permitting a label-only rename.
/// Profile.validate guarantees no password, passphrase or key bytes exist
/// in these fields. Digest is not authentication/encryption of local data.
pub(super) fn binding(row: &SavedProfile) -> io::Result<String> {
    row.profile.require_no_advanced()?;
    row.profile.require_no_jump()?;
    row.profile.require_no_vault_password()?;
    row.profile.validate()?;
    let p = &row.profile;
    let base = serde_json::to_vec(&(
        "nexaterm-native-snapshot-binding-v1",
        &row.id,
        &p.address,
        &p.user,
        p.auth,
        &p.identity,
        &p.host_key,
        &p.initial_dir,
    ))
    .map_err(|_| invalid())?;
    let material = if let Some(proxy) = &p.proxy {
        serde_json::to_vec(&("nexaterm-native-proxy-binding-v1", base, proxy))
            .map_err(|_| invalid())?
    } else {
        base
    };
    Ok(format!("{:x}", Sha256::digest(material)))
}

pub(super) fn valid_id(id: &ProfileId) -> bool {
    id.as_str().split_once('-').and_then(|(ns, tail)| {
        let (seq, nonce) = tail.split_once('-')?;
        Some(
            lower_hex(ns, 32)
                && lower_hex(seq, 16)
                && lower_hex(nonce, 32)
                && u64::from_str_radix(seq, 16).is_ok_and(|n| n != 0),
        )
    }) == Some(true)
}

fn valid_directory(path: &str) -> bool {
    path.len() <= MAX_DIRECTORY && crate::sftp::canonical_path(path)
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredPane {
    pub slot: u8,
    pub profile_id: ProfileId,
    binding: String,
    /// Directory metadata only, captured from a current successful listing.
    /// Never sent to the shell; revalidated by the SFTP listing operation.
    pub directory: Option<String>,
}
impl StoredPane {
    pub fn from_saved(row: &SavedProfile, slot: u8, directory: Option<String>) -> io::Result<Self> {
        let pane = Self {
            slot,
            profile_id: row.id.clone(),
            binding: binding(row)?,
            directory,
        };
        pane.validate()?;
        Ok(pane)
    }
    fn validate(&self) -> io::Result<()> {
        if self.slot >= 4
            || !valid_id(&self.profile_id)
            || !lower_hex(&self.binding, 64)
            || self
                .directory
                .as_deref()
                .is_some_and(|p| !valid_directory(p))
        {
            return Err(invalid());
        }
        Ok(())
    }
    pub fn matches_saved_target(&self, row: &SavedProfile) -> io::Result<bool> {
        // Existing snapshots have row-only bindings; advanced routes must
        // never match a previously saved ordinary target.
        if !supports_snapshot_target(row) {
            return Ok(false);
        }
        Ok(self.profile_id == row.id && self.binding == binding(row)?)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredTab {
    pub layout: Layout,
    pub panes: Vec<StoredPane>,
    pub active_slot: u8,
}
impl StoredTab {
    fn validate(&self) -> io::Result<()> {
        let slots = self.layout.slots()?;
        if !slots.iter().copied().eq(self.panes.iter().map(|p| p.slot))
            || !slots.contains(&self.active_slot)
        {
            return Err(invalid());
        }
        for pane in &self.panes {
            pane.validate()?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceSnapshot {
    pub capture: Capture,
    /// Order is native tab order, not runtime/entity IDs.
    pub tabs: Vec<StoredTab>,
    pub active_tab: Option<usize>,
    /// Explicitly disclose tabs with no saved SSH identity instead of
    /// silently pretending to have persisted them.
    pub omitted_tabs: usize,
    pub files_visible: bool,
}
impl WorkspaceSnapshot {
    pub fn validate(&self) -> io::Result<()> {
        if self.tabs.len() > MAX_TABS
            || self.omitted_tabs > MAX_TABS
            || self.tabs.len().saturating_add(self.omitted_tabs) > MAX_TABS
            || self.active_tab.is_some_and(|i| i >= self.tabs.len())
            || self.files_visible && self.active_tab.is_none()
        {
            return Err(invalid());
        }
        let mut panes = 0usize;
        for tab in &self.tabs {
            tab.validate()?;
            panes = panes.checked_add(tab.panes.len()).ok_or_else(invalid)?;
        }
        if panes > MAX_PANES {
            return Err(invalid());
        }
        Ok(())
    }
    fn same_layout(&self, other: &Self) -> bool {
        self.tabs == other.tabs
            && self.active_tab == other.active_tab
            && self.omitted_tabs == other.omitted_tabs
            && self.files_visible == other.files_visible
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoadedWorkspace {
    version: u32,
    revision: String,
    pub current: Option<WorkspaceSnapshot>,
    pub previous: Option<WorkspaceSnapshot>,
}
impl LoadedWorkspace {
    fn validate(&self) -> io::Result<()> {
        if self.version != VERSION
            || !lower_hex(&self.revision, 32)
            || self.current.is_none() && self.previous.is_some()
        {
            return Err(invalid());
        }
        if let Some(current) = &self.current {
            current.validate()?;
        }
        if let Some(previous) = &self.previous {
            previous.validate()?;
        }
        Ok(())
    }
}

pub struct WorkspaceSnapshotStore {
    path: PathBuf,
}
impl WorkspaceSnapshotStore {
    pub fn at(path: PathBuf) -> io::Result<Self> {
        if !path.is_absolute() || path.file_name().is_none() {
            return Err(invalid());
        }
        ordinary_path(path.parent().ok_or_else(invalid)?, true)?;
        ordinary_path(&path, false)?;
        Ok(Self { path })
    }
    pub fn load(&self) -> io::Result<Option<LoadedWorkspace>> {
        ordinary_path(self.path.parent().ok_or_else(invalid)?, true)?;
        ordinary_path(&self.path, false)?;
        match self.path.symlink_metadata() {
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
        let bytes = crate::sftp::read_local_regular_bounded(&self.path, MAX_BYTES as u64)
            .map_err(|_| invalid())?;
        let loaded: LoadedWorkspace = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        loaded.validate()?;
        Ok(Some(loaded))
    }
    pub fn verify_loaded(&self, expected: Option<&LoadedWorkspace>) -> io::Result<()> {
        if self.load()?.as_ref() == expected {
            Ok(())
        } else {
            Err(stale())
        }
    }

    /// CAS on the exact previous whole document under the existing profile
    /// writer-lock mechanism, using a separate lock filename. No writers
    /// silently overwrite a newer layout. Corrupt/future data fails closed.
    pub fn save(
        &self,
        expected: Option<&LoadedWorkspace>,
        snapshot: WorkspaceSnapshot,
    ) -> io::Result<LoadedWorkspace> {
        snapshot.validate()?;
        let _lock = writer_lock(&self.path)?;
        let loaded = self.load()?;
        if loaded.as_ref() != expected {
            return Err(stale());
        }
        self.save_locked(loaded.as_ref(), snapshot)
    }

    // Caller holds the snapshot writer lock and has checked the exact document.
    // Used by persistent recording after policy -> snapshot admission.
    fn save_locked(
        &self,
        loaded: Option<&LoadedWorkspace>,
        snapshot: WorkspaceSnapshot,
    ) -> io::Result<LoadedWorkspace> {
        if let Some(old) = loaded
            && old.current.as_ref() == Some(&snapshot)
        {
            return Ok(old.clone());
        }
        let previous = loaded.and_then(|old| {
            if old
                .current
                .as_ref()
                .is_some_and(|current| current.same_layout(&snapshot))
            {
                old.previous.clone() // checkpoint -> clean capture, no duplicate backup
            } else {
                old.current.clone()
            }
        });
        self.persist(loaded, Some(snapshot), previous)
    }

    /// Explicit forget writes a new revision tombstone, not delete/recreate
    /// (avoids an ABA against another cooperating instance that saw missing).
    pub fn clear(&self, expected: Option<&LoadedWorkspace>) -> io::Result<LoadedWorkspace> {
        let _lock = writer_lock(&self.path)?;
        let loaded = self.load()?;
        if loaded.as_ref() != expected {
            return Err(stale());
        }
        self.persist(loaded.as_ref(), None, None)
    }

    // Lock held. One atomic file includes both copies.
    fn persist(
        &self,
        old: Option<&LoadedWorkspace>,
        current: Option<WorkspaceSnapshot>,
        previous: Option<WorkspaceSnapshot>,
    ) -> io::Result<LoadedWorkspace> {
        let revision = loop {
            let revision = format!("{:032x}", rand::random::<u128>());
            if !old.is_some_and(|doc| doc.revision == revision) {
                break revision;
            }
        };
        let next = LoadedWorkspace {
            version: VERSION,
            revision,
            current,
            previous,
        };
        next.validate()?;
        let bytes = serde_json::to_vec_pretty(&next).map_err(|_| invalid())?;
        if bytes.len() > MAX_BYTES {
            return Err(invalid());
        }
        let dir = self.path.parent().ok_or_else(invalid)?;
        let mut tmp = NamedTempFile::new_in(dir)?;
        tmp.write_all(&bytes)?;
        tmp.as_file().sync_all()?;
        ordinary_path(dir, true)?;
        ordinary_path(&self.path, false)?;
        self.verify_loaded(old)?;
        if old.is_some() {
            tmp.persist(&self.path)
        } else {
            tmp.persist_noclobber(&self.path)
        }
        .map_err(|e| e.error)?;
        // On Unix, make the directory entry durable as well. If this fails
        // after rename, caller must reload rather than assume no write.
        #[cfg(unix)]
        File::open(dir).and_then(|f| f.sync_all()).map_err(|_| {
            Error::other("工作区文件可能已保存，但无法确认目录持久化；请重新读取。")
        })?;
        Ok(next)
    }
}

/// Fresh catalog lookup; no delayed lookups by label and no runtime session
/// objects ever enter the disk model. The current row is in-memory review data.
pub enum Candidate {
    Ready(Box<SavedProfile>),
    Missing,
    Changed,
}
pub struct ReviewedTab {
    pub snapshot: StoredTab,
    pub candidates: Vec<Candidate>,
}
impl ReviewedTab {
    pub fn ready(&self) -> bool {
        self.candidates.len() == self.snapshot.panes.len()
            && self
                .candidates
                .iter()
                .all(|p| matches!(p, Candidate::Ready(_)))
    }
}

pub struct WorkspaceReview {
    pub snapshot: WorkspaceSnapshot,
    pub tabs: Vec<ReviewedTab>,
}
pub struct ApprovedTab {
    pub snapshot_index: usize,
    pub snapshot: StoredTab,
    pub rows: Vec<SavedProfile>,
}
pub struct ApprovedWorkspace {
    pub tabs: Vec<ApprovedTab>,
    /// Index in selected tab order; absent means start from the home/review UI.
    pub active_tab: Option<usize>,
    pub files_visible: bool,
}
impl WorkspaceReview {
    /// User must have reviewed the exact eligible tab(s). Reject a partially
    /// resolvable split instead of silently substituting another profile or
    /// changing geometry. Duplicate use of one ProfileId across slots is legal.
    pub fn select(&self, selected: &[usize]) -> io::Result<ApprovedWorkspace> {
        let ids: BTreeSet<usize> = selected.iter().copied().collect();
        if ids.len() != selected.len() || ids.is_empty() {
            return Err(stale());
        }
        let mut tabs = Vec::new();
        let mut count = 0;
        let mut active_tab = None;
        for (index, tab) in self
            .tabs
            .iter()
            .enumerate()
            .filter(|(i, _)| ids.contains(i))
        {
            if !tab.ready() {
                return Err(stale());
            }
            let rows: Vec<_> = tab
                .candidates
                .iter()
                .filter_map(|p| match p {
                    Candidate::Ready(row) => Some(row.as_ref().clone()),
                    _ => None,
                })
                .collect();
            count += rows.len();
            if count > MAX_REVIEW_PANES {
                return Err(stale());
            }
            if self.snapshot.active_tab == Some(index) {
                active_tab = Some(tabs.len());
            }
            tabs.push(ApprovedTab {
                snapshot_index: index,
                snapshot: tab.snapshot.clone(),
                rows,
            });
        }
        if tabs.len() != ids.len() {
            return Err(stale());
        }
        Ok(ApprovedWorkspace {
            tabs,
            active_tab,
            files_visible: active_tab.is_some() && self.snapshot.files_visible,
        })
    }
}

/// Project one immutable, already-read catalog onto a validated snapshot.
fn review_workspace_rows(
    snapshot: &WorkspaceSnapshot,
    current: &[SavedProfile],
) -> io::Result<WorkspaceReview> {
    snapshot.validate()?;
    let mut tabs = Vec::new();
    for tab in &snapshot.tabs {
        let mut candidates = Vec::new();
        for pane in &tab.panes {
            let candidate = match current.iter().find(|row| row.id == pane.profile_id) {
                Some(row) if pane.matches_saved_target(row)? => {
                    Candidate::Ready(Box::new(row.clone()))
                }
                Some(_) => Candidate::Changed, // user must choose fresh target separately
                None => Candidate::Missing,
            };
            candidates.push(candidate);
        }
        tabs.push(ReviewedTab {
            snapshot: tab.clone(),
            candidates,
        });
    }
    Ok(WorkspaceReview {
        snapshot: snapshot.clone(),
        tabs,
    })
}

impl ProfileStore {
    pub fn workspace_snapshot_store(&self) -> io::Result<WorkspaceSnapshotStore> {
        WorkspaceSnapshotStore::at(self.path.with_file_name("workspace.json"))
    }

    pub fn review_workspace(&self, snapshot: &WorkspaceSnapshot) -> io::Result<WorkspaceReview> {
        snapshot.validate()?;
        ordinary_path(self.path.parent().ok_or_else(invalid)?, true)?;
        ordinary_path(&self.path, false)?;
        let current = match read_profiles(&self.path)? {
            DiskDocument::Current(doc) => doc.profiles,
            DiskDocument::Missing => Vec::new(),
            _ => return Err(stale()), // no migration/rewrite from the review path
        };
        review_workspace_rows(snapshot, &current)
    }

    /// Run immediately before hydration/each manual admission. Existing
    /// verify_records compares against ONE fresh atomic catalog read.
    pub fn verify_workspace_tabs(&self, approved: &ApprovedWorkspace) -> io::Result<()> {
        let rows = approved
            .tabs
            .iter()
            .flat_map(|t| t.rows.iter().cloned())
            .collect::<Vec<_>>();
        if rows.is_empty()
            || rows.len() > MAX_REVIEW_PANES
            || approved
                .active_tab
                .is_some_and(|i| i >= approved.tabs.len())
            || approved.files_visible && approved.active_tab.is_none()
            || approved
                .tabs
                .windows(2)
                .any(|w| w[0].snapshot_index >= w[1].snapshot_index)
        {
            return Err(stale());
        }
        for tab in &approved.tabs {
            tab.snapshot.validate()?;
            if tab.rows.len() != tab.snapshot.panes.len() {
                return Err(stale());
            }
            for (pane, row) in tab.snapshot.panes.iter().zip(&tab.rows) {
                if !pane.matches_saved_target(row)? {
                    return Err(stale());
                }
            }
        }
        self.verify_records(&rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Fingerprint,
        profiles::{Profile, ProfileAuth},
    };
    use std::fs;

    fn profile(label: &str) -> Profile {
        Profile {
            label: label.into(),
            address: "dev.example.invalid:2222".into(),
            user: "Tester".into(),
            auth: ProfileAuth::Password,
            identity: None,
            host_key: Fingerprint::Sha256([7; 32]).to_string(),
            proxy: None,
            jump_profile_id: None,
            vault_password_ref: None,
            advanced: None,
            initial_dir: None,
        }
    }
    fn create_profiles(tmp: &tempfile::TempDir) -> (ProfileStore, SavedProfile, SavedProfile) {
        let mut p = ProfileStore::at(tmp.path().join("profiles.json")).unwrap();
        let id_a = p.insert_with_id(profile("A")).unwrap();
        let id_b = p.insert_with_id(profile("B")).unwrap();
        let a = p.get_by_id(&id_a).unwrap().clone();
        let b = p.get_by_id(&id_b).unwrap().clone();
        (p, a, b)
    }
    fn dual(a: &SavedProfile, b: &SavedProfile) -> WorkspaceSnapshot {
        WorkspaceSnapshot {
            capture: Capture::Checkpoint,
            tabs: vec![StoredTab {
                layout: Layout::Dual {
                    stacked: true,
                    ratio: Ratio::from_view(0.63).unwrap(),
                    promoted_slots: Some([0, 2]),
                },
                panes: vec![
                    StoredPane::from_saved(a, 0, Some("/中文目录".into())).unwrap(),
                    StoredPane::from_saved(b, 2, None).unwrap(),
                ],
                active_slot: 2,
            }],
            active_tab: Some(0),
            omitted_tabs: 1,
            files_visible: true,
        }
    }
    #[test]
    fn changing_proxy_route_invalidates_snapshot_and_forward_rule_binding() {
        use crate::proxy::{ProxyKind, ProxyRoute};
        let tmp = tempfile::tempdir().unwrap();
        let (_, mut row, _) = create_profiles(&tmp);
        let direct = binding(&row).unwrap();
        row.profile.label = "renamed".into();
        assert_eq!(binding(&row).unwrap(), direct);
        row.profile.proxy = Some(Box::new(ProxyRoute {
            kind: ProxyKind::HttpConnect,
            address: "proxy.invalid:8080".into(),
            auth_mode: crate::proxy::ProxyAuthMode::NoAuth,
        }));
        let proxy = binding(&row).unwrap();
        assert_ne!(proxy, direct);
        row.profile.label = "renamed again".into();
        assert_eq!(binding(&row).unwrap(), proxy);
        row.profile.proxy.as_mut().unwrap().auth_mode = crate::proxy::ProxyAuthMode::UserPassword;
        assert_ne!(binding(&row).unwrap(), proxy);
        row.profile.proxy.as_mut().unwrap().auth_mode = crate::proxy::ProxyAuthMode::NoAuth;
        assert_eq!(binding(&row).unwrap(), proxy);
        row.profile.proxy.as_mut().unwrap().kind = ProxyKind::Socks5;
        assert_ne!(binding(&row).unwrap(), proxy);
        row.profile.proxy = None;
        assert_eq!(binding(&row).unwrap(), direct);
    }

    #[test]
    fn atomic_reopen_backup_and_cas_tombstone() {
        let tmp = tempfile::tempdir().unwrap();
        let (p, a, b) = create_profiles(&tmp);
        let s = p.workspace_snapshot_store().unwrap();
        let other = p.workspace_snapshot_store().unwrap();
        assert!(s.load().unwrap().is_none());
        let first = s.save(None, dual(&a, &b)).unwrap();
        assert_eq!(other.load().unwrap(), Some(first.clone()));
        assert!(other.save(None, dual(&a, &b)).is_err());
        let mut snapshot = dual(&a, &b);
        snapshot.tabs[0].active_slot = 0;
        let second = s.save(Some(&first), snapshot.clone()).unwrap();
        assert_eq!(second.previous, first.current);
        let old = second.clone();
        snapshot.capture = Capture::CleanExit;
        let clean = s.save(Some(&second), snapshot).unwrap();
        assert_eq!(clean.previous, second.previous);
        assert!(other.clear(Some(&old)).is_err());
        let tombstone = other.clear(Some(&clean)).unwrap();
        assert!(tombstone.current.is_none() && tombstone.previous.is_none());
        assert!(s.save(None, dual(&a, &b)).is_err());
        assert!(s.save(Some(&clean), dual(&a, &b)).is_err());
        assert!(s.save(Some(&tombstone), dual(&a, &b)).is_ok());
    }

    #[test]
    fn profile_rename_same_id_but_changed_target_deleted_and_recreated_are_blocked() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut p, a, b) = create_profiles(&tmp);
        let snapshot = dual(&a, &b);
        let review = p.review_workspace(&snapshot).unwrap();
        let approved = review.select(&[0]).unwrap();
        p.verify_workspace_tabs(&approved).unwrap();
        // A second pane may deliberately target the same stable profile.
        let repeated = dual(&a, &a);
        assert!(p.review_workspace(&repeated).unwrap().select(&[0]).is_ok());
        let mut renamed = a.profile.clone();
        renamed.label = "A renamed".into();
        p.save(&a, renamed).unwrap();
        // Any pre-rename in-memory approval is stale, but a new review
        // recognizes the stable identity with unchanged target digest.
        assert!(p.verify_workspace_tabs(&approved).is_err());
        let new_review = p.review_workspace(&snapshot).unwrap();
        let renamed = new_review.select(&[0]).unwrap();
        p.verify_workspace_tabs(&renamed).unwrap();
        assert_eq!(renamed.tabs[0].rows[0].id, a.id);
        let current = p.get_by_id(&a.id).unwrap().clone();
        let mut edited = current.profile.clone();
        edited.address = "other.example.invalid:2222".into();
        p.save(&current, edited).unwrap();
        let changed = p.review_workspace(&snapshot).unwrap();
        assert!(matches!(changed.tabs[0].candidates[0], Candidate::Changed));
        assert!(changed.select(&[0]).is_err()); // B stays ready, whole split blocked
        assert!(p.verify_workspace_tabs(&renamed).is_err());
        let edited = p.get_by_id(&a.id).unwrap().clone();
        p.remove(&edited).unwrap();
        let recreated = p.insert_with_id(a.profile.clone()).unwrap();
        assert_ne!(a.id, recreated);
        let missing = p.review_workspace(&snapshot).unwrap();
        assert!(matches!(missing.tabs[0].candidates[0], Candidate::Missing));
        assert!(missing.select(&[0]).is_err());
    }

    #[test]
    fn quad_three_sparse_slots_and_active_are_validated_exactly() {
        let tmp = tempfile::tempdir().unwrap();
        let (_, a, b) = create_profiles(&tmp);
        let mut snapshot = dual(&a, &b);
        let tab = &mut snapshot.tabs[0];
        tab.layout = Layout::Quad {
            ratios: [Ratio(5000), Ratio(6300), Ratio(2000)],
            absent_slot: Some(1),
        };
        tab.panes.push(StoredPane::from_saved(&a, 3, None).unwrap());
        assert!(snapshot.validate().is_ok());
        let mut broken = snapshot.clone();
        broken.tabs[0].active_slot = 1;
        assert!(broken.validate().is_err());
        let mut broken = snapshot.clone();
        broken.tabs[0].panes.swap(0, 1);
        assert!(broken.validate().is_err());
        let mut broken = snapshot.clone();
        broken.tabs[0].layout = Layout::Quad {
            ratios: [Ratio(0), Ratio(6300), Ratio(2000)],
            absent_slot: Some(1),
        };
        assert!(broken.validate().is_err());
        let mut broken = snapshot.clone();
        broken.tabs[0].panes[0].directory = Some("/a/../b".into());
        assert!(broken.validate().is_err());
        assert!(Ratio::from_view(f32::NAN).is_err());
    }

    #[test]
    fn strict_codec_refuses_unknown_secret_fields_version_and_overlimit_without_rewrite() {
        let tmp = tempfile::tempdir().unwrap();
        let (p, a, b) = create_profiles(&tmp);
        let s = p.workspace_snapshot_store().unwrap();
        let valid = s.save(None, dual(&a, &b)).unwrap();
        let raw = fs::read(&s.path).unwrap();
        let text = String::from_utf8(raw.clone()).unwrap();
        for marker in [
            "Tester",
            "dev.example.invalid",
            "password",
            "host_key",
            "session_id",
            "private_key",
        ] {
            assert!(!text.contains(marker), "{marker}");
        }
        let mut unknown = serde_json::to_value(&valid).unwrap();
        unknown["current"]["tabs"][0]["panes"][0]["password"] = "synthetic-secret".into();
        let unknown = serde_json::to_vec(&unknown).unwrap();
        fs::write(&s.path, &unknown).unwrap();
        assert!(s.load().is_err());
        assert!(s.save(Some(&valid), dual(&a, &b)).is_err());
        assert_eq!(fs::read(&s.path).unwrap(), unknown);
        let mut future = serde_json::to_value(&valid).unwrap();
        future["version"] = 2.into();
        let future = serde_json::to_vec(&future).unwrap();
        fs::write(&s.path, &future).unwrap();
        assert!(s.load().is_err());
        assert!(s.clear(Some(&valid)).is_err());
        assert_eq!(fs::read(&s.path).unwrap(), future);
        fs::write(&s.path, vec![b'x'; MAX_BYTES + 1]).unwrap();
        assert!(s.load().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_symlink_is_refused_without_changing_referent() {
        let tmp = tempfile::tempdir().unwrap();
        let (p, a, b) = create_profiles(&tmp);
        let s = p.workspace_snapshot_store().unwrap();
        let target = tmp.path().join("unrelated");
        fs::write(&target, "do not change").unwrap();
        std::os::unix::fs::symlink(&target, &s.path).unwrap();
        assert!(s.load().is_err());
        assert!(s.save(None, dual(&a, &b)).is_err());
        assert_eq!(fs::read_to_string(target).unwrap(), "do not change");
    }
}
