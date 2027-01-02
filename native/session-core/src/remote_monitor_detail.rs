//! Optional extended Linux metrics. Fixed Tauri-derived read-only sources;
//! no process arguments, mutation, probing external network or interpolation.
use super::*;
use std::num::NonZeroU64;

const EXTRA: &str = r#"printf 'MXBEGIN\tlscpu\n'
if command -v lscpu >/dev/null 2>&1; then lscpu 2>/dev/null || true; fi
printf 'MXEND\tlscpu\nMXBEGIN\tcpuinfo\n'
grep -E '^(model name|Hardware|Processor|cpu MHz)' /proc/cpuinfo 2>/dev/null || true
printf 'MXEND\tcpuinfo\nMXBEGIN\tcpu_freq\n'
for kind in scaling_cur_freq base_frequency cpuinfo_max_freq; do
  for f in /sys/devices/system/cpu/cpu[0-9]*/cpufreq/$kind; do
    [ -r "$f" ] || continue
    cpu=${f#/sys/devices/system/cpu/cpu}; cpu=${cpu%%/*}
    printf '%s\t%s\t%s\n' "$kind" "$cpu" "$(cat "$f" 2>/dev/null || true)"
  done
done
printf 'MXEND\tcpu_freq\nMXBEGIN\ttemp\n'
for f in /sys/class/thermal/thermal_zone*/temp /sys/class/hwmon/hwmon*/temp*_input; do
  [ -r "$f" ] || continue
  cat "$f" 2>/dev/null || true
done
printf 'MXEND\ttemp\nMXBEGIN\tgpu\n'
if command -v nvidia-smi >/dev/null 2>&1; then
  nvidia-smi --query-gpu=index,name,utilization.gpu,memory.used,memory.total,temperature.gpu,power.draw --format=csv,noheader,nounits 2>/dev/null || true
fi
printf 'MXEND\tgpu\nMXBEGIN\tdf\n'
df -P -B1 2>/dev/null || true
printf 'MXEND\tdf\nMXBEGIN\tlsblk\n'
if command -v lsblk >/dev/null 2>&1; then lsblk -b -P -o NAME,TYPE,SIZE,MODEL,TRAN 2>/dev/null || true; fi
printf 'MXEND\tlsblk\nMXBEGIN\tdiskstats\n'
cat /proc/diskstats 2>/dev/null || true
printf 'MXEND\tdiskstats\nMXBEGIN\tnet_route\n'
if command -v ip >/dev/null 2>&1; then ip route show default 2>/dev/null || true; fi
printf 'MXEND\tnet_route\nMXBEGIN\tnet_addr\n'
if command -v ip >/dev/null 2>&1; then ip -o addr show 2>/dev/null || true; fi
printf 'MXEND\tnet_addr\nMXBEGIN\tnet_sys\n'
for d in /sys/class/net/*; do
  [ -d "$d" ] || continue
  name=${d##*/}
  printf '%s\t%s\t%s\t%s\n' "$name" "$(cat "$d/ifindex" 2>/dev/null || true)" "$(cat "$d/operstate" 2>/dev/null || true)" "$(cat "$d/speed" 2>/dev/null || true)"
done
printf 'MXEND\tnet_sys\nMXBEGIN\tnet_dev\n'
cat /proc/net/dev 2>/dev/null || true
printf 'MXEND\tnet_dev\nMXBEGIN\tprocesses\n'
ps -eo pid=,ppid=,user=,pcpu=,pmem=,rss=,stat=,lstart=,comm= --sort=-pcpu 2>/dev/null | head -n 80
printf 'MXEND\tprocesses\n'"#;

const DETAILED: [&str; 18] = [
    "host",
    "os_release",
    "cpu_stat",
    "loadavg",
    "meminfo",
    "lscpu",
    "cpuinfo",
    "cpu_freq",
    "temp",
    "gpu",
    "df",
    "lsblk",
    "diskstats",
    "net_route",
    "net_addr",
    "net_sys",
    "net_dev",
    "processes",
];

pub fn detailed_command() -> ReviewedCommand {
    script_command(&format!("{SCRIPT}\n{EXTRA}"))
}

