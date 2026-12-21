//! Windows-only WSL discovery/launch primitives. Neither runs automatically.
use std::{collections::HashSet, fmt};

const MAX_OUTPUT: usize = 64 * 1024;
const MAX_DISTROS: usize = 128;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WslError {
    Unavailable,
    Busy,
    Cancelled,
    TimedOut,
    Io,
    CommandFailed,
    TooMuchOutput,
    InvalidOutput,
    EmptyCapture,
    UnknownDistribution,
}

impl fmt::Display for WslError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unavailable => "未找到 Windows 系统 WSL 程序。",
            Self::Busy => "上一次 WSL 查询仍在结束，请稍后刷新。",

            Self::Cancelled => "已取消 WSL 分发版查询。",
            Self::TimedOut => "查询 WSL 分发版超时。",
            Self::Io => "无法读取本机 WSL 查询结果。",
            Self::CommandFailed => "系统 WSL 未能列出可用分发版。",
            Self::TooMuchOutput => "WSL 分发版列表超过读取限制。",
            Self::InvalidOutput => "WSL 返回了不受支持的列表格式。",
            Self::EmptyCapture => "没有收到 WSL 分发版列表；可手动刷新。",
            Self::UnknownDistribution => "该 WSL 分发版不在本次查询结果中，请重新选择。",
        })
    }
}

impl std::error::Error for WslError {}

fn decode_list(input: &[u8]) -> Result<String, WslError> {
    if input.len() > MAX_OUTPUT {
        return Err(WslError::TooMuchOutput);
    }
    if input.starts_with(&[0xfe, 0xff]) {
        return Err(WslError::InvalidOutput);
    }
    let (utf16, data) = if let Some(le) = input.strip_prefix(&[0xff, 0xfe]) {
        (true, le)
    } else if let Some(utf8) = input.strip_prefix(&[0xef, 0xbb, 0xbf]) {
        (false, utf8)
    } else {
        // Each line is newline-terminated in quiet output. BOM-less UTF-16LE
        // therefore contains at least a NUL from the newline, including with
        // distro names consisting entirely of non-ASCII characters.
        if input.contains(&0) && !input.ends_with(&[b'\n', 0]) {
            return Err(WslError::InvalidOutput);
        }
        (input.contains(&0), input)
    };
    if utf16 {
        let (pairs, tail) = data.as_chunks::<2>();
        if !tail.is_empty() {
            return Err(WslError::InvalidOutput);
        }
        let units: Vec<_> = pairs.iter().copied().map(u16::from_le_bytes).collect();
        String::from_utf16(&units).map_err(|_| WslError::InvalidOutput)
    } else {
        std::str::from_utf8(data)
            .map(str::to_owned)
            .map_err(|_| WslError::InvalidOutput)
    }
}

fn valid_distro(name: &str) -> bool {
    !name.is_empty()
        && name.trim() == name
        && !name.starts_with('-')
        && name.encode_utf16().count() <= 255
        && !name.chars().any(|c| {
            c.is_control()
                || matches!(
                    c,
                    '"' | '\\' | '/' | '\u{061c}' | '\u{200e}' | '\u{200f}'
                    | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}'
                )
        })
}

fn parse_distribution_names(bytes: &[u8]) -> Result<Vec<String>, WslError> {
    let text = decode_list(bytes)?;
    if text.is_empty() || text.chars().all(|c| matches!(c, '\r' | '\n')) {
        return Err(WslError::EmptyCapture);
    }
    // The current WSL source writes each quiet name with a newline. Reject a
    // partial last record instead of turning a truncated name into a launch.
    if !text.ends_with('\n') {
        return Err(WslError::InvalidOutput);
    }
    let mut names = Vec::new();
    let mut folded = HashSet::new();
    for line in text.split_terminator('\n') {
        // WSL versions can emit CRLF, CRCRLF or LF. Only trim record framing.
        let name = line
            .strip_suffix("\r\r")
            .or_else(|| line.strip_suffix('\r'))
            .unwrap_or(line);
        if name.is_empty() {
            continue;
        }
        if names.len() == MAX_DISTROS {
            return Err(WslError::TooMuchOutput);
        }
        if !valid_distro(name) || !folded.insert(name.to_ascii_lowercase()) {
            return Err(WslError::InvalidOutput);
        }
        names.push(name.to_owned());
    }
    if names.is_empty() {
        return Err(WslError::EmptyCapture);
    }
    Ok(names)
}

fn distribution_args(name: &str) -> [&str; 2] {
    ["--distribution", name]
}

