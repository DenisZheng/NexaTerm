//! Explicit, fixed Docker container operations on the current reviewed SSH
//! exec lane. A reviewed full immutable Docker ID and observed state are
//! required. Nothing here discovers a connection or executes on its own.
use super::{Container, Image, Kind, Network, PREFIX, ValidateRow, full_network_id};
use crate::{
    PaneSession,
    remote_exec::{Admission, ExecTask, IncompleteReason, Outcome as ExecOutcome, ReviewedCommand},
};
use std::time::{Duration, Instant};

pub const DEFAULT_LOG_TAIL: u16 = 120;
pub const MAX_LOG_TAIL: u16 = 500;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Operation {
    Inspect,
    ImageInspect,
    NetworkInspect,
    Logs { tail: u16 },
    Start,
    Stop,
    Restart,
    Remove,
}
impl Operation {
    pub fn is_read_only_summary(self) -> bool {
        matches!(
            self,
            Self::Inspect | Self::ImageInspect | Self::NetworkInspect
        )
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
/// Exact immutable inventory row. The variant is part of review identity:
/// an image digest must never be reused as a container identifier or name.
#[derive(Clone, Eq, PartialEq)]
pub enum OperationRow {
    Container(Container),
    Image(Image),
    Network(Network),
}
impl OperationRow {
    pub fn id(&self) -> &str {
        match self {
            Self::Container(row) => &row.id,
            Self::Image(row) => &row.id,
            Self::Network(row) => &row.id,
        }
    }
    pub fn kind(&self) -> Kind {
        match self {
            Self::Container(_) => Kind::Containers,
            Self::Image(_) => Kind::Images,
            Self::Network(_) => Kind::Networks,
        }
    }
    pub fn display_name(&self) -> &str {
        match self {
            Self::Container(row) => &row.name,
            Self::Image(row) => &row.repository,
            Self::Network(row) => &row.name,
        }
    }
    pub fn display_state(&self) -> &str {
        match self {
            Self::Container(row) => &row.state,
            Self::Image(row) => &row.tag,
            Self::Network(row) => &row.scope,
        }
    }
}

/// Frozen selected inventory row. The caller owns the actual live pane,
/// generation, current receipt/page/ticket and confirmation UI; constructing
/// a review is inert and cannot admit anything.
pub struct Review {
    row: OperationRow,
    operation: Operation,
}
impl Review {
    pub fn new(row: &Container, operation: Operation) -> Result<Self, ReviewError> {
        Self::new_row(&OperationRow::Container(row.clone()), operation)
    }
    pub fn new_row(row: &OperationRow, operation: Operation) -> Result<Self, ReviewError> {
        if !operation.is_read_only_summary() {
            return Err(ReviewError::UnsupportedObservedState);
        }
        match row {
            OperationRow::Container(row) => {
                if !full_id(&row.id) {
                    return Err(ReviewError::InexactIdentity);
                }
                if !row.valid() {
                    return Err(ReviewError::InvalidRow);
                }
                if operation != Operation::Inspect || known_state(&row.state).is_none() {
                    return Err(ReviewError::UnsupportedObservedState);
                }
            }
            OperationRow::Image(row) => {
                // Full content-addressed ID from images --no-trunc. Never
                // accept a short name, tag, bare hex or alternate spelling.
                if !row.id.strip_prefix("sha256:").is_some_and(full_id) {
                    return Err(ReviewError::InexactIdentity);
                }
                if !row.valid() {
                    return Err(ReviewError::InvalidRow);
                }
                if operation != Operation::ImageInspect {
                    return Err(ReviewError::UnsupportedObservedState);
                }
            }
            OperationRow::Network(row) => {
                if !full_network_id(&row.id) {
                    return Err(ReviewError::InexactIdentity);
                }
                if !row.valid() {
                    return Err(ReviewError::InvalidRow);
                }
                if operation != Operation::NetworkInspect {
                    return Err(ReviewError::UnsupportedObservedState);
                }
            }
        };
        Ok(Self {
            row: row.clone(),
            operation,
        })
    }
    pub fn row(&self) -> &OperationRow {
        &self.row
    }
    pub fn operation(&self) -> Operation {
        self.operation
    }
    /// The exact observed row (not merely its display name or prefix) must
    /// still be the selected current inventory receipt before confirmation.
    pub fn matches(&self, current: &Container) -> bool {
        self.matches_row(&OperationRow::Container(current.clone()))
    }
    pub fn matches_row(&self, current: &OperationRow) -> bool {
        self.row == *current
    }
    pub fn command_preview(&self) -> String {
        let id = self.row.id();
        if self.operation == Operation::ImageInspect {
            return format!("{PREFIX} image inspect --format '{IMAGE_INSPECT_FORMAT}' -- {id}");
        }
        if self.operation == Operation::NetworkInspect {
            return format!("{PREFIX} network inspect --format '{NETWORK_INSPECT_FORMAT}' -- {id}");
        }
        if self.operation == Operation::Inspect {
            return format!(
                "{PREFIX} inspect --type container --format '{INSPECT_FORMAT}' -- {id}"
            );
        }
        unreachable!("Only a fixed summary operation can be reviewed")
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
        self.start_row(
            &OperationRow::Container(current.clone()),
            pane,
            expected_generation,
        )
    }
    pub fn start_row(
        self,
        current: &OperationRow,
        pane: &PaneSession,
        expected_generation: u64,
    ) -> Result<Task, StartError> {
        if !self.matches_row(current) || !self.operation.is_read_only_summary() {
            return Err(StartError::ChangedRow);
        }
        let command = ReviewedCommand::new(self.command_preview()).expect("fixed bounded command");
        let started = Instant::now();
        let task = pane
            .exec_reviewed(expected_generation, command)
            .map_err(StartError::Admission)?;
        Ok(Task {
            id: self.row.id().to_owned(),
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
// Literal projection: no Config.Env, Labels, commands, mounts, ports,
// raw JSON or daemon configuration, even on a malformed response.
const INSPECT_FORMAT: &str = r#"{"id":{{json .Id}},"name":{{json .Name}},"image_id":{{json .Image}},"status":{{json .State.Status}},"running":{{json .State.Running}},"restart_policy":{{json .HostConfig.RestartPolicy.Name}},"max_retries":{{json .HostConfig.RestartPolicy.MaximumRetryCount}},"created":{{json .Created}},"started_at":{{json .State.StartedAt}},"finished_at":{{json .State.FinishedAt}}}"#;
const MAX_INSPECT_BYTES: usize = 4096;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InspectSummary {
    pub id: String,
    pub name: String,
    pub image_id: String,
    pub status: String,
    pub running: bool,
    pub restart_policy: String,
    pub max_retries: u64,
    pub created: String,
    pub started_at: String,
    pub finished_at: String,
}
fn parse_inspect(expected_id: &str, bytes: &[u8]) -> Option<InspectSummary> {
    if bytes.is_empty() || bytes.len() > MAX_INSPECT_BYTES || !full_id(expected_id) {
        return None;
    }
    // Typed deserialization rejects duplicate/missing/unknown fields and trailing
    // non-whitespace content. Never expose a parse diagnostic containing input.
    let row: InspectSummary = serde_json::from_slice(bytes).ok()?;
    if row.id != expected_id
        || !row.image_id.strip_prefix("sha256:").is_some_and(full_id)
        || known_state(&row.status).is_none()
        || !matches!(
            row.restart_policy.as_str(),
            "no" | "always" | "unless-stopped" | "on-failure"
        )
        || row.max_retries > u64::from(u32::MAX)
        || !row.name.strip_prefix("/").is_some_and(|name| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        })
        || [&row.created, &row.started_at, &row.finished_at]
            .iter()
            .any(|value| {
                !value.bytes().all(|b| {
                    b.is_ascii_digit() || matches!(b, b'-' | b':' | b'T' | b'Z' | b'.' | b'+')
                })
            })
        || [&row.name, &row.created, &row.started_at, &row.finished_at]
            .iter()
            .any(|value| value.is_empty() || value.len() > 256 || !super::safe_field(value))
    {
        return None;
    }
    Some(row)
}

// Fixed projection only; never request IPAM, options, labels or endpoints.
const NETWORK_INSPECT_FORMAT: &str = r#"{"id":{{json .ID}},"name":{{json .Name}},"driver":{{json .Driver}},"scope":{{json .Scope}},"internal":{{json .Internal}},"attachable":{{json .Attachable}},"ingress":{{json .Ingress}},"ipv6":{{json .EnableIPv6}}}"#;
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkSummary {
    pub id: String,
    pub name: String,
    pub driver: String,
    pub scope: String,
    pub internal: bool,
    pub attachable: bool,
    pub ingress: bool,
    pub ipv6: bool,
}
fn parse_network(expected_id: &str, bytes: &[u8]) -> Option<NetworkSummary> {
    if bytes.is_empty() || bytes.len() > MAX_INSPECT_BYTES || !full_network_id(expected_id) {
        return None;
    }
    let row: NetworkSummary = serde_json::from_slice(bytes).ok()?;
    // Docker lookup accepts names when an ID is missing. Verify the returned
    // identity before displaying any projected fields. This is read-only;
    // checking identity afterwards cannot make a mutating lookup safe.
    if row.id != expected_id
        || [&row.name, &row.driver, &row.scope]
            .iter()
            .any(|value| value.is_empty() || value.len() > 256 || !super::safe_field(value))
    {
        return None;
    }
    Some(row)
}
const IMAGE_INSPECT_FORMAT: &str = r#"{"id":{{json .Id}},"architecture":{{json .Architecture}},"os":{{json .Os}},"created":{{json .Created}},"size":{{json .Size}}}"#;
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageSummary {
    pub id: String,
    pub architecture: String,
    pub os: String,
    pub created: String,
    pub size: u64,
}
fn parse_image(expected_id: &str, bytes: &[u8]) -> Option<ImageSummary> {
    if bytes.is_empty()
        || bytes.len() > MAX_INSPECT_BYTES
        || !expected_id.strip_prefix("sha256:").is_some_and(full_id)
    {
        return None;
    }
    let row: ImageSummary = serde_json::from_slice(bytes).ok()?;
    if row.id != expected_id
        || [&row.architecture, &row.os].iter().any(|v| {
            v.is_empty()
                || v.len() > 64
                || !v
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        })
        || row.created.len() > 256
        || !row
            .created
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'-' | b':' | b'T' | b'Z' | b'.' | b'+'))
    {
        return None;
    }
    Some(row)
}
pub enum Outcome {
    ImageReported(Box<ImageSummary>),
    NetworkReported(Box<NetworkSummary>),
    InspectReported(Box<InspectSummary>),
    InspectInvalid,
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
fn finish(operation: Operation, expected_id: &str, result: ExecOutcome) -> Outcome {
    if operation == Operation::ImageInspect {
        return match result {
            ExecOutcome::Completed {
                stdout,
                stderr,
                exit_status: 0,
            } if stderr.is_empty() => parse_image(expected_id, &stdout)
                .map_or(Outcome::InspectInvalid, |summary| {
                    Outcome::ImageReported(Box::new(summary))
                }),
            ExecOutcome::Completed { exit_status: 0, .. } => Outcome::InspectInvalid,
            ExecOutcome::Completed { exit_status, .. } => Outcome::Failed {
                exit_status,
                stdout: String::new(),
                stderr: String::new(),
            },
            ExecOutcome::Rejected => Outcome::Rejected,
            ExecOutcome::Incomplete {
                reason,
                may_have_run,
            } => Outcome::Incomplete {
                reason,
                may_have_run,
            },
        };
    }
    if operation == Operation::NetworkInspect {
        return match result {
            ExecOutcome::Completed {
                stdout,
                stderr,
                exit_status: 0,
            } if stderr.is_empty() => parse_network(expected_id, &stdout)
                .map_or(Outcome::InspectInvalid, |summary| {
                    Outcome::NetworkReported(Box::new(summary))
                }),
            ExecOutcome::Completed { exit_status: 0, .. } => Outcome::InspectInvalid,
            ExecOutcome::Completed { exit_status, .. } => Outcome::Failed {
                exit_status,
                stdout: String::new(),
                stderr: String::new(),
            },
            ExecOutcome::Rejected => Outcome::Rejected,
            ExecOutcome::Incomplete {
                reason,
                may_have_run,
            } => Outcome::Incomplete {
                reason,
                may_have_run,
            },
        };
    }
    if operation == Operation::Inspect {
        return match result {
            ExecOutcome::Completed {
                stdout,
                stderr,
                exit_status: 0,
            } if stderr.is_empty() => parse_inspect(expected_id, &stdout)
                .map_or(Outcome::InspectInvalid, |summary| {
                    Outcome::InspectReported(Box::new(summary))
                }),
            ExecOutcome::Completed { exit_status: 0, .. } => Outcome::InspectInvalid,
            ExecOutcome::Completed { exit_status, .. } => Outcome::Failed {
                exit_status,
                stdout: String::new(),
                stderr: String::new(),
            },
            ExecOutcome::Rejected => Outcome::Rejected,
            ExecOutcome::Incomplete {
                reason,
                may_have_run,
            } => Outcome::Incomplete {
                reason,
                may_have_run,
            },
        };
    }
    // No supported route emits raw logs or mutation receipts. Suppress any
    // unexpected operation result instead of reinterpreting unbound output.
    Outcome::Rejected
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
            outcome: finish(self.operation, &self.id, self.task.poll()?),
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
        let review = Review::new(&source, Operation::Inspect).unwrap();
        let preview = review.command_preview();
        assert!(preview.ends_with(&source.id));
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
                Review::new(&bad, Operation::Inspect),
                Err(ReviewError::InexactIdentity)
            ));
        }
    }
    #[test]
    fn raw_logs_and_all_mutations_are_refused_in_every_observed_state() {
        for state in [
            "created",
            "running",
            "paused",
            "restarting",
            "removing",
            "exited",
            "dead",
            "unknown",
        ] {
            let current = row(state);
            for operation in [
                Operation::Start,
                Operation::Stop,
                Operation::Restart,
                Operation::Remove,
                Operation::Logs { tail: 1 },
                Operation::Logs { tail: MAX_LOG_TAIL },
                Operation::Logs { tail: 0 },
            ] {
                assert!(!operation.is_read_only_summary());
                assert!(matches!(
                    Review::new(&current, operation),
                    Err(ReviewError::UnsupportedObservedState)
                ));
                assert!(matches!(
                    finish(
                        operation,
                        &current.id,
                        ExecOutcome::Completed {
                            stdout: b"private".to_vec(),
                            stderr: vec![],
                            exit_status: 0
                        }
                    ),
                    Outcome::Rejected
                ));
            }
        }
    }