#[derive(Clone, Debug, PartialEq)]
pub struct DetailedSnapshot {
    pub host: HostSnapshot,
    pub cpu_model: Option<String>,
    pub cpu_sockets: Option<u32>,
    pub physical_cores: Option<u32>,
    pub virtualized: bool,
    pub current_frequency_mhz: Option<f64>,
    pub base_frequency_mhz: Option<f64>,
    pub max_frequency_mhz: Option<f64>,
    /// Maximum observed system thermal/hwmon reading, not CPU-specific.
    pub highest_sensor_celsius: Option<f64>,
    pub gpus: Vec<Gpu>,
    pub mounts: Vec<Mount>,
    pub devices: Vec<Device>,
    pub network: Vec<Interface>,
    pub primary_interface: Option<String>,
    pub processes: Vec<Process>,
    pub section_errors: Vec<&'static str>,
    uptime_ms: Option<u64>,
    disk_counters: BTreeMap<DiskId, DiskCounter>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Gpu {
    pub index: u32,
    pub name: String,
    pub usage_percent: Option<f64>,
    pub memory_used_bytes: Option<u64>,
    pub memory_total_bytes: Option<u64>,
    pub temperature_celsius: Option<f64>,
    pub power_watts: Option<f64>,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Mount {
    pub filesystem: String,
    pub mount_point: String,
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub available_bytes: u64,
    pub usage_percent: u16,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Device {
    pub name: String,
    pub kind: String,
    pub size_bytes: Option<u64>,
    pub model: Option<String>,
    pub transport: Option<String>,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Interface {
    pub name: String,
    pub ifindex: Option<u32>,
    pub state: Option<String>,
    pub speed_mbps: Option<u64>,
    pub addresses: Vec<String>,
    pub rx_bytes: Option<u64>,
    pub tx_bytes: Option<u64>,
}
#[derive(Clone, Debug, PartialEq)]
pub struct Process {
    pub pid: u32,
    pub ppid: u32,
    pub user: String,
    pub command: String,
    /// Start timestamp as observed in this ps sample (second resolution).
    /// Never a stable kernel identity or authority to send a signal.
    pub observed_start: String,
    pub cpu_percent: f64,
    pub memory_percent: f64,
    pub rss_bytes: u64,
    pub state: String,
}
#[derive(Clone, Debug, PartialEq)]
pub struct DiskRate {
    pub name: String,
    pub read_bytes_per_sec: Option<f64>,
    pub write_bytes_per_sec: Option<f64>,
    pub busy_percent: Option<f64>,
}
#[derive(Clone, Debug, PartialEq)]
pub struct NetworkRate {
    pub name: String,
    pub rx_bytes_per_sec: Option<f64>,
    pub tx_bytes_per_sec: Option<f64>,
}
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct DiskId(u32, u32, String);
#[derive(Clone, Debug, Eq, PartialEq)]
struct DiskCounter {
    read: u64,
    write: u64,
    io_ms: u64,
}

pub fn from_detailed_outcome(outcome: Outcome) -> ParseResult<DetailedSnapshot> {
    match outcome {
        Outcome::Completed {
            stdout,
            exit_status: 0,
            ..
        } => parse_detail(&stdout),
        _ => Err(MonitorError::CommandFailed),
    }
}

fn uptime_ms(host: &[&str]) -> ParseResult<Option<u64>> {
    let values = fields(host, '\t')?;
    let Some(raw) = values.get("uptime").filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let seconds = raw
        .parse::<f64>()
        .map_err(|_| MonitorError::InvalidOutput)?;
    let ms = seconds * 1000.;
    if !ms.is_finite() || ms < 0. || ms >= u64::MAX as f64 {
        return bad();
    }
    Ok(Some(ms.round() as u64))
}

fn optional<T: Default>(
    name: &'static str,
    parsed: ParseResult<T>,
    errors: &mut Vec<&'static str>,
) -> T {
    match parsed {
        Ok(value) => value,
        Err(_) => {
            errors.push(name);
            T::default()
        }
    }
}

fn parse_detail(output: &[u8]) -> ParseResult<DetailedSnapshot> {
    let sections = strict_sections(validated_text(output)?, &DETAILED)?;
    let host = parse_host_sections(&sections[..5])?;
    let mut section_errors = Vec::new();
    let lscpu = lenient_colon(&sections[5]);
    let cpuinfo = lenient_colon(&sections[6]);
    let cpu_model = lscpu
        .get("Model name")
        .or_else(|| cpuinfo.get("model name"))
        .or_else(|| cpuinfo.get("Hardware"))
        .or_else(|| cpuinfo.get("Processor"))
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let cpu_sockets = lscpu
        .get("Socket(s)")
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|n| *n > 0);
    let virtualized =
        lscpu.contains_key("Hypervisor vendor") || lscpu.contains_key("Virtualization type");
    let physical_cores = (!virtualized)
        .then(|| cpu_sockets?.checked_mul(lscpu.get("Core(s) per socket")?.parse().ok()?))
        .flatten()
        .filter(|n| *n > 0);
    let (current_frequency_mhz, base_frequency_mhz, max_frequency_mhz) = optional(
        "CPU频率",
        parse_freq(&sections[7], &sections[6]),
        &mut section_errors,
    );
    let highest_sensor_celsius = sections[8]
        .iter()
        .filter_map(|line| line.trim().parse::<i64>().ok())
        .filter(|v| (-50_000..=200_000).contains(v))
        .max()
        .map(|v| v as f64 / 1000.);
    let gpus = optional("GPU", parse_gpu(&sections[9]), &mut section_errors);
    let mounts = optional("挂载", parse_mounts(&sections[10]), &mut section_errors);
    let devices = optional("块设备", parse_devices(&sections[11]), &mut section_errors);
    let disk_counters = optional("磁盘I/O", parse_disks(&sections[12]), &mut section_errors);
    let primary_interface = sections[13].iter().find_map(|line| {
        let mut tokens = line.split_whitespace();
        if tokens.next()? != "default" {
            return None;
        }
        while let Some(t) = tokens.next() {
            if t == "dev" {
                return tokens.next().filter(|n| valid_ifname(n)).map(str::to_owned);
            }
        }
        None
    });
    let network = optional(
        "网络接口",
        parse_network(&sections[14], &sections[15], &sections[16]),
        &mut section_errors,
    );
    let processes = optional("进程", parse_processes(&sections[17]), &mut section_errors);
    Ok(DetailedSnapshot {
        host,
        cpu_model,
        cpu_sockets,
        physical_cores,
        virtualized,
        current_frequency_mhz,
        base_frequency_mhz,
        max_frequency_mhz,
        highest_sensor_celsius,
        gpus,
        mounts,
        devices,
        network,
        primary_interface,
        processes,
        section_errors,
        uptime_ms: uptime_ms(&sections[0])?,
        disk_counters,
    })
}

impl DetailedSnapshot {
    fn elapsed_ms(&self, old: &Self) -> Option<NonZeroU64> {
        NonZeroU64::new(self.uptime_ms?.checked_sub(old.uptime_ms?)?)
    }
    /// Same pane/generation only. A new boot, counter reset or changed device
    /// identity yields unknown, not a zero rate.
    pub fn disk_rates(&self, old: Option<&Self>) -> Vec<DiskRate> {
        self.disk_counters
            .iter()
            .map(|(id, current)| {
                let previous = old.and_then(|o| o.disk_counters.get(id));
                let ms = old.and_then(|o| self.elapsed_ms(o));
                let rate = |now: u64, before: Option<u64>| -> Option<f64> {
                    Some(now.checked_sub(before?)? as f64 * 512. * 1000. / ms?.get() as f64)
                };
                let busy_percent = previous
                    .and_then(|p| {
                        Some(current.io_ms.checked_sub(p.io_ms)? as f64 * 100. / ms?.get() as f64)
                    })
                    .filter(|p| *p <= 100.);
                DiskRate {
                    name: id.2.clone(),
                    read_bytes_per_sec: rate(current.read, previous.map(|p| p.read)),
                    write_bytes_per_sec: rate(current.write, previous.map(|p| p.write)),
                    busy_percent,
                }
            })
            .collect()
    }
    pub fn network_rates(&self, old: Option<&Self>) -> Vec<NetworkRate> {
        self.network
            .iter()
            .map(|iface| {
                let previous = old.and_then(|o| {
                    o.network.iter().find(|p| {
                        p.name == iface.name
                            && iface.ifindex.is_some()
                            && p.ifindex == iface.ifindex
                    })
                });
                let ms = old.and_then(|o| self.elapsed_ms(o));
                let rate = |now: Option<u64>, before: Option<u64>| -> Option<f64> {
                    Some(now?.checked_sub(before?)? as f64 * 1000. / ms?.get() as f64)
                };
                NetworkRate {
                    name: iface.name.clone(),
                    rx_bytes_per_sec: rate(iface.rx_bytes, previous.and_then(|p| p.rx_bytes)),
                    tx_bytes_per_sec: rate(iface.tx_bytes, previous.and_then(|p| p.tx_bytes)),
                }
            })
            .collect()
    }
}

fn lenient_colon<'a>(lines: &[&'a str]) -> HashMap<&'a str, &'a str> {
    let mut map = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            map.entry(k.trim()).or_insert(v.trim());
        }
    }
    map
}

