//! Bounded, read-only preflight for uploading a single user-selected directory.
//! Relative components are validated before they are stored. The manifest pins
//! directory and file identities; every later open checks the original chain.
use std::{
    collections::HashSet,
    fs::{self, File, Metadata},
    path::{Component, Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

use tokio_util::sync::CancellationToken;

use super::{Reply, download::ordinary_windows_leaf, valid_leaf};

const MAX_NODES: usize = 1_000;
const MAX_DIRS: usize = 256;
const MAX_DEPTH: usize = 24;
const MAX_PATH: usize = 4_096;
const MAX_PATH_BYTES: usize = 4 * 1024 * 1024;
const MAX_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const PLAN_TIMEOUT: Duration = Duration::from_secs(120);
const LIMIT: &str = "本地目录树超出上传预检限制。";
const BAD_KIND: &str = "目录上传仅支持普通目录和普通文件，不跟随链接、重解析点或特殊文件。";
const CHANGED: &str = "本地目录树或文件已变化，已停止上传。";
const UNAVAILABLE: &str = "无法核对本地目录或文件，已停止上传。";
const CANCELLED: &str = "已取消本地目录预检。";

pub(super) struct LocalDirectory {
    pub(super) relative: Vec<String>,
    identity: Identity,
}

pub(super) struct LocalFile {
    pub(super) relative: Vec<String>,
    pub(super) size: u64,
    identity: Identity,
}

pub(super) struct LocalTreeManifest {
    pub(super) root_name: String,
    // Root is empty; parents precede descendants.
    pub(super) directories: Vec<LocalDirectory>,
    pub(super) files: Vec<LocalFile>,
    pub(super) total_bytes: u64,
    root: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Directory,
    File,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Identity {
    kind: Kind,
    device: u64,
    inode: u64,
    size: u64,
    modified: SystemTime,
    #[cfg(unix)]
    changed: (i64, i64),
}

impl Identity {
    pub(super) fn from_file(file: &File) -> Result<Self, String> {
        let attrs = file.metadata().map_err(|_| UNAVAILABLE)?;
        let kind = kind(&attrs)?;
        #[cfg(unix)]
        let (device, inode, changed) = {
            use std::os::unix::fs::MetadataExt;
            (
                attrs.dev(),
                attrs.ino(),
                (attrs.ctime(), attrs.ctime_nsec()),
            )
        };
        #[cfg(windows)]
        let (device, inode) = windows_identity(file)?;
        Ok(Self {
            kind,
            device,
            inode,
            size: attrs.len(),
            modified: attrs.modified().map_err(|_| UNAVAILABLE)?,
            #[cfg(unix)]
            changed,
        })
    }

    // A private download stage legitimately changes size and timestamps.
    // Compare its observed object identity, not source revision metadata.
    pub(super) fn same_object(&self, file: &File) -> Reply<()> {
        let current = Self::from_file(file)?;
        if self.kind == current.kind && self.device == current.device && self.inode == current.inode
        {
            Ok(())
        } else {
            Err(CHANGED.into())
        }
    }

    fn check(&self, file: &File) -> Result<(), String> {
        if Self::from_file(file)? != *self {
            return Err(CHANGED.into());
        }
        Ok(())
    }
}

fn kind(attrs: &Metadata) -> Result<Kind, String> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if attrs.file_attributes() & 0x400 != 0 {
            return Err(BAD_KIND.into());
        }
    }
    if attrs.is_dir() {
        Ok(Kind::Directory)
    } else if attrs.is_file() {
        Ok(Kind::File)
    } else {
        Err(BAD_KIND.into())
    }
}

fn valid_name(name: &str) -> bool {
    valid_leaf(name) && ordinary_windows_leaf(name) && !name.contains(['\u{2028}', '\u{2029}'])
}

fn validate_root(root: &Path) -> Result<String, String> {
    if !root.is_absolute() || root.components().any(|part| part == Component::ParentDir) {
        return Err("请选择有效的本地绝对目录。".into());
    }
    #[cfg(windows)]
    {
        use std::path::Prefix;
        match root.components().next() {
            Some(Component::Prefix(prefix)) => match prefix.kind() {
                Prefix::Disk(_) | Prefix::VerbatimDisk(_) => {}
                Prefix::UNC(_, share) | Prefix::VerbatimUNC(_, share)
                    if !matches!(
                        share.to_string_lossy().to_ascii_uppercase().as_str(),
                        "PIPE" | "MAILSLOT" | "IPC$"
                    ) => {}
                _ => return Err("不支持该 Windows 路径命名空间。".into()),
            },
            _ => return Err("不支持该 Windows 路径命名空间。".into()),
        }
    }
    root.file_name()
        .and_then(|name| name.to_str())
        .filter(|name| valid_name(name))
        .map(str::to_owned)
        .ok_or_else(|| "请选择有效的普通本地目录名，不能上传根目录。".into())
}

fn join(root: &Path, relative: &[String]) -> PathBuf {
    relative.iter().fold(root.to_path_buf(), |mut path, name| {
        path.push(name);
        path
    })
}

fn check_scan(stop: &CancellationToken, start: Instant) -> Result<(), String> {
    if stop.is_cancelled() {
        Err(CANCELLED.into())
    } else if start.elapsed() > PLAN_TIMEOUT {
        Err("本地目录预检超时。".into())
    } else {
        Ok(())
    }
}

struct Budget {
    nodes: usize,
    path_bytes: usize,
    total_bytes: u64,
}

impl Budget {
    fn new() -> Self {
        Self {
            nodes: 0,
            path_bytes: 0,
            total_bytes: 0,
        }
    }

    fn admit(&mut self, depth: usize, path_len: usize) -> Result<(), String> {
        if depth > MAX_DEPTH || path_len > MAX_PATH || self.nodes >= MAX_NODES {
            return Err(LIMIT.into());
        }
        self.path_bytes = self
            .path_bytes
            .checked_add(path_len)
            // Conservatively charge another copy for relative components and
            // the temporary name list while scanning this directory.
            .and_then(|n| n.checked_add(path_len))
            .filter(|n| *n <= MAX_PATH_BYTES)
            .ok_or(LIMIT)?;
        self.nodes += 1;
        Ok(())
    }

    fn file(&mut self, size: u64) -> Result<(), String> {
        self.total_bytes = self
            .total_bytes
            .checked_add(size)
            .filter(|n| *n <= MAX_BYTES)
            .ok_or("本地目录树总大小超过 4 GiB 上传限制。")?;
        Ok(())
    }
}

impl LocalTreeManifest {
    pub(super) fn scan(root: &Path, stop: &CancellationToken) -> Result<Self, String> {
        Self::scan_checked(root, stop, None)
    }

    pub(super) fn scan_checked(
        root: &Path,
        stop: &CancellationToken,
        admission: Option<&LocalSourceStamp>,
    ) -> Result<Self, String> {
        let start = Instant::now();
        check_scan(stop, start)?;
        let root_name = validate_root(root)?;
        // Remove trailing separators or "/." from the selected spelling.
        // On Unix these can otherwise cause a final symlink to be followed
        // despite O_NOFOLLOW (the final component would be a separator/dot).
        let root = root.parent().ok_or(UNAVAILABLE)?.join(&root_name);
        let mut budget = Budget::new();
        budget.admit(0, root_name.len())?;
        let root_file = open_root(&root)?;
        if let Some(stamp) = admission {
            stamp.check_tree_root(&root, &root_file)?;
        }
        let root_identity = Identity::from_file(&root_file)?;
        if root_identity.kind != Kind::Directory {
            return Err(BAD_KIND.into());
        }
        let mut manifest = Self {
            root_name,
            root,
            directories: vec![LocalDirectory {
                relative: vec![],
                identity: root_identity,
            }],
            files: Vec::new(),
            total_bytes: 0,
        };
        drop(root_file);
        let mut cursor = 0;
        while cursor < manifest.directories.len() {
            check_scan(stop, start)?;
            let dir = &manifest.directories[cursor];
            let relative = dir.relative.clone();
            let chain = manifest.open_directory_chain(&relative)?;
            let parent = chain.last().ok_or(UNAVAILABLE)?;
            let path = join(&manifest.root, &relative);
            let prefix_len = manifest.root_name.len()
                + relative.iter().map(|leaf| leaf.len() + 1).sum::<usize>();
            let mut names = Vec::new();
            let mut seen = HashSet::new();
            // Charge before allocating strings or adding them to the queue.
            let mut admit = |name: &str| -> Result<(), String> {
                check_scan(stop, start)?;
                if matches!(name, "." | "..") {
                    return Ok(());
                }
                if !valid_name(name) {
                    return Err("本地目录树包含不支持的名称。".into());
                }
                budget.admit(relative.len() + 1, prefix_len + name.len() + 1)?;
                if !seen.insert(name.to_ascii_lowercase()) {
                    return Err("本地目录包含名称冲突（含大小写差异）。".into());
                }
                names.push(name.to_owned());
                Ok(())
            };
            visit_names(parent, &path, &mut admit)?;
            names.sort_unstable();
            for name in names {
                check_scan(stop, start)?;
                let opened = open_child(parent, &path, &name, None)?;
                let identity = Identity::from_file(&opened)?;
                let mut child = relative.clone();
                child.push(name);
                match identity.kind {
                    Kind::Directory => {
                        if manifest.directories.len() >= MAX_DIRS {
                            return Err(LIMIT.into());
                        }
                        manifest.directories.push(LocalDirectory {
                            relative: child,
                            identity,
                        });
                    }
                    Kind::File => {
                        budget.file(identity.size)?;
                        manifest.files.push(LocalFile {
                            relative: child,
                            size: identity.size,
                            identity,
                        });
                    }
                }
            }
            manifest.directories[cursor].identity.check(parent)?;
            cursor += 1;
        }
        // Revalidate all directories before returning, including the root.
        // No writes can take place until the manifest is returned successfully.
        for dir in &manifest.directories {
            check_scan(stop, start)?;
            manifest.verify_directory(dir)?;
        }
        for file in &manifest.files {
            check_scan(stop, start)?;
            let _ = manifest.open_file(file)?;
        }
        manifest.total_bytes = budget.total_bytes;
        Ok(manifest)
    }

    fn open_directory_chain(&self, relative: &[String]) -> Result<Vec<File>, String> {
        let root_file = open_root(&self.root)?;
        self.directories
            .first()
            .ok_or(CHANGED)?
            .identity
            .check(&root_file)?;
        let mut chain = vec![root_file];
        let mut path = self.root.clone();
        for (index, name) in relative.iter().enumerate() {
            let expected = self
                .directories
                .iter()
                .find(|dir| dir.relative.as_slice() == &relative[..=index])
                .ok_or(CHANGED)?;
            let parent = chain.last().ok_or(CHANGED)?;
            let opened = open_child(parent, &path, name, Some(Kind::Directory))?;
            expected.identity.check(&opened)?;
            chain.push(opened);
            path.push(name);
        }
        Ok(chain)
    }

    pub(super) fn verify_directory(&self, dir: &LocalDirectory) -> Result<(), String> {
        let chain = self.open_directory_chain(&dir.relative)?;
        dir.identity.check(chain.last().ok_or(CHANGED)?)
    }

    pub(super) fn open_file(&self, file: &LocalFile) -> Result<File, String> {
        let (leaf, relative) = file.relative.split_last().ok_or(CHANGED)?;
        let chain = self.open_directory_chain(relative)?;
        let parent = chain.last().ok_or(CHANGED)?;
        let opened = open_child(parent, &join(&self.root, relative), leaf, Some(Kind::File))?;
        file.identity.check(&opened)?;
        Ok(opened)
    }
}

#[cfg(unix)]
pub(super) fn open_root(path: &Path) -> Result<File, String> {
    use rustix::fs::{Mode, OFlags, open};
    use std::os::unix::fs::MetadataExt;
    let before = fs::symlink_metadata(path).map_err(|_| UNAVAILABLE)?;
    if kind(&before)? != Kind::Directory {
        return Err(BAD_KIND.into());
    }
    let file = File::from(
        open(
            path,
            OFlags::RDONLY
                | OFlags::DIRECTORY
                | OFlags::NOFOLLOW
                | OFlags::NONBLOCK
                | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| UNAVAILABLE)?,
    );
    let after = file.metadata().map_err(|_| UNAVAILABLE)?;
    if kind(&after)? != Kind::Directory
        || (before.dev(), before.ino()) != (after.dev(), after.ino())
    {
        return Err(CHANGED.into());
    }
    Ok(file)
}

#[cfg(unix)]
pub(super) fn open_child(
    parent: &File,
    _path: &Path,
    name: &str,
    expected: Option<Kind>,
) -> Result<File, String> {
    use rustix::fs::{AtFlags, FileType, Mode, OFlags, fstat, openat, statat};
    let before = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW).map_err(|_| UNAVAILABLE)?;
    let kind_before = match FileType::from_raw_mode(before.st_mode) {
        FileType::Directory => Kind::Directory,
        FileType::RegularFile => Kind::File,
        _ => return Err(BAD_KIND.into()),
    };
    if expected.is_some_and(|expected| kind_before != expected) {
        return Err(CHANGED.into());
    }
    let mut flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    if kind_before == Kind::Directory {
        flags |= OFlags::DIRECTORY;
    }
    let file = File::from(openat(parent, name, flags, Mode::empty()).map_err(|_| UNAVAILABLE)?);
    let after = fstat(&file).map_err(|_| UNAVAILABLE)?;
    if (before.st_dev, before.st_ino) != (after.st_dev, after.st_ino)
        || FileType::from_raw_mode(before.st_mode) != FileType::from_raw_mode(after.st_mode)
    {
        return Err(CHANGED.into());
    }
    Ok(file)
}

