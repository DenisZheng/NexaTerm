//! Groundwork for one reviewed fresh Linux MCP monitor operation. This is
//! a fixed literal probe plus strict typed disclosure review, not a tool,
//! session capability, remote executor, network listener or autonomous job.
//! The future caller must separately bind the exact live pane and request,
//! authorize dispatch via the existing reviewed exec channel, and verify
//! the same owner/lease/receipt before approving disclosure.
use super::{
    MonitorError, Outcome, ReviewedCommand,
    detail::{Mount, parse_mounts},
    parse_host_sections, script_command, strict_sections, validated_text,
};
use crate::remote_exec::IncompleteReason;
use serde::Serialize;
use zeroize::Zeroizing;

pub const MAX_SAMPLE_BYTES: usize = 128 * 1024;
pub const MAX_DISCLOSURE_BYTES: usize = 16 * 1024;
pub const MAX_MOUNTS: usize = 20;
const MAX_MOUNT_NAME_BYTES: usize = 512;

// The two empty legacy host sections let us use the existing parser without
// collecting OS release, per-core counters, process IDs/args, interfaces,
// routes, device identity, GPU data or terminal text. No user/RPC values
// are interpolated. The memory filter copies only the fields used by the
// existing numeric parser. df source exit status is captured rather than
// lost through a pipe to head; the existing exec output and deadline caps
// bound total collection, and only the first twenty valid rows may leave.
const SCRIPT: &str = r#"LC_ALL=C; export LC_ALL
printf 'MXBEGIN\thost\n'
printf 'hostname\t%s\n' "$(hostname 2>/dev/null || true)"
printf 'uptime\t%s\n' "$(cut -d' ' -f1 /proc/uptime 2>/dev/null || true)"
printf 'MXEND\thost\nMXBEGIN\tos_release\nMXEND\tos_release\nMXBEGIN\tcpu_stat\nMXEND\tcpu_stat\nMXBEGIN\tloadavg\n'
cut -d' ' -f1-3 /proc/loadavg 2>/dev/null || true
printf 'MXEND\tloadavg\nMXBEGIN\tmeminfo\n'
grep -E '^(MemTotal|MemAvailable|MemFree|Buffers|Cached|SwapTotal|SwapFree):' /proc/meminfo 2>/dev/null || true
printf 'MXEND\tmeminfo\nMXBEGIN\tdf\n'
df -P -B1 -l 2>/dev/null
printf 'MXDFSTATUS\t%d\n' "$?"
printf 'MXEND\tdf\n'"#;
const SECTIONS: [&str; 6] = ["host", "os_release", "cpu_stat", "loadavg", "meminfo", "df"];

#[derive(Debug, Eq, PartialEq)]
pub enum ProbeError {
    Declined,
    Rejected,
    Incomplete {
        reason: IncompleteReason,
        may_have_run: bool,
    },
    NonZeroExit(u32),
    UnexpectedStderr,
    SampleLimit,
    InvalidOutput,
    DisclosureLimit,
}
impl From<MonitorError> for ProbeError {
    fn from(_: MonitorError) -> Self {
        Self::InvalidOutput
    }
}

/// Reviewable constant only; not a credential or transport permit.
pub struct ProbeReview {
    _private: (),
}
impl ProbeReview {
    pub fn new() -> Self {
        Self { _private: () }
    }
    /// Exact literal script for the trusted local user to inspect. The
    /// existing native quoting helper wraps this as one reviewed command.
    pub fn script(&self) -> &'static str {
        SCRIPT
    }
    /// A decline produces no command or pending result. Actual pane,
    /// service/client and request authority are separate future checks.
    pub fn approve(self, confirmed: bool) -> Result<(ReviewedCommand, PendingProbe), ProbeError> {
        if !confirmed {
            return Err(ProbeError::Declined);
        }
        Ok((script_command(SCRIPT), PendingProbe { _private: () }))
    }
}
impl Default for ProbeReview {
    fn default() -> Self {
        Self::new()
    }
}

