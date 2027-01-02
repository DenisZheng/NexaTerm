//! Initial Linux read-only host snapshot. Reuses the Tauri monitor collection
//! sections (/proc/stat, meminfo, loadavg, os-release) with strict native
//! framing and checked counters. No process arguments, writes or remote shell
//! interpolation; no parser invocation unless a complete zero-exit exec.
use crate::remote_exec::{MAX_OUTPUT, Outcome, ReviewedCommand};
use std::collections::{BTreeMap, HashMap};

#[path = "remote_monitor_detail.rs"]
mod detail;
#[path = "remote_monitor/mcp_probe.rs"]
pub mod mcp_probe;
pub use detail::{
    DetailedSnapshot, DiskRate, NetworkRate, Process, detailed_command, filter_processes,
    from_detailed_outcome,
};

const SCRIPT: &str = r#"LC_ALL=C; export LC_ALL
printf 'MXBEGIN\thost\n'
printf 'hostname\t%s\n' "$(hostname 2>/dev/null || true)"
printf 'uptime\t%s\n' "$(cut -d' ' -f1 /proc/uptime 2>/dev/null || true)"
printf 'uname\t%s\n' "$(uname -srm 2>/dev/null || true)"
printf 'MXEND\thost\nMXBEGIN\tos_release\n'
cat /etc/os-release 2>/dev/null || true
printf 'MXEND\tos_release\nMXBEGIN\tcpu_stat\n'
grep '^cpu' /proc/stat 2>/dev/null || true
printf 'MXEND\tcpu_stat\nMXBEGIN\tloadavg\n'
cat /proc/loadavg 2>/dev/null || true
printf 'MXEND\tloadavg\nMXBEGIN\tmeminfo\n'
cat /proc/meminfo 2>/dev/null || true
printf 'MXEND\tmeminfo\n'"#;

const SECTIONS: [&str; 5] = ["host", "os_release", "cpu_stat", "loadavg", "meminfo"];

pub fn command() -> ReviewedCommand {
    script_command(SCRIPT)
}

fn script_command(script: &str) -> ReviewedCommand {
    // The exact constant script only. POSIX single quotation (literal
    // quotes inside the script, not user input) preserves every byte.
    ReviewedCommand::new(format!("sh -c '{}'", script.replace('\'', "'\\''")))
        .expect("固定只读命令")
}

