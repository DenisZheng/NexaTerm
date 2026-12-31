//! Explicit external remote-desktop launcher, not an in-process RDP/VNC client.
//!
//! Callers must show and approve the exact runner and endpoint before consuming
//! a plan. Probing creates no process, file, network connection or credential.
use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{self, IsTerminal, Write},
    net::{IpAddr, Ipv6Addr},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, SystemTime},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunnerKind {
    WindowsMstsc,
    MacWindowsApp,
    MacMicrosoftRemoteDesktop,
    LinuxFreeRdpX11,
    LinuxFreeRdpWayland,
    TigerVnc,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Protocol {
    Rdp,
    Vnc,
}

impl RunnerKind {
    pub const fn protocol(self) -> Protocol {
        match self {
            Self::TigerVnc => Protocol::Vnc,
            _ => Protocol::Rdp,
        }
    }

    fn handoff(self) -> bool {
        matches!(self, Self::MacWindowsApp | Self::MacMicrosoftRemoteDesktop)
    }

    pub(crate) fn supported_here(self) -> bool {
        match self {
            Self::WindowsMstsc => cfg!(windows),
            Self::MacWindowsApp | Self::MacMicrosoftRemoteDesktop => cfg!(target_os = "macos"),
            Self::LinuxFreeRdpX11 | Self::LinuxFreeRdpWayland => cfg!(target_os = "linux"),
            Self::TigerVnc => cfg!(any(windows, target_os = "linux", target_os = "macos")),
        }
    }
}

#[derive(Debug, Eq, PartialEq, Clone, Copy)]
pub enum LaunchError {
    InvalidHost,
    InvalidPort,
    UnsupportedPlatform,
    UnsupportedTigerVncVersion,
    RunnerUnavailable,
    RunnerChanged,
    LocalDisplayUnavailable,
    CredentialPromptUnavailable,
    ConfigCreationFailed,
    SpawnFailed,
    ProcessStatusFailed,
    ProcessCloseFailed,
}

impl std::fmt::Display for LaunchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never propagate Command/child output, profile/credential details or OS
        // error messages that may contain unexpected sensitive strings.
        write!(f, "{self:?}")
    }
}
impl std::error::Error for LaunchError {}

enum Host {
    Name(String),
    V6(Ipv6Addr),
}

struct Endpoint {
    host: Host,
    port: u16,
}

impl Endpoint {
    fn new(host: &str, port: u16) -> Result<Self, LaunchError> {
        if port == 0 {
            return Err(LaunchError::InvalidPort);
        }
        // No URL, userinfo, command flags, paths, whitespace, zone identifiers,
        // line breaks, control characters or implicit ports. UI may IDNA-encode
        // an internationalized name explicitly before user review.
        let host = if let Some(bracketed) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']'))
        {
            Host::V6(bracketed.parse().map_err(|_| LaunchError::InvalidHost)?)
        } else if let Ok(ip) = host.parse::<IpAddr>() {
            match ip {
                IpAddr::V4(ip) => Host::Name(ip.to_string()),
                IpAddr::V6(ip) => Host::V6(ip),
            }
        } else {
            let name = host.strip_suffix('.').unwrap_or(host);
            if name.is_empty()
                || host.len() > 253
                || !name.split('.').all(|label| {
                    !label.is_empty()
                        && label.len() <= 63
                        && label.as_bytes()[0].is_ascii_alphanumeric()
                        && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
                        && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                })
                // Do not silently reinterpret unusual numeric IPv4 spellings.
                || name.split('.').all(|label| label.bytes().all(|b| b.is_ascii_digit()))
            {
                return Err(LaunchError::InvalidHost);
            }
            Host::Name(host.to_ascii_lowercase())
        };
        Ok(Self { host, port })
    }

    fn host_arg(&self) -> String {
        match &self.host {
            Host::Name(name) => name.clone(),
            Host::V6(ip) => format!("[{ip}]"),
        }
    }

    fn address(&self) -> String {
        format!("{}:{}", self.host_arg(), self.port)
    }

    fn vnc_address(&self) -> Result<String, LaunchError> {
        // This initial runner slice only claims the documented DNS/IPv4
        // host::port syntax. IPv6 needs a separate viewer-version smoke test.
        match &self.host {
            Host::V6(_) => Err(LaunchError::InvalidHost),
            Host::Name(name) => Ok(format!("{name}::{}", self.port)),
        }
    }
}

