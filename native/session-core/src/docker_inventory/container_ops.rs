//! Explicit, fixed Docker container operations on the current reviewed SSH
//! exec lane. A reviewed full immutable Docker ID and observed state are
//! required. Nothing here discovers a connection or executes on its own.
use super::{Container, PREFIX, ValidateRow};
use crate::{
    PaneSession,
    network_diagnostic::display_output,
    remote_exec::{Admission, ExecTask, IncompleteReason, Outcome as ExecOutcome, ReviewedCommand},
};
use std::time::{Duration, Instant};

pub const DEFAULT_LOG_TAIL: u16 = 120;
pub const MAX_LOG_TAIL: u16 = 500;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Operation {
    Logs { tail: u16 },
    Start,
    Stop,
    Restart,
    Remove,
}
impl Operation {
    fn action(self) -> Option<&'static str> {
        match self {
            Self::Start => Some("start"),
            Self::Stop => Some("stop"),
            Self::Restart => Some("restart"),
            Self::Remove => Some("rm"),
            Self::Logs { .. } => None,
        }
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReviewError {
    InexactIdentity,
    InvalidRow,
    InvalidTail,
    UnsupportedObservedState,
}
fn full_id(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn known_state(value: &str) -> Option<&'static str> {
    match value {
        "created" => Some("created"),
        "running" => Some("running"),
        "paused" => Some("paused"),
        "restarting" => Some("restarting"),
        "removing" => Some("removing"),
        "exited" => Some("exited"),
        "dead" => Some("dead"),
        _ => None,
    }
}
fn allowed(operation: Operation, state: &str) -> bool {
    match operation {
        Operation::Logs { tail } => (1..=MAX_LOG_TAIL).contains(&tail),
        Operation::Start => matches!(state, "created" | "exited"),
        Operation::Stop | Operation::Restart => state == "running",
        Operation::Remove => matches!(state, "created" | "exited" | "dead"),
    }
}

/// Frozen selected inventory row. The caller owns the actual live pane,
/// generation, current receipt/page/ticket and confirmation UI; constructing
/// a review is inert and cannot admit anything.
pub struct Review {
    row: Container,
    observed: &'static str,
    operation: Operation,
}
impl Review {
    pub fn new(row: &Container, operation: Operation) -> Result<Self, ReviewError> {
        if !full_id(&row.id) {
            return Err(ReviewError::InexactIdentity);
        }
        if !row.valid() {
            return Err(ReviewError::InvalidRow);
        }
        if let Operation::Logs { tail } = operation
            && !(1..=MAX_LOG_TAIL).contains(&tail)
        {
            return Err(ReviewError::InvalidTail);
        }
        let observed = known_state(&row.state).ok_or(ReviewError::UnsupportedObservedState)?;
        if !allowed(operation, observed) {
            return Err(ReviewError::UnsupportedObservedState);
        }
        Ok(Self {
            row: row.clone(),
            observed,
            operation,
        })
    }
    pub fn row(&self) -> &Container {
        &self.row
    }
    pub fn operation(&self) -> Operation {
        self.operation
    }
    /// The exact observed row (not merely its display name or prefix) must
    /// still be the selected current inventory receipt before confirmation.
    pub fn matches(&self, current: &Container) -> bool {
        self.row == *current
    }
    pub fn command_preview(&self) -> String {
        let id = &self.row.id;
        if let Operation::Logs { tail } = self.operation {
            return format!("{PREFIX} logs --tail {tail} -- {id}");
        }
        // The observed state is a fixed literal and the ID is exactly 64
        // lowercase hex digits. An independent read-only state check precedes
        // the one mutating command. This is not a transactional compare-and-
        // swap with the daemon; the state may change after inspection.
        let op = self.operation.action().expect("fixed mutating operation");
        let state = self.observed;
        format!(
            "state=$({PREFIX} inspect --format '{{{{.State.Status}}}}' -- {id}) || exit 70; [ \"$state\" = '{state}' ] || exit 71; exec {PREFIX} {op} -- {id}"
        )
    }
    /// Consumes the exact local reviewed row. Actual source/context freshness
    /// and deliberate approval must be established by the caller before
    /// invoking this method. No retry, no fresh connection, no arbitrary text.
    pub fn start(
        self,
        current: &Container,
        pane: &PaneSession,
        expected_generation: u64,
    ) -> Result<Task, StartError> {
        if !self.matches(current) {
            return Err(StartError::ChangedRow);
        }
        let command = ReviewedCommand::new(self.command_preview()).expect("fixed bounded command");
        let started = Instant::now();
        let task = pane
            .exec_reviewed(expected_generation, command)
            .map_err(StartError::Admission)?;
        Ok(Task {
            id: self.row.id,
            operation: self.operation,
            generation: expected_generation,
            started,
            task,
        })
    }
}
#[derive(Debug, Eq, PartialEq)]
pub enum StartError {
    ChangedRow,
    Admission(Admission),
}
pub enum Outcome {
    /// Logs are an explicitly bounded read-only output, not live tail/follow.
    LogsReported {
        stdout: String,
        stderr: String,
    },
    /// The Docker CLI reported a zero exit only. Refresh the inventory to
    /// observe current state; this is not an atomic daemon-side confirmation.
    CommandReported {
        stdout: String,
        stderr: String,
    },
    /// A nonzero exit does not establish that a daemon side effect never
    /// happened, especially when the remote state changes concurrently.
    Failed {
        exit_status: u32,
        stdout: String,
        stderr: String,
    },
    Rejected,
    Incomplete {
        reason: IncompleteReason,
        may_have_run: bool,
    },
}
fn finish(operation: Operation, result: ExecOutcome) -> Outcome {
    match result {
        ExecOutcome::Completed {
            stdout,
            stderr,
            exit_status: 0,
        } => {
            let stdout = display_output(&stdout);
            let stderr = display_output(&stderr);
            if matches!(operation, Operation::Logs { .. }) {
                Outcome::LogsReported { stdout, stderr }
            } else {
                Outcome::CommandReported { stdout, stderr }
            }
        }
        ExecOutcome::Completed {
            stdout,
            stderr,
            exit_status,
        } => Outcome::Failed {
            exit_status,
            stdout: display_output(&stdout),
            stderr: display_output(&stderr),
        },
        ExecOutcome::Rejected => Outcome::Rejected,
        ExecOutcome::Incomplete {
            reason,
            may_have_run,
        } => Outcome::Incomplete {
            reason,
            may_have_run,
        },
    }
}
pub struct Receipt {
    pub container_id: String,
    pub operation: Operation,
    pub generation: u64,
    pub elapsed: Duration,
    pub outcome: Outcome,
}
pub struct Task {
    id: String,
    operation: Operation,
    generation: u64,
    started: Instant,
    task: ExecTask,
}
impl Task {
    pub fn cancel(&self) {
        self.task.cancel();
    }
    pub fn poll(&mut self) -> Option<Receipt> {
        Some(Receipt {
            container_id: self.id.clone(),
            operation: self.operation,
            generation: self.generation,
            elapsed: self.started.elapsed(),
            outcome: finish(self.operation, self.task.poll()?),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn row(state: &str) -> Container {
        Container {
            id: "0123456789abcdef".repeat(4),
            name: "fixture".into(),
            image: "test:latest".into(),
            state: state.into(),
            status: "fixture status".into(),
            ports: String::new(),
            created_at: "fixture date".into(),
            running_for: "fixture duration".into(),
        }
    }
    #[test]
    fn exact_full_identity_fixed_remote_command_and_no_user_text_interpolation() {
        let mut source = row("running");
        source.name = "fixture $(bad)".into();
        let review = Review::new(&source, Operation::Stop).unwrap();
        let preview = review.command_preview();
        assert!(preview.contains("inspect --format '{{.State.Status}}' -- "));
        assert!(preview.contains("[ \"$state\" = 'running' ] || exit 71"));
        assert!(preview.ends_with(&format!("stop -- {}", source.id)));
        assert!(!preview.contains(&source.name));
        assert!(!preview.contains("sudo") && !preview.contains("DOCKER_CONTEXT="));
        let mut current = source.clone();
        current.state = "exited".into();
        assert!(!review.matches(&current));
        for invalid in [
            "0123456789ab",
            "sha256:0123456789ab",
            "--all",
            "a;id",
            "AABBCCDDEEFF",
        ] {
            let mut bad = source.clone();
            bad.id = invalid.into();
            assert!(matches!(
                Review::new(&bad, Operation::Stop),
                Err(ReviewError::InexactIdentity)
            ));
        }
    }
    #[test]
    fn logs_bounded_and_observed_state_actions_refused_without_fallback() {
        let running = row("running");
        let exited = row("exited");
        assert!(Review::new(&running, Operation::Start).is_err());
        assert!(Review::new(&running, Operation::Remove).is_err());
        assert!(Review::new(&exited, Operation::Stop).is_err());
        assert!(Review::new(&exited, Operation::Start).is_ok());
        assert!(Review::new(&exited, Operation::Remove).is_ok());
        let command = Review::new(
            &running,
            Operation::Logs {
                tail: DEFAULT_LOG_TAIL,
            },
        )
        .unwrap()
        .command_preview();
        assert_eq!(
            command,
            format!("{PREFIX} logs --tail 120 -- {}", running.id)
        );
        for tail in [0, MAX_LOG_TAIL + 1, u16::MAX] {
            assert!(matches!(
                Review::new(&running, Operation::Logs { tail }),
                Err(ReviewError::InvalidTail)
            ));
        }
        assert!(Review::new(&row("unknown"), Operation::Logs { tail: 1 }).is_err());
    }
    #[test]
    fn receipts_never_turn_nonzero_partial_or_unknown_into_success() {
        let op = Operation::Restart;
        assert!(matches!(
            finish(
                op,
                ExecOutcome::Completed {
                    stdout: b"ok".to_vec(),
                    stderr: vec![],
                    exit_status: 0
                }
            ),
            Outcome::CommandReported { .. }
        ));
        assert!(matches!(
            finish(
                op,
                ExecOutcome::Completed {
                    stdout: vec![],
                    stderr: b"fail".to_vec(),
                    exit_status: 71
                }
            ),
            Outcome::Failed {
                exit_status: 71,
                ..
            }
        ));
        assert!(matches!(
            finish(op, ExecOutcome::Rejected),
            Outcome::Rejected
        ));
        let logs = finish(
            Operation::Logs { tail: 1 },
            ExecOutcome::Completed {
                stdout: b"line\n".to_vec(),
                stderr: vec![],
                exit_status: 0,
            },
        );
        assert!(matches!(logs, Outcome::LogsReported { stdout, .. } if stdout.contains("line")));
    }
}
