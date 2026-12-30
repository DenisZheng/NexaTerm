//! Linux-only, explicitly reviewed local Xauthority and Unix display connector.
//! No default authority, DISPLAY/environment fallback, xauth subprocess or TCP.
use super::{Cookie, LocalDisplay, LocalPeer, Revocation};
use crate::{AttemptInputs, Fingerprint, ReviewedX11Attempt, Target, TargetAuth};
use rustix::{
    fs::{self, Mode, OFlags, ResolveFlags},
    io::Errno,
};
use std::{
    fs::File,
    os::unix::fs::{FileExt, FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};
use tokio::{net::UnixStream, sync::Semaphore};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

const FAMILY_LOCAL: u16 = 256;
const MIT_PROTOCOL: &[u8] = b"MIT-MAGIC-COOKIE-1";
const AUTHORITY_LIMIT: u64 = 64 * 1024;
const MAX_GLOBAL_BLOCKING: usize = 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LinuxReviewError {
    InvalidTarget,
    InvalidAuthorityPath,
    KernelUnsupported,
    AuthorityUnavailable,
    AuthorityPermissions,
    AuthorityChanged,
    InvalidHostname,
    SocketUnavailable,
    SocketPermissions,
    SocketChanged,
    InvalidAuthority,
    MissingCookie,
    AmbiguousCookie,
    InvalidCookie,
    PeerMismatch,
    Busy,
    Revoked,
    PrepareFailed,
}
impl std::fmt::Display for LinuxReviewError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for LinuxReviewError {}

type Result<T> = std::result::Result<T, LinuxReviewError>;

fn reviewed_path(path: &Path) -> bool {
    path.is_absolute()
        && path.to_str().is_some_and(|s| {
            !s.chars().any(char::is_control)
                && s.strip_prefix('/').is_some_and(|tail| {
                    !tail.is_empty()
                        && tail
                            .split('/')
                            .all(|p| !p.is_empty() && p != "." && p != "..")
                })
        })
}
fn open_exact(path: &Path, oflags: OFlags, error: LinuxReviewError) -> Result<File> {
    // Linux >=5.6 openat2 denies symlinks/magic link resolution along *every*
    // component. No fallback to path.stat then unsafe following open.
    fs::openat2(
        fs::CWD,
        path,
        oflags | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
    )
    .map(File::from)
    .map_err(|e| {
        if matches!(e, Errno::NOSYS | Errno::INVAL | Errno::PERM) {
            LinuxReviewError::KernelUnsupported
        } else {
            error
        }
    })
}
fn effective_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}
fn local_hostname() -> Result<Vec<u8>> {
    let node = rustix::system::uname();
    let raw = node.nodename().to_bytes();
    if raw.is_empty() || raw.len() > 255 || raw.iter().any(|b| b.is_ascii_control()) {
        return Err(LinuxReviewError::InvalidHostname);
    }
    Ok(raw.to_vec())
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct Identity {
    device: u64,
    inode: u64,
    uid: u32,
    gid: u32,
    mode: u32,
    links: u64,
}
impl Identity {
    fn from(m: &std::fs::Metadata) -> Self {
        Self {
            device: m.dev(),
            inode: m.ino(),
            uid: m.uid(),
            gid: m.gid(),
            mode: m.mode(),
            links: m.nlink(),
        }
    }
}
#[derive(Clone, Copy, Eq, PartialEq)]
struct AuthorityStamp {
    identity: Identity,
    size: u64,
    mtime: i64,
    mtime_ns: i64,
    ctime: i64,
    ctime_ns: i64,
}
impl AuthorityStamp {
    fn checked(metadata: &std::fs::Metadata, uid: u32) -> Result<Self> {
        if !metadata.is_file()
            || metadata.uid() != uid
            || metadata.mode() & 0o077 != 0
            || metadata.nlink() != 1
        {
            return Err(LinuxReviewError::AuthorityPermissions);
        }
        if metadata.len() == 0 || metadata.len() > AUTHORITY_LIMIT {
            return Err(LinuxReviewError::InvalidAuthority);
        }
        Ok(Self {
            identity: Identity::from(metadata),
            size: metadata.len(),
            mtime: metadata.mtime(),
            mtime_ns: metadata.mtime_nsec(),
            ctime: metadata.ctime(),
            ctime_ns: metadata.ctime_nsec(),
        })
    }
}
struct AuthorityReview {
    path: PathBuf,
    stamp: AuthorityStamp,
    _pinned_path: File,
    uid: u32,
    hostname: Vec<u8>,
    display: LocalDisplay,
}
impl AuthorityReview {
    fn inspect(path: PathBuf, uid: u32, hostname: Vec<u8>, display: LocalDisplay) -> Result<Self> {
        if !reviewed_path(&path) {
            return Err(LinuxReviewError::InvalidAuthorityPath);
        }
        // O_PATH metadata-only: no open/read of cookie contents, or FIFO/device
        // I/O. Hold original descriptor against inode reuse after replacement.
        let file = open_exact(&path, OFlags::PATH, LinuxReviewError::AuthorityUnavailable)?;
        let stamp = AuthorityStamp::checked(
            &file
                .metadata()
                .map_err(|_| LinuxReviewError::AuthorityUnavailable)?,
            uid,
        )?;
        Ok(Self {
            path,
            stamp,
            _pinned_path: file,
            uid,
            hostname,
            display,
        })
    }
    fn same_file(&self, file: &File) -> Result<()> {
        let stamp = AuthorityStamp::checked(
            &file
                .metadata()
                .map_err(|_| LinuxReviewError::AuthorityChanged)?,
            self.uid,
        )
        .map_err(|_| LinuxReviewError::AuthorityChanged)?;
        if stamp != self.stamp {
            Err(LinuxReviewError::AuthorityChanged)
        } else {
            Ok(())
        }
    }
    fn verify(&self) -> Result<()> {
        self.same_file(&self._pinned_path)?;
        let current = open_exact(&self.path, OFlags::PATH, LinuxReviewError::AuthorityChanged)?;
        self.same_file(&current)
    }
    fn cookie(&self, gate: &ReadGate) -> Result<Cookie> {
        gate.check()?;
        self.verify()?;
        gate.check()?;
        // Refuse special files even if changed between metadata review and
        // read: O_NONBLOCK + full nofollow traversal; fstat before reading.
        let file = open_exact(
            &self.path,
            OFlags::RDONLY | OFlags::NONBLOCK,
            LinuxReviewError::AuthorityChanged,
        )?;
        self.same_file(&file)?;
        let cookie = scoped_cookie(&file, self.stamp.size, &self.hostname, self.display, gate)?;
        gate.check()?;
        self.same_file(&file)?;
        self.verify()?;
        gate.check()?;
        Ok(cookie)
    }
}

// Reviewed directory identity omits mtime/nlink: other legitimate X displays
// may be created concurrently, while the actual reviewed path/socket is pinned.
#[derive(Clone, Copy, Eq, PartialEq)]
struct DirIdentity {
    device: u64,
    inode: u64,
    uid: u32,
    mode: u32,
}
impl DirIdentity {
    fn checked(metadata: &std::fs::Metadata) -> Result<Self> {
        if !metadata.is_dir()
            || metadata.uid() != 0
            || metadata.mode() & 0o022 != 0 && metadata.mode() & 0o1000 == 0
        {
            return Err(LinuxReviewError::SocketPermissions);
        }
        Ok(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            uid: metadata.uid(),
            mode: metadata.mode(),
        })
    }
}
struct DirectoryPin {
    path: PathBuf,
    identity: DirIdentity,
    _file: File,
}
impl DirectoryPin {
    fn inspect(path: &Path) -> Result<Self> {
        let file = open_exact(
            path,
            OFlags::PATH | OFlags::DIRECTORY,
            LinuxReviewError::SocketUnavailable,
        )?;
        let identity = DirIdentity::checked(
            &file
                .metadata()
                .map_err(|_| LinuxReviewError::SocketUnavailable)?,
        )?;
        Ok(Self {
            path: path.to_owned(),
            identity,
            _file: file,
        })
    }
    fn verify(&self) -> Result<()> {
        let current = open_exact(
            &self.path,
            OFlags::PATH | OFlags::DIRECTORY,
            LinuxReviewError::SocketChanged,
        )?;
        let identity = DirIdentity::checked(
            &current
                .metadata()
                .map_err(|_| LinuxReviewError::SocketChanged)?,
        )
        .map_err(|_| LinuxReviewError::SocketChanged)?;
        if identity == self.identity {
            Ok(())
        } else {
            Err(LinuxReviewError::SocketChanged)
        }
    }
}
#[derive(Clone, Copy, Eq, PartialEq)]
struct SocketIdentity {
    identity: Identity,
    ctime: i64,
    ctime_ns: i64,
}
impl SocketIdentity {
    fn checked(metadata: &std::fs::Metadata, uid: u32) -> Result<Self> {
        if !metadata.file_type().is_socket()
            || metadata.uid() != uid && metadata.uid() != 0
            || metadata.nlink() != 1
        {
            return Err(LinuxReviewError::SocketPermissions);
        }
        Ok(Self {
            identity: Identity::from(metadata),
            ctime: metadata.ctime(),
            ctime_ns: metadata.ctime_nsec(),
        })
    }
    fn check_peer(self, peer_uid: u32) -> Result<()> {
        if self.identity.uid == peer_uid {
            Ok(())
        } else {
            Err(LinuxReviewError::PeerMismatch)
        }
    }
}
struct SocketReview {
    path: PathBuf,
    dir: DirectoryPin,
    tmp: DirectoryPin,
    stamp: SocketIdentity,
    _file: File,
    uid: u32,
}
impl SocketReview {
    fn inspect(display: LocalDisplay, uid: u32) -> Result<Self> {
        let tmp = DirectoryPin::inspect(Path::new("/tmp"))?;
        let dir = DirectoryPin::inspect(Path::new("/tmp/.X11-unix"))?;
        let path = display.socket_path();
        let file = open_exact(&path, OFlags::PATH, LinuxReviewError::SocketUnavailable)?;
        let stamp = SocketIdentity::checked(
            &file
                .metadata()
                .map_err(|_| LinuxReviewError::SocketUnavailable)?,
            uid,
        )?;
        let review = Self {
            path,
            dir,
            tmp,
            stamp,
            _file: file,
            uid,
        };
        review.verify()?;
        Ok(review)
    }
    fn verify(&self) -> Result<()> {
        self.tmp.verify()?;
        self.dir.verify()?;
        let current = open_exact(&self.path, OFlags::PATH, LinuxReviewError::SocketChanged)?;
        let stamp = SocketIdentity::checked(
            &current
                .metadata()
                .map_err(|_| LinuxReviewError::SocketChanged)?,
            self.uid,
        )
        .map_err(|_| LinuxReviewError::SocketChanged)?;
        if stamp != self.stamp {
            return Err(LinuxReviewError::SocketChanged);
        }
        Ok(())
    }
}