type Frequencies = (Option<f64>, Option<f64>, Option<f64>);
fn parse_freq(lines: &[&str], cpuinfo: &[&str]) -> ParseResult<Frequencies> {
    let mut values: BTreeMap<(&str, u32), u64> = BTreeMap::new();
    for line in lines {
        let mut f = line.split('\t');
        let kind = f.next().ok_or(MonitorError::InvalidOutput)?;
        if !["scaling_cur_freq", "base_frequency", "cpuinfo_max_freq"].contains(&kind) {
            return bad();
        }
        let id = f
            .next()
            .and_then(|s| s.parse::<u32>().ok())
            .ok_or(MonitorError::InvalidOutput)?;
        let value = f.next().ok_or(MonitorError::InvalidOutput)?;
        if f.next().is_some() {
            return bad();
        }
        if value.is_empty() {
            continue;
        }
        let khz = value
            .parse::<u64>()
            .map_err(|_| MonitorError::InvalidOutput)?;
        if khz == 0 {
            continue;
        }
        if values.insert((kind, id), khz).is_some() {
            return bad();
        }
    }
    let average = |kind: &str| {
        let ns = values
            .iter()
            .filter(|((k, _), _)| *k == kind)
            .map(|(_, v)| *v as f64 / 1000.)
            .collect::<Vec<_>>();
        (!ns.is_empty()).then(|| ns.iter().sum::<f64>() / ns.len() as f64)
    };
    let fallback = || {
        let values = cpuinfo
            .iter()
            .filter_map(|line| {
                let (k, v) = line.split_once(':')?;
                (k.trim() == "cpu MHz").then(|| finite(v.trim())).flatten()
            })
            .collect::<Vec<_>>();
        (!values.is_empty()).then(|| values.iter().sum::<f64>() / values.len() as f64)
    };
    Ok((
        average("scaling_cur_freq").or_else(fallback),
        average("base_frequency"),
        average("cpuinfo_max_freq"),
    ))
}