#[cfg(unix)]
pub(super) fn visit_names(
    dir: &File,
    _path: &Path,
    admit: &mut impl FnMut(&str) -> Result<(), String>,
) -> Result<(), String> {
    let entries = rustix::fs::Dir::read_from(dir).map_err(|_| UNAVAILABLE)?;
    for entry in entries {
        let entry = entry.map_err(|_| UNAVAILABLE)?;
        let name = entry
            .file_name()
            .to_str()
            .map_err(|_| "本地目录名称不是 UTF-8。")?;
        admit(name)?;
    }
    Ok(())
}

#[cfg(windows)]
fn windows_identity(file: &File) -> Result<(u64, u64), String> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // SAFETY: The handle is valid for file's lifetime; the function initializes
    // the returned struct on success.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
        return Err(UNAVAILABLE.into());
    }
    let info = unsafe { info.assume_init() };
    let inode = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    if inode == 0 {
        return Err("无法核对 Windows 文件对象身份。".into());
    }
    Ok((u64::from(info.dwVolumeSerialNumber), inode))
}

#[cfg(windows)]
fn open_windows(path: &Path, expected: Option<Kind>) -> Result<File, String> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    let before = fs::symlink_metadata(path).map_err(|_| UNAVAILABLE)?;
    let expected_kind = kind(&before)?;
    if expected.is_some_and(|expected| expected != expected_kind) {
        return Err(CHANGED.into());
    }
    let mut options = fs::OpenOptions::new();
    options
        .read(true)
        // Hold ancestor directory handles without FILE_SHARE_DELETE while
        // walking descendants. A reparse point is never intentionally followed.
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
    let file = options.open(path).map_err(|_| UNAVAILABLE)?;
    if kind(&file.metadata().map_err(|_| UNAVAILABLE)?)? != expected_kind {
        return Err(CHANGED.into());
    }
    Ok(file)
}

