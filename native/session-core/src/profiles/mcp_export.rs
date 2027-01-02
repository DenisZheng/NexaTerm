//! Explicit read-only projection export from an exact persisted V5/V6 catalog.
use super::portable::local_file::{BackupFileError, BackupFileReceipt, NewBackupDestination};
use super::*;
use crate::mcp_protocol::{
    ConnectionProjection, MAX_ROWS, SnapshotReview,
    offline_snapshot::{EXTENSION, MAX_DOCUMENT, OfflineError, OfflineSnapshotReview},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExportError {
    NeedSavedCatalog,
    Stale,
    InvalidSelection,
    Declined,
    Snapshot(OfflineError),
    File(BackupFileError),
}
pub struct Destination(NewBackupDestination);
impl Destination {
    pub fn review(path: &Path) -> Result<Self, ExportError> {
        NewBackupDestination::review_extension(path, &[EXTENSION])
            .map(Self)
            .map_err(ExportError::File)
    }
    pub fn path(&self) -> &Path {
        self.0.path()
    }
}
pub struct ExportReview {
    path: PathBuf,
    catalog: Catalog,
    disclosure: OfflineSnapshotReview,
}
pub struct ExportReceipt {
    pub file: BackupFileReceipt,
    pub expires_at: u64,
}
impl ProfileStore {
    pub fn review_mcp_export(
        &self,
        selected: &[SavedProfile],
        recipient: String,
        seconds: u16,
    ) -> Result<ExportReview, ExportError> {
        if !self.persisted || !matches!(self.doc.version, ID_VERSION | VAULT_ID_VERSION) {
            return Err(ExportError::NeedSavedCatalog);
        }
        if selected.is_empty() || selected.len() > MAX_ROWS {
            return Err(ExportError::InvalidSelection);
        }
        let _guard = writer_lock(&self.path).map_err(|_| ExportError::Stale)?;
        let DiskDocument::Current(catalog) =
            read_profiles(&self.path).map_err(|_| ExportError::Stale)?
        else {
            return Err(ExportError::Stale);
        };
        if self.doc != catalog {
            return Err(ExportError::Stale);
        }
        let snapshot = selected_projection(&catalog, selected, false)?;
        let disclosure = OfflineSnapshotReview::new(snapshot, recipient, seconds)
            .map_err(ExportError::Snapshot)?;
        Ok(ExportReview {
            path: self.path.clone(),
            catalog,
            disclosure,
        })
    }
}
fn selected_projection(
    catalog: &Catalog,
    selected: &[SavedProfile],
    managed_organizer: bool,
) -> Result<SnapshotReview, ExportError> {
    if selected.is_empty() || selected.len() > MAX_ROWS {
        return Err(ExportError::InvalidSelection);
    }
    let rows = selected
        .iter()
        .map(|row| {
            if !catalog.profiles.contains(row) {
                return Err(ExportError::Stale);
            }
            let (host, port) = row
                .profile
                .address
                .rsplit_once(':')
                .ok_or(ExportError::InvalidSelection)?;
            let projection = ConnectionProjection::new(
                row.id.as_str().into(),
                row.profile.label.clone(),
                host.into(),
                port.parse().map_err(|_| ExportError::InvalidSelection)?,
                row.profile.user.clone(),
            )
            .map_err(|_| ExportError::InvalidSelection)?;
            if !managed_organizer {
                return Ok(projection);
            }
            let organization = catalog.organizer.organization(&row.id);
            // Tauri group metadata is a single display name. Expose only
            // the selected row's immediate named group, never sibling names,
            // internal group IDs, ancestry or recency.
            let group = match organization.group {
                Some(id) => {
                    catalog
                        .organizer
                        .group_path(&id)
                        .map_err(|_| ExportError::InvalidSelection)?
                        .pop()
                        .ok_or(ExportError::InvalidSelection)?
                        .name
                }
                None => String::new(),
            };
            projection
                .with_organizer(group, organization.favorite)
                .map_err(|_| ExportError::InvalidSelection)
        })
        .collect::<Result<Vec<_>, _>>()?;
    SnapshotReview::new(rows).map_err(|_| ExportError::InvalidSelection)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LiveReviewError {
    NeedSavedCatalog,
    Stale,
    InvalidSelection,
    Declined,
    Policy(crate::mcp_managed::PolicyError),
}

/// Explicit frozen metadata preview only. Creating it does no disk IO or
/// network; worker rechecks the exact saved catalog before any bind and
/// again before ready/disclosure/rotation. No settings/profile/token writes.
pub struct ManagedCatalogReview {
    witness: CatalogWitness,
    review: crate::mcp_managed::ManagedReview,
}

pub(crate) struct CatalogWitness {
    path: PathBuf,
    catalog: Catalog,
}

impl CatalogWitness {
    pub(crate) fn verify(&self) -> Result<(), LiveReviewError> {
        self.lock_for_transport().map(drop)
    }

    /// Exact reviewed catalog under its existing cooperative writer lock.
    /// Caller must retain this move-only guard only for bounded transport;
    /// external processes ignoring the lock are outside this guarantee.
    pub(crate) fn lock_for_transport(&self) -> Result<WriterGuard, LiveReviewError> {
        let guard = writer_lock(&self.path).map_err(|_| LiveReviewError::Stale)?;
        let DiskDocument::Current(current) =
            read_profiles(&self.path).map_err(|_| LiveReviewError::Stale)?
        else {
            return Err(LiveReviewError::Stale);
        };
        if self.catalog != current {
            return Err(LiveReviewError::Stale);
        }
        Ok(guard)
    }
}

impl ProfileStore {
    pub fn draft_mcp_live(
        &self,
        selected: &[SavedProfile],
        recipient: String,
        port: std::num::NonZeroU16,
    ) -> Result<ManagedCatalogReview, LiveReviewError> {
        if !self.persisted || !matches!(self.doc.version, ID_VERSION | VAULT_ID_VERSION) {
            return Err(LiveReviewError::NeedSavedCatalog);
        }
        let snapshot =
            selected_projection(&self.doc, selected, true).map_err(|error| match error {
                ExportError::Stale => LiveReviewError::Stale,
                _ => LiveReviewError::InvalidSelection,
            })?;
        let review = crate::mcp_managed::ManagedReview::new(port, recipient, snapshot)
            .map_err(LiveReviewError::Policy)?;
        Ok(ManagedCatalogReview {
            witness: CatalogWitness {
                path: self.path.clone(),
                catalog: self.doc.clone(),
            },
            review,
        })
    }
}

impl ManagedCatalogReview {
    pub fn preview(&self) -> &str {
        self.review.snapshot_preview()
    }
    pub fn recipient(&self) -> &str {
        self.review.intended_client()
    }
    pub fn endpoint(&self) -> std::net::SocketAddrV4 {
        self.review.endpoint()
    }
    pub fn revision(&self) -> Option<u64> {
        self.witness.catalog.catalog_revision
    }
    pub(crate) fn prepare(
        self,
        confirmed: bool,
    ) -> Result<(crate::mcp_managed::ManagedReview, CatalogWitness), LiveReviewError> {
        if !confirmed {
            return Err(LiveReviewError::Declined);
        }
        self.witness.verify()?;
        Ok((self.review, self.witness))
    }
}

impl ExportReview {
    pub fn preview(&self) -> &str {
        self.disclosure.snapshot_preview()
    }
    pub fn recipient(&self) -> &str {
        self.disclosure.recipient()
    }
    pub fn ttl_seconds(&self) -> u64 {
        self.disclosure.ttl().as_secs()
    }
    pub fn revision(&self) -> Option<u64> {
        self.catalog.catalog_revision
    }
    /// No write before explicit confirmation and exact re-read while holding the
    /// cooperating catalog lock. This makes a historical disclosure, not a live grant.
    pub fn write(
        self,
        destination: Destination,
        confirmed: bool,
    ) -> Result<ExportReceipt, ExportError> {
        if !confirmed {
            return Err(ExportError::Declined);
        }
        let _guard = writer_lock(&self.path).map_err(|_| ExportError::Stale)?;
        let DiskDocument::Current(current) =
            read_profiles(&self.path).map_err(|_| ExportError::Stale)?
        else {
            return Err(ExportError::Stale);
        };
        if current != self.catalog {
            return Err(ExportError::Stale);
        }
        let approved = self
            .disclosure
            .approve(true)
            .map_err(ExportError::Snapshot)?;
        let expires_at = approved.expires_at();
        let file = destination
            .0
            .write_bounded(approved.as_bytes(), MAX_DOCUMENT)
            .map_err(ExportError::File)?;
        Ok(ExportReceipt { file, expires_at })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp_protocol::offline_snapshot::SelectedOfflineSnapshot;
    fn profile(label: &str) -> Profile {
        Profile {
            label: label.into(),
            address: "[::1]:2222".into(),
            user: "fixture-user".into(),
            auth: ProfileAuth::PrivateKey,
            identity: Some(std::env::temp_dir().join("UNEXPORTED_KEY_PATH")),
            host_key: Fingerprint::Sha256([7; 32]).to_string(),
            proxy: None,
            jump_profile_id: None,
            vault_password_ref: None,
            advanced: None,
            initial_dir: Some("/UNEXPORTED_REMOTE_DIR".into()),
        }
    }
    fn fixture() -> (tempfile::TempDir, PathBuf, ProfileStore, SavedProfile) {
        let tmp = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let root = tmp.path().canonicalize().unwrap();
        #[cfg(windows)]
        let root = tmp.path().to_path_buf();
        let mut store = ProfileStore::at(root.join("profiles.json")).unwrap();
        store.insert(profile("SELECTED")).unwrap();
        store.insert(profile("UNSELECTED")).unwrap();
        let row = store.get_record("SELECTED").unwrap().clone();
        let draft = review(&store, &row);
        assert_eq!(draft.revision(), None);
        let v5_path = root.join("v5.nxpmcp");
        let receipt = draft
            .write(Destination::review(&v5_path).unwrap(), true)
            .unwrap();
        assert!(SelectedOfflineSnapshot::read(&v5_path, &receipt.file.sha256).is_ok());
        assert_eq!(store.vault_catalog_revision(), None);
        store.enable_vault_bindings().unwrap();
        (tmp, root, store, row)
    }
    fn review(store: &ProfileStore, row: &SavedProfile) -> ExportReview {
        store
            .review_mcp_export(std::slice::from_ref(row), "fixture-client".into(), 300)
            .unwrap()
    }
    #[test]
    fn explicit_new_file_only_exact_projection_and_reader() {
        let (_tmp, root, store, row) = fixture();
        let path = root.join("selected.nxpmcp");
        let before = std::fs::read(root.join("profiles.json")).unwrap();
        let draft = review(&store, &row);
        assert!(draft.preview().contains("SELECTED"));
        assert!(!draft.preview().contains("UNEXPORTED"));
        let dest = Destination::review(&path).unwrap();
        assert!(!path.exists());
        assert!(matches!(
            draft.write(dest, false),
            Err(ExportError::Declined)
        ));
        assert!(!path.exists());
        let receipt = review(&store, &row)
            .write(Destination::review(&path).unwrap(), true)
            .unwrap();
        assert_eq!(receipt.file.path, path);
        let wire = std::fs::read_to_string(&path).unwrap();
        assert!(wire.contains("fixture-client"));
        assert!(
            !wire.contains("UNSELECTED")
                && !wire.contains("UNEXPORTED")
                && !wire.contains("SHA256:")
        );
        assert!(SelectedOfflineSnapshot::read(&path, &receipt.file.sha256).is_ok());
        assert!(matches!(
            Destination::review(&path),
            Err(ExportError::File(BackupFileError::Occupied))
        ));
        assert_eq!(before, std::fs::read(root.join("profiles.json")).unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o077,
                0
            );
        }
    }
    #[test]
    fn external_catalog_aba_and_competing_creator_refused() {
        let (_tmp, root, store, row) = fixture();
        // Keep the reviewed destination alive during both catalog mutations.
        // On Windows its retained read-only directory handles do not share
        // writes/deletes; use a separate ordinary destination directory so
        // catalog replacement can actually exercise the ABA check.
        let destination_tmp = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let destination_root = destination_tmp.path().canonicalize().unwrap();
        #[cfg(windows)]
        let destination_root = destination_tmp.path().to_path_buf();
        let path = destination_root.join("selected.nxpmcp");
        let draft = review(&store, &row);
        let dest = Destination::review(&path).unwrap();
        let mut other = ProfileStore::at(root.join("profiles.json")).unwrap();
        let original = other.get_record("UNSELECTED").unwrap().clone();
        let mut changed = original.profile.clone();
        changed.label = "OTHER".into();
        other.save(&original, changed).unwrap();
        let changed = other.get_record("OTHER").unwrap().clone();
        other.save(&changed, original.profile).unwrap();
        assert!(matches!(draft.write(dest, true), Err(ExportError::Stale)));
        assert!(!path.exists());
        let draft = review(&other, &row);
        let dest = Destination::review(&path).unwrap();
        std::fs::write(&path, b"competitor").unwrap();
        assert!(matches!(
            draft.write(dest, true),
            Err(ExportError::File(BackupFileError::Occupied))
        ));
        assert_eq!(std::fs::read(path).unwrap(), b"competitor");
    }
    #[cfg(unix)]
    #[test]
    fn refuses_symlink_destination_and_replaced_parent() {
        let (_tmp, root, store, row) = fixture();
        let parent = root.join("child");
        std::fs::create_dir(&parent).unwrap();
        let path = parent.join("selected.nxpmcp");
        let dest = Destination::review(&path).unwrap();
        std::fs::rename(&parent, root.join("old")).unwrap();
        std::fs::create_dir(&parent).unwrap();
        assert!(matches!(
            review(&store, &row).write(dest, true),
            Err(ExportError::File(BackupFileError::Changed))
        ));
        assert!(!path.exists());
        std::os::unix::fs::symlink(root.join("uncreated"), &path).unwrap();
        assert!(matches!(
            Destination::review(&path),
            Err(ExportError::File(BackupFileError::Occupied))
        ));
    }
    #[test]
    fn live_selected_group_favorite_preview_and_offline_v1_stay_separate() {
        let (_tmp, root, mut store, row) = fixture();
        let parent = store
            .save_group(None, None, "UNEXPORTED_PARENT", "#112233")
            .unwrap();
        let parent_path = store.group_path(&parent).unwrap();
        let leaf = store
            .save_group(None, Some(&parent_path), "Selected Group", "#445566")
            .unwrap();
        let leaf_path = store.group_path(&leaf).unwrap();
        store.assign_group(&row, None, Some(&leaf_path)).unwrap();
        store.set_favorite(&row, false, true).unwrap();
        let hidden = store.get_record("UNSELECTED").unwrap().clone();
        let hidden_group = store
            .save_group(None, None, "UNEXPORTED_HIDDEN", "#778899")
            .unwrap();
        let hidden_path = store.group_path(&hidden_group).unwrap();
        store
            .assign_group(&hidden, None, Some(&hidden_path))
            .unwrap();
        let live = store
            .draft_mcp_live(
                std::slice::from_ref(&row),
                "synthetic".into(),
                std::num::NonZeroU16::new(18765).unwrap(),
            )
            .unwrap();
        let rows: serde_json::Value = serde_json::from_str(live.preview()).unwrap();
        assert_eq!(rows.as_array().unwrap().len(), 1);
        assert_eq!(rows[0]["group"], "Selected Group");
        assert_eq!(rows[0]["is_favorite"], true);
        assert!(!live.preview().contains("UNEXPORTED"));
        assert!(!live.preview().contains("UNSELECTED"));
        let offline = review(&store, &row);
        let old_rows: serde_json::Value = serde_json::from_str(offline.preview()).unwrap();
        assert!(old_rows[0].get("group").is_none());
        assert!(old_rows[0].get("is_favorite").is_none());
        let dest = root.join("unchanged-format.nxpmcp");
        let receipt = offline
            .write(Destination::review(&dest).unwrap(), true)
            .unwrap();
        assert!(SelectedOfflineSnapshot::read(&dest, &receipt.file.sha256).is_ok());
        let e: serde_json::Value = serde_json::from_slice(&std::fs::read(dest).unwrap()).unwrap();
        assert_eq!(e["version"], 1);
        assert_eq!(e["rows"], old_rows);
        let (_review, witness) = live.prepare(true).unwrap();
        store.set_favorite(&row, true, false).unwrap();
        assert_eq!(witness.verify(), Err(LiveReviewError::Stale));
    }
    #[test]
    fn live_preview_uses_identical_redaction_and_fresh_exact_catalog_witness() {
        let (_tmp, root, store, row) = fixture();
        let before = std::fs::read(root.join("profiles.json")).unwrap();
        let draft = store
            .draft_mcp_live(
                std::slice::from_ref(&row),
                "fixture-client".into(),
                std::num::NonZeroU16::new(18765).unwrap(),
            )
            .unwrap();
        assert!(draft.preview().contains("SELECTED"));
        assert!(!draft.preview().contains("UNEXPORTED"));
        assert!(!draft.preview().contains("UNSELECTED"));
        assert!(!draft.preview().contains("SHA256:"));
        assert_eq!(draft.endpoint().to_string(), "127.0.0.1:18765");
        assert_eq!(std::fs::read(root.join("profiles.json")).unwrap(), before);
        let (_managed, witness) = draft.prepare(true).unwrap();
        assert!(witness.verify().is_ok());
        let mut other = ProfileStore::at(root.join("profiles.json")).unwrap();
        let original = other.get_record("UNSELECTED").unwrap().clone();
        let mut changed = original.profile.clone();
        changed.label = "OTHER".into();
        other.save(&original, changed).unwrap();
        let changed = other.get_record("OTHER").unwrap().clone();
        other.save(&changed, original.profile).unwrap();
        assert_eq!(witness.verify(), Err(LiveReviewError::Stale));
    }
}