fn finite(text: &str) -> Option<f64> {
    text.parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.)
}
fn finite_percent(text: &str) -> Option<f64> {
    finite(text).filter(|v| *v <= 100.)
}
fn mib(text: &str) -> Option<u64> {
    let value = finite(text)? * 1048576.;
    (value < u64::MAX as f64).then(|| value.round() as u64)
}

// Small CSV decoder for nvidia-smi. Accept RFC-style quoted fields and
// doubled quotes; reject unterminated/stray quotes rather than split names.
fn csv(line: &str) -> ParseResult<Vec<String>> {
    let mut result = Vec::new();
    let mut rest = line;
    loop {
        rest = rest.trim_start();
        let mut field = String::new();
        if let Some(quoted) = rest.strip_prefix('"') {
            let mut chars = quoted.char_indices().peekable();
            let mut end = None;
            while let Some((i, c)) = chars.next() {
                if c == '"' {
                    if chars.peek().is_some_and(|(_, n)| *n == '"') {
                        chars.next();
                        field.push('"');
                    } else {
                        end = Some(i + 1);
                        break;
                    }
                } else {
                    field.push(c);
                }
            }
            let end = end.ok_or(MonitorError::InvalidOutput)?;
            rest = quoted[end..].trim_start();
        } else {
            let (value, tail) = rest.split_once(',').unwrap_or((rest, ""));
            if value.contains('"') {
                return bad();
            }
            field = value.trim().to_owned();
            // Preserve delimiter for common exit path.
            rest = &rest[value.len()..];
            debug_assert!(rest.starts_with(',') || tail.is_empty());
        }
        result.push(field);
        if rest.is_empty() {
            break;
        }
        rest = rest.strip_prefix(',').ok_or(MonitorError::InvalidOutput)?;
    }
    Ok(result)
}

fn parse_gpu(lines: &[&str]) -> ParseResult<Vec<Gpu>> {
    let mut result = BTreeMap::new();
    for line in lines {
        let f = csv(line)?;
        if f.len() != 7 || result.len() >= 64 {
            return bad();
        }
        let index = f[0].parse().map_err(|_| MonitorError::InvalidOutput)?;
        if f[1].is_empty() {
            return bad();
        }
        let memory_total_bytes = mib(&f[4]);
        let memory_used_bytes = mib(&f[3]).filter(|u| memory_total_bytes.is_none_or(|t| *u <= t));
        let gpu = Gpu {
            index,
            name: f[1].clone(),
            usage_percent: finite_percent(&f[2]),
            memory_used_bytes,
            memory_total_bytes,
            temperature_celsius: finite(&f[5]).filter(|v| *v <= 200.),
            power_watts: finite(&f[6]),
        };
        if result.insert(index, gpu).is_some() {
            return bad();
        }
    }
    Ok(result.into_values().collect())
}

