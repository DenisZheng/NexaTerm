//! Explicit native-only workspace startup policy. Read-only preparation and
//! consumption of an exact startup snapshot produce inert SSH target metadata,
//! never a connection, credential read, process, or terminal input.
pub mod recording;
use super::{ApprovedWorkspace, LoadedWorkspace, MAX_REVIEW_PANES, review_workspace_rows, stale};
use crate::{
    Target,
    profiles::{
        Catalog, DiskDocument, ProfileStore, lower_hex, ordinary_path, read_profiles, writer_lock,
    },
};
use serde::{Deserialize, Serialize};
use std::{
    io::{self, Error, ErrorKind, Write},
    path::{Component, Path, PathBuf},
};
use tempfile::NamedTempFile;

const FILE: &str = "workspace-policy.json";
const SCHEMA: &str = "nexaterm-native-workspace-policy";
const VERSION: u32 = 1;
const MAX_BYTES: u64 = 4096;

/// Independent, explicit opt-ins. Existing or missing legacy UI preferences
/// cannot enable either flag. Neither flag permits any automatic connection.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspacePolicy {
    pub restore_parked_on_launch: bool,
    pub record_layouts: bool,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    schema: String,
    version: u32,
    revision: String,
    settings: WorkspacePolicy,
}

impl Document {
    fn new(settings: WorkspacePolicy, old: Option<&Self>) -> Self {
        let revision = loop {
            let next = format!("{:032x}", rand::random::<u128>());
            if old.is_none_or(|old| old.revision != next) {
                break next;
            }
        };
        Self {
            schema: SCHEMA.into(),
            version: VERSION,
            revision,
            settings,
        }
    }

    fn validate(&self) -> io::Result<()> {
        if self.schema != SCHEMA || self.version != VERSION || !lower_hex(&self.revision, 32) {
            return Err(bad());
        }
        Ok(())
    }
}

fn invalid() -> Error {
    Error::new(
        ErrorKind::InvalidInput,
        "invalid native workspace policy path",
    )
}
fn bad() -> Error {
    Error::new(
        ErrorKind::InvalidData,
        "invalid or unsupported native workspace policy; original retained",
    )
}
fn policy_stale() -> Error {
    Error::new(
        ErrorKind::WouldBlock,
        "native workspace policy changed; reload and review",
    )
}

