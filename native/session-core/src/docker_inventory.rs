//! Read-only inventory on an explicitly reviewed live SSH pane. No Docker
//! mutation, daemon configuration, logs, image pull, privilege escalation,
//! local socket access, remote host fallback or arbitrary command input.
use crate::{
    PaneSession,
    network_diagnostic::display_output,
    remote_exec::{
        Admission, ExecTask, IncompleteReason, MAX_OUTPUT, Outcome as ExecOutcome, ReviewedCommand,
    },
};
pub mod container_ops;

use serde::Deserialize;
use std::time::{Duration, Instant};

const MAX_ROWS: usize = 512;
const MAX_FIELD: usize = 4096;
// A fixed rootful local Docker socket on the remote Linux host. An explicit
// socket and removal of DOCKER_CONTEXT/HOST prevent accidental CLI context
// redirection. Rootless/unavailable tools fail; never sudo or retry elsewhere.
const PREFIX: &str = "env -u DOCKER_HOST -u DOCKER_CONTEXT LC_ALL=C timeout --kill-after=1s 6s docker --host unix:///var/run/docker.sock";
const CONTAINERS: &str = r#"ps -a --no-trunc --format '{"ID":{{json .ID}},"Names":{{json .Names}},"Image":{{json .Image}},"State":{{json .State}},"Status":{{json .Status}},"Ports":{{json .Ports}},"CreatedAt":{{json .CreatedAt}},"RunningFor":{{json .RunningFor}}}'"#;
const IMAGES: &str = r#"images --no-trunc --format '{"ID":{{json .ID}},"Repository":{{json .Repository}},"Tag":{{json .Tag}},"CreatedAt":{{json .CreatedAt}},"CreatedSince":{{json .CreatedSince}},"Size":{{json .Size}}}'"#;
const NETWORKS: &str = r#"network ls --no-trunc --format '{"ID":{{json .ID}},"Name":{{json .Name}},"Driver":{{json .Driver}},"Scope":{{json .Scope}}}'"#;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Containers,
    Images,
    Networks,
}
impl Kind {
    /// Exact fixed remote command, displayed before a user-authorized one-shot
    /// admission. No user text, options, shell expansion or arbitrary URL.
    pub fn command_preview(self) -> String {
        format!(
            "{PREFIX} {}",
            match self {
                Self::Containers => CONTAINERS,
                Self::Images => IMAGES,
                Self::Networks => NETWORKS,
            }
        )
    }
    pub fn start(self, pane: &PaneSession, expected_generation: u64) -> Result<Task, Admission> {
        let started = Instant::now();
        let command = ReviewedCommand::new(self.command_preview()).expect("fixed bounded command");
        let exec = pane.exec_reviewed(expected_generation, command)?;
        Ok(Task {
            kind: self,
            generation: expected_generation,
            started,
            exec,
        })
    }
}

#[derive(Clone, Eq, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Container {
    #[serde(rename = "ID")]
    pub id: String,
    #[serde(rename = "Names")]
    pub name: String,
    #[serde(rename = "Image")]
    pub image: String,
    #[serde(rename = "State")]
    pub state: String,
    #[serde(rename = "Status")]
    pub status: String,
    #[serde(rename = "Ports")]
    pub ports: String,
    #[serde(rename = "CreatedAt")]
    pub created_at: String,
    #[serde(rename = "RunningFor")]
    pub running_for: String,
}
#[derive(Clone, Eq, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Image {
    #[serde(rename = "ID")]
    pub id: String,
    #[serde(rename = "Repository")]
    pub repository: String,
    #[serde(rename = "Tag")]
    pub tag: String,
    #[serde(rename = "CreatedAt")]
    pub created_at: String,
    #[serde(rename = "CreatedSince")]
    pub created_since: String,
    #[serde(rename = "Size")]
    pub size: String,
}
#[derive(Clone, Eq, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Network {
    #[serde(rename = "ID")]
    pub id: String,
    #[serde(rename = "Name")]
    pub name: String,
    #[serde(rename = "Driver")]
    pub driver: String,
    #[serde(rename = "Scope")]
    pub scope: String,
}

