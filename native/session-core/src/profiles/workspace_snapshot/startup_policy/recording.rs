//! Revision-bound authorization for a *subsequent* persistent layout write.
//! An enabled flag alone does not start a recorder. Only a desktop owner with
//! an already approved nonempty capture/restore baseline may prepare a job.
use super::{Document, WorkspacePolicyStore, read};
use crate::profiles::workspace_snapshot::{
    LoadedWorkspace, WorkspaceSnapshot, WorkspaceSnapshotStore,
};
use crate::profiles::writer_lock;
use std::{
    io::{self, Error, ErrorKind},
    path::PathBuf,
};

/// Opaque exact policy: no constructor from a boolean or a caller-supplied
/// revision. It can only authorize writes to its sibling workspace.json.
#[derive(Clone)]
pub struct RecordingAuthority {
    policy_path: PathBuf,
    document: Document,
}

impl WorkspacePolicyStore {
    /// Read-only. Disabled/missing policy is inert, even if a snapshot exists.
    /// A later worker rechecks this exact authority under the policy lock.
    pub fn recording_authority(&self) -> io::Result<Option<RecordingAuthority>> {
        self.verify()?;
        Ok(self
            .doc
            .as_ref()
            .filter(|doc| doc.settings.record_layouts)
            .map(|document| RecordingAuthority {
                policy_path: self.path.clone(),
                document: document.clone(),
            }))
    }
}

/// Known pre-admission failure; this job did not write workspace.json.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordingRejection {
    PolicyLockUnavailable,
    PolicyChangedOrUnreadable,
    SnapshotLockUnavailable,
    SnapshotChangedOrUnreadable,
}

/// Terminal one-shot result. Unknown means storage may have published the
/// requested capture (for example directory sync failed after rename).
/// Even a known rejection requires explicit review/reload, not auto-retry.
#[derive(Debug, Eq, PartialEq)]
pub enum RecordingOutcome {
    Recorded(Box<LoadedWorkspace>),
    NotAdmitted(RecordingRejection),
    Unknown,
}

impl RecordingOutcome {
    /// A successful worker result still belongs to a particular submission.
    /// The window owner must also check its own job sequence/epoch/owner.
    pub fn confirmed_for(&self, submitted: &WorkspaceSnapshot) -> Option<&LoadedWorkspace> {
        match self {
            Self::Recorded(loaded) if loaded.current.as_ref() == Some(submitted) => Some(loaded),
            _ => None,
        }
    }
}

/// Move-only job; no retry/replay API. A worker losing this job/reply after
/// dispatch must conservatively treat the absent receipt as unknown.
pub struct RecordingWrite {
    authority: RecordingAuthority,
    expected: LoadedWorkspace,
    snapshot: WorkspaceSnapshot,
}

impl RecordingAuthority {
    /// Requires a nonempty existing capture baseline and a nonempty proposed
    /// layout. Blank or unsupported-only windows cannot erase useful history.
    /// Partial layouts retain their explicit omitted-tabs count; this does
    /// not authorize automatic partial startup restoration.
    pub fn prepare(
        &self,
        expected: &LoadedWorkspace,
        snapshot: WorkspaceSnapshot,
    ) -> io::Result<RecordingWrite> {
        expected.validate()?;
        snapshot.validate()?;
        if expected.current.as_ref().is_none_or(|s| s.tabs.is_empty()) || snapshot.tabs.is_empty() {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "persistent recording requires a nonempty saved baseline and capture",
            ));
        }
        Ok(RecordingWrite {
            authority: self.clone(),
            expected: expected.clone(),
            snapshot,
        })
    }
}

impl RecordingWrite {
    /// Worker-only disk admission. All cooperating policy writers acquire
    /// only policy, all regular snapshot writers only snapshot. This path
    /// holds policy -> snapshot throughout admission/publication; never
    /// acquires in reverse and never waits or retries a contended lock.
    /// A policy disable that wins first rejects the job. Once admitted, a
    /// later disable cannot undo the already accepted write.
    pub fn execute(self) -> RecordingOutcome {
        self.execute_admitted(|| {})
    }