fn validate_path(path: &Path) -> io::Result<()> {
    if !path.is_absolute()
        || path.file_name().and_then(|n| n.to_str()) != Some(FILE)
        || path.components().any(|c| c == Component::ParentDir)
        || path
            .to_str()
            .is_none_or(|s| s.chars().any(char::is_control))
    {
        return Err(invalid());
    }
    #[cfg(windows)]
    {
        use std::path::Prefix;
        if !matches!(path.components().next(),Some(Component::Prefix(p)) if matches!(p.kind(),Prefix::Disk(_)|Prefix::VerbatimDisk(_)))
            || path.components().any(|c| matches!(c,Component::Normal(part) if part.to_str().is_none_or(|p|p.contains(':'))))
        {
            return Err(invalid());
        }
    }
    Ok(())
}
fn read(path: &Path) -> io::Result<Option<Document>> {
    ordinary_path(path.parent().ok_or_else(invalid)?, true)?;
    ordinary_path(path, false)?;
    match path.symlink_metadata() {
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    let bytes = crate::sftp::read_local_regular_bounded(path, MAX_BYTES).map_err(|_| bad())?;
    let document: Document = serde_json::from_slice(&bytes).map_err(|_| bad())?;
    document.validate()?;
    Ok(Some(document))
}

/// Exact observed policy document, separate from ui-preferences.json and
/// workspace.json. Loading never creates, upgrades, repairs or writes.
pub struct WorkspacePolicyStore {
    path: PathBuf,
    doc: Option<Document>,
}
impl WorkspacePolicyStore {
    pub fn at(path: PathBuf) -> io::Result<Self> {
        validate_path(&path)?;
        let doc = read(&path)?;
        Ok(Self { path, doc })
    }
    pub fn settings(&self) -> WorkspacePolicy {
        self.doc
            .as_ref()
            .map_or_else(WorkspacePolicy::default, |doc| doc.settings)
    }
    pub fn revision(&self) -> Option<&str> {
        self.doc.as_ref().map(|doc| doc.revision.as_str())
    }
    pub fn reload(&mut self) -> io::Result<()> {
        *self = Self::at(self.path.clone())?;
        Ok(())
    }

    /// Check the exact prior document (not just the booleans). In particular a
    /// cooperating disable/re-enable does not revive an old prepared startup.
    pub fn verify(&self) -> io::Result<()> {
        if read(&self.path)? == self.doc {
            Ok(())
        } else {
            Err(policy_stale())
        }
    }

    /// Explicit exact CAS. A stale writer never repairs or overwrites newer,
    /// malformed or unexpectedly removed policy. Unknown durability after
    /// rename requires reload, not a success or retry assumption.
    pub fn save(&mut self, settings: WorkspacePolicy) -> io::Result<()> {
        let _guard = writer_lock(&self.path)?;
        self.verify()?;
        if self
            .doc
            .as_ref()
            .is_some_and(|doc| doc.settings == settings)
        {
            return Ok(());
        }
        let next = Document::new(settings, self.doc.as_ref());
        let bytes = serde_json::to_vec_pretty(&next).map_err(|_| bad())?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(bad());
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
        .map_err(|error| error.error)?;
        #[cfg(unix)]
        std::fs::File::open(dir)
            .and_then(|file| file.sync_all())
            .map_err(|_| {
                Error::other("workspace policy may have been saved; durability unknown, reload")
            })?;
        self.doc = Some(next);
        Ok(())
    }
}

/// A manual review may still select valid complete tabs. A startup plan never
/// chooses a previous checkpoint or a partial subset automatically.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StartupBlock {
    NoCurrent,
    Empty,
    OmittedTabs,
    StoredDirectory,
    TooManyPanes,
    MissingCatalog,
    UnreadyTabs,
}
pub enum StartupPlan {
    Disabled,
    Manual(StartupBlock),
    Ready(Box<PreparedStartup>),
}

/// Move-only review ticket. The whole catalog is frozen here, not only its
/// selected rows; V6 monotonic revisions detect cooperating edit/revert ABA.
/// No raw credentials are contained in the saved profile metadata.
pub struct PreparedStartup {
    profile_path: PathBuf,
    catalog: Catalog,
    policy: WorkspacePolicyStore,
    snapshot: LoadedWorkspace,
    approved: ApprovedWorkspace,
}

/// Verified inert metadata for the existing parked workspace hydration path.
/// The desktop must still gate the actual window/epoch/empty workspace. This
/// is not authorization for starting a worker or reading a private key.
pub struct VerifiedStartup {
    approved: ApprovedWorkspace,
    targets: Vec<Vec<Target>>,
    snapshot: LoadedWorkspace,
    policy: WorkspacePolicyStore,
}
impl VerifiedStartup {
    pub fn into_parts(
        self,
    ) -> (
        ApprovedWorkspace,
        Vec<Vec<Target>>,
        LoadedWorkspace,
        WorkspacePolicyStore,
    ) {
        (self.approved, self.targets, self.snapshot, self.policy)
    }
}

impl ProfileStore {
    pub fn workspace_policy_store(&self) -> io::Result<WorkspacePolicyStore> {
        WorkspacePolicyStore::at(self.path.with_file_name(FILE))
    }