#[cfg(windows)]
pub(super) fn open_root(path: &Path) -> Result<File, String> {
    open_windows(path, Some(Kind::Directory))
}

#[cfg(windows)]
pub(super) fn open_child(
    _parent: &File,
    path: &Path,
    name: &str,
    expected: Option<Kind>,
) -> Result<File, String> {
    open_windows(&path.join(name), expected)
}

#[cfg(windows)]
pub(super) fn visit_names(
    _dir: &File,
    path: &Path,
    admit: &mut impl FnMut(&str) -> Result<(), String>,
) -> Result<(), String> {
    for entry in fs::read_dir(path).map_err(|_| UNAVAILABLE)? {
        let entry = entry.map_err(|_| UNAVAILABLE)?;
        let name = entry.file_name();
        admit(name.to_str().ok_or("本地目录名称不是 UTF-8。")?)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn empty_directories_and_files_are_independent_manifest_nodes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        let empty = LocalTreeManifest::scan(&root, &CancellationToken::new()).unwrap();
        assert_eq!(empty.root_name, "root");
        assert_eq!(empty.directories.len(), 1);
        assert!(empty.directories[0].relative.is_empty());
        assert!(empty.files.is_empty());
        assert_eq!(empty.total_bytes, 0);
        empty.verify_directory(&empty.directories[0]).unwrap();

        fs::create_dir_all(root.join("nested").join("empty")).unwrap();
        fs::create_dir(root.join("another-empty")).unwrap();
        fs::write(root.join("nested").join("hello"), b"hello").unwrap();
        let manifest = LocalTreeManifest::scan(&root, &CancellationToken::new()).unwrap();
        assert_eq!(
            manifest
                .directories
                .iter()
                .map(|dir| dir.relative.join("/"))
                .collect::<Vec<_>>(),
            ["", "another-empty", "nested", "nested/empty"]
        );
        assert_eq!(manifest.files.len(), 1);
        assert_eq!(manifest.total_bytes, 5);
        assert_eq!(manifest.files[0].relative, ["nested", "hello"]);
        let mut source = manifest.open_file(&manifest.files[0]).unwrap();
        let mut observed = Vec::new();
        source.read_to_end(&mut observed).unwrap();
        assert_eq!(observed, b"hello");
    }

    #[test]
    fn replaced_file_and_directory_are_not_opened_as_original_objects() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let nested = root.join("nested");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("file"), b"same").unwrap();
        let manifest = LocalTreeManifest::scan(&root, &CancellationToken::new()).unwrap();

        fs::rename(nested.join("file"), temp.path().join("old-file")).unwrap();
        fs::write(nested.join("file"), b"same").unwrap();
        assert!(manifest.open_file(&manifest.files[0]).is_err());

        let manifest = LocalTreeManifest::scan(&root, &CancellationToken::new()).unwrap();
        fs::rename(&nested, temp.path().join("old-nested")).unwrap();
        fs::create_dir(&nested).unwrap();
        fs::write(nested.join("file"), b"same").unwrap();
        assert!(manifest.verify_directory(&manifest.directories[1]).is_err());
        assert!(manifest.open_file(&manifest.files[0]).is_err());
    }

    #[test]
    fn file_size_and_directory_set_changes_are_refused() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("file"), b"first").unwrap();
        let manifest = LocalTreeManifest::scan(&root, &CancellationToken::new()).unwrap();
        fs::write(root.join("file"), b"expanded").unwrap();
        assert!(manifest.open_file(&manifest.files[0]).is_err());
    }

    #[test]
    fn budgets_and_cancel_gate_precede_admission() {
        let mut budget = Budget::new();
        assert!(budget.admit(MAX_DEPTH + 1, 1).is_err());
        assert!(budget.admit(0, MAX_PATH + 1).is_err());
        assert_eq!(budget.nodes, 0);
        for _ in 0..MAX_NODES {
            budget.admit(0, 1).unwrap();
        }
        assert!(budget.admit(0, 1).is_err());
        budget.file(MAX_BYTES).unwrap();
        assert!(budget.file(1).is_err());
        assert!(budget.file(u64::MAX).is_err());
        assert_eq!(budget.total_bytes, MAX_BYTES);
        let mut budget = Budget::new();
        for _ in 0..MAX_PATH_BYTES / (2 * MAX_PATH) {
            budget.admit(MAX_DEPTH, MAX_PATH).unwrap();
        }
        assert!(budget.admit(0, 1).is_err());
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        let stop = CancellationToken::new();
        stop.cancel();
        assert!(
            matches!(LocalTreeManifest::scan(&root, &stop), Err(reason) if reason == CANCELLED)
        );
    }

    #[test]
    fn directory_count_is_limited_even_when_all_are_empty() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        for index in 1..MAX_DIRS {
            fs::create_dir(root.join(format!("dir-{index}"))).unwrap();
        }
        let manifest = LocalTreeManifest::scan(&root, &CancellationToken::new()).unwrap();
        assert_eq!(manifest.directories.len(), MAX_DIRS);
        fs::create_dir(root.join("overflow")).unwrap();
        assert!(
            matches!(LocalTreeManifest::scan(&root, &CancellationToken::new()), Err(reason) if reason == LIMIT)
        );
    }

    #[cfg(unix)]
    #[test]
    fn root_symlink_and_child_links_are_refused_without_reading_targets() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        let root_link = temp.path().join("linked-root");
        symlink(&root, &root_link).unwrap();
        assert!(LocalTreeManifest::scan(&root_link, &CancellationToken::new()).is_err());
        let with_separator = PathBuf::from(format!("{}/", root_link.display()));
        assert!(LocalTreeManifest::scan(&with_separator, &CancellationToken::new()).is_err());
        let outside = temp.path().join("private");
        fs::write(&outside, b"outside").unwrap();
        let link = root.join("linked-file");
        symlink(&outside, &link).unwrap();
        assert!(LocalTreeManifest::scan(&root, &CancellationToken::new()).is_err());
        assert_eq!(fs::read(&outside).unwrap(), b"outside");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn fifo_is_rejected_without_blocking_on_open() {
        use rustix::fs::{CWD, Mode, mkfifoat};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        let fifo = root.join("fifo");
        mkfifoat(CWD, &fifo, Mode::RUSR | Mode::WUSR).unwrap();
        assert!(LocalTreeManifest::scan(&root, &CancellationToken::new()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn unix_socket_is_rejected_by_local_tree_scan() {
        // A separate test allows an explicitly recorded host-sandbox limitation
        // on AF_UNIX bind; CI must still execute the real socket fixture.
        use std::os::unix::net::UnixListener;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        let _listener = UnixListener::bind(root.join("socket")).unwrap();
        assert!(LocalTreeManifest::scan(&root, &CancellationToken::new()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn swapped_ancestor_symlink_cannot_escape_the_manifest() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(root.join("nested")).unwrap();
        fs::write(root.join("nested").join("file"), b"source").unwrap();
        let manifest = LocalTreeManifest::scan(&root, &CancellationToken::new()).unwrap();
        let moved = temp.path().join("moved");
        fs::rename(root.join("nested"), &moved).unwrap();
        symlink(&moved, root.join("nested")).unwrap();
        assert!(manifest.open_file(&manifest.files[0]).is_err());
    }
}

// Single-file uploads reuse the manifest's file identity logic without
// applying directory-tree count/size caps.
const REGULAR_BAD_KIND: &str = "仅支持普通本地文件，不跟随链接、重解析点或特殊文件。";
const REGULAR_CHANGED: &str = "本地文件或路径已变化，已停止上传；未发布目标。";
const REGULAR_UNAVAILABLE: &str = "无法安全打开或核对本地文件，已停止上传。";

pub(super) struct RegularSource {
    pub(super) file: File,
    pub(super) stamp: RegularSourceStamp,
}

#[derive(Clone, Debug)]
pub(super) struct RegularSourceStamp {
    path: PathBuf,
    identity: Identity,
}

impl RegularSourceStamp {
    pub(super) fn size(&self) -> u64 {
        self.identity.size
    }

    /// Verify while the original read handle is still live and before publication.
    /// No read or remote action occurs here.
    pub(super) fn verify(&self, file: &File) -> Result<(), String> {
        self.identity.check(file).map_err(|_| REGULAR_CHANGED)?;
        let current = open_regular_source(&self.path)?;
        self.identity
            .check(&current.file)
            .map_err(|_| REGULAR_CHANGED)?;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct DirectoryId {
    device: u64,
    inode: u64,
}

impl DirectoryId {
    pub(super) fn read(file: &File) -> Reply<Self> {
        let meta = file.metadata().map_err(|_| UNAVAILABLE)?;
        if kind(&meta)? != Kind::Directory {
            return Err(CHANGED.into());
        }
        #[cfg(unix)]
        let (device, inode) = {
            use std::os::unix::fs::MetadataExt;
            (meta.dev(), meta.ino())
        };
        #[cfg(windows)]
        let (device, inode) = windows_identity(file)?;
        Ok(Self { device, inode })
    }

    pub(super) fn verify(self, file: &File) -> Reply<()> {
        if Self::read(file)? != self {
            return Err(CHANGED.into());
        }
        Ok(())
    }
}

// Opaque, immutable, cloneable admission receipt (not a live handle).
#[derive(Clone, Debug)]
pub struct LocalSourceStamp {
    path: PathBuf,
    expected: SourceExpected,
}

#[derive(Clone, Debug)]
enum SourceExpected {
    File(RegularSourceStamp),
    Tree(DirectoryId),
}

impl LocalSourceStamp {
    /// Blocking; call from GPUI background executor or spawn_blocking.
    /// No content read or recursive scan at admission.
    pub fn capture(path: &Path, tree: bool) -> Reply<Self> {
        validate_regular_path(path)?;
        // Strip trailing separators/. without following a leaf symlink.
        let path: PathBuf = path.components().collect();
        let expected = if tree {
            validate_root(&path)?;
            let dir = open_root(&path)?;
            SourceExpected::Tree(DirectoryId::read(&dir)?)
        } else {
            let opened = open_regular_source(&path)?;
            SourceExpected::File(opened.stamp)
        };
        Ok(Self { path, expected })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn is_tree(&self) -> bool {
        matches!(&self.expected, SourceExpected::Tree(_))
    }

    /// Read-only validation of an original ordinary-file admission stamp.
    /// Retry never replaces the stamp with one from a newly observed path.
    pub fn verify_regular_identity(&self) -> Reply<()> {
        self.open_regular().map(drop)
    }

    // Compare actual opened worker file to admission (without a second
    // separate pre-open check that could be raced).
    pub(super) fn open_regular(&self) -> Reply<RegularSource> {
        let SourceExpected::File(expected) = &self.expected else {
            return Err(REGULAR_BAD_KIND.into());
        };
        let opened = open_regular_source(&self.path)?;
        if opened.stamp.identity != expected.identity {
            return Err("排队期间本地源文件已变化，请重新选择；未开始上传。".into());
        }
        // The returned worker stamp is equal to admission's observed
        // identity; existing PreparedSource::verify can remain unchanged.
        Ok(opened)
    }

    // LocalTreeManifest::scan_checked must call this on its actual root
    // handle immediately after open_root, before any visit_names.
    fn check_tree_root(&self, path: &Path, file: &File) -> Reply<()> {
        let SourceExpected::Tree(expected) = &self.expected else {
            return Err(BAD_KIND.into());
        };
        if self.path != path || expected.verify(file).is_err() {
            return Err("排队期间本地源目录已变化，请重新选择；未开始上传。".into());
        }
        Ok(())
    }
}

fn validate_regular_path(path: &Path) -> Result<(), String> {
    if path.file_name().is_none() {
        return Err("请选择普通本地绝对文件路径。".into());
    }
    validate_absolute_path(path)
}

pub(super) fn validate_absolute_path(path: &Path) -> Result<(), String> {
    if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
        return Err("请选择有效的本地绝对路径。".into());
    }
    #[cfg(windows)]
    {
        use std::path::Prefix;
        match path.components().next() {
            Some(Component::Prefix(prefix)) => match prefix.kind() {
                Prefix::Disk(_) | Prefix::VerbatimDisk(_) => {}
                Prefix::UNC(_, share) | Prefix::VerbatimUNC(_, share)
                    if !matches!(
                        share.to_string_lossy().to_ascii_uppercase().as_str(),
                        "PIPE" | "MAILSLOT" | "IPC$"
                    ) => {}
                _ => return Err("不支持该 Windows 路径命名空间。".into()),
            },
            _ => return Err("不支持该 Windows 路径命名空间。".into()),
        }
        for part in path.components() {
            if let Component::Normal(name) = part
                && !name.to_str().is_some_and(ordinary_windows_leaf)
            {
                return Err("不支持该 Windows 文件名。".into());
            }
        }
    }
    Ok(())
}

/// Split the stat/open boundary deliberately: the deterministic regressions
/// replace the selected leaf between these exact two functions.
fn regular_before(path: &Path) -> Result<Metadata, String> {
    validate_regular_path(path)?;
    let before = fs::symlink_metadata(path).map_err(|_| REGULAR_UNAVAILABLE)?;
    if kind(&before).map_err(|_| REGULAR_BAD_KIND)? != Kind::File {
        return Err(REGULAR_BAD_KIND.into());
    }
    Ok(before)
}

pub(super) fn open_regular_source(path: &Path) -> Result<RegularSource, String> {
    let before = regular_before(path)?;
    open_regular_after_stat(path, &before)
}

/// Returns a pinned read handle, rejecting leaf symlink/FIFO races.
fn open_regular_after_stat(path: &Path, before: &Metadata) -> Result<RegularSource, String> {
    if kind(before).map_err(|_| REGULAR_BAD_KIND)? != Kind::File {
        return Err(REGULAR_BAD_KIND.into());
    }
    #[cfg(unix)]
    let file = {
        use rustix::fs::{Mode, OFlags, open};
        File::from(
            open(
                path,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|_| REGULAR_UNAVAILABLE)?,
        )
    };
    #[cfg(windows)]
    let file = {
        use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_TYPE_DISK, GetFileType,
        };
        let file = fs::OpenOptions::new()
            .read(true)
            // Refuse concurrent writers/deleters. A sharing violation is a safe failure.
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .map_err(|_| REGULAR_UNAVAILABLE)?;
        // SAFETY: the handle remains owned by File throughout the call.
        if unsafe { GetFileType(file.as_raw_handle()) } != FILE_TYPE_DISK {
            return Err(REGULAR_BAD_KIND.into());
        }
        file
    };
    let after = file.metadata().map_err(|_| REGULAR_UNAVAILABLE)?;
    if kind(&after).map_err(|_| REGULAR_BAD_KIND)? != Kind::File
        || before.len() != after.len()
        || before.modified().map_err(|_| REGULAR_UNAVAILABLE)?
            != after.modified().map_err(|_| REGULAR_UNAVAILABLE)?
    {
        return Err(REGULAR_CHANGED.into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (
            before.dev(),
            before.ino(),
            before.ctime(),
            before.ctime_nsec(),
        ) != (after.dev(), after.ino(), after.ctime(), after.ctime_nsec())
        {
            return Err(REGULAR_CHANGED.into());
        }
    }
    #[cfg(windows)]
    {
        // Stable std Metadata does not expose a reliable pre-open Windows file ID.
        // Match available pre-stat timestamps; first safe opened handle defines identity.
        if before.created().map_err(|_| REGULAR_UNAVAILABLE)?
            != after.created().map_err(|_| REGULAR_UNAVAILABLE)?
        {
            return Err(REGULAR_CHANGED.into());
        }
    }
    let identity = Identity::from_file(&file).map_err(|_| REGULAR_UNAVAILABLE)?;
    // Also check our baseline against the first actual opened metadata, so
    // a write between handle metadata and the identity query is not accepted.
    if identity.size != after.len()
        || identity.modified != after.modified().map_err(|_| REGULAR_UNAVAILABLE)?
    {
        return Err(REGULAR_CHANGED.into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (identity.device, identity.inode, identity.changed)
            != (
                after.dev(),
                after.ino(),
                (after.ctime(), after.ctime_nsec()),
            )
        {
            return Err(REGULAR_CHANGED.into());
        }
    }
    Ok(RegularSource {
        file,
        stamp: RegularSourceStamp {
            path: path.to_path_buf(),
            identity,
        },
    })
}

#[cfg(test)]
mod regular_source_tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn exact_chinese_and_empty_source() {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in [("中文.txt", "中文\r\n末行"), ("空文件.txt", "")] {
            let path = dir.path().join(name);
            fs::write(&path, text).unwrap();
            let mut source = open_regular_source(&path).unwrap();
            let mut bytes = Vec::new();
            source.file.read_to_end(&mut bytes).unwrap();
            assert_eq!(source.stamp.size(), bytes.len() as u64);
            assert_eq!(bytes, text.as_bytes());
            source.stamp.verify(&source.file).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlink_to_original_inode_after_stat_is_rejected() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("original");
        let moved = dir.path().join("moved");
        fs::write(&path, b"same").unwrap();
        let before = regular_before(&path).unwrap();
        fs::rename(&path, &moved).unwrap();
        symlink(&moved, &path).unwrap();
        assert!(open_regular_after_stat(&path, &before).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn fifo_swap_after_stat_returns_without_writer() {
        use rustix::fs::{CWD, Mode, mkfifoat};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("original");
        fs::write(&path, b"same").unwrap();
        let before = regular_before(&path).unwrap();
        fs::rename(&path, dir.path().join("moved")).unwrap();
        mkfifoat(CWD, &path, Mode::RUSR | Mode::WUSR).unwrap();
        assert!(open_regular_after_stat(&path, &before).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn same_size_replacement_and_same_size_post_open_path_swap_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source");
        fs::write(&path, b"same").unwrap();
        let before = regular_before(&path).unwrap();
        fs::rename(&path, dir.path().join("old")).unwrap();
        fs::write(&path, b"same").unwrap();
        assert!(open_regular_after_stat(&path, &before).is_err());

        let source = open_regular_source(&path).unwrap();
        fs::rename(&path, dir.path().join("second")).unwrap();
        fs::write(&path, b"same").unwrap();
        assert!(source.stamp.verify(&source.file).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn same_size_write_during_open_read_fails_revalidation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source");
        fs::write(&path, b"ABCDEF").unwrap();
        let mut source = open_regular_source(&path).unwrap();
        let mut first = [0; 3];
        source.file.read_exact(&mut first).unwrap();
        assert_eq!(&first, b"ABC");
        fs::write(&path, b"UVWXYZ").unwrap();
        // Force a distinct stable timestamp, including filesystems with
        // coarse timestamp resolution. The original inode and length stay.
        let old_time = source.stamp.identity.modified;
        File::open(&path)
            .unwrap()
            .set_modified(old_time + Duration::from_secs(10))
            .unwrap();
        assert_eq!(source.file.metadata().unwrap().len(), source.stamp.size());
        assert!(source.stamp.verify(&source.file).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn rejects_windows_special_paths_and_conflicting_writer() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        for path in [
            r"\\.\NUL",
            r"\\?\GLOBALROOT\Device\HarddiskVolume1\file",
            r"C:\temp\CON.txt",
            r"C:\temp\valid.txt:stream",
            r"\\server\PIPE\name",
        ] {
            assert!(validate_regular_path(Path::new(path)).is_err());
        }
        assert!(validate_regular_path(Path::new(r"C:\temp\普通文本.txt")).is_ok());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.txt");
        fs::write(&path, b"same").unwrap();
        let writer = fs::OpenOptions::new()
            .write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .open(&path)
            .unwrap();
        assert!(open_regular_source(&path).is_err());
        drop(writer);
        let pinned = open_regular_source(&path).unwrap();
        assert!(
            fs::OpenOptions::new()
                .write(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
                .open(&path)
                .is_err()
        );
        pinned.stamp.verify(&pinned.file).unwrap();
    }
}

#[cfg(test)]
mod admission_stamp_tests {
    use super::*;

    #[test]
    fn admission_file_stamp_refuses_replaced_object_even_same_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("file.txt");
        fs::write(&path, b"same").unwrap();
        let stamp = LocalSourceStamp::capture(&path, false).unwrap();
        assert!(stamp.open_regular().is_ok());
        fs::rename(&path, temp.path().join("original")).unwrap();
        fs::write(&path, b"same").unwrap();
        assert!(stamp.open_regular().is_err());
        assert_eq!(fs::read(temp.path().join("original")).unwrap(), b"same");
        assert!(LocalSourceStamp::capture(&path, true).is_err());
    }

    #[test]
    fn admission_tree_stamp_pins_root_not_preexisting_contents() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("directory");
        fs::create_dir(&root).unwrap();
        let stamp = LocalSourceStamp::capture(&root, true).unwrap();
        fs::write(root.join("new"), b"added before actual scan").unwrap();
        let manifest =
            LocalTreeManifest::scan_checked(&root, &CancellationToken::new(), Some(&stamp))
                .unwrap();
        assert_eq!(manifest.files.len(), 1);
        fs::rename(&root, temp.path().join("old-directory")).unwrap();
        fs::create_dir(&root).unwrap();
        assert!(
            LocalTreeManifest::scan_checked(&root, &CancellationToken::new(), Some(&stamp))
                .is_err()
        );
        assert!(LocalSourceStamp::capture(&root, false).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn admission_stamp_refuses_replaced_symlink_and_fifo_without_blocking() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("source");
        fs::write(&path, b"bytes").unwrap();
        let stamp = LocalSourceStamp::capture(&path, false).unwrap();
        let original = temp.path().join("original");
        fs::rename(&path, &original).unwrap();
        std::os::unix::fs::symlink(&original, &path).unwrap();
        assert!(stamp.open_regular().is_err());
        fs::remove_file(&path).unwrap();
        #[cfg(target_os = "linux")]
        {
            use rustix::fs::{CWD, Mode, mkfifoat};
            mkfifoat(CWD, &path, Mode::RUSR | Mode::WUSR).unwrap();
            assert!(stamp.open_regular().is_err());
        }
    }
}