#[cfg(windows)]
mod windows {
    use super::{MAX_OUTPUT, WslError, distribution_args, parse_distribution_names};
    use portable_pty::CommandBuilder;
    use std::{
        ffi::OsString,
        io::{self, Read},
        os::windows::{ffi::OsStringExt, io::AsRawHandle, process::CommandExt},
        path::PathBuf,
        process::{Child, ChildStdout, Command, Stdio},
        ptr,
        sync::atomic::{AtomicBool, Ordering},
        thread,
        time::{Duration, Instant},
    };
    use windows_sys::Win32::{
        Foundation::ERROR_BROKEN_PIPE,
        System::{
            Pipes::PeekNamedPipe, SystemInformation::GetSystemDirectoryW,
            Threading::CREATE_NO_WINDOW,
        },
    };

    const QUERY_LIMIT: Duration = Duration::from_secs(5);
    const TICK: Duration = Duration::from_millis(15);

    /// An immutable, one-query snapshot. Access it only from an explicit local UI action.
    pub struct WslInventory {
        system_exe: PathBuf,
        names: Vec<String>,
    }

    /// Non-forgeable selection of one exact name from a local listing.
    #[derive(Clone)]
    pub struct WslLaunch {
        system_exe: PathBuf,
        name: String,
    }

    // Serialize explicit discovery across application windows, including UI
    // close/reopen while the previous cancellation is being drained.
    static DISCOVERING: AtomicBool = AtomicBool::new(false);
    struct QuerySlot;

    impl Drop for QuerySlot {
        fn drop(&mut self) {
            DISCOVERING.store(false, Ordering::Release);
        }
    }

    struct QueryProcess(Child);

    impl Drop for QueryProcess {
        fn drop(&mut self) {
            // Don't leave a query running if reading fails or UI cancels.
            // Briefly reap that child only; this never shuts down a distribution.
            if !matches!(self.0.try_wait(), Ok(Some(_))) && self.0.kill().is_ok() {
                for _ in 0..8 {
                    if !matches!(self.0.try_wait(), Ok(None)) {
                        break;
                    }
                    thread::sleep(TICK);
                }
            }
        }
    }

    fn system_exe() -> Result<PathBuf, WslError> {
        // The native production builds are 64-bit. Do not substitute PATH or
        // relative paths for the system Windows tool on a 32-bit process.
        if !cfg!(target_pointer_width = "64") {
            return Err(WslError::Unavailable);
        }
        let mut units = vec![0u16; 32768];
        // The caller owns the writable UTF-16 buffer for its full length.
        let len = unsafe { GetSystemDirectoryW(units.as_mut_ptr(), units.len() as u32) } as usize;
        if len == 0 || len >= units.len() {
            return Err(WslError::Unavailable);
        }
        let path = PathBuf::from(OsString::from_wide(&units[..len])).join("wsl.exe");
        if !path.is_absolute() || !path.is_file() {
            return Err(WslError::Unavailable);
        }
        Ok(path)
    }

