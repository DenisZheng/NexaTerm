//! Explicit local executable discovery and a one-shot reviewed PTY command.
//! No process is launched here. Paths and metadata are revalidated before the
//! command is constructed. portable-pty is path-based; this is not an atomic
//! exec-by-handle guarantee against a concurrent same-user file replacement.
use crate::external_desktop::object_identity;
use portable_pty::CommandBuilder;
use std::{
    collections::HashSet,
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io,
    path::{Component, Path, PathBuf},
    time::SystemTime,
};

mod environment;
pub use environment::EnvironmentOverrides;

const MAX_PATH_BYTES: usize = 4096;
const MAX_ARGS: usize = 32;
const MAX_ARG_BYTES: usize = 4096;
const MAX_ARG_TOTAL: usize = 16 * 1024;
const MAX_PATH_DIRS: usize = 128;
const MAX_CANDIDATES: usize = 32;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShellKind {
    Login,
    PowerShell,
    WindowsPowerShell,
    Cmd,
    GitBash,
    Zsh,
    Bash,
    Fish,
    Sh,
    Custom,
}

impl ShellKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Login => "登录 Shell",
            Self::PowerShell => "PowerShell 7",
            Self::WindowsPowerShell => "Windows PowerShell",
            Self::Cmd => "命令提示符",
            Self::GitBash => "Git Bash",
            Self::Zsh => "zsh",
            Self::Bash => "bash",
            Self::Fish => "fish",
            Self::Sh => "sh",
            Self::Custom => "自选本地程序",
        }
    }

    fn fixed_args(self) -> &'static [&'static str] {
        match self {
            Self::PowerShell | Self::WindowsPowerShell => &["-NoLogo", "-NoProfile"],
            // Disable cmd AutoRun hooks. No /C, /K or concatenated command.
            Self::Cmd => &["/D"],
            Self::GitBash => &["--login", "-i"],
            _ => &[],
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProfileError {
    InvalidPath,
    InvalidArguments,
    InvalidEnvironment,
    Unavailable,
    Changed,
    Unsupported,
}

impl std::fmt::Display for ProfileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidPath => "必须选择有效的绝对本地路径。",
            Self::InvalidArguments => "参数过长、含控制字符或不受此程序支持。",
            Self::InvalidEnvironment => "本次环境变量无效、重复、超限或属于保留键。",
            Self::Unavailable => "本地程序或工作目录不存在、不是普通文件/目录或不可执行。",
            Self::Changed => "审阅后的本地程序或工作目录已变化，请重新选择并确认。",
            Self::Unsupported => "当前平台不支持此本地程序类型。",
        })
    }
}

impl std::error::Error for ProfileError {}