    /// Read-only preparation; only ordinary current, fully restorable
    /// snapshots are eligible. An explicit disabled policy reads no snapshot.
    pub fn prepare_startup_restore(&self) -> io::Result<StartupPlan> {
        let policy = self.workspace_policy_store()?;
        if !policy.settings().restore_parked_on_launch {
            return Ok(StartupPlan::Disabled);
        }

        let store = self.workspace_snapshot_store()?;
        let Some(snapshot) = store.load()? else {
            return Ok(StartupPlan::Manual(StartupBlock::NoCurrent));
        };
        let Some(current) = snapshot.current.as_ref() else {
            return Ok(StartupPlan::Manual(StartupBlock::NoCurrent));
        };
        if current.omitted_tabs != 0 {
            return Ok(StartupPlan::Manual(StartupBlock::OmittedTabs));
        }
        if current.tabs.is_empty() {
            return Ok(StartupPlan::Manual(StartupBlock::Empty));
        }
        if current
            .tabs
            .iter()
            .flat_map(|tab| &tab.panes)
            .any(|pane| pane.directory.is_some())
        {
            return Ok(StartupPlan::Manual(StartupBlock::StoredDirectory));
        }
        if current
            .tabs
            .iter()
            .map(|tab| tab.panes.len())
            .sum::<usize>()
            > MAX_REVIEW_PANES
        {
            return Ok(StartupPlan::Manual(StartupBlock::TooManyPanes));
        }
        ordinary_path(self.path.parent().ok_or_else(invalid)?, true)?;
        ordinary_path(&self.path, false)?;
        let catalog = match read_profiles(&self.path)? {
            DiskDocument::Current(catalog) => catalog,
            DiskDocument::Missing => return Ok(StartupPlan::Manual(StartupBlock::MissingCatalog)),
            _ => return Err(stale()),
        };
        // The caller's loaded catalog must still describe the same disk
        // snapshot; do not hydrate against a stale organizer projection.
        if catalog != self.doc {
            return Err(stale());
        }
        let review = review_workspace_rows(current, &catalog.profiles)?;
        if review.tabs.iter().any(|tab| !tab.ready()) {
            return Ok(StartupPlan::Manual(StartupBlock::UnreadyTabs));
        }
        let selected = (0..review.tabs.len()).collect::<Vec<_>>();
        let approved = review.select(&selected)?;
        store.verify_loaded(Some(&snapshot))?;
        policy.verify()?;
        Ok(StartupPlan::Ready(Box::new(PreparedStartup {
            profile_path: self.path.clone(),
            catalog,
            policy,
            snapshot,
            approved,
        })))
    }
}