    fn read_available(out: &mut ChildStdout, bytes: &mut Vec<u8>) -> Result<bool, WslError> {
        let mut available = 0u32;
        // This worker is the sole reader; no concurrent blocking read of this
        // private handle. Only read the number of bytes reported available.
        let ok = unsafe {
            PeekNamedPipe(
                out.as_raw_handle(),
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                &mut available,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            return if io::Error::last_os_error().raw_os_error() == Some(ERROR_BROKEN_PIPE as i32) {
                Ok(false)
            } else {
                Err(WslError::Io)
            };
        }
        if available == 0 {
            return Ok(false);
        }
        if available as usize > MAX_OUTPUT - bytes.len() {
            return Err(WslError::TooMuchOutput);
        }
        let mut block = [0u8; 4096];
        let amount = block.len().min(available as usize);
        let n = out.read(&mut block[..amount]).map_err(|_| WslError::Io)?;
        bytes.extend_from_slice(&block[..n]);
        Ok(n != 0)
    }

    impl WslInventory {
        /// Blocking: use a background worker; always invalidate stale UI tickets.
        /// This calls only the local system WSL query, never an installer.
        pub fn discover(cancel: &AtomicBool) -> Result<Self, WslError> {
            if cancel.load(Ordering::Acquire) {
                return Err(WslError::Cancelled);
            }
            DISCOVERING
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .map_err(|_| WslError::Busy)?;
            let _slot = QuerySlot;
            let system_exe = system_exe()?;
            let deadline = Instant::now() + QUERY_LIMIT;
            let child = Command::new(&system_exe)
                .args(["--list", "--quiet"])
                .env("WSL_UTF8", "1")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .map_err(|_| WslError::Io)?;
            let mut child = QueryProcess(child);
            let mut stdout = child.0.stdout.take().ok_or(WslError::Io)?;
            let mut bytes = Vec::new();
            loop {
                if cancel.load(Ordering::Acquire) {
                    return Err(WslError::Cancelled);
                }
                if Instant::now() >= deadline {
                    return Err(WslError::TimedOut);
                }
                // Reap/query first so final bytes written before exit are read
                // afterwards. Do not wait on live inherited stdout handles.
                let status = child.0.try_wait().map_err(|_| WslError::Io)?;
                if read_available(&mut stdout, &mut bytes)? {
                    continue;
                }
                if let Some(status) = status {
                    if !status.success() {
                        return Err(WslError::CommandFailed);
                    }
                    let names = parse_distribution_names(&bytes)?;
                    return Ok(Self { system_exe, names });
                }
                thread::sleep(TICK);
            }
        }

        pub fn names(&self) -> &[String] {
            &self.names
        }

        pub fn select(&self, exact: &str) -> Result<WslLaunch, WslError> {
            let name = self
                .names
                .iter()
                .find(|name| name.as_str() == exact)
                .ok_or(WslError::UnknownDistribution)?;
            Ok(WslLaunch {
                system_exe: self.system_exe.clone(),
                name: name.clone(),
            })
        }
    }

    impl WslLaunch {
        pub fn name(&self) -> &str {
            &self.name
        }

        /// Build (but do not spawn) a PTY command. Recheck the trusted Windows path.
        pub(crate) fn command(&self) -> Result<CommandBuilder, WslError> {
            let executable = system_exe()?;
            if executable != self.system_exe {
                return Err(WslError::Unavailable);
            }
            let mut command = CommandBuilder::new(executable);
            command.args(distribution_args(self.name.as_str()));
            Ok(command)
        }
    }
}

#[cfg(windows)]
pub use windows::{WslInventory, WslLaunch};

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_le(text: &str, bom: bool) -> Vec<u8> {
        let mut bytes = if bom { vec![0xff, 0xfe] } else { Vec::new() };
        bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        bytes
    }

    #[test]
    fn utf8_and_both_le_variants_preserve_names_and_record_order() {
        let text = "Ubuntu-24.04\r\r\nA B 中文 🚀\r\nDebian\n";
        let mut utf8_bom = vec![0xef, 0xbb, 0xbf];
        utf8_bom.extend(text.as_bytes());
        for data in [
            text.as_bytes().to_vec(),
            utf8_bom,
            encode_le(text, true),
            encode_le(text, false),
        ] {
            assert_eq!(
                parse_distribution_names(&data).unwrap(),
                ["Ubuntu-24.04", "A B 中文 🚀", "Debian"]
            );
        }
    }

    #[test]
    fn blank_is_indeterminate_and_malformed_or_ambiguous_names_are_refused() {
        assert_eq!(parse_distribution_names(b""), Err(WslError::EmptyCapture));
        assert_eq!(
            parse_distribution_names(&encode_le("\r\n", true)),
            Err(WslError::EmptyCapture)
        );
        for raw in [
            b"Ubuntu".as_slice(),
            b"--install\n",
            b"X\rY\n",
            b"X \n",
            b"a\nA\n",
            b"\"x\"\n",
            b"\xff\xfe\x00",
        ] {
            assert_eq!(
                parse_distribution_names(raw),
                Err(WslError::InvalidOutput),
                "{raw:?}"
            );
        }
        assert_eq!(
            parse_distribution_names(&vec![b'a'; MAX_OUTPUT + 1]),
            Err(WslError::TooMuchOutput)
        );
    }

    #[test]
    fn all_non_ascii_bomless_and_nul_truncation_are_distinguished() {
        assert_eq!(
            parse_distribution_names(&encode_le("发行版\n", false)).unwrap(),
            ["发行版"]
        );
        assert_eq!(
            parse_distribution_names(b"wrong\0record\n"),
            Err(WslError::InvalidOutput)
        );
    }

    #[test]
    fn selected_name_remains_one_argument() {
        let name = "A B 中文 & test";
        assert_eq!(distribution_args(name), ["--distribution", name]);
    }

    #[cfg(windows)]
    #[test]
    fn public_wsl_error_is_not_a_raw_stderr_dump() {
        assert_eq!(
            WslError::CommandFailed.to_string(),
            "系统 WSL 未能列出可用分发版。"
        );
    }
}
