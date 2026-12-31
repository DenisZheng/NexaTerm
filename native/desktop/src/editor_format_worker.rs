//! Native formatter IPC. Only the running application is launched in a fixed
//! internal formatter mode. No source code or project path is an argument.
use std::{
    ffi::OsStr,
    io::{Read, Write},
    process::{Child, Command, ExitCode, Stdio},
    thread,
    time::{Duration, Instant},
};

const MODE: &str = "--internal-format-worker-v1";
const MAX: usize = 128 * 1024;
const TIMEOUT: Duration = Duration::from_secs(3);
const IPC: &str = "格式化进程失败；草稿未改变。";
const LIMIT: &str = "格式化超过 128 KiB 限额；草稿未改变。";
const REFUSED: &str = "语法错误、超限或无法验证安全格式化；草稿未改变。";
const TIMED_OUT: &str = "格式化超时；草稿未改变。";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Language {
    Json,
    JavaScript,
    JavaScriptModule,
    JavaScriptCommonJs,
    JavaScriptJsx,
    TypeScript,
    TypeScriptTsx,
    Jsonc,
    Css,
    Scss,
    Less,
    Html,
}

impl Language {
    pub fn for_path(path: &str) -> Option<Self> {
        let (base, extension) = path.rsplit('/').next()?.rsplit_once('.')?;
        // Keep the already shipped strict JSON extension semantics, including
        // a dotfile named .json. Do not guess other language dialects.
        if extension.eq_ignore_ascii_case("json") {
            Some(Self::Json)
        } else if base.is_empty() {
            None
        } else if extension.eq_ignore_ascii_case("jsonc") {
            Some(Self::Jsonc)
        } else if extension.eq_ignore_ascii_case("js") {
            Some(Self::JavaScript)
        } else if extension.eq_ignore_ascii_case("mjs") {
            Some(Self::JavaScriptModule)
        } else if extension.eq_ignore_ascii_case("cjs") {
            Some(Self::JavaScriptCommonJs)
        } else if extension.eq_ignore_ascii_case("jsx") {
            Some(Self::JavaScriptJsx)
        } else if extension.eq_ignore_ascii_case("ts") {
            Some(Self::TypeScript)
        } else if extension.eq_ignore_ascii_case("tsx") {
            Some(Self::TypeScriptTsx)
        } else if extension.eq_ignore_ascii_case("css") {
            Some(Self::Css)
        } else if extension.eq_ignore_ascii_case("scss") {
            Some(Self::Scss)
        } else if extension.eq_ignore_ascii_case("less") {
            Some(Self::Less)
        } else if (extension.eq_ignore_ascii_case("html") || extension.eq_ignore_ascii_case("htm"))
            && !base.to_ascii_lowercase().ends_with(".component")
        {
            Some(Self::Html)
        } else {
            None // no indented Sass, Angular, Vue, or other dialect guesses
        }
    }

    pub fn input_limit(self) -> usize {
        match self {
            Self::Json => session_core::sftp::TEXT_MAX_BYTES,
            _ => MAX,
        }
    }

    pub fn button(self) -> &'static str {
        match self {
            Self::Json => "格式化 JSON",
            Self::JavaScript => "格式化 JS",
            Self::JavaScriptModule => "格式化 MJS",
            Self::JavaScriptCommonJs => "格式化 CJS",
            Self::JavaScriptJsx => "格式化 JSX",
            Self::TypeScript => "格式化 TS",
            Self::TypeScriptTsx => "格式化 TSX",
            Self::Jsonc => "格式化 JSONC",
            Self::Html => "格式化 HTML",
            Self::Css => "格式化 CSS",
            Self::Scss => "格式化 SCSS",
            Self::Less => "格式化 Less",
        }
    }

    pub fn format(self, text: &str) -> Result<Option<String>, &'static str> {
        match self {
            Self::Json => {
                session_core::editor_format::format_json(text).map_err(|error| match error {
                    session_core::editor_format::FormatError::InvalidJson => {
                        "JSON 语法或字符串转义无效，原草稿未改变。"
                    }
                    session_core::editor_format::FormatError::Limit => {
                        "JSON 格式化超出长度/深度限制，原草稿未改变。"
                    }
                })
            }
            _ => format_in_worker(text, self),
        }
    }
}