#[derive(Clone, Debug, PartialEq)]
pub struct HostSnapshot {
    pub hostname: Option<String>,
    pub uptime_seconds: Option<u64>,
    pub kernel: Option<String>,
    pub os: Option<String>,
    pub load_avg: Option<[f64; 3]>,
    pub cpu: Option<CpuCounters>,
    pub memory: Option<Memory>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CpuCounters {
    aggregate: [u64; 8],
    cores: BTreeMap<u32, [u64; 8]>,
}
impl CpuCounters {
    pub fn logical_cores(&self) -> usize {
        self.cores.len()
    }
    /// Only use previous from the exact same live connection generation.
    /// Centiseconds/ticks cancel in the ratio; guest times are already in user/nice.
    pub fn usage_since(&self, previous: &Self) -> Option<f64> {
        if self.cores.keys().ne(previous.cores.keys()) {
            return None;
        }
        let delta = self
            .aggregate
            .iter()
            .zip(previous.aggregate)
            .map(|(now, old)| now.checked_sub(old))
            .collect::<Option<Vec<_>>>()?;
        for (id, counters) in &self.cores {
            if counters
                .iter()
                .zip(previous.cores.get(id)?)
                .any(|(a, b)| a < b)
            {
                return None;
            }
        }
        let total = delta.iter().try_fold(0_u64, |sum, d| sum.checked_add(*d))?;
        let idle = delta[3].checked_add(delta[4])?;
        if total == 0 || idle > total {
            return None;
        }
        Some((total - idle) as f64 * 100. / total as f64)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Memory {
    pub total_bytes: u64,
    pub available_bytes: Option<u64>,
    pub swap_total_bytes: Option<u64>,
    pub swap_used_bytes: Option<u64>,
}
impl Memory {
    pub fn used_bytes(&self) -> Option<u64> {
        self.total_bytes.checked_sub(self.available_bytes?)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MonitorError {
    CommandFailed,
    InvalidOutput,
}

pub fn from_outcome(outcome: Outcome) -> Result<HostSnapshot, MonitorError> {
    match outcome {
        Outcome::Completed {
            stdout,
            exit_status: 0,
            ..
        } => parse(&stdout),
        _ => Err(MonitorError::CommandFailed),
    }
}

type ParseResult<T> = Result<T, MonitorError>;
fn bad<T>() -> ParseResult<T> {
    Err(MonitorError::InvalidOutput)
}

fn validated_text(output: &[u8]) -> ParseResult<&str> {
    if output.len() > MAX_OUTPUT
        || output
            .iter()
            .any(|b| *b < 0x20 && !matches!(b, b'\n' | b'\t'))
    {
        return bad();
    }
    std::str::from_utf8(output).map_err(|_| MonitorError::InvalidOutput)
}

fn parse(output: &[u8]) -> ParseResult<HostSnapshot> {
    let sections = strict_sections(validated_text(output)?, &SECTIONS)?;
    parse_host_sections(&sections)
}

fn parse_host_sections(sections: &[Vec<&str>]) -> ParseResult<HostSnapshot> {
    let host = fields(&sections[0], '\t')?;
    let os = fields(&sections[1], '=')?;
    let value = |v: Option<&&str>| v.filter(|s| !s.is_empty()).map(|s| s.to_string());
    let uptime_seconds = host
        .get("uptime")
        .filter(|s| !s.is_empty())
        .map(|value| {
            let v = value
                .parse::<f64>()
                .map_err(|_| MonitorError::InvalidOutput)?;
            if !v.is_finite() || v < 0. || v >= u64::MAX as f64 {
                return bad();
            }
            Ok(v.floor() as u64)
        })
        .transpose()?;
    let os = os
        .get("PRETTY_NAME")
        .or_else(|| os.get("NAME"))
        .map(|s| s.trim_matches(['\'', '"']))
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let cpu = parse_cpu(&sections[2])?;
    let load_avg = parse_load(&sections[3])?;
    let memory = parse_memory(&sections[4])?;
    Ok(HostSnapshot {
        hostname: value(host.get("hostname")),
        uptime_seconds,
        kernel: value(host.get("uname")),
        os,
        load_avg,
        cpu,
        memory,
    })
}

/// Exact non-nested, ordered and complete section envelopes. Empty section
/// means unavailable; duplicate/trailing/malformed marker rejects the sample.
fn strict_sections<'a, const N: usize>(
    text: &'a str,
    names: &[&str; N],
) -> ParseResult<[Vec<&'a str>; N]> {
    let mut sections = std::array::from_fn::<_, N, _>(|_| Vec::new());
    let mut index = 0;
    let mut inside = false;
    for line in text.lines() {
        if let Some(name) = line.strip_prefix("MXBEGIN\t") {
            if inside || names.get(index) != Some(&name) {
                return bad();
            }
            inside = true;
        } else if let Some(name) = line.strip_prefix("MXEND\t") {
            if !inside || names.get(index) != Some(&name) {
                return bad();
            }
            inside = false;
            index += 1;
        } else if inside {
            sections[index].push(line);
        } else {
            return bad();
        }
    }
    if index != names.len() || inside {
        return bad();
    }
    Ok(sections)
}

fn fields<'a>(lines: &[&'a str], delimiter: char) -> ParseResult<HashMap<&'a str, &'a str>> {
    let mut values = HashMap::new();
    for line in lines {
        if line.trim().is_empty() || delimiter == '=' && line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once(delimiter) else {
            return bad();
        };
        if key.is_empty() || value.len() > 4096 || values.insert(key, value).is_some() {
            return bad();
        }
    }
    Ok(values)
}

fn parse_cpu(lines: &[&str]) -> ParseResult<Option<CpuCounters>> {
    if lines.is_empty() {
        return Ok(None);
    }
    let mut aggregate = None;
    let mut cores = BTreeMap::new();
    for line in lines {
        let mut fields = line.split_whitespace();
        let key = fields.next().ok_or(MonitorError::InvalidOutput)?;
        let counters = fields
            .map(str::parse::<u64>)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| MonitorError::InvalidOutput)?;
        if counters.len() < 4 || counters.len() > 32 {
            return bad();
        }
        let mut first = [0u64; 8];
        let n = counters.len().min(8);
        first[..n].copy_from_slice(&counters[..n]);
        if first
            .iter()
            .try_fold(0u64, |a, b| a.checked_add(*b))
            .is_none()
        {
            return bad();
        }
        if key == "cpu" {
            if aggregate.replace(first).is_some() {
                return bad();
            }
        } else {
            let id = key
                .strip_prefix("cpu")
                .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|id| id.parse::<u32>().ok())
                .ok_or(MonitorError::InvalidOutput)?;
            if cores.len() >= 4096 || cores.insert(id, first).is_some() {
                return bad();
            }
        }
    }
    Ok(Some(CpuCounters {
        aggregate: aggregate.ok_or(MonitorError::InvalidOutput)?,
        cores,
    }))
}