    // The hook is private, also used to test the exact lock-order boundary.
    fn execute_admitted(self, admitted: impl FnOnce()) -> RecordingOutcome {
        use RecordingRejection::*;
        let Ok(_policy_lock) = writer_lock(&self.authority.policy_path) else {
            return RecordingOutcome::NotAdmitted(PolicyLockUnavailable);
        };
        match read(&self.authority.policy_path) {
            Ok(Some(doc)) if doc == self.authority.document && doc.settings.record_layouts => {}
            _ => return RecordingOutcome::NotAdmitted(PolicyChangedOrUnreadable),
        }
        let Ok(store) =
            WorkspaceSnapshotStore::at(self.authority.policy_path.with_file_name("workspace.json"))
        else {
            return RecordingOutcome::NotAdmitted(SnapshotChangedOrUnreadable);
        };
        let Ok(_snapshot_lock) = writer_lock(&store.path) else {
            return RecordingOutcome::NotAdmitted(SnapshotLockUnavailable);
        };
        let Ok(Some(loaded)) = store.load() else {
            return RecordingOutcome::NotAdmitted(SnapshotChangedOrUnreadable);
        };
        if loaded != self.expected {
            return RecordingOutcome::NotAdmitted(SnapshotChangedOrUnreadable);
        }

        // No further automatic retry. After this point any failure is
        // conservative Unknown, even if the atomic file wasn't published.
        admitted();
        match store.save_locked(Some(&loaded), self.snapshot) {
            Ok(next) => RecordingOutcome::Recorded(Box::new(next)),
            Err(_) => RecordingOutcome::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        WorkspacePolicy,
        tests::{fixture, save, single},
    };
    use super::*;
    use crate::profiles::workspace_snapshot::Capture;

    fn enabled(store: &crate::profiles::ProfileStore) -> WorkspacePolicyStore {
        let mut policy = store.workspace_policy_store().unwrap();
        policy
            .save(WorkspacePolicy {
                record_layouts: true,
                ..WorkspacePolicy::default()
            })
            .unwrap();
        policy
    }

    #[test]
    fn disabled_missing_and_empty_do_not_arm_or_replace_history() {
        let (_dir, profiles, a, _) = fixture();
        let baseline = save(&profiles, single(&a));
        let policy = profiles.workspace_policy_store().unwrap();
        assert!(policy.recording_authority().unwrap().is_none());
        assert!(!policy.path.exists());
        let authority = enabled(&profiles).recording_authority().unwrap().unwrap();
        let mut blank = single(&a);
        blank.tabs.clear();
        blank.active_tab = None;
        blank.files_visible = false;
        assert!(authority.prepare(&baseline, blank.clone()).is_err());
        blank.omitted_tabs = 2;
        assert!(authority.prepare(&baseline, blank).is_err());
        assert_eq!(
            profiles.workspace_snapshot_store().unwrap().load().unwrap(),
            Some(baseline)
        );
    }

    #[test]
    fn policy_disable_and_reenable_reject_old_job_without_touching_snapshot() {
        let (_dir, profiles, a, b) = fixture();
        let baseline = save(&profiles, single(&a));
        let mut policy = enabled(&profiles);
        let authority = policy.recording_authority().unwrap().unwrap();
        let job = authority.prepare(&baseline, single(&b)).unwrap();
        let old = policy.settings();
        policy.save(WorkspacePolicy::default()).unwrap();
        policy.save(old).unwrap();
        assert_eq!(
            job.execute(),
            RecordingOutcome::NotAdmitted(RecordingRejection::PolicyChangedOrUnreadable)
        );
        assert_eq!(
            profiles.workspace_snapshot_store().unwrap().load().unwrap(),
            Some(baseline)
        );
    }

    #[test]
    fn exact_snapshot_cas_and_receipt_match_no_replay() {
        let (_dir, profiles, a, b) = fixture();
        let baseline = save(&profiles, single(&a));
        let authority = enabled(&profiles).recording_authority().unwrap().unwrap();
        let proposal = single(&b);
        let job = authority.prepare(&baseline, proposal.clone()).unwrap();
        let retired = authority.prepare(&baseline, proposal.clone()).unwrap();
        let result = job.execute();
        let recorded = result.confirmed_for(&proposal).unwrap();
        assert!(result.confirmed_for(&single(&a)).is_none());
        assert_eq!(recorded.previous, baseline.current);
        assert_eq!(
            retired.execute(),
            RecordingOutcome::NotAdmitted(RecordingRejection::SnapshotChangedOrUnreadable)
        );
        let mut clean = proposal.clone();
        clean.capture = Capture::CleanExit;
        let final_result = authority
            .prepare(recorded, clean.clone())
            .unwrap()
            .execute();
        let final_saved = final_result.confirmed_for(&clean).unwrap();
        assert_eq!(final_saved.previous, recorded.previous);
        assert_eq!(
            profiles
                .workspace_snapshot_store()
                .unwrap()
                .load()
                .unwrap()
                .as_ref(),
            Some(final_saved)
        );
        assert!(RecordingOutcome::Unknown.confirmed_for(&clean).is_none());
    }

    #[test]
    fn accepted_boundary_holds_both_locks_and_has_no_automatic_retry() {
        let (_dir, profiles, a, b) = fixture();
        let baseline = save(&profiles, single(&a));
        let mut policy = enabled(&profiles);
        let authority = policy.recording_authority().unwrap().unwrap();
        let proposal = single(&b);
        let store = profiles.workspace_snapshot_store().unwrap();

        let policy_lock = writer_lock(&policy.path).unwrap();
        assert_eq!(
            authority
                .prepare(&baseline, proposal.clone())
                .unwrap()
                .execute(),
            RecordingOutcome::NotAdmitted(RecordingRejection::PolicyLockUnavailable)
        );
        drop(policy_lock);
        let snapshot_lock = writer_lock(&store.path).unwrap();
        assert_eq!(
            authority
                .prepare(&baseline, proposal.clone())
                .unwrap()
                .execute(),
            RecordingOutcome::NotAdmitted(RecordingRejection::SnapshotLockUnavailable)
        );
        drop(snapshot_lock);
        let result = authority
            .prepare(&baseline, proposal.clone())
            .unwrap()
            .execute_admitted(|| {
                assert!(policy.save(WorkspacePolicy::default()).is_err());
                assert!(store.clear(Some(&baseline)).is_err());
                assert_eq!(store.load().unwrap().as_ref(), Some(&baseline));
            });
        let saved = result.confirmed_for(&proposal).unwrap();
        policy.save(WorkspacePolicy::default()).unwrap();
        assert_eq!(store.load().unwrap().as_ref(), Some(saved));
        assert_eq!(
            authority.prepare(saved, single(&a)).unwrap().execute(),
            RecordingOutcome::NotAdmitted(RecordingRejection::PolicyChangedOrUnreadable)
        );
    }

    #[test]
    fn corrupt_snapshot_and_post_admission_failure_are_distinct() {
        let (_dir, profiles, a, b) = fixture();
        let baseline = save(&profiles, single(&a));
        let authority = enabled(&profiles).recording_authority().unwrap().unwrap();
        let store = profiles.workspace_snapshot_store().unwrap();
        let original = std::fs::read(&store.path).unwrap();
        std::fs::write(&store.path, b"invalid fixture").unwrap();
        assert_eq!(
            authority.prepare(&baseline, single(&b)).unwrap().execute(),
            RecordingOutcome::NotAdmitted(RecordingRejection::SnapshotChangedOrUnreadable)
        );
        assert_eq!(std::fs::read(&store.path).unwrap(), b"invalid fixture");
        std::fs::write(&store.path, original).unwrap();
        // Simulate a non-cooperating filesystem mutation after admission.
        let result = authority
            .prepare(&baseline, single(&b))
            .unwrap()
            .execute_admitted(|| {
                std::fs::write(&store.path, b"external mutation").unwrap();
            });
        assert_eq!(result, RecordingOutcome::Unknown);
        assert_eq!(std::fs::read(&store.path).unwrap(), b"external mutation");
    }
}