fn clean_text(text: &str) -> bool {
    !text.contains(['\r', '\0']) && !text.starts_with('\u{feff}')
}

fn format_in_worker(text: &str, language: Language) -> Result<Option<String>, &'static str> {
    if text.len() > MAX || !clean_text(text) {
        return Err(LIMIT);
    }
    let executable = std::env::current_exe().map_err(|_| IPC)?;
    // Preserve no application credentials or formatter configuration in the
    // child's environment. SystemRoot is an OS loader dependency on Windows.
    let mut cmd = Command::new(executable);
    cmd.arg(MODE)
        .arg(match language {
            Language::JavaScript => "js",
            Language::JavaScriptModule => "mjs",
            Language::JavaScriptCommonJs => "cjs",
            Language::JavaScriptJsx => "jsx",
            Language::TypeScript => "ts",
            Language::TypeScriptTsx => "tsx",
            Language::Jsonc => "jsonc",
            Language::Css => "css",
            Language::Scss => "scss",
            Language::Less => "less",
            Language::Html => "html",
            Language::Json => return Err(IPC), // JSON stays on existing bounded path.
        })
        .env_clear();
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        if let Some(root) = std::env::var_os("SystemRoot") {
            cmd.env("SystemRoot", root);
        }
        // CREATE_NO_WINDOW. Redirected stdio remains available even when the
        // release application is built with windows_subsystem = "windows".
        cmd.creation_flags(0x0800_0000);
    }
    let bytes = run(&mut cmd, text, TIMEOUT)?;
    match bytes.split_first() {
        Some((&0, [])) => Ok(None),
        Some((&2, [])) => Err(REFUSED),
        Some((&1, body)) if !body.is_empty() && body.len() <= MAX => {
            let result = std::str::from_utf8(body).map_err(|_| IPC)?;
            if !clean_text(result) {
                return Err(IPC);
            }
            Ok((result != text).then(|| result.to_owned()))
        }
        _ => Err(IPC),
    }
}

fn run(cmd: &mut Command, text: &str, timeout: Duration) -> Result<Vec<u8>, &'static str> {
    let deadline = Instant::now() + timeout;
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null()) // never forward parser diagnostics or remote text
        .spawn()
        .map_err(|_| IPC)?;
    exchange(&mut child, text, deadline)
}

// Always return with child reaped, including error/timeout. The only production
// child is the fixed formatter worker; it does not create subprocesses.
// Threads run concurrently, so either direction can exceed an OS pipe buffer.
fn exchange(child: &mut Child, text: &str, deadline: Instant) -> Result<Vec<u8>, &'static str> {
    thread::scope(|scope| {
        let result = exchange_inner(child, text, deadline, scope);
        if result.is_err() {
            let _ = child.kill();
        }
        // try_wait may already have reaped it; wait returns cached status.
        // Kill/reap BEFORE scope auto-joins the I/O threads on error.
        let status = child.wait().map_err(|_| IPC)?;
        match result {
            Ok(response) if status.success() => Ok(response),
            Ok(_) => Err(IPC),
            Err(error) => Err(error),
        }
    })
}