fn parse_load(lines: &[&str]) -> ParseResult<Option<[f64; 3]>> {
    if lines.is_empty() {
        return Ok(None);
    }
    if lines.len() != 1 {
        return bad();
    }
    let fields = lines[0]
        .split_whitespace()
        .take(3)
        .map(str::parse::<f64>)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| MonitorError::InvalidOutput)?;
    let values: [f64; 3] = fields.try_into().map_err(|_| MonitorError::InvalidOutput)?;
    if values.iter().any(|f| !f.is_finite() || *f < 0.) {
        return bad();
    }
    Ok(Some(values))
}

fn parse_memory(lines: &[&str]) -> ParseResult<Option<Memory>> {
    let mut values = HashMap::new();
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            return bad();
        };
        if !matches!(
            name,
            "MemTotal"
                | "MemAvailable"
                | "MemFree"
                | "Buffers"
                | "Cached"
                | "SwapTotal"
                | "SwapFree"
        ) {
            continue;
        }
        let mut fields = value.split_whitespace();
        let bytes = fields
            .next()
            .and_then(|v| v.parse::<u64>().ok())
            .and_then(|n| n.checked_mul(1024))
            .ok_or(MonitorError::InvalidOutput)?;
        if fields.next() != Some("kB")
            || fields.next().is_some()
            || values.insert(name, bytes).is_some()
        {
            return bad();
        }
    }
    let Some(&total_bytes) = values.get("MemTotal") else {
        return if values.is_empty() { Ok(None) } else { bad() };
    };
    if total_bytes == 0 {
        return bad();
    }
    let available_bytes = values
        .get("MemAvailable")
        .copied()
        .or_else(|| {
            values
                .get("MemFree")?
                .checked_add(*values.get("Buffers")?)?
                .checked_add(*values.get("Cached")?)
        })
        .filter(|available| *available <= total_bytes);
    let swap_total_bytes = values.get("SwapTotal").copied();
    let swap_used_bytes =
        swap_total_bytes.and_then(|total| total.checked_sub(*values.get("SwapFree")?));
    Ok(Some(Memory {
        total_bytes,
        available_bytes,
        swap_total_bytes,
        swap_used_bytes,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(cpu: &str, mem: &str) -> String {
        format!(
            "MXBEGIN\thost\nhostname\tfixture\nuptime\t120.5\nuname\tLinux 6.1 x86_64\nMXEND\thost\nMXBEGIN\tos_release\nPRETTY_NAME=\"Example Linux\"\nMXEND\tos_release\nMXBEGIN\tcpu_stat\n{cpu}MXEND\tcpu_stat\nMXBEGIN\tloadavg\n0.10 0.20 0.30 2/100 1\nMXEND\tloadavg\nMXBEGIN\tmeminfo\n{mem}MXEND\tmeminfo\n"
        )
    }

    #[test]
    fn monitor_cpu_memory_counters_and_missing_fields() {
        let mem = "MemTotal: 1024 kB\nMemAvailable: 256 kB\nSwapTotal: 512 kB\nSwapFree: 128 kB\n";
        let first = parse(
            fixture(
                "cpu 10 0 10 80 0 0 0 0 0 0\ncpu0 10 0 10 80 0 0 0 0 0 0\n",
                mem,
            )
            .as_bytes(),
        )
        .unwrap();
        let second = parse(
            fixture(
                "cpu 30 0 20 150 0 0 0 0 0 0\ncpu0 30 0 20 150 0 0 0 0 0 0\n",
                mem,
            )
            .as_bytes(),
        )
        .unwrap();
        assert_eq!(first.hostname.as_deref(), Some("fixture"));
        assert_eq!(first.uptime_seconds, Some(120));
        assert_eq!(first.os.as_deref(), Some("Example Linux"));
        assert_eq!(first.load_avg, Some([0.1, 0.2, 0.3]));
        assert_eq!(
            first.memory.as_ref().unwrap().used_bytes(),
            Some(768 * 1024)
        );
        assert_eq!(
            first.memory.as_ref().unwrap().swap_used_bytes,
            Some(384 * 1024)
        );
        assert_eq!(
            second
                .cpu
                .as_ref()
                .unwrap()
                .usage_since(first.cpu.as_ref().unwrap()),
            Some(30.)
        );
        assert_eq!(
            first
                .cpu
                .as_ref()
                .unwrap()
                .usage_since(second.cpu.as_ref().unwrap()),
            None
        );
        assert_eq!(
            first
                .cpu
                .as_ref()
                .unwrap()
                .usage_since(first.cpu.as_ref().unwrap()),
            None
        );
        let absent = parse(fixture("", "").as_bytes()).unwrap();
        assert!(absent.cpu.is_none() && absent.memory.is_none());
    }

    #[test]
    fn monitor_rejects_partial_duplicate_nonfinite_and_overflow() {
        let good = fixture("cpu 1 2 3 4\n", "MemTotal: 100 kB\n");
        for bad in [
            good.replace("MXEND\tmeminfo\n", ""),
            good.replace("MXBEGIN\tcpu_stat", "MXBEGIN\thost"),
            good.replace("uptime\t120.5", "uptime\tNaN"),
            good.replace("0.10 0.20", "inf 0.20"),
            good.replace("MemTotal: 100 kB", "MemTotal: 18446744073709551615 kB"),
            good.replace("cpu 1 2 3 4", "cpu 1 2 3 4\ncpu 1 2 3 4"),
            format!("{good}unexpected\n"),
        ] {
            assert_eq!(parse(bad.as_bytes()), Err(MonitorError::InvalidOutput));
        }
        assert_eq!(
            from_outcome(Outcome::Completed {
                stdout: good.into_bytes(),
                stderr: vec![],
                exit_status: 1
            }),
            Err(MonitorError::CommandFailed)
        );
    }

    #[test]
    fn monitor_memory_missing_available_and_negative_delta_not_faked() {
        let snapshot =
            parse(fixture("cpu 1 2 3 4\n", "MemTotal: 100 kB\nMemAvailable: 101 kB\n").as_bytes())
                .unwrap();
        assert_eq!(snapshot.memory.unwrap().used_bytes(), None);
        let fallback = parse(
            fixture(
                "",
                "MemTotal: 100 kB\nMemFree: 10 kB\nBuffers: 5 kB\nCached: 20 kB\n",
            )
            .as_bytes(),
        )
        .unwrap();
        assert_eq!(fallback.memory.unwrap().available_bytes, Some(35 * 1024));
    }
}