impl PreparedStartup {
    /// Consumes exactly this review. No partial hydration or receiver choice.
    /// Rechecks cooperating policy/catalog/snapshot immediately before handing
    /// inert targets to the UI. A later manual pane connection still rechecks
    /// its current profile and actual visible layout.
    pub fn verify(self, profiles: &ProfileStore) -> io::Result<VerifiedStartup> {
        if profiles.path != self.profile_path || !self.policy.settings().restore_parked_on_launch {
            return Err(stale());
        }
        self.policy.verify()?;
        profiles
            .workspace_snapshot_store()?
            .verify_loaded(Some(&self.snapshot))?;
        ordinary_path(profiles.path.parent().ok_or_else(invalid)?, true)?;
        ordinary_path(&profiles.path, false)?;
        let DiskDocument::Current(current) = read_profiles(&profiles.path)? else {
            return Err(stale());
        };
        if current != self.catalog || current != profiles.doc {
            return Err(stale());
        }
        profiles.verify_workspace_tabs(&self.approved)?;
        let targets = self
            .approved
            .tabs
            .iter()
            .map(|tab| {
                tab.rows
                    .iter()
                    .map(|row| row.profile.target())
                    .collect::<io::Result<Vec<_>>>()
            })
            .collect::<io::Result<Vec<_>>>()?;
        // Recheck all independently stored sources once more; this is not an
        // atomic cross-file transaction and cannot prevent later external edits.
        let DiskDocument::Current(current) = read_profiles(&profiles.path)? else {
            return Err(stale());
        };
        if current != self.catalog {
            return Err(stale());
        }
        profiles
            .workspace_snapshot_store()?
            .verify_loaded(Some(&self.snapshot))?;
        self.policy.verify()?;
        Ok(VerifiedStartup {
            approved: self.approved,
            targets,
            snapshot: self.snapshot,
            policy: self.policy,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        Candidate, Capture, Layout, Ratio, StoredPane, StoredTab, WorkspaceSnapshot,
    };
    use super::*;
    use crate::{
        Fingerprint,
        profiles::{Profile, ProfileAuth, SavedProfile},
        vault::SecretRef,
    };
    use std::fs;

    fn root(dir: &tempfile::TempDir) -> PathBuf {
        // Windows canonicalize returns a verbatim path, intentionally refused
        // by ordinary private-key path validation. Use the existing ordinary
        // absolute temp directory there; retain canonical Unix paths.
        #[cfg(windows)]
        {
            let path = dir.path().to_path_buf();
            assert!(path.is_absolute());
            path
        }
        #[cfg(not(windows))]
        {
            dir.path().canonicalize().unwrap()
        }
    }
    fn profile(label: &str, port: u16) -> Profile {
        Profile {
            label: label.into(),
            address: format!("fixture.invalid:{port}"),
            user: "fixture".into(),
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
    pub(super) fn fixture() -> (tempfile::TempDir, ProfileStore, SavedProfile, SavedProfile) {
        let dir = tempfile::tempdir().unwrap();
        let mut store = ProfileStore::at(root(&dir).join("profiles.json")).unwrap();
        let a = store.insert_with_id(profile("A", 2221)).unwrap();
        let b = store.insert_with_id(profile("B", 2222)).unwrap();
        let a = store.get_by_id(&a).unwrap().clone();
        let b = store.get_by_id(&b).unwrap().clone();
        (dir, store, a, b)
    }
    pub(super) fn single(a: &SavedProfile) -> WorkspaceSnapshot {
        WorkspaceSnapshot {
            capture: Capture::Checkpoint,
            tabs: vec![StoredTab {
                layout: Layout::Single,
                panes: vec![StoredPane::from_saved(a, 0, None).unwrap()],
                active_slot: 0,
            }],
            active_tab: Some(0),
            omitted_tabs: 0,
            files_visible: true,
        }
    }
    fn mixed(a: &SavedProfile, b: &SavedProfile) -> WorkspaceSnapshot {
        let mut snapshot = single(a);
        snapshot.tabs.push(StoredTab {
            layout: Layout::Dual {
                stacked: false,
                ratio: Ratio::from_view(0.63).unwrap(),
                promoted_slots: Some([0, 2]),
            },
            panes: vec![
                StoredPane::from_saved(a, 0, None).unwrap(),
                StoredPane::from_saved(b, 2, None).unwrap(),
            ],
            active_slot: 2,
        });
        snapshot.tabs.push(StoredTab {
            layout: Layout::Quad {
                ratios: [
                    Ratio::from_view(0.6).unwrap(),
                    Ratio::from_view(0.3).unwrap(),
                    Ratio::from_view(0.8).unwrap(),
                ],
                absent_slot: Some(1),
            },
            panes: vec![
                StoredPane::from_saved(b, 0, None).unwrap(),
                StoredPane::from_saved(a, 2, None).unwrap(),
                StoredPane::from_saved(a, 3, None).unwrap(),
            ],
            active_slot: 3,
        });
        snapshot.active_tab = Some(2);
        snapshot
    }
    fn enable(store: &ProfileStore) -> WorkspacePolicyStore {
        let mut policy = store.workspace_policy_store().unwrap();
        policy
            .save(WorkspacePolicy {
                restore_parked_on_launch: true,
                record_layouts: false,
            })
            .unwrap();
        policy
    }
    pub(super) fn save(store: &ProfileStore, snapshot: WorkspaceSnapshot) -> LoadedWorkspace {
        let store = store.workspace_snapshot_store().unwrap();
        let expected = store.load().unwrap();
        store.save(expected.as_ref(), snapshot).unwrap()
    }
    fn ready(store: &ProfileStore) -> Box<PreparedStartup> {
        let StartupPlan::Ready(plan) = store.prepare_startup_restore().unwrap() else {
            panic!("fully restorable fixture should produce a startup plan");
        };
        plan
    }

    #[test]
    fn default_inert_and_exact_policy_cas_no_implicit_creation() {
        let (dir, store, a, _) = fixture();
        let path = root(&dir).join(FILE);
        let mut first = store.workspace_policy_store().unwrap();
        let mut second = store.workspace_policy_store().unwrap();
        assert_eq!(first.settings(), WorkspacePolicy::default());
        assert!(first.revision().is_none() && !path.exists());
        let saved = save(&store, single(&a));
        assert!(matches!(
            store.prepare_startup_restore().unwrap(),
            StartupPlan::Disabled
        ));
        assert!(!path.exists());
        let record_only = WorkspacePolicy {
            record_layouts: true,
            ..WorkspacePolicy::default()
        };
        first.save(record_only).unwrap();
        assert!(second.save(record_only).is_err());
        second.reload().unwrap();
        assert_eq!(second.settings(), record_only);
        assert!(matches!(
            store.prepare_startup_restore().unwrap(),
            StartupPlan::Disabled
        ));
        let first_revision = first.revision().unwrap().to_owned();
        let both = WorkspacePolicy {
            restore_parked_on_launch: true,
            record_layouts: true,
        };
        second.save(both).unwrap();
        second.save(record_only).unwrap();
        assert_ne!(first_revision, second.revision().unwrap());
        assert!(
            first.verify().is_err(),
            "edit/revert must not revive an old policy receipt"
        );
        assert_eq!(
            store.workspace_snapshot_store().unwrap().load().unwrap(),
            Some(saved)
        );
    }

    #[test]
    fn bad_policy_never_repaired_or_used_as_opt_in() {
        let (dir, store, _, _) = fixture();
        let mut policy = enable(&store);
        let path = root(&dir).join(FILE);
        let raw = fs::read(&path).unwrap();
        for content in [
            br#"{"schema":"nexaterm-native-workspace-policy","version":2,"revision":"00000000000000000000000000000000","settings":{"restore_parked_on_launch":true,"record_layouts":true}}"#.to_vec(),
            br#"{"schema":"nexaterm-native-workspace-policy","version":1,"revision":"00000000000000000000000000000000","settings":{"restore_parked_on_launch":true,"record_layouts":true,"reopen_terminal":true}}"#.to_vec(),
            vec![b'x'; MAX_BYTES as usize + 1],
        ] {
            fs::write(&path, &content).unwrap();
            assert!(store.prepare_startup_restore().is_err());
            assert!(policy.save(WorkspacePolicy::default()).is_err());
            assert_eq!(fs::read(&path).unwrap(), content);
        }
        fs::write(&path, raw).unwrap();
        assert!(policy.verify().is_ok());
        fs::remove_file(&path).unwrap();
        assert!(policy.save(WorkspacePolicy::default()).is_err());
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn policy_refuses_symlink_and_special_path_without_reading_referent() {
        let (dir, store, _, _) = fixture();
        let root = root(&dir);
        let path = root.join(FILE);
        let referent = root.join("other");
        fs::write(&referent, b"fixture").unwrap();
        std::os::unix::fs::symlink(&referent, &path).unwrap();
        assert!(store.workspace_policy_store().is_err());
        assert_eq!(fs::read(&referent).unwrap(), b"fixture");
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(store.workspace_policy_store().is_err());
        assert!(path.is_dir());
        #[cfg(target_os = "linux")]
        {
            fs::remove_dir(&path).unwrap();
            rustix::fs::mknodat(
                rustix::fs::CWD,
                &path,
                rustix::fs::FileType::Fifo,
                rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
                0,
            )
            .unwrap();
            assert!(store.workspace_policy_store().is_err());
        }
    }

    #[test]
    fn verified_startup_keeps_exact_layout_and_inert_targets_without_saving() {
        let (dir, mut store, a, b) = fixture();
        let policy = enable(&store);
        let snapshot = mixed(&a, &b);
        let loaded = save(&store, snapshot.clone());
        let policy_bytes = fs::read(root(&dir).join(FILE)).unwrap();
        let snapshot_bytes = fs::read(root(&dir).join("workspace.json")).unwrap();

        // A new review may describe a label-only rename, but not a previously
        // frozen review. The on-disk binding retains the exact stable ID.
        let old = ready(&store);
        let mut renamed = a.profile.clone();
        renamed.label = "renamed A".into();
        store.save(&a, renamed).unwrap();
        assert!(old.verify(&store).is_err());
        let verified = ready(&store).verify(&store).unwrap();
        let (approved, targets, baseline, verified_policy) = verified.into_parts();
        assert_eq!(approved.active_tab, Some(2));
        assert!(approved.files_visible);
        assert_eq!(baseline, loaded);
        assert_eq!(verified_policy.revision(), policy.revision());
        assert!(verified_policy.verify().is_ok());
        assert_eq!(approved.tabs.len(), 3);
        for (approved, original) in approved.tabs.iter().zip(snapshot.tabs) {
            assert_eq!(approved.snapshot, original);
        }
        assert_eq!(
            targets.iter().map(Vec::len).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert_eq!(targets[1][1].address, b.profile.address);
        assert_eq!(approved.tabs[0].rows[0].profile.label, "renamed A");
        assert_eq!(fs::read(root(&dir).join(FILE)).unwrap(), policy_bytes);
        assert_eq!(
            fs::read(root(&dir).join("workspace.json")).unwrap(),
            snapshot_bytes
        );
    }

    #[test]
    fn startup_manual_blocks_empty_omitted_old_directory_oversize_and_changed_profile() {
        let (_dir, mut store, a, b) = fixture();
        let _ = enable(&store);
        assert!(matches!(
            store.prepare_startup_restore().unwrap(),
            StartupPlan::Manual(StartupBlock::NoCurrent)
        ));
        let initial = save(&store, mixed(&a, &b));
        let mut empty = single(&a);
        empty.tabs.clear();
        empty.active_tab = None;
        empty.files_visible = false;
        let current = save(&store, empty);
        assert_eq!(current.previous, initial.current);
        assert!(matches!(
            store.prepare_startup_restore().unwrap(),
            StartupPlan::Manual(StartupBlock::Empty)
        ));
        let mut omitted = single(&a);
        omitted.omitted_tabs = 1;
        save(&store, omitted);
        assert!(matches!(
            store.prepare_startup_restore().unwrap(),
            StartupPlan::Manual(StartupBlock::OmittedTabs)
        ));
        let mut directory = single(&a);
        directory.tabs[0].panes[0].directory = Some("/old-directory".into());
        save(&store, directory);
        assert!(matches!(
            store.prepare_startup_restore().unwrap(),
            StartupPlan::Manual(StartupBlock::StoredDirectory)
        ));
        let mut large = single(&a);
        large.tabs = vec![large.tabs[0].clone(); MAX_REVIEW_PANES + 1];
        save(&store, large);
        assert!(matches!(
            store.prepare_startup_restore().unwrap(),
            StartupPlan::Manual(StartupBlock::TooManyPanes)
        ));
        save(&store, mixed(&a, &b));
        let mut changed = a.profile.clone();
        changed.address = "other.invalid:2221".into();
        store.save(&a, changed).unwrap();
        assert!(matches!(
            store.prepare_startup_restore().unwrap(),
            StartupPlan::Manual(StartupBlock::UnreadyTabs)
        ));
        let old = store.get_by_id(&a.id).unwrap().clone();
        store.remove(&old).unwrap();
        let recreated = store.insert_with_id(a.profile.clone()).unwrap();
        assert_ne!(recreated, a.id);
        assert!(matches!(
            store.prepare_startup_restore().unwrap(),
            StartupPlan::Manual(StartupBlock::UnreadyTabs)
        ));
    }

    #[test]
    fn stale_plan_rejects_policy_aba_snapshot_and_whole_v6_catalog_aba() {
        let (_dir, mut store, a, b) = fixture();
        let mut policy = enable(&store);
        save(&store, mixed(&a, &b));
        let old = ready(&store);
        policy.save(WorkspacePolicy::default()).unwrap();
        policy
            .save(WorkspacePolicy {
                restore_parked_on_launch: true,
                record_layouts: false,
            })
            .unwrap();
        assert!(old.verify(&store).is_err());
        let old = ready(&store);
        save(&store, single(&a));
        assert!(old.verify(&store).is_err());

        let unrelated = store.insert_with_id(profile("Unrelated", 2223)).unwrap();
        store.enable_vault_bindings().unwrap();
        let old = ready(&store);
        let prior = store.get_by_id(&unrelated).unwrap().clone();
        let mut renamed = prior.profile.clone();
        renamed.label = "new unrelated".into();
        store.save(&prior, renamed).unwrap();
        let updated = store.get_by_id(&unrelated).unwrap().clone();
        store.save(&updated, prior.profile).unwrap();
        assert!(old.verify(&store).is_err());
        assert!(ready(&store).verify(&store).is_ok());
    }

    #[test]
    fn saved_jump_catalog_transition_blocks_old_direct_review_and_startup() {
        let (dir, mut store, _, _) = fixture();
        let mut parent = profile("parent", 2224);
        parent.auth = ProfileAuth::PrivateKey;
        parent.identity = Some(root(&dir).join("fixture-parent-key-never-read"));
        let mut target = profile("target", 2225);
        target.auth = ProfileAuth::PrivateKey;
        target.identity = Some(root(&dir).join("fixture-target-key-never-read"));
        let parent_id = store.insert_with_id(parent).unwrap();
        let target_id = store.insert_with_id(target).unwrap();
        let prior = store.get_by_id(&target_id).unwrap().clone();
        let old = single(&prior);
        save(&store, old.clone());
        let _ = enable(&store);
        let pending = ready(&store);
        let mut jumped = prior.profile.clone();
        jumped.jump_profile_id = Some(Box::new(parent_id));
        store.save(&prior, jumped).unwrap();
        let changed = store.get_by_id(&target_id).unwrap();
        assert!(!super::super::supports_snapshot_target(changed));
        assert!(StoredPane::from_saved(changed, 0, None).is_err());
        assert!(pending.verify(&store).is_err());
        let review = store.review_workspace(&old).unwrap();
        assert!(matches!(review.tabs[0].candidates[0], Candidate::Changed));
        assert!(matches!(
            store.prepare_startup_restore().unwrap(),
            StartupPlan::Manual(StartupBlock::UnreadyTabs)
        ));
    }

    #[test]
    fn newly_bound_vault_or_jump_never_matches_old_direct_snapshot() {
        let (_dir, mut store, a, b) = fixture();
        let _ = enable(&store);
        let old = mixed(&a, &b);
        save(&store, old.clone());
        store.enable_vault_bindings().unwrap();

        // Fixture-only metadata: simulate a catalog persisted by the explicit
        // binding worker, without opening a vault or reading a real secret.
        let reference: SecretRef = serde_json::from_value(serde_json::json!({
            "id": [1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1],
            "revision": 1, "kind": "SshPassword"
        }))
        .unwrap();
        let mut catalog = store.doc.clone();
        let row = catalog
            .profiles
            .iter_mut()
            .find(|row| row.id == a.id)
            .unwrap();
        row.profile.vault_password_ref = Some(Box::new(reference));
        catalog.catalog_revision = catalog.catalog_revision.map(|revision| revision + 1);
        let bytes = serde_json::to_vec_pretty(&catalog).unwrap();
        fs::write(&store.path, bytes).unwrap();
        let store = ProfileStore::at(store.path.clone()).unwrap();
        let review = store.review_workspace(&old).unwrap();
        assert!(matches!(review.tabs[0].candidates[0], Candidate::Changed));
        assert!(
            !review.tabs[1].ready(),
            "one changed split member bars the whole tab"
        );
        assert!(matches!(
            store.prepare_startup_restore().unwrap(),
            StartupPlan::Manual(StartupBlock::UnreadyTabs)
        ));
        let mut jumped = b.clone();
        jumped.profile.jump_profile_id = Some(Box::new(a.id.clone()));
        assert!(!super::super::supports_snapshot_target(&jumped));
        assert!(!old.tabs[1].panes[1].matches_saved_target(&jumped).unwrap());
        assert!(StoredPane::from_saved(&jumped, 0, None).is_err());
    }
}
