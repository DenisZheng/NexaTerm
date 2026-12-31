// Queue scheduling policy. The workspace adapter supplies the actual
// owner EntityId, connection generation and captured immutable target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Upload,
    Download,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lane<O> {
    pub owner: O,
    pub generation: u64,
    pub direction: Direction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Waiting,   // Not submitted to a session worker. Can cancel locally.
    Submitted, // Accepted by backend; retain slot until terminal receipt.
    Complete,
    Cancelled,
    // The present backend folds unknown outcomes into Failed(String).
    // Treat all such receipts as protected until explicitly cleared.
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Row<O> {
    pub id: usize,
    pub lane: Lane<O>,
    pub phase: Phase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    CancelStale(usize),
    Dispatch(usize),
}

// Input rows are ordered first admission to most recent. No callback may
// silently transfer a captured job to another pane or new generation.
pub fn next_action<O: Copy + Eq>(
    rows: &[Row<O>],
    paused: bool,
    max_in_flight: usize,
    current: impl Fn(Lane<O>) -> bool,
) -> Option<Action> {
    // Even paused, settle stale *undispatched* jobs. Never synthesize a
    // terminal outcome for submitted jobs: the worker owns their receipts.
    if let Some(stale) = rows
        .iter()
        .find(|r| r.phase == Phase::Waiting && !current(r.lane))
    {
        return Some(Action::CancelStale(stale.id));
    }

    if paused || rows.iter().filter(|r| r.phase == Phase::Submitted).count() >= max_in_flight {
        return None;
    }

    let head = rows.iter().find(|r| r.phase == Phase::Waiting)?;
    // A backend lane may serialize work. Dispatch only one per lane so a
    // worker backlog cannot bypass pause. Preserve strict admission FIFO.
    (!rows
        .iter()
        .any(|r| r.phase == Phase::Submitted && r.lane == head.lane))
    .then_some(Action::Dispatch(head.id))
}

// Plan pruning without modifying the rows. Caller applies the plan only
// when the corresponding batch is successfully admitted.
pub fn prune_for_admission<O>(
    rows: &[Row<O>],
    requested: usize,
    capacity: usize,
) -> Option<Vec<usize>> {
    if requested == 0 || requested > capacity || rows.len() > capacity {
        return None;
    }
    let needed = rows.len().checked_add(requested)?.saturating_sub(capacity);
    let ids: Vec<_> = rows
        .iter()
        .filter(|r| matches!(r.phase, Phase::Complete | Phase::Cancelled))
        .take(needed)
        .map(|r| r.id)
        .collect();
    (ids.len() == needed).then_some(ids)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: usize, owner: u64, generation: u64, direction: Direction, phase: Phase) -> Row<u64> {
        Row {
            id,
            lane: Lane {
                owner,
                generation,
                direction,
            },
            phase,
        }
    }
    fn upload(id: usize, owner: u64, phase: Phase) -> Row<u64> {
        row(id, owner, 1, Direction::Upload, phase)
    }

    #[test]
    fn paused_accepted_job_finishes_without_new_dispatch() {
        let mut rows = vec![
            upload(1, 1, Phase::Submitted),
            upload(2, 1, Phase::Waiting),
            upload(3, 2, Phase::Waiting),
        ];
        assert_eq!(next_action(&rows, true, 2, |_| true), None);
        rows[0].phase = Phase::Complete;
        rows.push(upload(4, 3, Phase::Waiting));
        assert_eq!(next_action(&rows, true, 2, |_| true), None);
        assert_eq!(
            next_action(&rows, false, 2, |_| true),
            Some(Action::Dispatch(2))
        );
        rows[1].phase = Phase::Submitted;
        assert_eq!(
            next_action(&rows, false, 2, |_| true),
            Some(Action::Dispatch(3))
        );
        rows[2].phase = Phase::Submitted;
        assert_eq!(next_action(&rows, false, 2, |_| true), None);
        rows[1].phase = Phase::Complete;
        assert_eq!(
            next_action(&rows, false, 2, |_| true),
            Some(Action::Dispatch(4))
        );
    }

    #[test]
    fn live_limit_change_does_not_cancel_or_retarget_accepted_jobs() {
        let mut rows = vec![
            upload(1, 1, Phase::Submitted),
            upload(2, 2, Phase::Submitted),
            upload(3, 3, Phase::Submitted),
            upload(4, 3, Phase::Waiting),
            upload(5, 4, Phase::Waiting),
        ];
        assert_eq!(next_action(&rows, false, 1, |_| true), None);
        assert_eq!(next_action(&rows, false, 10, |_| true), None); // FIFO lane 3 remains busy
        rows[2].phase = Phase::Complete;
        assert_eq!(next_action(&rows, false, 1, |_| true), None);
        assert_eq!(next_action(&rows, false, 2, |_| true), None);
        assert_eq!(
            next_action(&rows, false, 4, |_| true),
            Some(Action::Dispatch(4))
        );
        rows[3].phase = Phase::Submitted;
        assert_eq!(next_action(&rows, true, 10, |_| true), None);
        assert_eq!(
            next_action(&rows, false, 4, |_| true),
            Some(Action::Dispatch(5))
        );
        assert_eq!(rows[0].phase, Phase::Submitted);
        assert_eq!(rows[1].phase, Phase::Submitted);
        assert_eq!(rows[3].lane.owner, 3);
    }
    #[test]
    fn strict_fifo_and_no_backend_backlog() {
        let mut rows = vec![
            upload(1, 1, Phase::Submitted),
            upload(2, 1, Phase::Waiting),
            upload(3, 2, Phase::Waiting),
        ];
        assert_eq!(next_action(&rows, false, 4, |_| true), None);
        rows[0].phase = Phase::Failed;
        assert_eq!(
            next_action(&rows, false, 4, |_| true),
            Some(Action::Dispatch(2))
        );
    }

    #[test]
    fn paused_stale_waiting_settles_but_submitted_receipt_retained() {
        let mut rows = vec![
            upload(1, 1, Phase::Submitted),
            upload(2, 1, Phase::Waiting),
            upload(3, 2, Phase::Waiting),
            row(4, 1, 2, Direction::Upload, Phase::Waiting),
        ];
        // Same owner reconnected with generation 2; old submitted job
        // must still wait for its own final receipt.
        let current = |lane: Lane<u64>| lane.owner == 2 || lane.generation == 2;
        assert_eq!(
            next_action(&rows, true, 3, current),
            Some(Action::CancelStale(2))
        );
        rows[1].phase = Phase::Cancelled;
        assert_eq!(next_action(&rows, true, 3, current), None);
        assert_eq!(
            next_action(&rows, false, 3, current),
            Some(Action::Dispatch(3))
        );
        rows[2].phase = Phase::Submitted;
        assert_eq!(
            next_action(&rows, false, 3, current),
            Some(Action::Dispatch(4))
        );
    }

    #[test]
    fn direction_is_independent_and_zero_capacity_disables_dispatch() {
        let rows = vec![
            upload(1, 1, Phase::Submitted),
            row(2, 1, 1, Direction::Download, Phase::Waiting),
        ];
        assert_eq!(next_action(&rows, false, 0, |_| true), None);
        assert_eq!(
            next_action(&rows, false, 2, |_| true),
            Some(Action::Dispatch(2))
        );
    }

    #[test]
    fn capacity_does_not_evict_failure_unknown_or_live_rows() {
        let mut rows = (0..128)
            .map(|id| upload(id, 1, Phase::Waiting))
            .collect::<Vec<_>>();
        rows[0].phase = Phase::Failed;
        rows[1].phase = Phase::Complete;
        rows[2].phase = Phase::Submitted;
        rows[3].phase = Phase::Cancelled;
        assert_eq!(prune_for_admission(&rows, 0, 128), None);
        assert_eq!(prune_for_admission(&rows, 3, 128), None);
        assert_eq!(prune_for_admission(&rows, 2, 128), Some(vec![1, 3]));
        assert_eq!(rows[0].phase, Phase::Failed);
        assert_eq!(rows.len(), 128);
        assert_eq!(prune_for_admission(&rows[..90], 32, 128), Some(vec![]));
    }
}