fn head_fields(line: &str, count: usize) -> Option<(Vec<&str>, &str)> {
    let mut rest = line;
    let mut values = Vec::with_capacity(count);
    for _ in 0..count {
        rest = rest.trim_start();
        if rest.is_empty() {
            return None;
        }
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        values.push(&rest[..end]);
        rest = &rest[end..];
    }
    Some((values, rest.trim_start()))
}
pub(super) fn parse_mounts(lines: &[&str]) -> ParseResult<Vec<Mount>> {
    let mut result = Vec::new();
    if lines.is_empty() {
        return Ok(result);
    }
    if !lines[0].starts_with("Filesystem") {
        return bad();
    }
    for line in &lines[1..] {
        if result.len() >= 512 {
            return bad();
        }
        let (f, mount) = head_fields(line, 5).ok_or(MonitorError::InvalidOutput)?;
        let total: u64 = f[1].parse().map_err(|_| MonitorError::InvalidOutput)?;
        let used: u64 = f[2].parse().map_err(|_| MonitorError::InvalidOutput)?;
        let available: u64 = f[3].parse().map_err(|_| MonitorError::InvalidOutput)?;
        let usage: u16 = f[4]
            .strip_suffix('%')
            .and_then(|v| v.parse().ok())
            .ok_or(MonitorError::InvalidOutput)?;
        if mount.is_empty() || used > total || available > total || usage > 100 {
            return bad();
        }
        result.push(Mount {
            filesystem: f[0].into(),
            mount_point: mount.into(),
            total_bytes: total,
            used_bytes: used,
            available_bytes: available,
            usage_percent: usage,
        });
    }
    Ok(result)
}