pub enum Rows {
    Containers(Vec<Container>),
    Images(Vec<Image>),
    Networks(Vec<Network>),
}
impl Rows {
    pub fn len(&self) -> usize {
        match self {
            Self::Containers(v) => v.len(),
            Self::Images(v) => v.len(),
            Self::Networks(v) => v.len(),
        }
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ParseError {
    TooLarge,
    TooManyRows,
    Malformed,
    InvalidField,
}
fn safe_field(s: &str) -> bool {
    s.len() <= MAX_FIELD
        && !s.chars().any(|c| {
            c.is_control()
                || matches!(c,'\u{2028}'|'\u{2029}'|'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
        })
}
fn identifier(s: &str) -> bool {
    let hex = s.strip_prefix("sha256:").unwrap_or(s);
    (12..=64).contains(&hex.len()) && hex.bytes().all(|b| b.is_ascii_hexdigit())
}
trait ValidateRow {
    fn valid(&self) -> bool;
}
impl ValidateRow for Container {
    fn valid(&self) -> bool {
        identifier(&self.id)
            && !self.name.is_empty()
            && !self.image.is_empty()
            && [
                &self.name,
                &self.image,
                &self.state,
                &self.status,
                &self.ports,
                &self.created_at,
                &self.running_for,
            ]
            .iter()
            .all(|s| safe_field(s))
    }
}
impl ValidateRow for Image {
    fn valid(&self) -> bool {
        identifier(&self.id)
            && !self.repository.is_empty()
            && !self.tag.is_empty()
            && [
                &self.repository,
                &self.tag,
                &self.created_at,
                &self.created_since,
                &self.size,
            ]
            .iter()
            .all(|s| safe_field(s))
    }
}
pub(super) fn full_network_id(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
impl ValidateRow for Network {
    fn valid(&self) -> bool {
        full_network_id(&self.id)
            && !self.name.is_empty()
            && !self.driver.is_empty()
            && !self.scope.is_empty()
            && [&self.name, &self.driver, &self.scope]
                .iter()
                .all(|s| safe_field(s))
    }
}
fn json_lines<T: serde::de::DeserializeOwned + ValidateRow>(
    stdout: &[u8],
) -> Result<Vec<T>, ParseError> {
    if stdout.len() > MAX_OUTPUT {
        return Err(ParseError::TooLarge);
    }
    let text = std::str::from_utf8(stdout).map_err(|_| ParseError::Malformed)?;
    let mut rows = Vec::new();
    for line in text.lines() {
        if rows.len() >= MAX_ROWS {
            return Err(ParseError::TooManyRows);
        }
        if line.trim().is_empty() {
            return Err(ParseError::Malformed);
        }
        let row: T = serde_json::from_str(line).map_err(|_| ParseError::Malformed)?;
        if !row.valid() {
            return Err(ParseError::InvalidField);
        }
        rows.push(row);
    }
    Ok(rows)
}
pub fn parse(kind: Kind, stdout: &[u8]) -> Result<Rows, ParseError> {
    match kind {
        Kind::Containers => json_lines(stdout).map(Rows::Containers),
        Kind::Images => json_lines(stdout).map(Rows::Images),
        Kind::Networks => {
            let rows: Vec<Network> = json_lines(stdout)?;
            let mut ids = std::collections::HashSet::new();
            if !rows.iter().all(|row| ids.insert(row.id.as_str())) {
                return Err(ParseError::InvalidField);
            }
            Ok(Rows::Networks(rows))
        }
    }
}

pub enum Outcome {
    Listed {
        rows: Rows,
        stderr: String,
    },
    InvalidOutput {
        error: ParseError,
        stderr: String,
    },
    CommandFailed {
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
fn finish(kind: Kind, outcome: ExecOutcome) -> Outcome {
    match outcome {
        ExecOutcome::Completed {
            stdout,
            stderr,
            exit_status: 0,
        } => match parse(kind, &stdout) {
            Ok(rows) => Outcome::Listed {
                rows,
                stderr: display_output(&stderr),
            },
            Err(error) => Outcome::InvalidOutput {
                error,
                stderr: display_output(&stderr),
            },
        },
        ExecOutcome::Completed {
            stdout,
            stderr,
            exit_status,
        } => Outcome::CommandFailed {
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
    pub kind: Kind,
    pub generation: u64,
    pub elapsed: Duration,
    pub outcome: Outcome,
}
pub struct Task {
    kind: Kind,
    generation: u64,
    started: Instant,
    exec: ExecTask,
}
impl Task {
    pub fn cancel(&self) {
        self.exec.cancel();
    }
    pub fn poll(&mut self) -> Option<Receipt> {
        let outcome = self.exec.poll()?;
        Some(Receipt {
            kind: self.kind,
            generation: self.generation,
            elapsed: self.started.elapsed(),
            outcome: finish(self.kind, outcome),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const CONTAINER:&[u8]=br#"{"ID":"0123456789ab","Names":"fixture","Image":"fixture:latest","State":"running","Status":"Up","Ports":"","CreatedAt":"today","RunningFor":"1h"}"#;
    const IMAGE:&[u8]=br#"{"ID":"sha256:0123456789abcdef","Repository":"fixture","Tag":"latest","CreatedAt":"today","CreatedSince":"1h","Size":"12MB"}"#;
    const NETWORK: &[u8] =
        br#"{"ID":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","Name":"fixture","Driver":"bridge","Scope":"local"}"#;
    #[test]
    fn fixed_preview_uses_explicit_local_socket_and_no_mutation() {
        for (kind, sub) in [
            (Kind::Containers, "ps -a --no-trunc"),
            (Kind::Images, "images --no-trunc"),
            (Kind::Networks, "network ls --no-trunc"),
        ] {
            let command = kind.command_preview();
            assert!(command.starts_with(PREFIX));
            assert!(command.contains(sub));
            assert!(
                !command.contains("sudo")
                    && !command.contains("docker rm")
                    && !command.contains("docker start")
            );
            assert!(
                !command.contains("{{json .}}"),
                "only selected fields, not command/labels"
            );
        }
    }
    #[test]
    fn actual_json_lines_are_typed_and_duplicates_images_are_valid() {
        assert!(
            matches!(parse(Kind::Containers,CONTAINER).unwrap(),Rows::Containers(v) if v.len()==1 && v[0].name=="fixture")
        );
        let twice = [IMAGE, b"\n", IMAGE].concat();
        assert!(matches!(parse(Kind::Images,&twice).unwrap(),Rows::Images(v) if v.len()==2));
        assert!(
            matches!(parse(Kind::Networks,NETWORK).unwrap(),Rows::Networks(v) if v.len()==1 && v[0].driver=="bridge")
        );
        assert!(parse(Kind::Containers, b"").unwrap().is_empty());
    }
    #[test]
    fn network_full_identity_duplicates_and_short_ids() {
        let row = String::from_utf8(NETWORK.to_vec()).unwrap();
        let full = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        for bad in ["0123456789ab", "unknown", &"A".repeat(64)] {
            assert_eq!(
                parse(Kind::Networks, row.replace(full, bad).as_bytes()).err(),
                Some(ParseError::InvalidField)
            );
        }
        assert_eq!(
            parse(
                Kind::Networks,
                [NETWORK, b"\n", NETWORK].concat().as_slice()
            )
            .err(),
            Some(ParseError::InvalidField)
        );
        let second = row.replace(full, &"a".repeat(64));
        assert!(
            matches!(parse(Kind::Networks,format!("{row}\n{second}\n").as_bytes()), Ok(Rows::Networks(v)) if v.len() == 2)
        );
    }
    #[test]
    fn malformed_partial_or_control_output_is_never_an_empty_success() {
        for bad in [
            b"not json".as_slice(),
            b"\n",
            b"{}",
            b"{\"ID\":\"abc\"}",
            b"\xff",
        ] {
            assert!(parse(Kind::Containers, bad).is_err());
        }
        let bad = String::from_utf8(CONTAINER.to_vec())
            .unwrap()
            .replace("fixture\",\"Image", "fixture\\u001b\",\"Image");
        assert_eq!(
            parse(Kind::Containers, bad.as_bytes()).err(),
            Some(ParseError::InvalidField)
        );
        let too_many = (0..MAX_ROWS + 1)
            .flat_map(|_| [NETWORK, b"\n"].concat())
            .collect::<Vec<_>>();
        assert_eq!(
            parse(Kind::Networks, &too_many).err(),
            Some(ParseError::TooManyRows)
        );
        assert_eq!(
            parse(Kind::Containers, &vec![b'x'; MAX_OUTPUT + 1]).err(),
            Some(ParseError::TooLarge)
        );
    }
    #[test]
    fn only_exit_zero_and_fully_parsed_data_are_listed() {
        assert!(matches!(
            finish(
                Kind::Containers,
                ExecOutcome::Completed {
                    stdout: CONTAINER.to_vec(),
                    stderr: vec![],
                    exit_status: 0
                }
            ),
            Outcome::Listed { .. }
        ));
        assert!(
            matches!(finish(Kind::Containers,ExecOutcome::Completed{stdout:CONTAINER.to_vec(),stderr:b"denied\x1b".to_vec(),exit_status:1}),Outcome::CommandFailed{exit_status:1,stderr,..} if !stderr.contains('\x1b'))
        );
        assert!(matches!(
            finish(
                Kind::Containers,
                ExecOutcome::Completed {
                    stdout: b"{bad".to_vec(),
                    stderr: vec![],
                    exit_status: 0
                }
            ),
            Outcome::InvalidOutput { .. }
        ));
        assert!(matches!(
            finish(
                Kind::Containers,
                ExecOutcome::Incomplete {
                    reason: IncompleteReason::TimedOut,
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
    fn stale_or_local_pane_fails_before_any_exec_admission() {
        let local = PaneSession::new_local();
        assert!(matches!(
            Kind::Containers.start(&local, local.generation()),
            Err(Admission::NotConnected)
        ));
        assert!(matches!(
            Kind::Networks.start(&local, local.generation() + 1),
            Err(Admission::Stale)
        ));
    }
}