    #[test]
    fn inspect_exact_projection_and_no_raw_output_on_failure() {
        let source = row("running");
        let review = Review::new(&source, Operation::Inspect).unwrap();
        let command = review.command_preview();
        assert_eq!(
            command,
            format!(
                "{PREFIX} inspect --type container --format '{INSPECT_FORMAT}' -- {}",
                source.id
            )
        );
        for excluded in [
            ".Config",
            ".Mounts",
            ".NetworkSettings",
            ".Args",
            ".Path",
            ".Labels",
            ".Env",
            "sudo",
        ] {
            assert!(!command.contains(excluded));
        }
        let value = serde_json::json!({
            "id":source.id, "name":"/fixture", "image_id":format!("sha256:{}", "a".repeat(64)),
            "status":"running", "running":true, "restart_policy":"no", "max_retries":0,
            "created":"2026-01-01T00:00:00Z","started_at":"2026-01-01T00:00:00Z",
            "finished_at":"0001-01-01T00:00:00Z"
        });
        let good = serde_json::to_vec(&value).unwrap();
        let complete = |bytes: Vec<u8>| ExecOutcome::Completed {
            stdout: bytes,
            stderr: vec![],
            exit_status: 0,
        };
        assert!(
            matches!(finish(Operation::Inspect, &source.id, complete(good.clone())), Outcome::InspectReported(r) if r.id == source.id)
        );
        let mut extra = value.clone();
        extra["Env"] = serde_json::json!(["SECRET=fixture"]);
        assert!(matches!(
            finish(
                Operation::Inspect,
                &source.id,
                complete(serde_json::to_vec(&extra).unwrap())
            ),
            Outcome::InspectInvalid
        ));
        assert!(matches!(
            finish(Operation::Inspect, &"b".repeat(64), complete(good.clone())),
            Outcome::InspectInvalid
        ));
        let mut trailing = good.clone();
        trailing.extend_from_slice(b"SECRET");
        assert!(matches!(
            finish(Operation::Inspect, &source.id, complete(trailing)),
            Outcome::InspectInvalid
        ));
        assert!(matches!(
            finish(
                Operation::Inspect,
                &source.id,
                complete(good[..good.len() - 1].to_vec())
            ),
            Outcome::InspectInvalid
        ));
        assert!(matches!(
            finish(
                Operation::Inspect,
                &source.id,
                complete(vec![b'x'; MAX_INSPECT_BYTES + 1])
            ),
            Outcome::InspectInvalid
        ));
        assert!(matches!(
            finish(
                Operation::Inspect,
                &source.id,
                ExecOutcome::Completed {
                    stdout: good.clone(),
                    stderr: b"SECRET".to_vec(),
                    exit_status: 0
                }
            ),
            Outcome::InspectInvalid
        ));
        assert!(
            matches!(finish(Operation::Inspect, &source.id, ExecOutcome::Completed {stdout:good, stderr:b"SECRET".to_vec(), exit_status:1}), Outcome::Failed {stdout,stderr,..} if stdout.is_empty() && stderr.is_empty())
        );
        assert!(matches!(
            finish(
                Operation::Inspect,
                &source.id,
                ExecOutcome::Incomplete {
                    reason: IncompleteReason::Cancelled,
                    may_have_run: true
                }
            ),
            Outcome::Incomplete { .. }
        ));
        let mut changed = source.clone();
        changed.status = "changed".into();
        assert!(!review.matches(&changed));
    }