/// One pending result slot, consuming even an invalid/failing outcome.
/// Caller associates this with its actual exact ExecTask and owner.
pub struct PendingProbe {
    _private: (),
}
impl PendingProbe {
    pub fn finish(self, outcome: Outcome) -> Result<DisclosureReview, ProbeError> {
        match outcome {
            Outcome::Completed {
                stdout,
                stderr,
                exit_status,
            } => {
                // Remote-controlled content can contain secrets even in a
                // nominally read-only result. Raw bytes never enter the
                // review JSON or errors and are zeroized on this path.
                let stdout = Zeroizing::new(stdout);
                let stderr = Zeroizing::new(stderr);
                if exit_status != 0 {
                    return Err(ProbeError::NonZeroExit(exit_status));
                }
                if !stderr.is_empty() {
                    return Err(ProbeError::UnexpectedStderr);
                }
                let result = parse(&stdout)?;
                let json = Zeroizing::new(
                    serde_json::to_string_pretty(&result).map_err(|_| ProbeError::InvalidOutput)?,
                );
                if json.len() > MAX_DISCLOSURE_BYTES {
                    return Err(ProbeError::DisclosureLimit);
                }
                Ok(DisclosureReview { json })
            }
            Outcome::Rejected => Err(ProbeError::Rejected),
            Outcome::Incomplete {
                reason,
                may_have_run,
            } => Err(ProbeError::Incomplete {
                reason,
                may_have_run,
            }),
        }
    }
}

/// Exact normalized, bounded result to be inspected by the local user.
/// Remote text is untrusted and may contain private data. Raw hostname and
/// mount labels are never automatically forwarded and may be declined.
pub struct DisclosureReview {
    json: Zeroizing<String>,
}
impl DisclosureReview {
    pub fn preview(&self) -> &str {
        &self.json
    }
    /// Explicit approval consumes the review and preserves the exact
    /// displayed JSON. This pure step never sends it to any recipient.
    pub fn approve(self, confirmed: bool) -> Result<ApprovedSnapshot, ProbeError> {
        if !confirmed {
            return Err(ProbeError::Declined);
        }
        Ok(ApprovedSnapshot { json: self.json })
    }
}

/// Move-only result for a future exact local authorized response. No
/// runtime owner is encoded here; the caller must independently recheck it.
pub struct ApprovedSnapshot {
    json: Zeroizing<String>,
}
impl ApprovedSnapshot {
    pub fn json(&self) -> &str {
        &self.json
    }
}

#[derive(Serialize)]
struct Snapshot {
    complete: bool,
    hostname: Option<String>,
    uptime_seconds: Option<u64>,
    load_average: Option<[f64; 3]>,
    memory: Option<MemoryProjection>,
    disk: DiskProjection,
}
#[derive(Serialize)]
struct MemoryProjection {
    total_bytes: u64,
    available_bytes: Option<u64>,
    used_bytes: Option<u64>,
    swap_total_bytes: Option<u64>,
    swap_used_bytes: Option<u64>,
}
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum DiskSource {
    Complete,
    CommandFailed,
    Unavailable,
}
#[derive(Serialize)]
struct DiskProjection {
    source: DiskSource,
    truncated: bool,
    observed_mount_count: usize,
    mounts: Vec<MountProjection>,
}
#[derive(Serialize)]
struct MountProjection {
    mount_point: String,
    total_bytes: u64,
    used_bytes: u64,
    available_bytes: u64,
    usage_percent: u16,
}

