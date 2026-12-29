//! Read-only view of the remote user's crontab and Tauri-managed records.
//! Never execute metadata, write a crontab, create remote temp files or logs,
//! infer successful scheduling from declared metadata, or retry automatically.
use crate::{
    PaneSession,
    network_diagnostic::display_output,
    remote_exec::{
        Admission, ExecTask, IncompleteReason, MAX_OUTPUT, Outcome as ExecOutcome, ReviewedCommand,
    },
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use std::time::{Duration, Instant};

pub const READ_COMMAND: &str = "LC_ALL=C timeout --kill-after=1s 6s crontab -l";
const BEGIN: &str = "# MXTERM-SCHEDULE-BEGIN";
const END: &str = "# MXTERM-SCHEDULE-END";
const MAX_TASKS: usize = 128;
const MAX_LINES: usize = 4096;
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ParseError {
    TooLarge,
    TooMany,
    Malformed,
    DuplicateId,
    InvalidMetadata,
}
/// Declared fields only; remote metadata is untrusted, never an executable
/// plan or proof that its body actually runs what the metadata says.
pub struct ManagedTask {
    pub id: String,
    pub name: String,
    pub cron: String,
    pub command: String,
    pub declared_enabled: bool,
    pub updated_at: String,
    pub actual_line: String,
    pub prefix_consistent: bool,
}
pub struct Listing {
    pub managed: Vec<ManagedTask>,
    pub unmanaged_lines: usize,
}
fn safe_metadata(s: &str, max: usize) -> bool {
    !s.trim().is_empty()
        && s.len() <= max
        && !s.chars().any(|c| {
            c.is_control()
                || matches!(c,'\u{2028}'|'\u{2029}'|'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
        })
}
fn decode(s: &str, max: usize, command: bool) -> Result<String, ParseError> {
    let bytes = URL_SAFE_NO_PAD
        .decode(s)
        .map_err(|_| ParseError::InvalidMetadata)?;
    if bytes.is_empty() || bytes.len() > max || URL_SAFE_NO_PAD.encode(&bytes) != s {
        return Err(ParseError::InvalidMetadata);
    }
    let text = String::from_utf8(bytes).map_err(|_| ParseError::InvalidMetadata)?;
    if command {
        if text.trim().is_empty()
            || text.contains('\0')
            || text
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\r' | '\n' | '\t'))
        {
            return Err(ParseError::InvalidMetadata);
        }
    } else if !safe_metadata(&text, max) {
        return Err(ParseError::InvalidMetadata);
    }
    Ok(text)
}
fn field<'a>(line: &'a str, key: &str) -> Result<&'a str, ParseError> {
    let (actual, value) = line
        .strip_prefix("# ")
        .and_then(|s| s.split_once('='))
        .ok_or(ParseError::InvalidMetadata)?;
    if actual != key || value.is_empty() {
        return Err(ParseError::InvalidMetadata);
    }
    Ok(value)
}
fn parse_block(block: &[&str]) -> Result<ManagedTask, ParseError> {
    // Exact generated order from fixed Tauri renderer. Unexpected versions
    // are reported as unsupported/malformed instead of inventing a task.
    if block.len() != 7 {
        return Err(ParseError::Malformed);
    }
    let id = field(block[0], "id")?;
    if id.len() > 96
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(ParseError::InvalidMetadata);
    }
    let name = decode(field(block[1], "name")?, 512, false)?;
    let cron = decode(field(block[2], "cron")?, 256, false)?;
    if cron.starts_with('@') {
        if !matches!(
            cron.as_str(),
            "@hourly" | "@daily" | "@weekly" | "@monthly" | "@reboot"
        ) {
            return Err(ParseError::InvalidMetadata);
        }
    } else if cron.split_whitespace().count() != 5 {
        return Err(ParseError::InvalidMetadata);
    }
    let command = decode(field(block[3], "command")?, 4096, true)?;
    let declared_enabled = match field(block[4], "enabled")? {
        "true" => true,
        "false" => false,
        _ => return Err(ParseError::InvalidMetadata),
    };
    let updated_at = field(block[5], "updated_at")?;
    if !safe_metadata(updated_at, 128) {
        return Err(ParseError::InvalidMetadata);
    }
    let actual = block[6];
    if actual.is_empty() || actual.len() > 16384 || actual.contains('\0') {
        return Err(ParseError::Malformed);
    }
    let prefix = if declared_enabled {
        format!("{cron} ")
    } else {
        format!("# disabled: {cron} ")
    };
    // Prefix consistency is a warning only, not equivalence to decoded metadata.
    let prefix_consistent = actual.starts_with(&prefix);
    Ok(ManagedTask {
        id: id.into(),
        name,
        cron,
        command,
        declared_enabled,
        updated_at: updated_at.into(),
        actual_line: actual.into(),
        prefix_consistent,
    })
}
pub fn parse(stdout: &[u8]) -> Result<Listing, ParseError> {
    if stdout.len() > MAX_OUTPUT {
        return Err(ParseError::TooLarge);
    }
    let text = std::str::from_utf8(stdout).map_err(|_| ParseError::Malformed)?;
    if text.contains('\0') {
        return Err(ParseError::Malformed);
    }
    let lines: Vec<_> = text.lines().collect();
    if lines.len() > MAX_LINES {
        return Err(ParseError::TooMany);
    }
    let mut i = 0;
    let mut managed: Vec<ManagedTask> = Vec::new();
    let mut unmanaged_lines = 0;
    while i < lines.len() {
        let line = lines[i].trim();
        if line == END {
            return Err(ParseError::Malformed);
        }
        if line != BEGIN {
            unmanaged_lines += 1;
            i += 1;
            continue;
        }
        if managed.len() >= MAX_TASKS {
            return Err(ParseError::TooMany);
        }
        let start = i + 1;
        i = start;
        while i < lines.len() && lines[i].trim() != END {
            if lines[i].trim() == BEGIN {
                return Err(ParseError::Malformed);
            }
            i += 1;
        }
        if i == lines.len() {
            return Err(ParseError::Malformed);
        }
        let task = parse_block(&lines[start..i])?;
        if managed.iter().any(|t| t.id == task.id) {
            return Err(ParseError::DuplicateId);
        }
        managed.push(task);
        i += 1;
    }
    Ok(Listing {
        managed,
        unmanaged_lines,
    })
}
pub enum Outcome {
    Listed {
        listing: Listing,
        stderr: String,
    },
    InvalidOutput {
        error: ParseError,
        stderr: String,
    },
    CommandFailed {
        exit_status: u32,
        stderr: String,
    },
    Rejected,
    Incomplete {
        reason: IncompleteReason,
        may_have_run: bool,
    },
}
fn finish(outcome: ExecOutcome) -> Outcome {
    match outcome {
        ExecOutcome::Completed {
            stdout,
            stderr,
            exit_status: 0,
        } => match parse(&stdout) {
            Ok(listing) => Outcome::Listed {
                listing,
                stderr: display_output(&stderr),
            },
            Err(error) => Outcome::InvalidOutput {
                error,
                stderr: display_output(&stderr),
            },
        },
        // Do not interpret arbitrary "no crontab" substrings, permission
        // errors, or missing tools as a successful empty inventory.
        ExecOutcome::Completed {
            stderr,
            exit_status,
            ..
        } => Outcome::CommandFailed {
            exit_status,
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
pub struct Task {
    generation: u64,
    started: Instant,
    exec: ExecTask,
}
pub struct Receipt {
    pub generation: u64,
    pub observed_elapsed: Duration,
    pub outcome: Outcome,
}
pub fn start(pane: &PaneSession, generation: u64) -> Result<Task, Admission> {
    let started = Instant::now();
    let exec = pane.exec_reviewed(
        generation,
        ReviewedCommand::new(READ_COMMAND.into()).expect("fixed command"),
    )?;
    Ok(Task {
        generation,
        started,
        exec,
    })
}
impl Task {
    pub fn cancel(&self) {
        self.exec.cancel();
    }
    pub fn poll(&mut self) -> Option<Receipt> {
        Some(Receipt {
            generation: self.generation,
            observed_elapsed: self.started.elapsed(),
            outcome: finish(self.exec.poll()?),
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn block(id: &str, enabled: bool, body: &str) -> String {
        format!(
            "{BEGIN}\n# id={id}\n# name={}\n# cron={}\n# command={}\n# enabled={enabled}\n# updated_at=2026-12-28T00:00:00Z\n{body}\n{END}\n",
            URL_SAFE_NO_PAD.encode("测试".as_bytes()),
            URL_SAFE_NO_PAD.encode(b"*/5 * * * *"),
            URL_SAFE_NO_PAD.encode(b"echo synthetic")
        )
    }
    #[test]
    fn generated_records_and_unmanaged_count_keep_declared_vs_actual_distinct() {
        let text = format!(
            "# unmanaged\nMAILTO=local\n{}{}{}",
            block("id-1", true, "*/5 * * * * fixture-wrapper"),
            block("id-2", false, "# disabled: */5 * * * * fixture-wrapper"),
            block("id-3", true, "# tampered actual body")
        );
        let list = parse(text.as_bytes()).ok().unwrap();
        assert_eq!(list.unmanaged_lines, 2);
        assert_eq!(list.managed.len(), 3);
        assert_eq!(list.managed[0].name, "测试");
        assert_eq!(list.managed[0].command, "echo synthetic");
        assert!(list.managed[0].declared_enabled && list.managed[0].prefix_consistent);
        assert!(!list.managed[1].declared_enabled && list.managed[1].prefix_consistent);
        assert!(list.managed[2].declared_enabled && !list.managed[2].prefix_consistent);
        assert!(parse(b"").ok().unwrap().managed.is_empty());
    }
    #[test]
    fn malformed_managed_blocks_never_become_successful_empty_list() {
        let valid = block("fixture", true, "*/5 * * * * wrapper");
        for bad in [
            format!("{BEGIN}\n"),
            format!("{BEGIN}\n{BEGIN}\n{END}"),
            format!("{END}\n"),
            valid.replace("# id=fixture", "# id=bad/id"),
            valid.replace("# enabled=true", "# enabled=maybe"),
            valid.replace("# command=ZWNobyBzeW50aGV0aWM", "# command=invalid%"),
            valid.replace("# name=", "# id="),
        ] {
            assert!(parse(bad.as_bytes()).is_err());
        }
        let duplicate = format!("{valid}{valid}");
        assert_eq!(
            parse(duplicate.as_bytes()).err(),
            Some(ParseError::DuplicateId)
        );
        assert_eq!(
            parse(&vec![b'x'; MAX_OUTPUT + 1]).err(),
            Some(ParseError::TooLarge)
        );
    }
    #[test]
    fn exit_nonzero_and_incomplete_never_infer_no_crontab() {
        assert!(matches!(
            finish(ExecOutcome::Completed {
                stdout: vec![],
                stderr: b"no crontab for fixture".to_vec(),
                exit_status: 1
            }),
            Outcome::CommandFailed { exit_status: 1, .. }
        ));
        assert!(matches!(
            finish(ExecOutcome::Incomplete {
                reason: IncompleteReason::TimedOut,
                may_have_run: true
            }),
            Outcome::Incomplete {
                may_have_run: true,
                ..
            }
        ));
        assert!(matches!(
            finish(ExecOutcome::Completed {
                stdout: b"\xff".to_vec(),
                stderr: vec![],
                exit_status: 0
            }),
            Outcome::InvalidOutput { .. }
        ));
        let local = PaneSession::new_local();
        assert!(matches!(
            start(&local, local.generation()),
            Err(Admission::NotConnected)
        ));
    }
}