    #[test]
    fn image_inspect_requires_full_digest_and_never_mutates_or_retargets() {
        let mut row = Image {
            id: format!("sha256:{}", "a".repeat(64)),
            repository: "fixture;$(bad)".into(),
            tag: "latest".into(),
            created_at: "fixture".into(),
            created_since: "fixture".into(),
            size: "1MB".into(),
        };
        let exact = OperationRow::Image(row.clone());
        let review = Review::new_row(&exact, Operation::ImageInspect).unwrap();
        assert_eq!(
            review.command_preview(),
            format!(
                "{PREFIX} image inspect --format '{IMAGE_INSPECT_FORMAT}' -- {}",
                row.id
            )
        );
        assert!(!review.command_preview().contains("--force"));
        assert!(!review.command_preview().contains(&row.repository));
        assert!(review.matches_row(&exact));
        row.tag = "changed".into();
        assert!(!review.matches_row(&OperationRow::Image(row.clone())));
        assert!(Review::new_row(&exact, Operation::Remove).is_err());
        assert!(Review::new(&super::tests::row("exited"), Operation::ImageInspect).is_err());
        for invalid in [
            "sha256:123abc",
            "name:tag",
            "--force",
            &"a".repeat(64),
            &format!("sha256:{}", "A".repeat(64)),
        ] {
            row.id = invalid.to_owned();
            assert!(
                Review::new_row(&OperationRow::Image(row.clone()), Operation::ImageInspect)
                    .is_err()
            );
        }
        assert!(matches!(
            finish(
                Operation::ImageInspect,
                exact.id(),
                ExecOutcome::Incomplete {
                    reason: IncompleteReason::Cancelled,
                    may_have_run: true
                }
            ),
            Outcome::Incomplete {
                may_have_run: true,
                ..
            }
        ));
    }
    #[test]
    fn image_inspection_matches_full_digest_and_hides_raw_failures() {
        let id = format!("sha256:{}", "a".repeat(64));
        let json = format!(
            r#"{{"id":"{id}","architecture":"amd64","os":"linux","created":"2026-01-01T00:00:00Z","size":123}}"#
        );
        let completed = |stdout: String, stderr: &str, exit_status| ExecOutcome::Completed {
            stdout: stdout.into_bytes(),
            stderr: stderr.as_bytes().to_vec(),
            exit_status,
        };
        assert!(
            matches!(finish(Operation::ImageInspect,&id,completed(json.clone(),"",0)),Outcome::ImageReported(v) if v.id == id)
        );
        for invalid in [
            json.replace(&id, &format!("sha256:{}", "b".repeat(64))),
            json.replace("\"size\":123", "\"size\":123,\"env\":[]"),
            json[..json.len() - 1].into(),
        ] {
            assert!(matches!(
                finish(Operation::ImageInspect, &id, completed(invalid, "", 0)),
                Outcome::InspectInvalid
            ));
        }
        assert!(matches!(
            finish(
                Operation::ImageInspect,
                &id,
                completed(json.clone(), "private", 0)
            ),
            Outcome::InspectInvalid
        ));
        assert!(
            matches!(finish(Operation::ImageInspect,&id,completed(json,"private",1)),Outcome::Failed{stdout,stderr,..} if stdout.is_empty() && stderr.is_empty())
        );
    }
    #[test]
    fn network_inspect_exact_projected_identity_and_no_mutation() {
        let net = Network {
            id: "a".repeat(64),
            name: "fixture".into(),
            driver: "bridge".into(),
            scope: "local".into(),
        };
        let source = OperationRow::Network(net.clone());
        let review = Review::new_row(&source, Operation::NetworkInspect).unwrap();
        assert_eq!(
            review.command_preview(),
            format!(
                "{PREFIX} network inspect --format '{NETWORK_INSPECT_FORMAT}' -- {}",
                net.id
            )
        );
        assert!(Review::new_row(&source, Operation::Remove).is_err());
        assert!(Review::new_row(&source, Operation::ImageInspect).is_err());
        assert!(Review::new_row(&source, Operation::Inspect).is_err());
        let mut stale = net.clone();
        stale.name = "changed".into();
        assert!(!review.matches_row(&OperationRow::Network(stale)));
        let json = format!(
            r#"{{"id":"{}","name":"fixture","driver":"bridge","scope":"local","internal":false,"attachable":true,"ingress":false,"ipv6":false}}"#,
            net.id
        );
        let completed = |stdout: String, stderr: &str, exit_status| ExecOutcome::Completed {
            stdout: stdout.into_bytes(),
            stderr: stderr.as_bytes().to_vec(),
            exit_status,
        };
        assert!(
            matches!(finish(Operation::NetworkInspect,&net.id,completed(json.clone(),"",0)), Outcome::NetworkReported(v) if v.id == net.id)
        );
        for invalid in [
            json.replace(&net.id, &"b".repeat(64)),
            json.replace("fixture", "x\\u001b"),
            json.replace("\"ipv6\":false", "\"ipv6\":false,\"labels\":{}"),
            json.replace("\"ipv6\":false", "\"ipv6\":false,\"ipv6\":true"),
            json[..json.len() - 1].into(),
        ] {
            assert!(matches!(
                finish(
                    Operation::NetworkInspect,
                    &net.id,
                    completed(invalid, "", 0)
                ),
                Outcome::InspectInvalid
            ));
        }
        assert!(matches!(
            finish(
                Operation::NetworkInspect,
                &net.id,
                completed(json.clone(), "private", 0)
            ),
            Outcome::InspectInvalid
        ));
        assert!(
            matches!(finish(Operation::NetworkInspect,&net.id,completed(json,"private",1)),Outcome::Failed{stdout,stderr,..} if stdout.is_empty() && stderr.is_empty())
        );
    }
}