pub(crate) fn path_ok(path: &Path, resolved: bool) -> bool {
    if !path.is_absolute()
        || path.to_str().is_none_or(|s| {
            s.is_empty() || s.len() > MAX_PATH_BYTES || s.chars().any(char::is_control)
        })
        || path.components().any(|c| c == Component::ParentDir)
    {
        return false;
    }
    #[cfg(unix)]
    {
        let _ = resolved;
        // Device paths, fd aliases and kernel virtual files are not local
        // executable/cwd candidates even when a symlink resolves into them.
        if ["/dev", "/proc", "/sys"]
            .iter()
            .any(|p| path.starts_with(p))
        {
            return false;
        }
    }
    #[cfg(windows)]
    {
        use std::path::Prefix;
        let prefix = path.components().next();
        let fixed_disk = match prefix {
            Some(Component::Prefix(p)) => match p.kind() {
                Prefix::Disk(_) => true,
                Prefix::VerbatimDisk(_) => resolved,
                _ => false, // UNC, pipe, device and opaque prefixes
            },
            _ => false,
        };
        if !fixed_disk {
            return false;
        }
        // Reject ADS, reserved path characters and Win32 normalization aliases.
        for component in path.components() {
            if let Component::Normal(name) = component {
                let Some(s) = name.to_str() else { return false };
                if s.ends_with(['.', ' '])
                    || s.chars()
                        .any(|ch| matches!(ch, ':' | '"' | '<' | '>' | '|' | '?' | '*'))
                {
                    return false;
                }
                let stem = s.split('.').next().unwrap_or("").to_ascii_uppercase();
                if matches!(
                    stem.as_str(),
                    "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
                ) || ["COM", "LPT"].iter().any(|prefix| {
                    stem.strip_prefix(prefix).is_some_and(|n| {
                        matches!(
                            n,
                            "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                        )
                    })
                }) {
                    return false;
                }
            }
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = resolved;
        return false;
    }
    true
}

fn executable_name(path: &Path) -> Option<&str> {
    path.file_name()?.to_str()
}

pub(crate) fn known_name(kind: ShellKind, path: &Path) -> bool {
    let Some(name) = executable_name(path) else {
        return false;
    };
    #[cfg(windows)]
    {
        let name = name.to_ascii_lowercase();
        // Refuse all scripts/PATHEXT shortcuts and the WSL launcher masquerading
        // as a Git Bash shell. The canonical path is also checked, below.
        if !name.ends_with(".exe") {
            return false;
        }
        match kind {
            ShellKind::PowerShell => name == "pwsh.exe",
            ShellKind::WindowsPowerShell => name == "powershell.exe",
            ShellKind::Cmd => name == "cmd.exe",
            ShellKind::GitBash => name == "bash.exe" && git_install_shape(path),
            ShellKind::Custom => !matches!(name.as_str(), "wsl.exe" | "bash.exe" | "cmd.exe"),
            _ => false,
        }
    }
    #[cfg(unix)]
    {
        match kind {
            ShellKind::Login | ShellKind::Sh => matches!(
                name,
                "sh" | "dash" | "bash" | "zsh" | "fish" | "ksh" | "mksh" | "csh" | "tcsh" | "pwsh"
            ),
            ShellKind::PowerShell => name == "pwsh",
            ShellKind::Zsh => name == "zsh",
            ShellKind::Bash => name == "bash",
            ShellKind::Fish => name == "fish",
            ShellKind::Custom => true,
            _ => false,
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (kind, name);
        false
    }
}

#[cfg(windows)]
fn git_install_shape(path: &Path) -> bool {
    let Some(bin) = path.parent() else {
        return false;
    };
    let Some(mut root) = bin.parent() else {
        return false;
    };
    let eq = |path: &Path, name: &str| {
        path.file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|n| n.eq_ignore_ascii_case(name))
    };
    if !eq(bin, "bin") {
        return false;
    }
    if eq(root, "usr") {
        let Some(parent) = root.parent() else {
            return false;
        };
        root = parent;
    }
    eq(root, "Git")
}

fn ordinary(metadata: &fs::Metadata, directory: bool) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    if directory {
        return metadata.is_dir();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        metadata.is_file()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Stamp {
    identity: (u64, u64),
    executable: Option<(u64, SystemTime)>,
    #[cfg(unix)]
    change: Option<(i64, i64, u32)>,
}

fn stamp(file: &File, directory: bool) -> io::Result<Stamp> {
    let metadata = file.metadata()?;
    if !ordinary(&metadata, directory) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(Stamp {
        identity: object_identity(file)?,
        executable: if directory {
            None
        } else {
            Some((metadata.len(), metadata.modified()?))
        },
        #[cfg(unix)]
        change: if directory {
            None
        } else {
            use std::os::unix::fs::MetadataExt;
            Some((metadata.ctime(), metadata.ctime_nsec(), metadata.mode()))
        },
    })
}

fn open_ordinary(path: &Path, directory: bool) -> io::Result<File> {
    if !ordinary(&fs::symlink_metadata(path)?, directory) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt;
        let mut flags = OFlags::NOFOLLOW | OFlags::NONBLOCK;
        if directory {
            flags |= OFlags::DIRECTORY;
        }
        options.custom_flags(flags.bits() as i32);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        };
        options.custom_flags(
            FILE_FLAG_OPEN_REPARSE_POINT
                | if directory {
                    FILE_FLAG_BACKUP_SEMANTICS
                } else {
                    0
                },
        );
    }
    let file = options.open(path)?;
    if !ordinary(&file.metadata()?, directory) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

struct Object {
    original: PathBuf,
    resolved: PathBuf,
    stamp: Stamp,
    // Hold the actual reviewed object so it cannot silently become a new
    // object with a recycled inode/file identity while review is pending.
    _handle: File,
}

impl Object {
    fn inspect(path: &Path, directory: bool) -> Result<Self, ProfileError> {
        if !path_ok(path, false) {
            return Err(ProfileError::InvalidPath);
        }
        // Unlike ordinary Unix install symlinks, Windows AppExecLink and
        // junction/reparse leaves are not approved program or cwd objects.
        #[cfg(windows)]
        if !ordinary(
            &fs::symlink_metadata(path).map_err(|_| ProfileError::Unavailable)?,
            directory,
        ) {
            return Err(ProfileError::Unavailable);
        }
        let resolved = path.canonicalize().map_err(|_| ProfileError::Unavailable)?;
        if !path_ok(&resolved, true) {
            return Err(ProfileError::InvalidPath);
        }
        let file = open_ordinary(&resolved, directory).map_err(|_| ProfileError::Unavailable)?;
        let stamp = stamp(&file, directory).map_err(|_| ProfileError::Unavailable)?;
        Ok(Self {
            original: path.to_owned(),
            resolved,
            stamp,
            _handle: file,
        })
    }

    fn revalidate(&self, directory: bool) -> Result<(), ProfileError> {
        let now = Self::inspect(&self.original, directory).map_err(|_| ProfileError::Changed)?;
        if now.resolved != self.resolved || now.stamp != self.stamp {
            return Err(ProfileError::Changed);
        }
        Ok(())
    }
}

fn inspect_shell(kind: ShellKind, path: &Path) -> Result<Object, ProfileError> {
    if !path_ok(path, false) {
        return Err(ProfileError::InvalidPath);
    }
    if !known_name(kind, path) {
        return Err(ProfileError::Unsupported);
    }
    let object = Object::inspect(path, false)?;
    if !known_name(kind, &object.resolved) {
        return Err(ProfileError::Unsupported);
    }
    Ok(object)
}

/// A detector result is a metadata observation, not a trusted or signed
/// executable. User must select the exact source and canonical path for review.
#[derive(Clone)]
pub struct DetectedShell {
    kind: ShellKind,
    source: PathBuf,
    executable: PathBuf,
    stamp: Stamp,
}

impl DetectedShell {
    pub fn kind(&self) -> ShellKind {
        self.kind
    }
    pub fn source(&self) -> &Path {
        &self.source
    }
    pub fn executable(&self) -> &Path {
        &self.executable
    }

    /// Detection and review are distinct; replacement after discovery refuses.
    pub fn prepare(&self, cwd: &Path) -> Result<ShellReview, ProfileError> {
        let executable =
            inspect_shell(self.kind, &self.source).map_err(|_| ProfileError::Changed)?;
        if executable.resolved != self.executable || executable.stamp != self.stamp {
            return Err(ProfileError::Changed);
        }
        ShellReview::new(
            self.kind,
            executable,
            self.kind.fixed_args().iter().map(|s| (*s).into()).collect(),
            cwd,
        )
    }
}

fn discover_candidates(
    candidates: impl IntoIterator<Item = (ShellKind, PathBuf)>,
) -> Vec<DetectedShell> {
    let mut seen = HashSet::new();
    candidates
        .into_iter()
        .filter_map(|(kind, path)| {
            let object = inspect_shell(kind, &path).ok()?;
            if !seen.insert((kind, object.resolved.clone())) {
                return None;
            }
            Some(DetectedShell {
                kind,
                source: object.original,
                executable: object.resolved,
                stamp: object.stamp,
            })
        })
        .take(MAX_CANDIDATES)
        .collect()
}

fn path_candidates(path: Option<&OsStr>, names: &[(ShellKind, &str)]) -> Vec<(ShellKind, PathBuf)> {
    path.into_iter()
        .flat_map(std::env::split_paths)
        .take(MAX_PATH_DIRS)
        .filter(|dir| path_ok(dir, false))
        .flat_map(|dir| {
            names
                .iter()
                .map(move |(kind, name)| (*kind, dir.join(name)))
        })
        .collect()
}

/// Call only from an explicit user action. No subprocesses, shell startup,
/// PATH modification, environment scan beyond these known inputs, or installs.
pub fn discover() -> Vec<DetectedShell> {
    #[cfg(unix)]
    {
        let names = [
            (ShellKind::PowerShell, "pwsh"),
            (ShellKind::Zsh, "zsh"),
            (ShellKind::Bash, "bash"),
            (ShellKind::Fish, "fish"),
            (ShellKind::Sh, "sh"),
        ];
        let mut candidates = Vec::new();
        if let Some(shell) = std::env::var_os("SHELL") {
            candidates.push((ShellKind::Login, PathBuf::from(shell)));
        }
        for dir in ["/bin", "/usr/bin", "/usr/local/bin", "/opt/homebrew/bin"] {
            candidates.extend(
                names
                    .iter()
                    .map(|(kind, name)| (*kind, Path::new(dir).join(name))),
            );
        }
        candidates.extend(path_candidates(std::env::var_os("PATH").as_deref(), &names));
        discover_candidates(candidates)
    }
    #[cfg(windows)]
    {
        let mut candidates = Vec::new();
        if let Some(root) = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .filter(|p| path_ok(p, false))
        {
            candidates.extend([
                (
                    ShellKind::WindowsPowerShell,
                    root.join("System32/WindowsPowerShell/v1.0/powershell.exe"),
                ),
                (ShellKind::Cmd, root.join("System32/cmd.exe")),
            ]);
        }
        for key in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(root) = std::env::var_os(key)
                .map(PathBuf::from)
                .filter(|p| path_ok(p, false))
            {
                candidates.extend([
                    (ShellKind::PowerShell, root.join("PowerShell/7/pwsh.exe")),
                    (ShellKind::GitBash, root.join("Git/bin/bash.exe")),
                    (ShellKind::GitBash, root.join("Git/usr/bin/bash.exe")),
                ]);
            }
        }
        candidates.extend(path_candidates(
            std::env::var_os("PATH").as_deref(),
            &[
                (ShellKind::PowerShell, "pwsh.exe"),
                // Only installation-shaped Git Bash; never System32/bash.exe.
                (ShellKind::GitBash, "bash.exe"),
            ],
        ));
        discover_candidates(candidates)
    }
    #[cfg(not(any(unix, windows)))]
    Vec::new()
}

pub(crate) fn args_ok(args: &[String]) -> bool {
    args.len() <= MAX_ARGS
        && args
            .iter()
            .all(|a| a.len() <= MAX_ARG_BYTES && !a.chars().any(char::is_control))
        && args.iter().map(String::len).sum::<usize>() <= MAX_ARG_TOTAL
}

/// Move-only review. Not serializable; do not persist executable arguments or
/// enter passwords in them. Custom arguments are literal separate argv items,
/// not a command line. Optional literal environment overrides are move-only
/// and must be explicitly inspected along with the path, cwd and argv. The
/// selected program can itself run arbitrary commands.
pub struct ShellReview {
    kind: ShellKind,
    executable: Object,
    args: Vec<String>,
    cwd: Object,
    environment: EnvironmentOverrides,
}

impl ShellReview {
    fn new(
        kind: ShellKind,
        executable: Object,
        args: Vec<String>,
        cwd: &Path,
    ) -> Result<Self, ProfileError> {
        if !args_ok(&args) {
            return Err(ProfileError::InvalidArguments);
        }
        let cwd = Object::inspect(cwd, true)?;
        Ok(Self {
            kind,
            executable,
            args,
            cwd,
            environment: EnvironmentOverrides::default(),
        })
    }

    pub fn custom(path: &Path, args: Vec<String>, cwd: &Path) -> Result<Self, ProfileError> {
        if !args_ok(&args) {
            return Err(ProfileError::InvalidArguments);
        }
        let executable = inspect_shell(ShellKind::Custom, path)?;
        Self::new(ShellKind::Custom, executable, args, cwd)
    }

    /// Explicitly selected known shell path. Arguments remain fixed for
    /// this kind; custom argv must use the separate custom review.
    pub fn known_preset(kind: ShellKind, path: &Path, cwd: &Path) -> Result<Self, ProfileError> {
        Self::prepare_template(kind, path, None, cwd)
    }

    pub(crate) fn prepare_template(
        kind: ShellKind,
        path: &Path,
        custom_args: Option<Vec<String>>,
        cwd: &Path,
    ) -> Result<Self, ProfileError> {
        if kind == ShellKind::Custom {
            return Self::custom(
                path,
                custom_args.ok_or(ProfileError::InvalidArguments)?,
                cwd,
            );
        }
        if custom_args.is_some() {
            return Err(ProfileError::InvalidArguments);
        }
        let executable = inspect_shell(kind, path)?;
        Self::new(
            kind,
            executable,
            kind.fixed_args().iter().map(|s| (*s).into()).collect(),
            cwd,
        )
    }

    pub(crate) fn cwd_source(&self) -> &Path {
        &self.cwd.original
    }

    pub fn kind(&self) -> ShellKind {
        self.kind
    }
    pub fn source(&self) -> &Path {
        &self.executable.original
    }
    pub fn executable(&self) -> &Path {
        &self.executable.resolved
    }
    pub fn args(&self) -> &[String] {
        &self.args
    }
    pub fn cwd(&self) -> &Path {
        &self.cwd.resolved
    }
    /// Explicit per-launch overrides. No template field is updated and no
    /// existing process environment is inspected or mutated.
    pub fn with_environment(mut self, environment: EnvironmentOverrides) -> Self {
        self.environment = environment;
        self
    }

    pub fn environment(&self) -> &EnvironmentOverrides {
        &self.environment
    }
    /// Consume only after a fresh explicit confirmation of all preview fields.
    pub fn confirm(self) -> ReviewedShell {
        ReviewedShell(self)
    }
}

/// Move-only launch, no implicit restart/replay. A later caller must consume
/// this adjacent to the actual PTY spawn, not cache a built command.
pub struct ReviewedShell(ShellReview);

impl ReviewedShell {
    pub fn command(self) -> Result<CommandBuilder, ProfileError> {
        self.with_command(|command| command)
    }

    // The actual worker consumes the review here and invokes only its owned
    // PTY spawn closure, with reviewed handles still live. The OS launch
    // API remains path-based; this narrows but cannot eliminate its race.
    pub(crate) fn with_command<T>(
        self,
        launch: impl FnOnce(CommandBuilder) -> T,
    ) -> Result<T, ProfileError> {
        let review = self.0;
        review.executable.revalidate(false)?;
        review.cwd.revalidate(true)?;
        let mut command = CommandBuilder::new(&review.executable.resolved);
        command.args(review.args.iter());
        command.cwd(&review.cwd.resolved);
        review.environment.apply(&mut command);
        // Protected keys are applied last even though explicit overrides
        // already reject them, preserving the fixed selected launch contract.
        #[cfg(unix)]
        command.env("TERM", "xterm-256color");
        // portable-pty Windows search_path tries extensions even for
        // absolute paths that disappeared. Do not allow fallback to .BAT,
        // .CMD or other file types; the exact reviewed .EXE is mandatory.
        #[cfg(windows)]
        command.env("PATHEXT", ".EXE");
        let result = launch(command);
        drop(review);
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, b"synthetic file, never executed").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        path
    }
    fn name() -> &'static str {
        if cfg!(windows) {
            "fixture.exe"
        } else {
            "fixture"
        }
    }

    #[test]
    fn custom_preview_preserves_exact_separate_arguments_and_cwd_without_execution() {
        let dir = tempfile::tempdir().unwrap();
        let executable = fixture(dir.path(), name());
        let cwd = dir.path().join("cwd with spaces");
        fs::create_dir(&cwd).unwrap();
        let args = vec!["two words".into(), "a;b&c".into(), "".into()];
        let review = ShellReview::custom(&executable, args.clone(), &cwd).unwrap();
        let canonical = executable.canonicalize().unwrap();
        let actual_cwd = cwd.canonicalize().unwrap();
        assert_eq!(review.executable(), canonical);
        assert_eq!(review.cwd(), actual_cwd);
        assert_eq!(review.args(), args);
        let command = review.confirm().command().unwrap();
        assert_eq!(command.get_argv()[0], canonical.as_os_str());
        assert_eq!(
            command.get_argv()[1..],
            args.iter()
                .map(std::ffi::OsString::from)
                .collect::<Vec<_>>()
        );
        assert_eq!(command.get_cwd(), Some(&actual_cwd.into_os_string()));
        #[cfg(windows)]
        assert_eq!(command.get_env("PATHEXT"), Some(OsStr::new(".EXE")));
    }

    #[test]
    fn reviewed_command_gets_only_explicit_literal_overrides_without_replay() {
        let root = tempfile::tempdir().unwrap();
        let executable = fixture(root.path(), name());
        let key = format!("NEXATERM_FIXTURE_{:032X}", rand::random::<u128>());
        let value = "  nonsecret = & literal  ";
        let empty_key = format!("{key}_EMPTY");
        let env = EnvironmentOverrides::new(vec![
            (key.clone(), value.into()),
            (empty_key.clone(), String::new()),
        ])
        .unwrap();
        let reviewed = ShellReview::custom(&executable, vec![], root.path())
            .unwrap()
            .with_environment(env);
        assert_eq!(
            reviewed.environment().entries().collect::<Vec<_>>(),
            [(key.as_str(), value), (empty_key.as_str(), "")]
        );
        let command = reviewed.confirm().command().unwrap();
        assert_eq!(command.get_env(&key), Some(OsStr::new(value)));
        assert_eq!(command.get_env(&empty_key), Some(OsStr::new("")));
        #[cfg(windows)]
        assert_eq!(command.get_env("PATHEXT"), Some(OsStr::new(".EXE")));
        #[cfg(unix)]
        assert_eq!(command.get_env("TERM"), Some(OsStr::new("xterm-256color")));
        // Fresh review has no overrides; the selected environment is neither
        // a reusable profile nor a process-global set_var.
        let fresh = ShellReview::custom(&executable, vec![], root.path()).unwrap();
        assert!(fresh.environment().is_empty());
        let fresh_command = fresh.confirm().command().unwrap();
        assert!(fresh_command.get_env(&key).is_none());
        assert!(fresh_command.get_env(&empty_key).is_none());
    }

    #[test]
    fn stale_program_or_cwd_refuses_without_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let executable = fixture(dir.path(), name());
        let cwd = dir.path().join("cwd");
        fs::create_dir(&cwd).unwrap();
        let review = ShellReview::custom(&executable, vec![], &cwd).unwrap();
        fs::rename(&executable, dir.path().join("retired")).unwrap();
        fixture(dir.path(), name());
        assert!(matches!(
            review.confirm().command(),
            Err(ProfileError::Changed)
        ));
        let review = ShellReview::custom(&executable, vec![], &cwd).unwrap();
        fs::rename(&cwd, dir.path().join("old-cwd")).unwrap();
        fs::create_dir(&cwd).unwrap();
        assert!(matches!(
            review.confirm().command(),
            Err(ProfileError::Changed)
        ));
    }

    #[test]
    fn stale_review_never_invokes_worker_spawn_closure() {
        let root = tempfile::tempdir().unwrap();
        let executable = fixture(root.path(), name());
        let review = ShellReview::custom(&executable, vec![], root.path())
            .unwrap()
            .confirm();
        fs::rename(&executable, root.path().join("retired")).unwrap();
        fixture(root.path(), name());
        let called = std::cell::Cell::new(false);
        let result = review.with_command(|_| called.set(true));
        assert!(matches!(result, Err(ProfileError::Changed)));
        assert!(!called.get());
    }

    #[test]
    fn invalid_path_and_arguments_fail_before_any_execution() {
        let dir = tempfile::tempdir().unwrap();
        let executable = fixture(dir.path(), name());
        for args in [
            vec!["bad\0arg".into()],
            vec!["bad\narg".into()],
            vec!["x".repeat(MAX_ARG_BYTES + 1)],
            vec![String::new(); MAX_ARGS + 1],
        ] {
            assert!(matches!(
                ShellReview::custom(&executable, args, dir.path()),
                Err(ProfileError::InvalidArguments)
            ));
        }
        assert!(matches!(
            ShellReview::custom(Path::new(name()), vec![], dir.path()),
            Err(ProfileError::InvalidPath)
        ));
        assert!(matches!(
            ShellReview::custom(&executable, vec![], Path::new("relative")),
            Err(ProfileError::InvalidPath)
        ));
        assert!(ShellReview::custom(dir.path(), vec![], dir.path()).is_err());
        let absent = dir.path().join("absent");
        assert!(ShellReview::custom(&executable, vec![], &absent).is_err());
    }

    #[test]
    fn synthetic_detection_deduplicates_and_declines_changed_executable() {
        let dir = tempfile::tempdir().unwrap();
        let name = if cfg!(windows) { "pwsh.exe" } else { "pwsh" };
        let executable = fixture(dir.path(), name);
        let profiles = discover_candidates(vec![
            (ShellKind::PowerShell, PathBuf::from(name)),
            (ShellKind::PowerShell, executable.clone()),
            (ShellKind::PowerShell, executable.clone()),
        ]);
        assert_eq!(profiles.len(), 1);
        assert_eq!(
            profiles[0].prepare(dir.path()).unwrap().args(),
            ["-NoLogo", "-NoProfile"]
        );
        fs::rename(&executable, dir.path().join("old")).unwrap();
        fixture(dir.path(), name);
        assert!(matches!(
            profiles[0].prepare(dir.path()),
            Err(ProfileError::Changed)
        ));
    }

    #[test]
    fn path_candidates_only_expand_bounded_absolute_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let joined = std::env::join_paths([Path::new("."), Path::new(""), dir.path()]).unwrap();
        assert_eq!(
            path_candidates(Some(&joined), &[(ShellKind::PowerShell, "pwsh")]),
            [(ShellKind::PowerShell, dir.path().join("pwsh"))]
        );
    }

    #[cfg(unix)]
    #[test]
    fn ordinary_symlink_is_shown_canonically_and_retarget_refuses() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        fs::create_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        let first = fixture(&a, "bash");
        let second = fixture(&b, "bash");
        let alias = dir.path().join("bash");
        symlink(&first, &alias).unwrap();
        let detected = discover_candidates([(ShellKind::Bash, alias.clone())]);
        assert_eq!(detected[0].executable(), first.canonicalize().unwrap());
        let review = detected[0].prepare(dir.path()).unwrap();
        fs::remove_file(&alias).unwrap();
        symlink(&second, &alias).unwrap();
        assert!(matches!(
            review.confirm().command(),
            Err(ProfileError::Changed)
        ));
        fs::set_permissions(&second, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(discover_candidates([(ShellKind::Bash, alias)]).is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn fifo_and_fd_alias_are_not_executable_or_opened_as_regular_files() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("bash");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &fifo,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_bits_truncate(0o700),
            0,
        )
        .unwrap();
        assert!(ShellReview::custom(&fifo, vec![], dir.path()).is_err());
        assert!(!path_ok(Path::new("/dev/fd/0"), false));
    }

    #[cfg(unix)]
    #[test]
    fn directory_and_broken_alias_are_not_executable() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let alias = dir.path().join("alias");
        let missing = dir.path().join("missing");
        symlink(dir.path(), &alias).unwrap();
        assert!(ShellReview::custom(&alias, vec![], dir.path()).is_err());
        fs::remove_file(&alias).unwrap();
        symlink(&missing, &alias).unwrap();
        assert!(ShellReview::custom(&alias, vec![], dir.path()).is_err());
        assert!(!path_ok(Path::new("/dev/fd/0"), false));
    }

    #[cfg(windows)]
    #[test]
    fn windows_scripts_devices_ads_and_system_bash_are_not_candidates() {
        let dir = tempfile::tempdir().unwrap();
        let script = fixture(dir.path(), "sample.cmd");
        assert!(ShellReview::custom(&script, vec![], dir.path()).is_err());
        assert!(!path_ok(Path::new(r"C:\temp\file.exe:stream"), false));
        assert!(!path_ok(Path::new(r"C:\temp\NUL.exe"), false));
        assert!(!path_ok(Path::new(r"\\.\pipe\name"), false));
        assert!(!known_name(
            ShellKind::GitBash,
            Path::new(r"C:\Windows\System32\bash.exe")
        ));
        assert!(known_name(
            ShellKind::GitBash,
            Path::new(r"C:\Program Files\Git\bin\bash.exe")
        ));
        assert!(!known_name(
            ShellKind::Custom,
            Path::new(r"C:\Windows\System32\cmd.exe")
        ));
    }
}