struct ReadGate {
    owner: Option<Revocation>,
    attempt: CancellationToken,
}
impl ReadGate {
    fn check(&self) -> Result<()> {
        if self.attempt.is_cancelled() || self.owner.as_ref().is_some_and(Revocation::is_revoked) {
            Err(LinuxReviewError::Revoked)
        } else {
            Ok(())
        }
    }
}
trait ReadAt {
    fn read_at(&self, buffer: &mut [u8], offset: u64) -> std::io::Result<usize>;
}
impl ReadAt for File {
    fn read_at(&self, buffer: &mut [u8], offset: u64) -> std::io::Result<usize> {
        FileExt::read_at(self, buffer, offset)
    }
}
fn exact_at(
    reader: &impl ReadAt,
    mut bytes: &mut [u8],
    mut offset: u64,
    gate: &ReadGate,
) -> Result<()> {
    while !bytes.is_empty() {
        gate.check()?;
        match reader.read_at(bytes, offset) {
            Ok(0) => return Err(LinuxReviewError::InvalidAuthority),
            Ok(n) if n <= bytes.len() => {
                offset = offset
                    .checked_add(n as u64)
                    .ok_or(LinuxReviewError::InvalidAuthority)?;
                bytes = &mut bytes[n..];
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            _ => return Err(LinuxReviewError::InvalidAuthority),
        }
    }
    gate.check()
}
#[derive(Clone, Copy)]
struct Field {
    offset: u64,
    len: u16,
}
fn number(reader: &impl ReadAt, total: u64, offset: &mut u64, gate: &ReadGate) -> Result<u16> {
    if offset.checked_add(2).is_none_or(|end| end > total) {
        return Err(LinuxReviewError::InvalidAuthority);
    }
    let mut bytes = [0u8; 2];
    exact_at(reader, &mut bytes, *offset, gate)?;
    *offset += 2;
    Ok(u16::from_be_bytes(bytes))
}
fn field(reader: &impl ReadAt, total: u64, offset: &mut u64, gate: &ReadGate) -> Result<Field> {
    let len = number(reader, total, offset, gate)?;
    let value = Field {
        offset: *offset,
        len,
    };
    *offset = offset
        .checked_add(u64::from(len))
        .filter(|end| *end <= total)
        .ok_or(LinuxReviewError::InvalidAuthority)?;
    Ok(value)
}
fn field_eq(reader: &impl ReadAt, value: Field, expected: &[u8], gate: &ReadGate) -> Result<bool> {
    if usize::from(value.len) != expected.len() {
        return Ok(false);
    }
    let mut buffer = Zeroizing::new([0u8; 256]);
    let bytes = buffer
        .get_mut(..expected.len())
        .ok_or(LinuxReviewError::InvalidAuthority)?;
    exact_at(reader, bytes, value.offset, gate)?;
    Ok(bytes == expected)
}
/// The Xau binary record is a BE u16 family followed by four BE u16
/// length-prefixed fields: address, number, name, data (AuRead.c). This parser
/// walks offsets and only reads necessary matching metadata; no unrelated
/// credential bytes are fetched. Reject truncated tail and ambiguous matches
/// BEFORE reading the single 16-byte auth data field.
fn scoped_cookie(
    reader: &impl ReadAt,
    total: u64,
    hostname: &[u8],
    display: LocalDisplay,
    gate: &ReadGate,
) -> Result<Cookie> {
    if total == 0 || total > AUTHORITY_LIMIT || hostname.is_empty() || hostname.len() > 255 {
        return Err(LinuxReviewError::InvalidAuthority);
    }
    let number_text = display.display().to_string();
    let mut offset = 0u64;
    let mut found = None;
    while offset < total {
        let family = number(reader, total, &mut offset, gate)?;
        let address = field(reader, total, &mut offset, gate)?;
        let number = field(reader, total, &mut offset, gate)?;
        let name = field(reader, total, &mut offset, gate)?;
        let data = field(reader, total, &mut offset, gate)?;
        if family == FAMILY_LOCAL
            && field_eq(reader, address, hostname, gate)?
            && field_eq(reader, number, number_text.as_bytes(), gate)?
            && field_eq(reader, name, MIT_PROTOCOL, gate)?
        {
            if data.len != 16 {
                return Err(LinuxReviewError::InvalidCookie);
            }
            if found.replace(data).is_some() {
                return Err(LinuxReviewError::AmbiguousCookie);
            }
        }
    }
    let data = found.ok_or(LinuxReviewError::MissingCookie)?;
    let mut secret = Zeroizing::new([0u8; 16]);
    exact_at(reader, secret.as_mut(), data.offset, gate)?;
    if secret.iter().all(|&b| b == 0) {
        return Err(LinuxReviewError::InvalidCookie);
    }
    Ok(Cookie::from_bytes(secret))
}

/// Explicit local metadata review, before any credential read, socket connect
/// or SSH request. The underlying Target is consumed, not supplied again at
/// confirmation. Callers should run metadata inspection off their UI thread.
pub struct LinuxReview {
    target: Target,
    local: ApprovedLocal,
}
impl LinuxReview {
    pub fn inspect(target: Target, display: LocalDisplay, authority: PathBuf) -> Result<Self> {
        if target.proxy.is_some()
            || !crate::profiles::valid_address(&target.address)
            || target.user.is_empty()
            || target.user.chars().any(char::is_control)
        {
            return Err(LinuxReviewError::InvalidTarget);
        }
        let uid = effective_uid();
        let hostname = local_hostname()?;
        let authority = AuthorityReview::inspect(authority, uid, hostname, display)?;
        let socket = SocketReview::inspect(display, uid)?;
        Ok(Self {
            target,
            local: ApprovedLocal {
                authority: Arc::new(authority),
                socket: Arc::new(socket),
            },
        })
    }
    pub fn target_address(&self) -> &str {
        &self.target.address
    }
    pub fn target_user(&self) -> &str {
        &self.target.user
    }
    pub fn target_fingerprint(&self) -> Fingerprint {
        self.target.host_key
    }
    pub fn target_auth(&self) -> &TargetAuth {
        &self.target.auth
    }
    pub fn display(&self) -> LocalDisplay {
        self.local.authority.display
    }
    pub fn authority_path(&self) -> &Path {
        &self.local.authority.path
    }
    pub fn local_hostname(&self) -> &[u8] {
        &self.local.authority.hostname
    }
    pub fn socket_path(&self) -> &Path {
        &self.local.socket.path
    }
    pub fn socket_uid(&self) -> u32 {
        self.local.socket.stamp.identity.uid
    }
    /// Call only after displaying the exact host pin/target, authority and
    /// display risk to user and receiving fresh approval. Metadata is checked
    /// again, no real cookie read here. Input secrets stay in existing SSH
    /// attempt types and only authenticate the pinned remote host.
    pub fn confirm(self, inputs: AttemptInputs) -> Result<ReviewedX11Attempt> {
        if inputs.proxy.is_some() {
            return Err(LinuxReviewError::InvalidTarget);
        }
        self.local.verify()?;
        let Self { target, local } = self;
        ReviewedX11Attempt::from_linux_review(target, inputs, local)
    }
}

pub(crate) struct ApprovedLocal {
    authority: Arc<AuthorityReview>,
    socket: Arc<SocketReview>,
}
impl ApprovedLocal {
    pub(crate) fn display(&self) -> LocalDisplay {
        self.authority.display
    }
    fn verify(&self) -> Result<()> {
        self.authority.verify()?;
        self.socket.verify()?;
        if self.authority.hostname != local_hostname()? || self.authority.uid != effective_uid() {
            return Err(LinuxReviewError::AuthorityChanged);
        }
        Ok(())
    }
}

fn global_slots() -> Arc<Semaphore> {
    static SLOTS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    SLOTS
        .get_or_init(|| Arc::new(Semaphore::new(MAX_GLOBAL_BLOCKING)))
        .clone()
}
/// Fixed upper bound on actual blocking filesystem tasks, INCLUDING any
/// already-admitted kernel syscall which outlives a dropped future. Permit is
/// moved inside closure and not released until the OS task actually exits.
async fn bounded_blocking<T: Send + 'static>(
    owner_slots: Arc<Semaphore>,
    global_slots: Arc<Semaphore>,
    gate: ReadGate,
    task: impl FnOnce(&ReadGate) -> Result<T> + Send + 'static,
) -> Result<T> {
    gate.check()?;
    let owner = owner_slots
        .try_acquire_owned()
        .map_err(|_| LinuxReviewError::Busy)?;
    let global = global_slots
        .try_acquire_owned()
        .map_err(|_| LinuxReviewError::Busy)?;
    tokio::task::spawn_blocking(move || {
        let (_owner, _global) = (owner, global);
        gate.check()?;
        let result = task(&gate)?;
        gate.check()?;
        Ok(result)
    })
    .await
    .map_err(|_| LinuxReviewError::AuthorityUnavailable)?
}