// lsblk -P quotes values, hex-escapes unsafe bytes. Do not interpret
// backslash escapes into control characters; display the literal form.
fn pairs(mut line: &str) -> ParseResult<HashMap<&str, &str>> {
    let mut result = HashMap::new();
    while !line.trim_start().is_empty() {
        line = line.trim_start();
        let (key, tail) = line.split_once("=\"").ok_or(MonitorError::InvalidOutput)?;
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_uppercase()) {
            return bad();
        }
        let (value, rest) = tail.split_once('"').ok_or(MonitorError::InvalidOutput)?;
        if !rest.is_empty() && !rest.starts_with(' ') {
            return bad();
        }
        if result.insert(key, value).is_some() {
            return bad();
        }
        line = rest;
    }
    Ok(result)
}
fn parse_devices(lines: &[&str]) -> ParseResult<Vec<Device>> {
    let mut result = Vec::new();
    for line in lines {
        if result.len() >= 512 {
            return bad();
        }
        let f = pairs(line)?;
        let required = |key| {
            f.get(key)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .ok_or(MonitorError::InvalidOutput)
        };
        let name = required("NAME")?;
        let kind = required("TYPE")?;
        let size_bytes = f
            .get("SIZE")
            .filter(|s| !s.is_empty())
            .map(|s| s.parse::<u64>().map_err(|_| MonitorError::InvalidOutput))
            .transpose()?;
        result.push(Device {
            name,
            kind,
            size_bytes,
            model: f
                .get("MODEL")
                .filter(|s| !s.is_empty())
                .map(|s| s.trim().to_owned()),
            transport: f
                .get("TRAN")
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string()),
        });
    }
    Ok(result)
}
fn parse_disks(lines: &[&str]) -> ParseResult<BTreeMap<DiskId, DiskCounter>> {
    let mut result = BTreeMap::new();
    for line in lines {
        if result.len() >= 512 {
            return bad();
        }
        let f = line.split_whitespace().collect::<Vec<_>>();
        if f.len() < 14 {
            return bad();
        }
        let major = f[0].parse().map_err(|_| MonitorError::InvalidOutput)?;
        let minor = f[1].parse().map_err(|_| MonitorError::InvalidOutput)?;
        let counter = |i: usize| f[i].parse::<u64>().map_err(|_| MonitorError::InvalidOutput);
        let key = DiskId(major, minor, f[2].to_owned());
        if result
            .insert(
                key,
                DiskCounter {
                    read: counter(5)?,
                    write: counter(9)?,
                    io_ms: counter(12)?,
                },
            )
            .is_some()
        {
            return bad();
        }
    }
    Ok(result)
}
fn valid_ifname(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b == b'/' || b == b':')
}
fn interface(name: &str) -> Interface {
    Interface {
        name: name.into(),
        ifindex: None,
        state: None,
        speed_mbps: None,
        addresses: vec![],
        rx_bytes: None,
        tx_bytes: None,
    }
}
fn parse_network(addrs: &[&str], sys: &[&str], dev: &[&str]) -> ParseResult<Vec<Interface>> {
    let mut result = BTreeMap::new();
    for line in sys {
        let f = line.split('\t').collect::<Vec<_>>();
        if f.len() != 4 || !valid_ifname(f[0]) || result.len() >= 512 {
            return bad();
        }
        let mut row = interface(f[0]);
        row.ifindex = f[1].parse().ok().filter(|n| *n > 0);
        row.state = (!f[2].is_empty()).then(|| f[2].to_owned());
        row.speed_mbps = f[3].parse().ok().filter(|n| *n > 0);
        if result.insert(f[0].to_owned(), row).is_some() {
            return bad();
        }
    }
    for line in addrs {
        let f = line.split_whitespace().collect::<Vec<_>>();
        if f.len() < 4 {
            return bad();
        }
        let Some(index) = f[0].strip_suffix(':').and_then(|s| s.parse::<u32>().ok()) else {
            return bad();
        };
        let name = f[1].split('@').next().unwrap();
        if !valid_ifname(name) {
            return bad();
        }
        if !matches!(f[2], "inet" | "inet6") {
            continue;
        }
        let Some((ip, prefix)) = f[3].split_once('/') else {
            return bad();
        };
        let parsed = ip
            .parse::<std::net::IpAddr>()
            .map_err(|_| MonitorError::InvalidOutput)?;
        let prefix = prefix
            .parse::<u8>()
            .map_err(|_| MonitorError::InvalidOutput)?;
        if (parsed.is_ipv4() && f[2] != "inet")
            || (parsed.is_ipv6() && f[2] != "inet6")
            || prefix > if parsed.is_ipv4() { 32 } else { 128 }
        {
            return bad();
        }
        if result.len() >= 512 && !result.contains_key(name) {
            return bad();
        }
        let row = result.entry(name.into()).or_insert_with(|| interface(name));
        if row.ifindex.is_some_and(|i| i != index) {
            return bad();
        }
        row.ifindex = Some(index);
        if row.addresses.len() >= 128 {
            return bad();
        }
        row.addresses.push(f[3].into());
    }
    if !dev.is_empty() {
        if dev.len() < 2 || !dev[0].contains("Receive") || !dev[1].contains("bytes") {
            return bad();
        }
        for line in &dev[2..] {
            let (name, values) = line.split_once(':').ok_or(MonitorError::InvalidOutput)?;
            let name = name.trim();
            if !valid_ifname(name) || result.len() >= 512 && !result.contains_key(name) {
                return bad();
            }
            let fields = values
                .split_whitespace()
                .map(str::parse::<u64>)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| MonitorError::InvalidOutput)?;
            if fields.len() != 16 {
                return bad();
            }
            let row = result.entry(name.into()).or_insert_with(|| interface(name));
            if row.rx_bytes.replace(fields[0]).is_some()
                || row.tx_bytes.replace(fields[8]).is_some()
            {
                return bad();
            }
        }
    }
    Ok(result.into_values().collect())
}
/// Filters a captured sample locally; no additional remote request.
pub fn filter_processes<'a>(
    processes: &'a [Process],
    query: &str,
    hot_only: bool,
) -> Vec<&'a Process> {
    let query: String = query
        .trim()
        .chars()
        .take(128)
        .collect::<String>()
        .to_lowercase();
    let mut rows: Vec<_> = processes
        .iter()
        .filter(|p| {
            (!hot_only || p.cpu_percent >= 1.0 || p.memory_percent >= 1.0)
                && (query.is_empty()
                    || p.pid.to_string().contains(&query)
                    || p.user.to_lowercase().contains(&query)
                    || p.command.to_lowercase().contains(&query))
        })
        .collect();
    rows.sort_by(|a, b| {
        b.cpu_percent
            .total_cmp(&a.cpu_percent)
            .then_with(|| b.memory_percent.total_cmp(&a.memory_percent))
            .then_with(|| a.pid.cmp(&b.pid))
    });
    rows
}