/// Pure endpoint validation for device-local external desktop templates.
/// Reuse the actual launcher grammar, including the current VNC IPv6
/// limitation. No runner probing, process/network or filesystem access.
pub(crate) fn template_endpoint(
    protocol: Protocol,
    host: &str,
    port: u16,
) -> Result<String, LaunchError> {
    let endpoint = Endpoint::new(host, port)?;
    if protocol == Protocol::Vnc {
        endpoint.vnc_address()?;
    }
    Ok(endpoint.host_arg())
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct FileStamp {
    length: u64,
    modified: SystemTime,
    identity: (u64, u64),
}

impl FileStamp {
    fn from_file(file: &File) -> io::Result<Self> {
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let identity = object_identity(file)?;
        Ok(Self {
            length: metadata.len(),
            modified: metadata.modified()?,
            identity,
        })
    }

    fn at(path: &Path) -> io::Result<Self> {
        Self::from_file(&File::open(path)?)
    }
}

pub(crate) fn object_identity(file: &File) -> io::Result<(u64, u64)> {
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt;
        let metadata = file.metadata()?;
        (metadata.dev(), metadata.ino())
    };
    #[cfg(windows)]
    let identity = {
        use std::{mem::MaybeUninit, os::windows::io::AsRawHandle};
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
        };
        let mut info = MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
        // SAFETY: file is open and info points to writable storage; success
        // guarantees the structure was initialized by Windows.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let info = unsafe { info.assume_init() };
        (
            u64::from(info.dwVolumeSerialNumber),
            (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        )
    };
    #[cfg(not(any(unix, windows)))]
    let identity = return Err(io::ErrorKind::Unsupported.into());
    Ok(identity)
}

#[derive(Clone)]
struct Candidate {
    kind: RunnerKind,
    executable: PathBuf,
    app: Option<PathBuf>,
}

#[derive(Clone)]
struct Present {
    executable: PathBuf,
    stamp: FileStamp,
    app: Option<(PathBuf, FileStamp)>,
}

