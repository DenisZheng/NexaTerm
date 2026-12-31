use session_core::{
    batch_launch::{BatchLaunch, Decision},
    profiles::{MAX_BATCH_ACTIVE, SavedProfile},
};
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RowState {
    Queued,
    AwaitLayout,
    Connecting,
    WaitingUser,
    Cancelling,
    Success,
    Failed(String),
    Cancelled,
}
impl RowState {
    pub fn done(&self) -> bool {
        matches!(self, Self::Success | Self::Failed(_) | Self::Cancelled)
    }
    pub fn active(&self) -> bool {
        !self.done() && !matches!(self, Self::Queued)
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Observation {
    Layout,
    Connecting,
    WaitingUser,
    Stopping,
    Failed,
    Closed,
    Missing,
    Detached,
}
pub struct Row<H> {
    pub saved: SavedProfile,
    pub state: RowState,
    pub gate: BatchLaunch,
    pub handle: Option<H>,
}
impl<H> Row<H> {
    pub fn new(saved: SavedProfile) -> Self {
        Self {
            saved,
            state: RowState::Queued,
            gate: BatchLaunch::new(),
            handle: None,
        }
    }
    pub fn observe(&mut self, obs: Observation, failure: Option<&str>) {
        if self.state.done() || self.state == RowState::Queued {
            return;
        }
        let snap = self.gate.snapshot();
        if let Decision::Ack(_) = snap.decision {
            self.state = RowState::Success;
            return;
        }
        if snap.decision == Decision::Cancel {
            self.state = if snap.workers == 0 {
                RowState::Cancelled
            } else {
                RowState::Cancelling
            };
            return;
        }
        self.state = match obs {
            Observation::Layout => RowState::AwaitLayout,
            Observation::Connecting => RowState::Connecting,
            Observation::WaitingUser => RowState::WaitingUser,
            Observation::Stopping => RowState::Cancelling,
            Observation::Failed
            | Observation::Closed
            | Observation::Missing
            | Observation::Detached => {
                if snap.workers > 0 {
                    RowState::Cancelling
                } else {
                    RowState::Failed(failure.unwrap_or("原连接尝试已结束，未确认 shell").into())
                }
            }
        };
    }
}
pub struct Run<H> {
    pub rows: Vec<Row<H>>,
    pub cancelled: bool,
    pub paused: bool,
}
impl<H> Run<H> {
    pub fn new(rows: Vec<SavedProfile>) -> Self {
        Self {
            rows: rows.into_iter().map(Row::new).collect(),
            cancelled: false,
            paused: false,
        }
    }
    pub fn active_count(&self) -> usize {
        self.rows.iter().filter(|r| r.state.active()).count()
    }
    pub fn next(&self) -> Option<usize> {
        if self.cancelled
            || self.paused
            || self.active_count() >= MAX_BATCH_ACTIVE
            || self.rows.iter().any(|r| r.state == RowState::AwaitLayout)
        {
            return None;
        }
        self.rows.iter().position(|r| r.state == RowState::Queued)
    }
    // Must then call cancel_batch on all matching active pane handles.
    pub fn cancel(&mut self) {
        self.cancelled = true;
        for r in &mut self.rows {
            if r.state.done() {
                continue;
            }
            if !r.gate.cancel_pending() {
                r.state = RowState::Success;
                continue;
            }
            match r.state {
                RowState::Queued => r.state = RowState::Cancelled,
                _ => r.state = RowState::Cancelling,
            }
        }
    }
    pub fn stop_queued(&mut self, reason: &str) {
        self.paused = true;
        for r in &mut self.rows {
            if r.state == RowState::Queued {
                r.state = RowState::Failed(reason.into());
            }
        }
    }
    pub fn done(&self) -> bool {
        self.rows.iter().all(|r| r.state.done())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use session_core::{
        Fingerprint,
        profiles::{Profile, ProfileAuth, ProfileStore},
    };
    fn rows(count: usize) -> Vec<SavedProfile> {
        let temp = tempfile::tempdir().unwrap();
        let mut store = ProfileStore::at(temp.path().join("profiles.json")).unwrap();
        for i in 0..count {
            store
                .insert(Profile {
                    label: format!("Fixture {i}"),
                    address: "fixture.invalid:22".into(),
                    user: "test".into(),
                    auth: ProfileAuth::Password,
                    identity: None,
                    host_key: Fingerprint::Sha256([1; 32]).to_string(),
                    proxy: None,
                    jump_profile_id: None,
                    vault_password_ref: None,
                    advanced: None,
                    initial_dir: None,
                })
                .unwrap();
        }
        store.search_records("").into_iter().cloned().collect()
    }
    #[test]
    fn scheduler_counts_waiting_user_and_cleanup_and_only_one_await_layout() {
        let mut run = Run::<u64>::new(rows(6));
        assert_eq!(run.next(), Some(0));
        run.rows[0].state = RowState::AwaitLayout;
        assert_eq!(run.next(), None);
        run.rows[0].state = RowState::Connecting;
        assert_eq!(run.next(), Some(1));
        run.rows[1].state = RowState::WaitingUser;
        run.rows[2].state = RowState::Cancelling;
        run.rows[3].state = RowState::Connecting;
        assert_eq!(run.active_count(), 4);
        assert_eq!(run.next(), None);
        run.rows[3].state = RowState::Failed("fixture".into());
        assert_eq!(run.next(), Some(4));
        run.paused = true;
        assert_eq!(run.next(), None);
    }
    #[test]
    fn cancel_never_replays_queued_or_changes_success() {
        let mut run = Run::<u64>::new(rows(4));
        run.rows[0].state = RowState::Success;
        run.rows[1].state = RowState::Connecting;
        run.rows[1].handle = Some(12);
        run.rows[2].state = RowState::WaitingUser;
        run.cancel();
        assert_eq!(run.rows[0].state, RowState::Success);
        assert_eq!(run.rows[3].state, RowState::Cancelled);
        for row in &mut run.rows[1..3] {
            assert_eq!(row.state, RowState::Cancelling);
            row.observe(Observation::Closed, None);
            assert_eq!(row.state, RowState::Cancelled);
        }
        assert!(run.done());
        assert_eq!(run.next(), None);
        assert_eq!(run.rows[1].handle, Some(12));
    }
}