fn exchange_inner<'scope, 'env>(
    child: &mut Child,
    text: &str,
    deadline: Instant,
    scope: &'scope thread::Scope<'scope, 'env>,
) -> Result<Vec<u8>, &'static str> {
    if text.len() > MAX {
        return Err(LIMIT);
    }
    let mut input = child.stdin.take().ok_or(IPC)?;
    let output = child.stdout.take().ok_or(IPC)?;
    let owned = text.as_bytes().to_vec();

    // Use explicit channels: no join before process exit, and no unbounded
    // waiting for a pipe. On normal completion both threads finish all I/O;
    // on failure exchange kills/reaps the child before scope joins them.
    let (write_tx, write_rx) = std::sync::mpsc::sync_channel(1);
    let writer = thread::Builder::new()
        .name("format-input".into())
        .spawn_scoped(scope, move || {
            let result = input.write_all(&owned);
            drop(input); // worker reads until EOF
            let _ = write_tx.send(result);
        })
        .map_err(|_| IPC)?;
    let (read_tx, read_rx) = std::sync::mpsc::sync_channel(1);
    let reader = thread::Builder::new()
        .name("format-output".into())
        .spawn_scoped(scope, move || {
            let mut bytes = Vec::new();
            let result = output.take((MAX + 2) as u64).read_to_end(&mut bytes);
            let _ = read_tx.send(result.map(|_| bytes));
        })
        .map_err(|_| IPC)?;

    let mut written = false;
    let mut response = None;
    loop {
        if Instant::now() >= deadline {
            return Err(TIMED_OUT);
        }
        use std::sync::mpsc::TryRecvError;
        if !written {
            match write_rx.try_recv() {
                Ok(Ok(())) => written = true,
                Ok(Err(_)) | Err(TryRecvError::Disconnected) => return Err(IPC),
                Err(TryRecvError::Empty) => {}
            }
        }
        if response.is_none() {
            match read_rx.try_recv() {
                Ok(Ok(bytes)) if bytes.len() <= MAX + 1 => response = Some(bytes),
                Ok(Ok(_)) => return Err(LIMIT),
                Ok(Err(_)) | Err(TryRecvError::Disconnected) => return Err(IPC),
                Err(TryRecvError::Empty) => {}
            }
        }
        if let Some(status) = child.try_wait().map_err(|_| IPC)? {
            if !status.success() {
                return Err(IPC);
            }
            if written && response.is_some() {
                // Both channels have delivered after I/O finished; joining
                // here cannot wait on open pipes or child computation.
                writer.join().map_err(|_| IPC)?;
                reader.join().map_err(|_| IPC)?;
                return response.ok_or(IPC);
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
}

// Call before GPUI initialization and argument/profile processing. The exact
// reserved flag is internal, not a general command interface.
pub(crate) fn maybe_worker() -> Option<ExitCode> {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(OsStr::new(MODE)) {
        return None;
    }
    let language = match args.next().as_deref().and_then(OsStr::to_str) {
        Some("js") => Language::JavaScript,
        Some("mjs") => Language::JavaScriptModule,
        Some("cjs") => Language::JavaScriptCommonJs,
        Some("jsx") => Language::JavaScriptJsx,
        Some("ts") => Language::TypeScript,
        Some("tsx") => Language::TypeScriptTsx,
        Some("jsonc") => Language::Jsonc,
        Some("css") => Language::Css,
        Some("scss") => Language::Scss,
        Some("less") => Language::Less,
        Some("html") => Language::Html,
        _ => return Some(ExitCode::FAILURE),
    };
    if args.next().is_some() {
        return Some(ExitCode::FAILURE);
    }
    Some(if worker(language).is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn worker(language: Language) -> std::io::Result<()> {
    let mut bytes = Vec::new();
    std::io::stdin()
        .lock()
        .take((MAX + 1) as u64)
        .read_to_end(&mut bytes)?;
    let result = if bytes.len() <= MAX {
        match std::str::from_utf8(&bytes) {
            Ok(text) if clean_text(text) => match language {
                Language::JavaScript => crate::editor_format_js_ts::format_js_ts(text, false),
                Language::JavaScriptModule => {
                    crate::editor_format_js_ts::format_js_family(text, "mjs")
                }
                Language::JavaScriptCommonJs => {
                    crate::editor_format_js_ts::format_js_family(text, "cjs")
                }
                Language::JavaScriptJsx => {
                    crate::editor_format_js_ts::format_js_family(text, "jsx")
                }
                Language::TypeScript => crate::editor_format_js_ts::format_js_ts(text, true),
                Language::TypeScriptTsx => {
                    crate::editor_format_js_ts::format_js_family(text, "tsx")
                }
                Language::Jsonc => crate::editor_format::format_jsonc(text),
                Language::Css => crate::editor_format_css::format_css(text, raffia::Syntax::Css),
                Language::Scss => crate::editor_format_css::format_css(text, raffia::Syntax::Scss),
                Language::Less => crate::editor_format_css::format_css(text, raffia::Syntax::Less),
                Language::Html => crate::editor_format_html::format_html(text),
                Language::Json => Err(REFUSED),
            },
            _ => Err(REFUSED),
        }
    } else {
        Err(LIMIT)
    };
    // One status byte, followed only by bounded normalized UTF-8 on change.
    // Error statuses are constant (no leaked source or diagnostics).
    let mut out = std::io::stdout().lock();
    match result {
        Ok(None) => out.write_all(&[0])?,
        Ok(Some(text)) if !text.is_empty() && text.len() <= MAX && clean_text(&text) => {
            out.write_all(&[1])?;
            out.write_all(text.as_bytes())?;
        }
        _ => out.write_all(&[2])?,
    }
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_extensions_do_not_guess_dialects() {
        assert_eq!(Language::for_path("/中/a.JS"), Some(Language::JavaScript));
        assert_eq!(Language::for_path("/中/a.Ts"), Some(Language::TypeScript));
        assert_eq!(Language::for_path("/tmp/a.json"), Some(Language::Json));
        assert_eq!(Language::for_path("/tmp/a.jsonc"), Some(Language::Jsonc));
        assert_eq!(
            Language::for_path("/tmp/a.jsx"),
            Some(Language::JavaScriptJsx)
        );
        assert_eq!(
            Language::for_path("/tmp/a.tsx"),
            Some(Language::TypeScriptTsx)
        );
        assert_eq!(
            Language::for_path("/tmp/a.mjs"),
            Some(Language::JavaScriptModule)
        );
        assert_eq!(
            Language::for_path("/tmp/a.cjs"),
            Some(Language::JavaScriptCommonJs)
        );
        assert_eq!(Language::for_path("/tmp/a.HTML"), Some(Language::Html));
        assert_eq!(Language::for_path("/tmp/a.htm"), Some(Language::Html));
        assert_eq!(Language::for_path("/tmp/a.component.html"), None);
        assert_eq!(Language::for_path("/tmp/a.vue"), None);
        assert_eq!(Language::for_path("/tmp/a.CSS"), Some(Language::Css));
        assert_eq!(Language::for_path("/tmp/a.scss"), Some(Language::Scss));
        assert_eq!(Language::for_path("/tmp/a.less"), Some(Language::Less));
        assert_eq!(Language::for_path("/tmp/a.sass"), None);
        for p in ["/.js", "/x.js.txt", "/foo"] {
            assert_eq!(Language::for_path(p), None);
        }
    }

    // Executed only as a specially launched test-harness child. It never
    // sleeps in the regular unit test run. No fixture switches in production.
    #[test]
    fn worker_hang_fixture() {
        if std::env::var_os("NEXA_TEST_FORMAT_HANG").is_some() {
            thread::sleep(Duration::from_secs(30));
        }
    }

    #[test]
    fn worker_overflow_fixture() {
        if std::env::var_os("NEXA_TEST_FORMAT_OVERFLOW").is_some() {
            let mut stdout = std::io::stdout().lock();
            let _ = stdout.write_all(&vec![b'x'; MAX + 2]);
            let _ = stdout.flush();
            thread::sleep(Duration::from_secs(30));
        }
    }

    #[test]
    fn oversized_output_is_rejected_and_child_reaped() {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "editor_format_worker::tests::worker_overflow_fixture",
                "--nocapture",
            ])
            .env("NEXA_TEST_FORMAT_OVERFLOW", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        assert_eq!(
            exchange(&mut child, "", Instant::now() + Duration::from_secs(5)),
            Err(LIMIT)
        );
        assert!(child.try_wait().unwrap().is_some());
    }

    #[test]
    fn timeout_kills_and_reaps_even_with_blocked_input() {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "editor_format_worker::tests::worker_hang_fixture",
                "--nocapture",
            ])
            .env("NEXA_TEST_FORMAT_HANG", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let start = Instant::now();
        let result = exchange(
            &mut child,
            &"a".repeat(MAX),
            start + Duration::from_millis(150),
        );
        assert_eq!(result, Err(TIMED_OUT));
        assert!(child.try_wait().unwrap().is_some());
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