pub(crate) struct LinuxProvider {
    local: Arc<ApprovedLocal>,
    revocation: Revocation,
    slots: Arc<Semaphore>,
}
impl LinuxProvider {
    pub(crate) fn new(local: ApprovedLocal, revocation: Revocation) -> Self {
        Self {
            local: Arc::new(local),
            revocation,
            slots: Arc::new(Semaphore::new(1)),
        }
    }
    pub(crate) fn acquire(
        &self,
        display: LocalDisplay,
    ) -> impl std::future::Future<Output = Result<LocalPeer<UnixStream>>> + Send + 'static + use<>
    {
        let local = self.local.clone();
        let slots = self.slots.clone();
        let revoke = self.revocation.clone();
        async move {
            if display != local.display() {
                return Err(LinuxReviewError::SocketChanged);
            }
            let read_review = local.clone();
            let connect_review = local.clone();
            let verify_review = local;
            acquire_checked(
                display,
                revoke,
                slots,
                global_slots(),
                move |g| {
                    read_review.verify()?;
                    g.check()?;
                    let cookie = read_review.authority.cookie(g)?;
                    read_review.socket.verify()?;
                    Ok(cookie)
                },
                move || async move {
                    // Fixed reviewed Unix path, never TCP/DNS/custom fallback.
                    let stream = UnixStream::connect(&connect_review.socket.path)
                        .await
                        .map_err(|_| LinuxReviewError::SocketUnavailable)?;
                    connect_review.socket.stamp.check_peer(
                        stream
                            .peer_cred()
                            .map_err(|_| LinuxReviewError::PeerMismatch)?
                            .uid(),
                    )?;
                    Ok(stream)
                },
                move |g| {
                    g.check()?;
                    verify_review.verify()
                },
            )
            .await
        }
    }
}