impl Candidate {
    fn inspect(&self) -> io::Result<Present> {
        if !self.kind.supported_here() || !self.executable.is_absolute() {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let executable = self.executable.canonicalize()?;
        if !executable.is_file() {
            return Err(io::ErrorKind::NotFound.into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if executable.metadata()?.permissions().mode() & 0o111 == 0 {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            // A packaged /usr/bin alias may resolve to another known install
            // directory; never follow a symlink to a user-controlled location.
            if !self.kind.handoff()
                && cfg!(target_os = "linux")
                && !executable.starts_with("/usr/bin")
                && !executable.starts_with("/usr/local/bin")
            {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        let stamp = FileStamp::at(&executable)?;
        let app = self
            .app
            .as_ref()
            .map(|app| -> io::Result<(PathBuf, FileStamp)> {
                let resolved = app.canonicalize()?;
                if !resolved.is_dir() || !resolved.join("Contents/MacOS").is_dir() {
                    return Err(io::ErrorKind::NotFound.into());
                }
                let stamp = FileStamp::at(&resolved.join("Contents/Info.plist"))?;
                Ok((resolved, stamp))
            })
            .transpose()?;
        Ok(Present {
            executable,
            stamp,
            app,
        })
    }
}

impl Present {
    fn matches(&self, now: &Present) -> bool {
        self.executable == now.executable && self.stamp == now.stamp && self.app == now.app
    }
}

/// Locate only known installation paths without running any external command.
/// Presence is a filesystem observation, not a verified version, signature,
/// live display, available network, or a connected session.
pub struct RunnerProbe {
    candidate: Candidate,
    present: Option<Present>,
}

impl RunnerProbe {
    pub fn kind(&self) -> RunnerKind {
        self.candidate.kind
    }
    pub fn executable(&self) -> &Path {
        self.present
            .as_ref()
            .map_or(&self.candidate.executable, |p| &p.executable)
    }
    pub fn application(&self) -> Option<&Path> {
        self.present
            .as_ref()
            .and_then(|p| p.app.as_ref().map(|a| a.0.as_path()))
            .or(self.candidate.app.as_deref())
    }
    pub fn present(&self) -> bool {
        self.present.is_some()
    }
}

#[cfg(windows)]
fn system_mstsc_path() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
    let mut buffer = vec![0u16; 32768];
    // SAFETY: buffer length accurately describes writable UTF-16 storage.
    let len = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    if len == 0 || len >= buffer.len() {
        return None;
    }
    let dir = PathBuf::from(OsString::from_wide(&buffer[..len]));
    dir.is_absolute().then(|| dir.join("mstsc.exe"))
}

pub fn probe_runners() -> Vec<RunnerProbe> {
    let mut candidates = Vec::new();
    let mut add = |kind, path: PathBuf, app| {
        candidates.push(Candidate {
            kind,
            executable: path,
            app,
        })
    };
    if cfg!(target_os = "linux") {
        for (kind, binary) in [
            (RunnerKind::LinuxFreeRdpX11, "xfreerdp"),
            (RunnerKind::LinuxFreeRdpX11, "xfreerdp3"),
            (RunnerKind::LinuxFreeRdpWayland, "wlfreerdp"),
            (RunnerKind::LinuxFreeRdpWayland, "wlfreerdp3"),
            (RunnerKind::TigerVnc, "xtigervncviewer"),
            (RunnerKind::TigerVnc, "tigervnc-viewer"),
            (RunnerKind::TigerVnc, "vncviewer"),
        ] {
            for dir in ["/usr/bin", "/usr/local/bin"] {
                add(kind, Path::new(dir).join(binary), None);
            }
        }
    }
    if cfg!(target_os = "macos") {
        for (kind, app) in [
            (RunnerKind::MacWindowsApp, "/Applications/Windows App.app"),
            (
                RunnerKind::MacMicrosoftRemoteDesktop,
                "/Applications/Microsoft Remote Desktop.app",
            ),
        ] {
            add(kind, "/usr/bin/open".into(), Some(app.into()));
        }
        add(
            RunnerKind::TigerVnc,
            "/Applications/TigerVNC Viewer.app/Contents/MacOS/TigerVNC Viewer".into(),
            None,
        );
    }
    #[cfg(windows)]
    {
        if let Some(path) = system_mstsc_path() {
            add(RunnerKind::WindowsMstsc, path, None);
        }
        for variable in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(path) = std::env::var_os(variable)
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
            {
                add(
                    RunnerKind::TigerVnc,
                    path.join("TigerVNC").join("vncviewer.exe"),
                    None,
                );
            }
        }
    }
    candidates
        .into_iter()
        .map(|candidate| RunnerProbe {
            present: candidate.inspect().ok(),
            candidate,
        })
        .collect()
}

/// Explicitly attested installed version (not a version probe). Other major or
/// older versions are outside the reviewed CLI contract. A generic vncviewer
/// may be another vendor; the caller must ask the user to identify TigerVNC.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TigerVncVersion {
    V1_15,
    V1_16,
}

/// Plan holds the exact runner and immutable endpoint; no credentials even as
/// optional fields. Callers must discard it when a review is cancelled/edited.
pub struct LaunchPlan {
    candidate: Candidate,
    present: Present,
    endpoint: Endpoint,
    tiger_version: Option<TigerVncVersion>,
}

pub fn prepare_launch(
    runner: &RunnerProbe,
    host: &str,
    port: u16,
    tiger_version: Option<TigerVncVersion>,
) -> Result<LaunchPlan, LaunchError> {
    let endpoint = Endpoint::new(host, port)?;
    if !runner.kind().supported_here() {
        return Err(LaunchError::UnsupportedPlatform);
    }
    if runner.kind() == RunnerKind::TigerVnc {
        if tiger_version.is_none() {
            return Err(LaunchError::UnsupportedTigerVncVersion);
        }
        endpoint.vnc_address()?;
    }
    let present = runner
        .present
        .as_ref()
        .ok_or(LaunchError::RunnerUnavailable)?;
    let now = runner
        .candidate
        .inspect()
        .map_err(|_| LaunchError::RunnerChanged)?;
    if !present.matches(&now) {
        return Err(LaunchError::RunnerChanged);
    }
    Ok(LaunchPlan {
        candidate: runner.candidate.clone(),
        present: now,
        endpoint,
        tiger_version,
    })
}

impl LaunchPlan {
    pub fn kind(&self) -> RunnerKind {
        self.candidate.kind
    }
    pub fn endpoint(&self) -> String {
        self.endpoint.address()
    }
    pub fn executable(&self) -> &Path {
        &self.present.executable
    }
    pub fn application(&self) -> Option<&Path> {
        self.present.app.as_ref().map(|a| a.0.as_path())
    }
    pub fn tiger_version(&self) -> Option<TigerVncVersion> {
        self.tiger_version
    }

    /// This is a deliberate caller action *after* showing plan details to the
    /// user. Neither this nor any other core API automatically approves itself.
    pub fn confirm(self) -> ReviewedLaunch {
        ReviewedLaunch(self)
    }
}

/// Move-only one-shot approval. No public arbitrary command or argument API.
pub struct ReviewedLaunch(LaunchPlan);

const HANDOFF_FILE_GRACE: Duration = Duration::from_secs(60);

impl ReviewedLaunch {
    pub fn start(self) -> Result<RunnerProcess, LaunchError> {
        let plan = self.0;
        let kind = plan.kind();
        let now = plan
            .candidate
            .inspect()
            .map_err(|_| LaunchError::RunnerChanged)?;
        if !plan.present.matches(&now) {
            return Err(LaunchError::RunnerChanged);
        }
        if cfg!(target_os = "linux") {
            let required = match kind {
                RunnerKind::LinuxFreeRdpX11 | RunnerKind::TigerVnc => Some("DISPLAY"),
                RunnerKind::LinuxFreeRdpWayland => Some("WAYLAND_DISPLAY"),
                _ => None,
            };
            if required.is_some_and(|name| std::env::var_os(name).is_none_or(|v| v.is_empty())) {
                return Err(LaunchError::LocalDisplayUnavailable);
            }
        }
        if matches!(
            kind,
            RunnerKind::LinuxFreeRdpX11 | RunnerKind::LinuxFreeRdpWayland
        ) && !(io::stdin().is_terminal()
            && io::stdout().is_terminal()
            && io::stderr().is_terminal())
        {
            // No verified GUI credential prompt has been integrated. Running
            // FreeRDP's console prompt behind a hidden desktop is not support.
            return Err(LaunchError::CredentialPromptUnavailable);
        }
        let file = if kind.protocol() == Protocol::Rdp
            && !matches!(
                kind,
                RunnerKind::LinuxFreeRdpX11 | RunnerKind::LinuxFreeRdpWayland
            ) {
            Some(TempRdp::create(&plan.endpoint).map_err(|_| LaunchError::ConfigCreationFailed)?)
        } else {
            None
        };
        let args = runner_arguments(
            kind,
            &plan.endpoint,
            file.as_ref().map(|f| f.path.as_path()),
            plan.application(),
        )?;
        let mut command = Command::new(plan.executable());
        command.args(args);
        sanitize_command(&mut command, kind);
        RunnerProcess::spawn(command, kind.handoff(), file)
    }
}

fn runner_arguments(
    kind: RunnerKind,
    endpoint: &Endpoint,
    rdp_path: Option<&Path>,
    app: Option<&Path>,
) -> Result<Vec<OsString>, LaunchError> {
    Ok(match kind {
        RunnerKind::WindowsMstsc => vec![
            rdp_path.ok_or(LaunchError::ConfigCreationFailed)?.into(),
            "/prompt".into(),
            "/public".into(),
        ],
        RunnerKind::MacWindowsApp | RunnerKind::MacMicrosoftRemoteDesktop => vec![
            "-a".into(),
            app.ok_or(LaunchError::RunnerUnavailable)?.into(),
            rdp_path.ok_or(LaunchError::ConfigCreationFailed)?.into(),
        ],
        RunnerKind::LinuxFreeRdpX11 | RunnerKind::LinuxFreeRdpWayland => vec![
            format!("/v:{}", endpoint.address()).into(),
            "/sec:nla".into(),
            "/cert:deny".into(),
            "-clipboard".into(),
            "-drives".into(),
            "/audio-mode:2".into(),
        ],
        RunnerKind::TigerVnc => vec![
            "-SecurityTypes=X509Vnc,X509Plain".into(),
            "-Shared=1".into(),
            "-AcceptClipboard=0".into(),
            "-SendClipboard=0".into(),
            "-SendPrimary=0".into(),
            "-SetPrimary=0".into(),
            "-ReconnectOnError=0".into(),
            endpoint.vnc_address()?.into(),
        ],
    })
}

fn sanitize_command(command: &mut Command, kind: RunnerKind) {
    // External clients own their own credential UI, including any existing OS
    // authentication state; do not pass NexaTerm secrets or allow inherited
    // documented credential environment variables / arbitrary helper command.
    for name in [
        "VNC_USERNAME",
        "VNC_PASSWORD",
        "VNC_VIA_CMD",
        "FREERDP_ASKPASS",
    ] {
        command.env_remove(name);
    }
    // FreeRDP is only admitted with a verified attached local terminal; the
    // external program prompts the user there, not through NexaTerm logging.
    if !matches!(
        kind,
        RunnerKind::LinuxFreeRdpX11 | RunnerKind::LinuxFreeRdpWayland
    ) {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
    }
}

fn rdp_contents(endpoint: &Endpoint) -> String {
    // Strict allow-list. Only the canonical endpoint is interpolated; no saved
    // username/password, raw settings, gateway, RemoteApp or resource sharing.
    format!(
        "full address:s:{}\r\nprompt for credentials:i:1\r\nauthentication level:i:1\r\nenablecredsspsupport:i:1\r\nnegotiate security layer:i:1\r\nredirectclipboard:i:0\r\nredirectdrives:i:0\r\ndrivestoredirect:s:\r\nredirectprinters:i:0\r\nredirectsmartcards:i:0\r\nredirectcomports:i:0\r\nredirectposdevices:i:0\r\ndevicestoredirect:s:\r\naudiomode:i:2\r\naudiocapturemode:i:0\r\ngatewayusagemethod:i:0\r\nremoteapplicationmode:i:0\r\n",
        endpoint.address()
    )
}

struct TempRdp {
    dir: PathBuf,
    path: PathBuf,
    stamp: FileStamp,
    file: Option<File>,
    dir_file: Option<File>,
    dir_identity: (u64, u64),
}

impl TempRdp {
    fn create(endpoint: &Endpoint) -> io::Result<Self> {
        let mut builder = tempfile::Builder::new();
        builder.prefix("nexaterm-rdp-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let dir = builder.tempdir()?.keep();
        let dir_file = open_directory(&dir)?;
        let dir_identity = object_identity(&dir_file)?;
        let path = dir.join("connection.rdp");
        let mut options = OpenOptions::new();
        options.write(true).read(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = match options.open(&path) {
            Ok(file) => file,
            Err(error) => {
                if directory_matches(&dir, dir_identity) {
                    let _ = fs::remove_dir(&dir);
                }
                return Err(error);
            }
        };
        // On write/sync error, leave the private staged file if its ownership
        // cannot be established; never recursively remove the directory.
        let result = file
            .write_all(rdp_contents(endpoint).as_bytes())
            .and_then(|_| file.sync_all());
        let stamp = FileStamp::from_file(&file)?;
        let staged = Self {
            dir,
            path,
            stamp,
            file: Some(file),
            dir_file: Some(dir_file),
            dir_identity,
        };
        result?;
        Ok(staged)
    }

    fn cleanup(&mut self) {
        // Never recursively delete a directory, follow a replacement symlink or
        // delete a file with a different identity/stamp. Hold original file open
        // until checked, so immediate inode reuse cannot fool the comparison.
        // This is not an OS-wide atomic compare-and-unlink vs a malicious same-UID
        // writer. Temp directory is private; if the file changed leave it alone.
        let intact_dir = directory_matches(&self.dir, self.dir_identity);
        let intact = intact_dir
            && fs::symlink_metadata(&self.path)
                .is_ok_and(|m| m.file_type().is_file() && not_reparse(&m))
            && FileStamp::at(&self.path).is_ok_and(|stamp| stamp == self.stamp);
        drop(self.file.take());
        if intact {
            let _ = fs::remove_file(&self.path);
        }
        let intact_dir = intact_dir && directory_matches(&self.dir, self.dir_identity);
        drop(self.dir_file.take());
        if intact_dir {
            let _ = fs::remove_dir(&self.dir);
        }
    }
}

fn open_directory(path: &Path) -> io::Result<File> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || !not_reparse(&metadata) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        };
        options.custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(
            (rustix::fs::OFlags::DIRECTORY | rustix::fs::OFlags::NOFOLLOW).bits() as i32,
        );
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_dir() || !not_reparse(&metadata) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

fn directory_matches(path: &Path, expected: (u64, u64)) -> bool {
    open_directory(path)
        .and_then(|file| object_identity(&file))
        .is_ok_and(|identity| identity == expected)
}

fn not_reparse(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
    }
    #[cfg(not(windows))]
    {
        !metadata.file_type().is_symlink()
    }
}

impl Drop for TempRdp {
    fn drop(&mut self) {
        self.cleanup();
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RunnerState {
    /// Only the launched process is known to exist, not a remote connection.
    ProcessRunning,
    ProcessExited {
        code: Option<i32>,
        success: bool,
    },
    ProcessCancelled,
    HandoffPending,
    HandoffSubmitted,
    HandoffFailed {
        code: Option<i32>,
    },
    /// The open launcher was cancelled; it may already have handed off to the
    /// external application. Closing that application is the user's job.
    HandoffUnknown,
}

/// Owns one specific child and never signals a process by a reused PID. Even
/// when a direct launcher exits, its external descendants are not managed or
/// assumed to be disconnected. There is no credential, shell or retry method.
pub struct RunnerProcess {
    child: Option<Child>,
    rdp_file: Option<TempRdp>,
    handoff: bool,
    state: RunnerState,
}

impl RunnerProcess {
    fn spawn(
        mut command: Command,
        handoff: bool,
        rdp_file: Option<TempRdp>,
    ) -> Result<Self, LaunchError> {
        let child = command.spawn().map_err(|_| LaunchError::SpawnFailed)?;
        Ok(Self {
            child: Some(child),
            rdp_file,
            handoff,
            state: if handoff {
                RunnerState::HandoffPending
            } else {
                RunnerState::ProcessRunning
            },
        })
    }

    pub fn state(&self) -> RunnerState {
        self.state
    }

    fn finish(&mut self, state: RunnerState) {
        self.child = None;
        self.state = state;
        let file = self.rdp_file.take();
        if self.handoff
            && let Some(file) = file
        {
            // LaunchServices can consume the .rdp asynchronously. Retain only
            // this secret-free config for a bounded grace period after handoff.
            let _ = std::thread::Builder::new()
                .name("nexaterm-rdp-cleanup".into())
                .spawn(move || {
                    std::thread::sleep(HANDOFF_FILE_GRACE);
                    drop(file);
                });
        }
    }

    fn finished_state(&self, status: ExitStatus) -> RunnerState {
        if self.handoff {
            if status.success() {
                RunnerState::HandoffSubmitted
            } else {
                RunnerState::HandoffFailed {
                    code: status.code(),
                }
            }
        } else {
            RunnerState::ProcessExited {
                code: status.code(),
                success: status.success(),
            }
        }
    }

    pub fn poll(&mut self) -> Result<RunnerState, LaunchError> {
        if let Some(child) = &mut self.child
            && let Some(status) = child
                .try_wait()
                .map_err(|_| LaunchError::ProcessStatusFailed)?
        {
            self.finish(self.finished_state(status));
        }
        Ok(self.state)
    }

    /// Cancel the specific owned launcher. Must run off the UI thread: waiting
    /// for child exit is an OS operation. For macOS this never kills the app.
    pub fn cancel(&mut self) -> Result<RunnerState, LaunchError> {
        self.poll()?;
        if let Some(child) = &mut self.child {
            if child.kill().is_err() {
                // It may have exited between poll and kill. Keep ownership and
                // report errors unless the exit can be observed and reaped.
                if let Some(status) = child
                    .try_wait()
                    .map_err(|_| LaunchError::ProcessStatusFailed)?
                {
                    self.finish(self.finished_state(status));
                    return Ok(self.state);
                }
                return Err(LaunchError::ProcessCloseFailed);
            }
            child.wait().map_err(|_| LaunchError::ProcessCloseFailed)?;
            self.finish(if self.handoff {
                RunnerState::HandoffUnknown
            } else {
                RunnerState::ProcessCancelled
            });
        }
        Ok(self.state)
    }
}

impl Drop for RunnerProcess {
    fn drop(&mut self) {
        let _ = self.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn endpoint_is_not_a_url_argument_or_rdp_line_injection() {
        for invalid in [
            "",
            "-listen",
            "/v:evil",
            "example.org\r\nredirectclipboard:i:1",
            "a b",
            "user@host",
            "host:3389",
            "ssh://host",
            "host/path",
            "host\\path",
            "host%2e",
            "a..b",
            "foo-",
            "127.1",
            "010.0.0.1",
            "[host]",
            "fe80::1%5",
            "中文",
        ] {
            assert!(
                matches!(Endpoint::new(invalid, 3389), Err(LaunchError::InvalidHost)),
                "{invalid:?}"
            );
        }
        assert!(matches!(
            Endpoint::new("localhost", 0),
            Err(LaunchError::InvalidPort)
        ));
        assert_eq!(
            Endpoint::new("LOCALHOST", 65535).unwrap().address(),
            "localhost:65535"
        );
        assert_eq!(
            Endpoint::new("127.0.0.1", 3389).unwrap().address(),
            "127.0.0.1:3389"
        );
        assert_eq!(
            Endpoint::new("[2001:db8::1]", 3389).unwrap().address(),
            "[2001:db8::1]:3389"
        );
        assert!(
            Endpoint::new("2001:db8::1", 5900)
                .unwrap()
                .vnc_address()
                .is_err()
        );
    }

    #[test]
    fn fixed_plan_does_not_interpolate_credentials_or_raw_options() {
        let endpoint = Endpoint::new("example.invalid", 5590).unwrap();
        let path = Path::new("path with spaces.rdp");
        let app = Path::new("/Applications/Windows App.app");
        let args = |kind| runner_arguments(kind, &endpoint, Some(path), Some(app)).unwrap();
        assert_eq!(
            args(RunnerKind::WindowsMstsc),
            [OsString::from(path), "/prompt".into(), "/public".into()]
        );
        assert_eq!(
            args(RunnerKind::MacWindowsApp),
            [OsString::from("-a"), app.into(), path.into()]
        );
        for kind in [RunnerKind::LinuxFreeRdpX11, RunnerKind::LinuxFreeRdpWayland] {
            assert_eq!(
                args(kind),
                [
                    OsString::from("/v:example.invalid:5590"),
                    "/sec:nla".into(),
                    "/cert:deny".into(),
                    "-clipboard".into(),
                    "-drives".into(),
                    "/audio-mode:2".into()
                ]
            );
        }
        let vnc = args(RunnerKind::TigerVnc);
        assert_eq!(
            vnc,
            [
                OsString::from("-SecurityTypes=X509Vnc,X509Plain"),
                "-Shared=1".into(),
                "-AcceptClipboard=0".into(),
                "-SendClipboard=0".into(),
                "-SendPrimary=0".into(),
                "-SetPrimary=0".into(),
                "-ReconnectOnError=0".into(),
                "example.invalid::5590".into()
            ]
        );
        let contents = rdp_contents(&endpoint);
        assert!(contents.starts_with("full address:s:example.invalid:5590\r\n"));
        assert!(contents.contains("authentication level:i:1\r\n"));
        assert!(contents.contains("enablecredsspsupport:i:1\r\n"));
        assert!(contents.contains("redirectclipboard:i:0\r\n"));
        assert!(contents.contains("redirectdrives:i:0\r\n"));
        assert!(!contents.contains("username") && !contents.contains("password"));
    }

    #[test]
    fn probe_is_platform_guarded_and_never_starts_missing_runner() {
        // Use synthetic private candidate, not a real environment probe.
        let dir = tempfile::tempdir().unwrap();
        let kind = if cfg!(windows) {
            RunnerKind::WindowsMstsc
        } else if cfg!(target_os = "linux") {
            RunnerKind::LinuxFreeRdpX11
        } else {
            RunnerKind::MacWindowsApp
        };
        let runner = RunnerProbe {
            candidate: Candidate {
                kind,
                executable: dir.path().join("missing"),
                app: None,
            },
            present: None,
        };
        let expected = if kind.supported_here() {
            LaunchError::RunnerUnavailable
        } else {
            LaunchError::UnsupportedPlatform
        };
        assert!(
            matches!(prepare_launch(&runner, "example.invalid", 3389, None), Err(e) if e == expected)
        );
        let unsupported = if cfg!(windows) {
            RunnerKind::LinuxFreeRdpX11
        } else {
            RunnerKind::WindowsMstsc
        };
        let runner = RunnerProbe {
            candidate: Candidate {
                kind: unsupported,
                executable: dir.path().join("missing"),
                app: None,
            },
            present: None,
        };
        assert!(matches!(
            prepare_launch(&runner, "example.invalid", 3389, None),
            Err(LaunchError::UnsupportedPlatform)
        ));
        if RunnerKind::TigerVnc.supported_here() {
            let runner = RunnerProbe {
                candidate: Candidate {
                    kind: RunnerKind::TigerVnc,
                    executable: dir.path().join("missing"),
                    app: None,
                },
                present: None,
            };
            assert!(matches!(
                prepare_launch(&runner, "example.invalid", 5900, None),
                Err(LaunchError::UnsupportedTigerVncVersion)
            ));
        }
    }

    #[test]
    fn private_rdp_file_removes_only_original_unchanged_file() {
        let endpoint = Endpoint::new("example.invalid", 3389).unwrap();
        let file = TempRdp::create(&endpoint).unwrap();
        let path = file.path.clone();
        let dir = file.dir.clone();
        assert_eq!(fs::read_to_string(&path).unwrap(), rdp_contents(&endpoint));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o077, 0);
        }
        drop(file);
        assert!(!path.exists() && !dir.exists());
        let file = TempRdp::create(&endpoint).unwrap();
        let path = file.path.clone();
        let dir = file.dir.clone();
        let original = dir.join("original.rdp");
        fs::rename(&path, &original).unwrap();
        fs::write(&path, rdp_contents(&endpoint)).unwrap(); // same bytes, different identity
        drop(file);
        assert!(path.exists() && original.exists());
        fs::remove_file(path).unwrap();
        fs::remove_file(original).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    // All actual child tests invoke the current test executable, never an RDP,
    // VNC, SSH, shell, script interpreter or external system client. The fixture
    // is intentionally inert in its regular test-harness run.
    #[test]
    fn benign_fixture_child() {
        match std::env::var("NEXATERM_EXTERNAL_FIXTURE_MODE").as_deref() {
            Ok("success") => std::process::exit(0),
            Ok("failure") => std::process::exit(7),
            Ok("hold") => {
                std::thread::sleep(Duration::from_secs(15));
                std::process::exit(0);
            }
            Ok("capture") => {
                let path = std::env::var_os("NEXATERM_EXTERNAL_FIXTURE_PATH").unwrap();
                let args = std::env::args_os().collect::<Vec<_>>();
                let args = args.iter().map(|a| a.to_string_lossy()).collect::<Vec<_>>();
                fs::write(path, args.join("\n")).unwrap();
                std::process::exit(0);
            }
            _ => {}
        }
    }

    fn fixture(mode: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "external_desktop::tests::benign_fixture_child",
                "--nocapture",
            ])
            .env("NEXATERM_EXTERNAL_FIXTURE_MODE", mode)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    fn wait_for_exit(process: &mut RunnerProcess) -> RunnerState {
        let limit = Instant::now() + Duration::from_secs(10);
        loop {
            let state = process.poll().unwrap();
            if !matches!(
                state,
                RunnerState::ProcessRunning | RunnerState::HandoffPending
            ) {
                return state;
            }
            assert!(Instant::now() < limit, "benign fixture did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn child_exit_code_and_handoff_are_not_remote_connectivity() {
        let mut direct = RunnerProcess::spawn(fixture("failure"), false, None).unwrap();
        assert_eq!(
            wait_for_exit(&mut direct),
            RunnerState::ProcessExited {
                code: Some(7),
                success: false
            }
        );
        assert_eq!(direct.cancel().unwrap(), direct.state());
        let mut open = RunnerProcess::spawn(fixture("success"), true, None).unwrap();
        assert_eq!(wait_for_exit(&mut open), RunnerState::HandoffSubmitted);
        assert_eq!(open.cancel().unwrap(), RunnerState::HandoffSubmitted);
        let mut failed = RunnerProcess::spawn(fixture("failure"), true, None).unwrap();
        assert_eq!(
            wait_for_exit(&mut failed),
            RunnerState::HandoffFailed { code: Some(7) }
        );
    }

    #[test]
    fn cancel_reaps_only_one_owned_child_and_cleans_its_file() {
        let file = TempRdp::create(&Endpoint::new("example.invalid", 3389).unwrap()).unwrap();
        let path = file.path.clone();
        let mut first = RunnerProcess::spawn(fixture("hold"), false, Some(file)).unwrap();
        let mut other = RunnerProcess::spawn(fixture("hold"), false, None).unwrap();
        assert_eq!(first.cancel().unwrap(), RunnerState::ProcessCancelled);
        assert!(!path.exists());
        assert_eq!(first.cancel().unwrap(), RunnerState::ProcessCancelled);
        assert_eq!(other.poll().unwrap(), RunnerState::ProcessRunning);
        assert_eq!(other.cancel().unwrap(), RunnerState::ProcessCancelled);
        let mut handoff = RunnerProcess::spawn(fixture("hold"), true, None).unwrap();
        assert_eq!(handoff.cancel().unwrap(), RunnerState::HandoffUnknown);
    }

    #[test]
    fn spawn_failure_cleans_own_config_without_retry() {
        let file = TempRdp::create(&Endpoint::new("example.invalid", 3389).unwrap()).unwrap();
        let path = file.path.clone();
        let missing = file.dir.join("missing-executable");
        assert!(matches!(
            RunnerProcess::spawn(Command::new(missing), false, Some(file)),
            Err(LaunchError::SpawnFailed)
        ));
        assert!(!path.exists());
    }

    #[test]
    fn actual_argv_capture_preserves_one_path_with_spaces() {
        // The harness accepts `--exact <test-name>` as two arguments. Capture
        // the received values to prove Windows/Unix std::process argument
        // boundaries (including a space-bearing argv value) without executing
        // any third-party viewer. Use --skip with a space-bearing test filter.
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("argv output.txt");
        let mut command = fixture("capture");
        command.args(["--skip", "path with spaces.rdp"]);
        command.env("NEXATERM_EXTERNAL_FIXTURE_PATH", &record);
        let mut process = RunnerProcess::spawn(command, false, None).unwrap();
        assert_eq!(
            wait_for_exit(&mut process),
            RunnerState::ProcessExited {
                code: Some(0),
                success: true
            }
        );
        let captured = fs::read_to_string(record).unwrap();
        assert!(captured.lines().any(|arg| arg == "path with spaces.rdp"));
        assert!(!captured.lines().any(|arg| arg == "path"));
    }
}