fn observed_process_start(fields: &[&str]) -> ParseResult<String> {
    let [weekday, month, day, clock, year] = fields else {
        return bad();
    };
    if !matches!(
        *weekday,
        "Mon" | "Tue" | "Wed" | "Thu" | "Fri" | "Sat" | "Sun"
    ) || !matches!(
        *month,
        "Jan"
            | "Feb"
            | "Mar"
            | "Apr"
            | "May"
            | "Jun"
            | "Jul"
            | "Aug"
            | "Sep"
            | "Oct"
            | "Nov"
            | "Dec"
    ) || !day.parse::<u8>().is_ok_and(|n| (1..=31).contains(&n))
        || year.len() != 4
        || !year.bytes().all(|b| b.is_ascii_digit())
    {
        return bad();
    }
    let time: Vec<_> = clock.split(':').collect();
    if time.len() != 3
        || time.iter().enumerate().any(|(i, field)| {
            field.len() != 2
                || !field.bytes().all(|b| b.is_ascii_digit())
                || !field
                    .parse::<u8>()
                    .is_ok_and(|n| n <= if i == 0 { 23 } else { 59 })
        })
    {
        return bad();
    }
    Ok(fields.join(" "))
}

fn parse_processes(lines: &[&str]) -> ParseResult<Vec<Process>> {
    let mut result = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for line in lines {
        if result.len() >= 80 {
            return bad();
        }
        let (f, command) = head_fields(line, 12).ok_or(MonitorError::InvalidOutput)?;
        let pid = f[0].parse().map_err(|_| MonitorError::InvalidOutput)?;
        let ppid = f[1].parse().map_err(|_| MonitorError::InvalidOutput)?;
        if pid == 0 || !seen.insert(pid) || command.is_empty() {
            return bad();
        }
        let cpu_percent = finite(f[3]).ok_or(MonitorError::InvalidOutput)?;
        let memory_percent = finite_percent(f[4]).ok_or(MonitorError::InvalidOutput)?;
        let rss_bytes = f[5]
            .parse::<u64>()
            .ok()
            .and_then(|n| n.checked_mul(1024))
            .ok_or(MonitorError::InvalidOutput)?;
        result.push(Process {
            pid,
            ppid,
            user: f[2].into(),
            command: command.into(),
            observed_start: observed_process_start(&f[7..12])?,
            cpu_percent,
            memory_percent,
            rss_bytes,
            state: f[6].into(),
        });
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture(uptime: &str, read: u64, write: u64, rx: u64, tx: u64) -> String {
        format!(
            "MXBEGIN\thost\nhostname\tfixture\nuptime\t{uptime}\nuname\tLinux 6.1 x86_64\nMXEND\thost\nMXBEGIN\tos_release\nPRETTY_NAME=\"Fixture Linux\"\nMXEND\tos_release\nMXBEGIN\tcpu_stat\ncpu 10 0 10 80\ncpu0 10 0 10 80\nMXEND\tcpu_stat\nMXBEGIN\tloadavg\n0.1 0.2 0.3\nMXEND\tloadavg\nMXBEGIN\tmeminfo\nMemTotal: 1024 kB\nMXEND\tmeminfo\nMXBEGIN\tlscpu\nModel name: Fixture CPU\nSocket(s): 1\nCore(s) per socket: 2\nMXEND\tlscpu\nMXBEGIN\tcpuinfo\ncpu MHz: 1200\nMXEND\tcpuinfo\nMXBEGIN\tcpu_freq\nscaling_cur_freq\t0\t1500000\nbase_frequency\t0\t1200000\ncpuinfo_max_freq\t0\t2500000\nMXEND\tcpu_freq\nMXBEGIN\ttemp\n40000\n55000\nMXEND\ttemp\nMXBEGIN\tgpu\n0, \"Fixture, GPU\", 55, 128, 512, 40, 15.5\nMXEND\tgpu\nMXBEGIN\tdf\nFilesystem 1-blocks Used Available Capacity Mounted on\n/dev/sda1 1000 100 800 12% /some path\nMXEND\tdf\nMXBEGIN\tlsblk\nNAME=\"sda\" TYPE=\"disk\" SIZE=\"1000\" MODEL=\"Fixture Disk\" TRAN=\"sata\"\nMXEND\tlsblk\nMXBEGIN\tdiskstats\n8 0 sda 1 0 {read} 3 1 0 {write} 5 0 10 5\nMXEND\tdiskstats\nMXBEGIN\tnet_route\ndefault via 192.0.2.1 dev en0\nMXEND\tnet_route\nMXBEGIN\tnet_addr\n2: en0 inet 192.0.2.2/24 scope global en0\nMXEND\tnet_addr\nMXBEGIN\tnet_sys\nen0\t2\tup\t1000\nMXEND\tnet_sys\nMXBEGIN\tnet_dev\nInter-| Receive | Transmit\n face |bytes packets errs drop fifo frame compressed multicast|bytes packets errs drop fifo colls carrier compressed\nen0: {rx} 0 0 0 0 0 0 0 {tx} 0 0 0 0 0 0 0\nMXEND\tnet_dev\nMXBEGIN\tprocesses\n100 1 fixture 123.4 2.5 64 S Wed Dec 30 12:34:56 2026 process name\nMXEND\tprocesses\n"
        )
    }
    #[test]
    fn process_start_and_local_filters() {
        let rows = parse_processes(&[
            "12 1 alice 3.0 0.5 64 S Wed Dec 30 12:34:56 2026 Shell Worker",
            "13 1 bob 0.2 1.1 64 S Wed Dec 30 12:34:57 2026 Other",
            "14 1 alice 0.1 0.1 64 S Wed Dec 30 12:34:58 2026 Idle",
        ])
        .unwrap();
        assert_eq!(rows[0].observed_start, "Wed Dec 30 12:34:56 2026");
        assert_eq!(filter_processes(&rows, "ALICE", false).len(), 2);
        assert_eq!(filter_processes(&rows, " shelL ", true)[0].pid, 12);
        assert_eq!(filter_processes(&rows, "13", true)[0].pid, 13);
        assert_eq!(filter_processes(&rows, "", true).len(), 2);
        assert!(filter_processes(&rows, "Idle", true).is_empty());
        for line in [
            "12 1 alice 3.0 0.5 64 S Wed Dec 30 25:34:56 2026 shell",
            "12 1 alice 3.0 0.5 64 S Wed Dec 99 12:34:56 2026 shell",
        ] {
            assert!(parse_processes(&[line]).is_err());
        }
    }
    #[test]
    fn detailed_metrics_rates_checked_and_missing() {
        let a = parse_detail(fixture("10.00", 10, 20, 1000, 2000).as_bytes()).unwrap();
        let b = parse_detail(fixture("12.00", 14, 26, 3000, 6000).as_bytes()).unwrap();
        assert_eq!(b.cpu_model.as_deref(), Some("Fixture CPU"));
        assert_eq!(b.physical_cores, Some(2));
        assert_eq!(b.current_frequency_mhz, Some(1500.));
        assert_eq!(b.highest_sensor_celsius, Some(55.));
        assert_eq!(b.gpus[0].name, "Fixture, GPU");
        assert_eq!(b.gpus[0].memory_used_bytes, Some(128 * 1048576));
        assert_eq!(b.mounts[0].mount_point, "/some path");
        assert_eq!(b.devices[0].model.as_deref(), Some("Fixture Disk"));
        assert_eq!(b.disk_rates(Some(&a))[0].read_bytes_per_sec, Some(1024.));
        assert_eq!(b.disk_rates(Some(&a))[0].write_bytes_per_sec, Some(1536.));
        assert_eq!(b.network_rates(Some(&a))[0].rx_bytes_per_sec, Some(1000.));
        assert_eq!(b.network[0].addresses, ["192.0.2.2/24"]);
        assert_eq!(b.processes[0].command, "process name");
        assert_eq!(b.processes[0].cpu_percent, 123.4);
        assert_eq!(a.disk_rates(Some(&b))[0].read_bytes_per_sec, None);
        assert_eq!(a.network_rates(None)[0].rx_bytes_per_sec, None);
    }
    #[test]
    fn detailed_malformed_sections_and_identity_change() {
        let good = fixture("10.00", 10, 20, 1000, 2000);
        assert_eq!(
            parse_detail(good.replace("MXEND\tprocesses\n", "").as_bytes()),
            Err(MonitorError::InvalidOutput)
        );
        for (bad_input, expected) in [
            (
                good.replace("NAME=\"sda\"", "NAME=\"sda\" NAME=\"other\""),
                "块设备",
            ),
            (good.replace("\"Fixture, GPU\"", "\"unterminated"), "GPU"),
            (good.replace("192.0.2.2/24", "192.0.2.2/99"), "网络接口"),
            (good.replace("100 1 fixture", "0 1 fixture"), "进程"),
            (good.replace("1000 100 800", "1000 2000 800"), "挂载"),
        ] {
            let partial = parse_detail(bad_input.as_bytes()).unwrap();
            assert_eq!(partial.section_errors, [expected]);
            assert_eq!(partial.host.hostname.as_deref(), Some("fixture"));
        }
        let a = parse_detail(good.as_bytes()).unwrap();
        let changed = fixture("12.00", 14, 26, 3000, 6000)
            .replace("2: en0", "3: en0")
            .replace("en0\t2\tup", "en0\t3\tup");
        let b = parse_detail(changed.as_bytes()).unwrap();
        assert_eq!(b.network_rates(Some(&a))[0].rx_bytes_per_sec, None);
    }
}