// Private orchestration seam. Tests supply only synthetic files/socketpairs;
// production's adapter above has a single fixed Unix path and pinned peer.
async fn acquire_checked<C, F>(
    display: LocalDisplay,
    revoke: Revocation,
    slots: Arc<Semaphore>,
    global: Arc<Semaphore>,
    read: impl FnOnce(&ReadGate) -> Result<Cookie> + Send + 'static,
    connect: C,
    verify: impl FnOnce(&ReadGate) -> Result<()> + Send + 'static,
) -> Result<LocalPeer<UnixStream>>
where
    C: FnOnce() -> F,
    F: std::future::Future<Output = Result<UnixStream>>,
{
    let cancel = CancellationToken::new();
    let _drop = cancel.clone().drop_guard();
    let gate = || ReadGate {
        owner: Some(revoke.clone()),
        attempt: cancel.clone(),
    };
    gate().check()?;
    // Called by the ChannelLease only after constant-time fake-cookie auth.
    // Dropped future cancels the attempt; bounded already-admitted file I/O
    // can finish but cannot publish a result or cause a late socket connect.
    let cookie = bounded_blocking(slots.clone(), global.clone(), gate(), read).await?;
    gate().check()?;
    let stream = tokio::select! {
        biased;
        _ = revoke.cancelled() => return Err(LinuxReviewError::Revoked),
        result = async { connect().await } => result?,
    };
    gate().check()?;
    bounded_blocking(slots, global, gate(), verify).await?;
    gate().check()?;
    Ok(LocalPeer::new(display, stream, cookie))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::RefCell,
        fs::{self as stdfs, OpenOptions},
        io::Write,
        os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink},
        sync::atomic::{AtomicUsize, Ordering},
    };

    const HOST: &[u8] = b"synthetic-x11-host";
    const SECRET: [u8; 16] = [0x42; 16];
    fn display() -> LocalDisplay {
        LocalDisplay::parse(":41.0").unwrap()
    }
    fn gate() -> ReadGate {
        ReadGate {
            owner: None,
            attempt: CancellationToken::new(),
        }
    }
    fn record(
        dst: &mut Vec<u8>,
        family: u16,
        host: &[u8],
        number: &[u8],
        name: &[u8],
        secret: &[u8],
    ) -> std::ops::Range<usize> {
        dst.extend(family.to_be_bytes());
        for field in [host, number, name, secret] {
            dst.extend((field.len() as u16).to_be_bytes());
            dst.extend(field);
        }
        dst.len() - secret.len()..dst.len()
    }
    struct Tracked {
        bytes: Vec<u8>,
        reads: RefCell<Vec<std::ops::Range<usize>>>,
    }
    impl ReadAt for Tracked {
        fn read_at(&self, buffer: &mut [u8], offset: u64) -> std::io::Result<usize> {
            let i = offset as usize;
            let n = buffer.len().min(self.bytes.len().saturating_sub(i));
            buffer[..n].copy_from_slice(&self.bytes[i..i + n]);
            self.reads.borrow_mut().push(i..i + n);
            Ok(n)
        }
    }
    impl Tracked {
        fn new(bytes: Vec<u8>) -> Self {
            Self {
                bytes,
                reads: RefCell::new(Vec::new()),
            }
        }
        fn parse(&self) -> Result<Cookie> {
            scoped_cookie(self, self.bytes.len() as u64, HOST, display(), &gate())
        }
        fn touched(&self, target: std::ops::Range<usize>) -> bool {
            self.reads
                .borrow()
                .iter()
                .any(|r| r.start < target.end && target.start < r.end)
        }
    }

    #[test]
    fn only_unique_exact_family_local_cookie_data_read() {
        let mut bytes = vec![];
        let wildcard = record(&mut bytes, 65535, HOST, b"41", MIT_PROTOCOL, &[1; 16]);
        let wrong_host = record(
            &mut bytes,
            FAMILY_LOCAL,
            b"another-host",
            b"41",
            MIT_PROTOCOL,
            &[2; 16],
        );
        let wrong_display = record(
            &mut bytes,
            FAMILY_LOCAL,
            HOST,
            b"42",
            MIT_PROTOCOL,
            &[3; 16],
        );
        let wrong_protocol = record(&mut bytes, FAMILY_LOCAL, HOST, b"41", b"OTHER", &[4; 64]);
        let selected = record(&mut bytes, FAMILY_LOCAL, HOST, b"41", MIT_PROTOCOL, &SECRET);
        let fixture = Tracked::new(bytes);
        let cookie = fixture.parse().unwrap();
        assert!(cookie.matches(&SECRET));
        assert!(fixture.touched(selected));
        for unrelated in [wildcard, wrong_host, wrong_display, wrong_protocol] {
            assert!(!fixture.touched(unrelated));
        }
    }

    #[test]
    fn duplicate_truncation_wrong_length_and_zero_cookie_fail_closed() {
        let mut bytes = vec![];
        let first = record(&mut bytes, FAMILY_LOCAL, HOST, b"41", MIT_PROTOCOL, &SECRET);
        let second = record(&mut bytes, FAMILY_LOCAL, HOST, b"41", MIT_PROTOCOL, &SECRET);
        let fixture = Tracked::new(bytes);
        assert_eq!(
            fixture.parse().err(),
            Some(LinuxReviewError::AmbiguousCookie)
        );
        assert!(!fixture.touched(first));
        assert!(!fixture.touched(second));
        let mut bytes = vec![];
        let selected = record(&mut bytes, FAMILY_LOCAL, HOST, b"41", MIT_PROTOCOL, &SECRET);
        bytes.push(0);
        let fixture = Tracked::new(bytes);
        assert_eq!(
            fixture.parse().err(),
            Some(LinuxReviewError::InvalidAuthority)
        );
        assert!(!fixture.touched(selected));
        for (data, expected) in [
            (vec![0; 16], LinuxReviewError::InvalidCookie),
            (vec![1; 15], LinuxReviewError::InvalidCookie),
        ] {
            let mut bytes = vec![];
            record(&mut bytes, FAMILY_LOCAL, HOST, b"41", MIT_PROTOCOL, &data);
            assert_eq!(Tracked::new(bytes).parse().err(), Some(expected));
        }
        let mut bytes = vec![];
        let wildcard = record(&mut bytes, 65535, HOST, b"41", MIT_PROTOCOL, &SECRET);
        let fixture = Tracked::new(bytes);
        assert_eq!(fixture.parse().err(), Some(LinuxReviewError::MissingCookie));
        assert!(!fixture.touched(wildcard));
    }

    fn write_fixture(path: &Path) {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .unwrap();
        let mut bytes = vec![];
        record(&mut bytes, FAMILY_LOCAL, HOST, b"41", MIT_PROTOCOL, &SECRET);
        file.write_all(&bytes).unwrap();
    }
    fn inspect_fixture(path: &Path) -> Result<AuthorityReview> {
        AuthorityReview::inspect(path.to_owned(), effective_uid(), HOST.to_vec(), display())
    }

    #[test]
    fn pinned_synthetic_authority_permissions_and_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture-authority");
        write_fixture(&path);
        let review = inspect_fixture(&path).unwrap();
        assert!(review.cookie(&gate()).unwrap().matches(&SECRET));
        let alias = dir.path().join("alias");
        symlink(&path, &alias).unwrap();
        assert!(inspect_fixture(&alias).is_err());
        let parent_alias = dir.path().join("parent-alias");
        symlink(dir.path(), &parent_alias).unwrap();
        assert!(inspect_fixture(&parent_alias.join("fixture-authority")).is_err());
        let hard = dir.path().join("hard");
        stdfs::hard_link(&path, &hard).unwrap();
        assert_eq!(
            inspect_fixture(&path).err(),
            Some(LinuxReviewError::AuthorityPermissions)
        );
        stdfs::remove_file(&hard).unwrap();
        stdfs::set_permissions(&path, stdfs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            inspect_fixture(&path).err(),
            Some(LinuxReviewError::AuthorityPermissions)
        );
        stdfs::set_permissions(&path, stdfs::Permissions::from_mode(0o600)).unwrap();
        let fresh = inspect_fixture(&path).unwrap();
        stdfs::rename(&path, dir.path().join("prior")).unwrap();
        write_fixture(&path);
        assert_eq!(
            fresh.cookie(&gate()).err(),
            Some(LinuxReviewError::AuthorityChanged)
        );
        let fresh = inspect_fixture(&path).unwrap();
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(&[0]).unwrap();
        assert_eq!(
            fresh.cookie(&gate()).err(),
            Some(LinuxReviewError::AuthorityChanged)
        );
        assert!(inspect_fixture(dir.path()).is_err());
    }

    fn revoke() -> Revocation {
        Revocation(CancellationToken::new())
    }

    #[tokio::test]
    async fn cancellation_retains_actual_blocking_slots_and_never_connects_late() {
        let cancel = revoke();
        let slots = Arc::new(Semaphore::new(1));
        let global = Arc::new(Semaphore::new(2));
        let calls = Arc::new(AtomicUsize::new(0));
        let connect_calls = calls.clone();
        let (entered_send, entered_recv) = tokio::sync::oneshot::channel();
        let (release_send, release_recv) = std::sync::mpsc::channel();
        let future = acquire_checked(
            display(),
            cancel.clone(),
            slots.clone(),
            global.clone(),
            move |g| {
                entered_send.send(()).unwrap();
                release_recv
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .unwrap();
                g.check()?;
                Ok(Cookie::from_bytes(Zeroizing::new(SECRET)))
            },
            move || async move {
                connect_calls.fetch_add(1, Ordering::SeqCst);
                Err(LinuxReviewError::SocketUnavailable)
            },
            |_| Ok(()),
        );
        let task = tokio::spawn(future);
        entered_recv.await.unwrap();
        let owner_permits = slots.available_permits();
        let global_permits = global.available_permits();
        cancel.revoke();
        task.abort();
        assert!(task.await.err().unwrap().is_cancelled());
        assert_eq!(slots.available_permits(), owner_permits);
        assert_eq!(global.available_permits(), global_permits);
        release_send.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while slots.available_permits() != 1 || global.available_permits() != 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn synthetic_socketpair_only_after_scoped_cookie_and_postconnect_verify() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture-authority");
        write_fixture(&path);
        let review = Arc::new(inspect_fixture(&path).unwrap());
        let read = review.clone();
        let (local, peer) = UnixStream::pair().unwrap();
        let uid = peer.peer_cred().unwrap().uid();
        assert_eq!(uid, effective_uid());
        let verify = review.clone();
        let out = acquire_checked(
            display(),
            revoke(),
            Arc::new(Semaphore::new(1)),
            Arc::new(Semaphore::new(2)),
            move |g| read.cookie(g),
            move || async move { Ok(local) },
            move |_| verify.verify(),
        )
        .await
        .unwrap();
        assert!(out.cookie.matches(&SECRET));
        assert_eq!(out.stream.peer_cred().unwrap().uid(), uid);
        let read = review.clone();
        let (local, _peer) = UnixStream::pair().unwrap();
        let verify = review;
        let out = acquire_checked(
            display(),
            revoke(),
            Arc::new(Semaphore::new(1)),
            Arc::new(Semaphore::new(2)),
            move |g| read.cookie(g),
            move || async move { Ok(local) },
            move |_| {
                verify.verify()?;
                Err(LinuxReviewError::PeerMismatch)
            },
        )
        .await;
        assert_eq!(out.err(), Some(LinuxReviewError::PeerMismatch));
    }
}