fn safe_mount_name(name: &str) -> bool {
    name.starts_with('/')
        && name.len() <= MAX_MOUNT_NAME_BYTES
        && name.trim() == name
        && name.chars().all(|c| {
            (c.is_ascii() && (c == ' ' || c.is_ascii_graphic()))
                || (!c.is_ascii() && c.is_alphanumeric())
        })
}
fn safe_hostname(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 253
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}
fn project_mount(m: Mount) -> Result<MountProjection, ProbeError> {
    if !safe_mount_name(&m.mount_point) {
        return Err(ProbeError::InvalidOutput);
    }
    // Never disclose df filesystem source: network paths can contain
    // server addresses, account or credential-like segments.
    Ok(MountProjection {
        mount_point: m.mount_point,
        total_bytes: m.total_bytes,
        used_bytes: m.used_bytes,
        available_bytes: m.available_bytes,
        usage_percent: m.usage_percent,
    })
}
fn disk(lines: &[&str]) -> Result<DiskProjection, ProbeError> {
    let (last, rows) = lines.split_last().ok_or(ProbeError::InvalidOutput)?;
    let status = last
        .strip_prefix("MXDFSTATUS\t")
        .filter(|t| !t.is_empty() && t.len() <= 3 && t.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|n| n.parse::<u8>().ok())
        .ok_or(ProbeError::InvalidOutput)?;
    let parsed = parse_mounts(rows)?;
    let count = parsed.len();
    let source = if status != 0 {
        DiskSource::CommandFailed
    } else if count == 0 {
        DiskSource::Unavailable
    } else {
        DiskSource::Complete
    };
    // Validate every row, including undisclosed tails, so structurally
    // malformed or unexpected paths cannot masquerade as complete data.
    let mut mounts = Vec::with_capacity(count.min(MAX_MOUNTS));
    for m in parsed {
        let projection = project_mount(m)?;
        if mounts.len() < MAX_MOUNTS {
            mounts.push(projection);
        }
    }
    Ok(DiskProjection {
        source,
        truncated: count > MAX_MOUNTS,
        observed_mount_count: count,
        mounts,
    })
}
fn parse(output: &[u8]) -> Result<Snapshot, ProbeError> {
    if output.len() > MAX_SAMPLE_BYTES {
        return Err(ProbeError::SampleLimit);
    }
    let text = validated_text(output)?;
    let sections = strict_sections(text, &SECTIONS)?;
    // Fail on extra host/OS/cpu fields; only the literal narrow probe shape
    // is accepted. Existing host parser checks numeric values and units.
    if !sections[1].is_empty()
        || !sections[2].is_empty()
        || sections[0].iter().any(|line| {
            !line
                .split_once('\t')
                .is_some_and(|(key, _)| matches!(key, "hostname" | "uptime"))
        })
        || sections[3]
            .iter()
            .any(|line| line.split_whitespace().count() != 3)
        || sections[4].iter().any(|line| {
            !line.split_once(':').is_some_and(|(key, _)| {
                matches!(
                    key,
                    "MemTotal"
                        | "MemAvailable"
                        | "MemFree"
                        | "Buffers"
                        | "Cached"
                        | "SwapTotal"
                        | "SwapFree"
                )
            })
        })
    {
        return Err(ProbeError::InvalidOutput);
    }
    let host = parse_host_sections(&sections[..5])?;
    if host
        .hostname
        .as_deref()
        .is_some_and(|name| !safe_hostname(name))
    {
        return Err(ProbeError::InvalidOutput);
    }
    let memory = host.memory.map(|m| MemoryProjection {
        total_bytes: m.total_bytes,
        available_bytes: m.available_bytes,
        used_bytes: m.used_bytes(),
        swap_total_bytes: m.swap_total_bytes,
        swap_used_bytes: m.swap_used_bytes,
    });
    let disk = disk(&sections[5])?;
    let complete = host.hostname.is_some()
        && host.uptime_seconds.is_some()
        && host.load_avg.is_some()
        && memory.as_ref().is_some_and(|m| {
            m.available_bytes.is_some()
                && m.used_bytes.is_some()
                && m.swap_total_bytes.is_some()
                && m.swap_used_bytes.is_some()
        })
        && matches!(disk.source, DiskSource::Complete)
        && !disk.truncated;
    // All absent cannot be mislabelled as a successful empty snapshot.
    if host.hostname.is_none()
        && host.uptime_seconds.is_none()
        && host.load_avg.is_none()
        && memory.is_none()
        && disk.mounts.is_empty()
    {
        return Err(ProbeError::InvalidOutput);
    }
    Ok(Snapshot {
        complete,
        hostname: host.hostname,
        uptime_seconds: host.uptime_seconds,
        load_average: host.load_avg,
        memory,
        disk,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    const HOST: &str = "hostname\tfixture-host\nuptime\t123.75\n";
    const LOAD: &str = "0.10 0.20 0.30\n";
    const MEM: &str =
        "MemTotal: 1024 kB\nMemAvailable: 256 kB\nSwapTotal: 512 kB\nSwapFree: 128 kB\n";
    const DF: &str = "Filesystem 1-blocks Used Available Capacity Mounted on\n//UNEXPORTED-source 100 40 60 40% /fixture mount\n";
    fn fixture(host: &str, load: &str, mem: &str, df: &str, status: u8) -> Vec<u8> {
        format!("MXBEGIN\thost\n{host}MXEND\thost\nMXBEGIN\tos_release\nMXEND\tos_release\nMXBEGIN\tcpu_stat\nMXEND\tcpu_stat\nMXBEGIN\tloadavg\n{load}MXEND\tloadavg\nMXBEGIN\tmeminfo\n{mem}MXEND\tmeminfo\nMXBEGIN\tdf\n{df}MXDFSTATUS\t{status}\nMXEND\tdf\n").into_bytes()
    }
    fn completed(stdout: Vec<u8>) -> Outcome {
        Outcome::Completed {
            stdout,
            stderr: vec![],
            exit_status: 0,
        }
    }
    fn pending() -> PendingProbe {
        ProbeReview::new().approve(true).unwrap().1
    }
    fn value(review: &DisclosureReview) -> Value {
        serde_json::from_str(review.preview()).unwrap()
    }

    #[test]
    fn fixed_literal_probe_no_secret_paths_or_extra_scope() {
        let review = ProbeReview::new();
        assert!(review.script().contains("df -P -B1 -l"));
        assert!(review.script().contains("MXDFSTATUS"));
        for bad in [
            "/etc/os-release",
            "/proc/stat",
            "/proc/net",
            "ps -",
            "nvidia",
            "lsblk",
            "sudo",
            "curl",
            "ssh ",
        ] {
            assert!(!review.script().contains(bad));
        }
        assert!(matches!(review.approve(false), Err(ProbeError::Declined)));
    }

    #[test]
    fn complete_snapshot_exact_bounded_review_and_no_filesystem_source() {
        let bytes = fixture(HOST, LOAD, MEM, DF, 0);
        let review = pending().finish(completed(bytes)).unwrap();
        let v = value(&review);
        assert_eq!(v["complete"], true);
        assert_eq!(v["hostname"], "fixture-host");
        assert_eq!(v["uptime_seconds"], 123);
        assert_eq!(v["load_average"], serde_json::json!([0.1, 0.2, 0.3]));
        assert_eq!(v["memory"]["total_bytes"], 1048576);
        assert_eq!(v["memory"]["used_bytes"], 786432);
        assert_eq!(v["memory"]["swap_used_bytes"], 393216);
        assert_eq!(v["disk"]["source"], "complete");
        assert_eq!(v["disk"]["mounts"][0]["mount_point"], "/fixture mount");
        assert_eq!(v["disk"]["mounts"][0]["usage_percent"], 40);
        assert!(!review.preview().contains("UNEXPORTED"));
        assert!(!review.preview().contains("filesystem"));
        let shown = review.preview().to_owned();
        assert_eq!(review.approve(true).unwrap().json(), shown);
        let review = pending()
            .finish(completed(fixture(HOST, LOAD, MEM, DF, 0)))
            .unwrap();
        assert!(matches!(review.approve(false), Err(ProbeError::Declined)));
    }

    #[test]
    fn missing_partial_command_failure_and_mount_truncation_are_honest() {
        let review = pending()
            .finish(completed(fixture(
                "hostname\t\nuptime\t123\n",
                "",
                "",
                "",
                1,
            )))
            .unwrap();
        let v = value(&review);
        assert_eq!(v["complete"], false);
        assert!(v["hostname"].is_null());
        assert!(v["memory"].is_null());
        assert_eq!(v["disk"]["source"], "command_failed");
        // Even an exit-zero df with no mount observations is unavailable,
        // rather than a complete disk sample with fabricated zero values.
        let no_disk = pending()
            .finish(completed(fixture(HOST, LOAD, MEM, "", 0)))
            .unwrap();
        let v = value(&no_disk);
        assert_eq!(v["disk"]["source"], "unavailable");
        assert_eq!(v["complete"], false);
        let review = pending()
            .finish(completed(fixture(HOST, LOAD, MEM, DF, 1)))
            .unwrap();
        let v = value(&review);
        assert_eq!(v["complete"], false);
        assert_eq!(v["disk"]["source"], "command_failed");
        assert_eq!(v["disk"]["mounts"].as_array().unwrap().len(), 1);
        let header = "Filesystem 1-blocks Used Available Capacity Mounted on\n";
        let df = (0..MAX_MOUNTS + 3).fold(header.to_owned(), |mut s, i| {
            use std::fmt::Write;
            writeln!(&mut s, "UNEXPORTED-{i} 100 20 80 20% /fixture-{i}").unwrap();
            s
        });
        let review = pending()
            .finish(completed(fixture(HOST, LOAD, MEM, &df, 0)))
            .unwrap();
        let v = value(&review);
        assert_eq!(v["complete"], false);
        assert_eq!(v["disk"]["truncated"], true);
        assert_eq!(v["disk"]["observed_mount_count"], 23);
        assert_eq!(v["disk"]["mounts"].as_array().unwrap().len(), 20);
        assert!(!review.preview().contains("UNEXPORTED"));
        assert!(!review.preview().contains("/fixture-22"));
        assert!(matches!(
            pending().finish(completed(fixture("", "", "", "", 1))),
            Err(ProbeError::InvalidOutput)
        ));
    }

    #[test]
    fn bad_shape_arbitrary_text_and_nonfinite_numbers_reject_whole_result() {
        for bytes in [
            fixture("hostname\tprivate@fixture\nuptime\t1\n", LOAD, MEM, DF, 0),
            fixture("hostname\tfixture\nuptime\tNaN\n", LOAD, MEM, DF, 0),
            fixture("hostname\tfixture\nhidden\tsecret\n", LOAD, MEM, DF, 0),
            fixture(HOST, "NaN 0 0\n", MEM, DF, 0),
            fixture(HOST, "0 0 0 1/2 99\n", MEM, DF, 0),
            fixture(HOST, LOAD, "MemTotal: 1 kB\nUNEXPORTED: 2 kB\n", DF, 0),
            fixture(
                HOST,
                LOAD,
                MEM,
                &DF.replace("/fixture mount", "/\u{202e}hidden"),
                0,
            ),
            fixture(HOST, LOAD, MEM, &DF.replace("40 60", "120 60"), 0),
            fixture(
                HOST,
                LOAD,
                MEM,
                &DF.replace("/fixture mount", "relative"),
                0,
            ),
            fixture(
                HOST,
                LOAD,
                MEM,
                &DF.replace("/fixture mount", &format!("/{}", "a".repeat(512))),
                0,
            ),
        ] {
            assert!(matches!(
                pending().finish(completed(bytes)),
                Err(ProbeError::InvalidOutput)
            ));
        }
        let valid = String::from_utf8(fixture(HOST, LOAD, MEM, DF, 0)).unwrap();
        for invalid in [
            valid.replace("MXDFSTATUS\t0\n", ""),
            valid.replace("MXDFSTATUS\t0\n", "MXDFSTATUS\t0\nMXDFSTATUS\t0\n"),
            valid.replace("MXDFSTATUS\t0\n", "MXDFSTATUS\t256\n"),
            valid.replace(
                "MXBEGIN\tos_release\n",
                "MXBEGIN\tos_release\nPRETTY_NAME=UNEXPORTED\n",
            ),
            valid.replace("MXEND\tdf\n", ""),
            valid.clone() + "UNEXPORTED",
        ] {
            assert!(matches!(
                pending().finish(completed(invalid.into_bytes())),
                Err(ProbeError::InvalidOutput)
            ));
        }
        assert!(matches!(
            pending().finish(completed(vec![b'a'; MAX_SAMPLE_BYTES + 1])),
            Err(ProbeError::SampleLimit)
        ));
    }

    #[test]
    fn incomplete_or_stderr_never_becomes_disclosure_and_flags_preserved() {
        assert!(matches!(
            pending().finish(Outcome::Rejected),
            Err(ProbeError::Rejected)
        ));
        for may_have_run in [false, true] {
            let result = pending().finish(Outcome::Incomplete {
                reason: IncompleteReason::TimedOut,
                may_have_run,
            });
            assert!(
                matches!(result,Err(ProbeError::Incomplete{reason:IncompleteReason::TimedOut,may_have_run:actual}) if actual==may_have_run)
            );
        }
        assert!(matches!(
            pending().finish(Outcome::Completed {
                stdout: fixture(HOST, LOAD, MEM, DF, 0),
                stderr: b"UNEXPORTED".to_vec(),
                exit_status: 0
            }),
            Err(ProbeError::UnexpectedStderr)
        ));
        assert!(matches!(
            pending().finish(Outcome::Completed {
                stdout: fixture(HOST, LOAD, MEM, DF, 0),
                stderr: vec![],
                exit_status: 9
            }),
            Err(ProbeError::NonZeroExit(9))
        ));
    }

    #[test]
    fn escaped_result_over_disclosure_budget_never_truncates_untrusted_text() {
        let header = "Filesystem 1-blocks Used Available Capacity Mounted on\n";
        let mount = format!("/{}", "\\".repeat(MAX_MOUNT_NAME_BYTES - 1));
        let rows = format!("source 100 20 80 20% {mount}\n").repeat(MAX_MOUNTS);
        let df = format!("{header}{rows}");
        assert!(matches!(
            pending().finish(completed(fixture(HOST, LOAD, MEM, &df, 0))),
            Err(ProbeError::DisclosureLimit)
        ));
    }
}
