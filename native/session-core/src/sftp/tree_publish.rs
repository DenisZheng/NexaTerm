//! Owned same-parent download staging for files AND trees.
//!
//! Unix creates, opens, renames and removes names relative to verified directory
//! handles. Windows keeps the chosen parent open without delete sharing during
//! work and mutates a verified DELETE-access handle. Neither platform offers a portable atomic
//! compare-identity-and-rename/unlink for every supported filesystem. Refuse
//! observed substitutions and unknown children; never use recursive path cleanup
//! or a tempfile destructor. A hostile writer with access to the staging
//! namespace can still race the final name operation. Use a trusted parent.
use super::{
    Reply,
    download::ordinary_windows_leaf,
    local_destination::DestinationLease,
    local_tree_manifest::{DirectoryId, Identity, Kind, open_child, visit_names},
    valid_leaf,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io,
    path::{Path, PathBuf},
};

#[cfg(unix)]
use std::ffi::OsStr;
#[cfg(windows)]
use std::fs;

pub(super) const OCCUPIED: &str = "本地目标已存在，未覆盖。";
const STAGE_CHANGED: &str = "本地暂存目录或已创建对象发生变化，停止操作。";
const STAGE_UNAVAILABLE: &str = "无法安全访问暂存对象。";
const PAYLOAD: &str = "payload";

struct StagedFile {
    identity: Identity,
    length: u64,
}

struct DirAccess {
    // Keeping ancestors open also preserves Windows' no-delete-sharing
    // guard until the current pathname operation returns.
    _chain: Vec<File>,
    path: PathBuf,
}

impl DirAccess {
    fn file(&self) -> &File {
        self._chain.last().expect("directory chain")
    }
}

pub(super) struct TreeStage {
    lease: DestinationLease,
    stage_name: String,
    root: File,
    identity: DirectoryId,
    directories: BTreeMap<Vec<String>, DirectoryId>,
    files: BTreeMap<Vec<String>, StagedFile>,
}

impl TreeStage {
    /// Blocking. No target content is created until the lease is revalidated.
    /// Stage names use create-directory exclusivity, not path-based TempDir
    /// auto-removal. If a new object's identity cannot be captured, leave it.
    pub(super) fn new(lease: DestinationLease, tree: bool) -> Reply<Self> {
        lease.verify()?;
        require_absent(&lease)?;
        let prefix = if tree {
            ".nexaterm-tree-"
        } else {
            ".nexaterm-download-"
        };
        for _ in 0..8 {
            let name = format!("{prefix}{:032x}", rand::random::<u128>());
            let parent_path = lease.canonical_parent();
            match mkdir(&lease.parent, parent_path, &name) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(_) => return Err("无法在原目标父目录独占创建暂存目录。".into()),
            }
            let path = parent_path.join(&name);
            let root = open_stage_root(&lease, &name).map_err(|_| residue(&path, STAGE_CHANGED))?;
            let identity = DirectoryId::read(&root).map_err(|_| residue(&path, STAGE_CHANGED))?;
            let stage = Self {
                lease,
                stage_name: name,
                root,
                identity,
                directories: BTreeMap::from([(Vec::new(), identity)]),
                files: BTreeMap::new(),
            };
            if let Err(reason) = stage
                .verify_root()
                .and_then(|_| require_absent(&stage.lease))
            {
                return Err(stage.with_cleanup_error(reason));
            }
            return Ok(stage);
        }
        Err("无法分配独占暂存目录名称。".into())
    }

    #[cfg(test)]
    fn root_path(&self) -> PathBuf {
        self.path()
    }

    fn path(&self) -> PathBuf {
        self.lease.canonical_parent().join(&self.stage_name)
    }

    fn verify_root(&self) -> Reply<()> {
        self.lease.verify()?;
        self.identity
            .verify(&self.root)
            .map_err(|_| STAGE_CHANGED)?;
        let current = open_stage_root(&self.lease, &self.stage_name).map_err(|_| STAGE_CHANGED)?;
        self.identity
            .verify(&current)
            .map_err(|_| STAGE_CHANGED.into())
    }

    fn directory(&self, relative: &[String]) -> Reply<DirAccess> {
        self.verify_root()?;
        let mut chain = vec![self.root.try_clone().map_err(|_| STAGE_UNAVAILABLE)?];
        let mut path = self.path();
        for (index, leaf) in relative.iter().enumerate() {
            let identity = self
                .directories
                .get(&relative[..=index])
                .ok_or(STAGE_CHANGED)?;
            let child = open_child(
                chain.last().expect("parent"),
                &path,
                leaf,
                Some(Kind::Directory),
            )
            .map_err(|_| STAGE_CHANGED)?;
            identity.verify(&child).map_err(|_| STAGE_CHANGED)?;
            path.push(leaf);
            chain.push(child);
        }
        Ok(DirAccess {
            _chain: chain,
            path,
        })
    }

    fn parts(relative: &[String]) -> Reply<(&str, &[String])> {
        let (leaf, parent) = relative.split_last().ok_or(STAGE_CHANGED)?;
        if relative
            .iter()
            .any(|part| !valid_leaf(part) || !ordinary_windows_leaf(part))
        {
            return Err("暂存路径名称无效。".into());
        }
        Ok((leaf.as_str(), parent))
    }

    pub(super) fn reserve_dir(&mut self, relative: &[String]) -> Reply<()> {
        let (leaf, parent) = Self::parts(relative)?;
        let dir = self.directory(parent)?;
        mkdir(dir.file(), &dir.path, leaf)
            .map_err(|_| "无法独占创建暂存子目录，可能存在本地名称冲突。")?;
        let child = open_child(dir.file(), &dir.path, leaf, Some(Kind::Directory))
            .map_err(|_| STAGE_CHANGED)?;
        let identity = DirectoryId::read(&child).map_err(|_| STAGE_CHANGED)?;
        self.directories.insert(relative.to_vec(), identity);
        Ok(())
    }

    pub(super) fn reserve_file(&mut self, relative: &[String], length: u64) -> Reply<File> {
        let (leaf, parent) = Self::parts(relative)?;
        let dir = self.directory(parent)?;
        let file = open_write(dir.file(), &dir.path, leaf, true)
            .map_err(|_| "无法独占创建暂存文件，可能存在本地名称冲突。")?;
        let identity = Identity::from_file(&file).map_err(|_| STAGE_CHANGED)?;
        self.files
            .insert(relative.to_vec(), StagedFile { identity, length });
        Ok(file)
    }

    pub(super) fn reserve_payload(&mut self, length: u64) -> Reply<File> {
        self.reserve_file(&[PAYLOAD.into()], length)
    }

    pub(super) fn open_file(&self, relative: &[String]) -> Reply<File> {
        let (leaf, parent) = Self::parts(relative)?;
        let expected = self.files.get(relative).ok_or(STAGE_CHANGED)?;
        let dir = self.directory(parent)?;
        let opened = open_write(dir.file(), &dir.path, leaf, false).map_err(|_| STAGE_CHANGED)?;
        // Check the actual handle before any bytes are written. Do not
        // truncate a path, follow its links, or open an unchecked replacement.
        expected
            .identity
            .same_object(&opened)
            .map_err(|_| STAGE_CHANGED)?;
        if opened.metadata().map_err(|_| STAGE_CHANGED)?.len() != 0 {
            return Err(STAGE_CHANGED.into());
        }
        Ok(opened)
    }

    fn check_file(&self, relative: &[String], publication: bool) -> Reply<(DirAccess, File)> {
        let (leaf, parent) = Self::parts(relative)?;
        let expected = self.files.get(relative).ok_or(STAGE_CHANGED)?;
        let dir = self.directory(parent)?;
        let file =
            open_child(dir.file(), &dir.path, leaf, Some(Kind::File)).map_err(|_| STAGE_CHANGED)?;
        expected
            .identity
            .same_object(&file)
            .map_err(|_| STAGE_CHANGED)?;
        if publication && file.metadata().map_err(|_| STAGE_CHANGED)?.len() != expected.length {
            return Err(STAGE_CHANGED.into());
        }
        Ok((dir, file))
    }

    fn verify_all(&self, publication: bool) -> Reply<()> {
        for relative in self.directories.keys() {
            let dir = self.directory(relative)?;
            let expected: BTreeSet<&str> = self
                .directories
                .keys()
                .chain(self.files.keys())
                .filter(|path| path.len() == relative.len() + 1 && path.starts_with(relative))
                .map(|path| path.last().expect("child").as_str())
                .collect();
            let mut left = expected;
            // Reject the first unplanned name. Bound time/memory by the
            // reviewed manifest, rather than enumerating attacker-sized data.
            visit_names(dir.file(), &dir.path, &mut |name| {
                if matches!(name, "." | "..") || left.remove(name) {
                    Ok(())
                } else {
                    Err(STAGE_CHANGED.into())
                }
            })
            .map_err(|_| STAGE_CHANGED)?;
            if !left.is_empty() {
                return Err(STAGE_CHANGED.into());
            }
        }
        for relative in self.files.keys() {
            self.check_file(relative, publication)?;
        }
        Ok(())
    }

    /// Explicit best-effort cleanup of recorded, still-observed objects only.
    /// If the parent/stage/manifest is changed or uncertain, leave residue
    /// rather than recursively removing unfamiliar paths.
    pub(super) fn cleanup(mut self) -> Reply<()> {
        let path = self.path();
        self.cleanup_checked()
            .map_err(|reason| residue(&path, &reason))?;
        // Windows disposition removes the object once our final guard closes.
        // Keep the original parent leased and verify the old spelling is now
        // absent. A new foreign object there is never removed.
        let Self {
            lease,
            root,
            stage_name,
            ..
        } = self;
        drop(root);
        lease
            .verify()
            .and_then(|_| stage_absent(&lease, &stage_name))
            .map_err(|reason| residue(&path, &reason))
    }

    fn cleanup_checked(&mut self) -> Reply<()> {
        self.verify_all(false)?;
        for relative in self.files.keys().cloned().collect::<Vec<_>>() {
            let (leaf, _) = Self::parts(&relative)?;
            let (dir, file) = self.check_file(&relative, false)?;
            remove_checked(&dir, leaf, file, false)?;
            self.files.remove(&relative);
        }
        let mut dirs: Vec<_> = self
            .directories
            .keys()
            .filter(|path| !path.is_empty())
            .cloned()
            .collect();
        dirs.sort_by_key(|path| std::cmp::Reverse(path.len()));
        for relative in dirs {
            let (leaf, parent) = Self::parts(&relative)?;
            let dir = self.directory(parent)?;
            let child = open_child(dir.file(), &dir.path, leaf, Some(Kind::Directory))
                .map_err(|_| STAGE_CHANGED)?;
            self.directories[&relative]
                .verify(&child)
                .map_err(|_| STAGE_CHANGED)?;
            remove_checked(&dir, leaf, child, true)?;
            self.directories.remove(&relative);
        }
        self.verify_root()?;
        // RMDIR is non-recursive and rejects unexpected entries that arrive
        // during cleanup. No automatic walk of the changed tree.
        remove_root(&self.lease, &self.stage_name, self.identity)?;
        Ok(())
    }

    pub(super) fn with_cleanup_error(self, mut reason: String) -> String {
        if let Err(cleanup) = self.cleanup() {
            reason.push(' ');
            reason.push_str(&cleanup);
        }
        reason
    }

    /// One atomic no-replace rename of the fully populated tree. Filesystem
    /// object comparison and rename are separate on supported Unix systems.
    /// Never fall back to recursive copy/overwrite.
    pub(super) fn publish(self) -> Reply<()> {
        if let Err(reason) = self.verify_all(true).and_then(|_| self.verify_root()) {
            return Err(self.with_cleanup_error(reason));
        }
        #[cfg(unix)]
        let result = rename_new(
            &self.lease.parent,
            self.lease.canonical_parent(),
            OsStr::new(&self.stage_name),
            &self.lease,
        );
        #[cfg(windows)]
        let result = (|| -> io::Result<()> {
            let source = super::windows_stage::open_delete(&self.path())?;
            self.identity
                .verify(&source)
                .map_err(|_| io::ErrorKind::InvalidData)?;
            self.lease
                .verify()
                .map_err(|_| io::ErrorKind::InvalidData)?;
            super::windows_stage::rename_no_replace(&source, &self.lease.parent, self.lease.leaf())
        })();
        match result {
            Ok(()) => self
                .lease
                .verify()
                .and_then(|_| open_published(&self.lease, true))
                .and_then(|target| self.identity.verify(&target))
                .map_err(|_| {
                    "目录提交已返回成功，但原目标身份复核失败，请核对；不会自动重试。".into()
                }),
            // No old-path destructor after successful rename.
            Err(error) => {
                let reason = publish_error(&self.lease, error);
                Err(self.with_cleanup_error(reason))
            }
        }
    }

    pub(super) fn publish_payload(mut self) -> Reply<()> {
        let relative = [PAYLOAD.to_owned()];
        if let Err(reason) = self.verify_all(true) {
            return Err(self.with_cleanup_error(reason));
        }
        let (dir, file) = match self.check_file(&relative, true) {
            Ok(value) => value,
            Err(reason) => return Err(self.with_cleanup_error(reason)),
        };
        #[cfg(unix)]
        let result = rename_new(dir.file(), &dir.path, OsStr::new(PAYLOAD), &self.lease);
        #[cfg(unix)]
        drop(file);
        #[cfg(windows)]
        let result = (|| -> io::Result<()> {
            // The checked read handle does not share DELETE. Reopen with
            // DELETE access and recompare the actual object before rename.
            drop(file);
            let source = super::windows_stage::open_delete(&dir.path.join(PAYLOAD))?;
            self.files[relative.as_slice()]
                .identity
                .same_object(&source)
                .map_err(|_| io::ErrorKind::InvalidData)?;
            if source.metadata()?.len() != self.files[relative.as_slice()].length {
                return Err(io::ErrorKind::InvalidData.into());
            }
            self.lease
                .verify()
                .map_err(|_| io::ErrorKind::InvalidData)?;
            super::windows_stage::rename_no_replace(&source, &self.lease.parent, self.lease.leaf())
        })();
        drop(dir);
        match result {
            Ok(()) => {
                let expected = &self.files[relative.as_slice()];
                let verified = self
                    .lease
                    .verify()
                    .and_then(|_| open_published(&self.lease, false))
                    .and_then(|file| {
                        expected.identity.same_object(&file)?;
                        if file.metadata().map_err(|_| STAGE_CHANGED)?.len() != expected.length {
                            return Err(STAGE_CHANGED.into());
                        }
                        Ok(())
                    });
                self.files.remove(relative.as_slice());
                let cleanup = self.cleanup();
                match (verified, cleanup) {
                    (Ok(()), Ok(())) => Ok(()),
                    (Ok(()), Err(reason)) => Err(format!("目标文件已发布；{reason}")),
                    (Err(_), Ok(())) => Err(
                        "文件提交已返回成功，但原目标身份复核失败，请核对；不会自动重试。".into(),
                    ),
                    (Err(_), Err(reason)) => Err(format!(
                        "文件提交已返回成功，但原目标身份复核失败；{reason}"
                    )),
                }
            }
            Err(error) => {
                let reason = publish_error(&self.lease, error);
                Err(self.with_cleanup_error(reason))
            }
        }
    }
}

fn residue(path: &Path, reason: &str) -> String {
    format!("{reason} 无法确认安全清理；本地可能留有暂存对象，请核对原父目录：{path:?}。")
}

fn publish_error(lease: &DestinationLease, error: io::Error) -> String {
    if error.kind() == io::ErrorKind::InvalidData {
        STAGE_CHANGED.into()
    } else if error.kind() == io::ErrorKind::AlreadyExists
        || matches!(require_absent(lease), Err(reason) if reason == OCCUPIED)
    {
        OCCUPIED.into()
    } else {
        // Keep the native OS error available (not a path or payload) to
        // distinguish unsupported filesystems, sharing, permission and API
        // errors; do not retry or attempt a different rename.
        let mut reason =
            "无法无覆盖提交下载；目标文件系统可能不支持，请核对，不会自动重试。".to_owned();
        if let Some(code) = error.raw_os_error() {
            reason.push_str(&format!(" (OS error {code})"));
        }
        reason
    }
}

fn stage_absent(lease: &DestinationLease, name: &str) -> Reply<()> {
    #[cfg(unix)]
    let result = rustix::fs::statat(&lease.parent, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW)
        .map(|_| ())
        .map_err(io::Error::from);
    #[cfg(windows)]
    let result = fs::symlink_metadata(lease.canonical_parent().join(name)).map(|_| ());
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        _ => Err(STAGE_CHANGED.into()),
    }
}

#[cfg(unix)]
fn open_published(lease: &DestinationLease, directory: bool) -> Reply<File> {
    use rustix::fs::{AtFlags, FileType, Mode, OFlags, fstat, openat, statat};
    let expected_kind = if directory {
        FileType::Directory
    } else {
        FileType::RegularFile
    };
    let before = statat(&lease.parent, lease.leaf(), AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|_| STAGE_CHANGED)?;
    if FileType::from_raw_mode(before.st_mode) != expected_kind {
        return Err(STAGE_CHANGED.into());
    }
    let mut flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    if directory {
        flags |= OFlags::DIRECTORY;
    }
    let file = File::from(
        openat(&lease.parent, lease.leaf(), flags, Mode::empty()).map_err(|_| STAGE_CHANGED)?,
    );
    let after = fstat(&file).map_err(|_| STAGE_CHANGED)?;
    if (before.st_dev, before.st_ino) != (after.st_dev, after.st_ino)
        || FileType::from_raw_mode(after.st_mode) != expected_kind
    {
        return Err(STAGE_CHANGED.into());
    }
    Ok(file)
}

#[cfg(windows)]
fn open_published(lease: &DestinationLease, directory: bool) -> Reply<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    if directory {
        return super::local_destination::open_parent(&lease.target(), true);
    }
    fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(lease.target())
        .map_err(|_| STAGE_CHANGED.into())
}

fn require_absent(lease: &DestinationLease) -> Reply<()> {
    lease.verify()?;
    #[cfg(unix)]
    let result = rustix::fs::statat(
        &lease.parent,
        lease.leaf(),
        rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
    )
    .map(|_| ())
    .map_err(io::Error::from);
    #[cfg(windows)]
    let result = fs::symlink_metadata(lease.target()).map(|_| ());
    match result {
        Ok(_) => Err(OCCUPIED.into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err("无法检查原本地目标。".into()),
    }
}

#[cfg(unix)]
fn open_stage_root(lease: &DestinationLease, name: &str) -> Reply<File> {
    open_child(
        &lease.parent,
        lease.canonical_parent(),
        name,
        Some(Kind::Directory),
    )
}

#[cfg(windows)]
fn open_stage_root(lease: &DestinationLease, name: &str) -> Reply<File> {
    // Root handle needs delete sharing for its final handle-based rename/disposition.
    // The destination parent itself is held without delete sharing.
    super::local_destination::open_parent(&lease.canonical_parent().join(name), true)
}

#[cfg(unix)]
fn mkdir(parent: &File, _path: &Path, leaf: &str) -> io::Result<()> {
    use rustix::fs::{Mode, mkdirat};
    mkdirat(parent, leaf, Mode::RUSR | Mode::WUSR | Mode::XUSR).map_err(io::Error::from)
}

#[cfg(windows)]
fn mkdir(_parent: &File, path: &Path, leaf: &str) -> io::Result<()> {
    fs::create_dir(path.join(leaf))
}

#[cfg(unix)]
fn open_write(parent: &File, _path: &Path, leaf: &str, create: bool) -> io::Result<File> {
    use rustix::fs::{AtFlags, FileType, Mode, OFlags, openat, statat};
    let mut flags = OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    if create {
        flags |= OFlags::CREATE | OFlags::EXCL;
    } else {
        let attrs = statat(parent, leaf, AtFlags::SYMLINK_NOFOLLOW).map_err(io::Error::from)?;
        if FileType::from_raw_mode(attrs.st_mode) != FileType::RegularFile {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    openat(parent, leaf, flags, Mode::RUSR | Mode::WUSR)
        .map(File::from)
        .map_err(io::Error::from)
}

#[cfg(windows)]
fn open_write(_parent: &File, path: &Path, leaf: &str, create: bool) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};
    fs::OpenOptions::new()
        .write(true)
        .create_new(create)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path.join(leaf))
}

#[cfg(unix)]
fn remove_checked(dir: &DirAccess, leaf: &str, file: File, directory: bool) -> Reply<()> {
    use rustix::fs::{AtFlags, unlinkat};
    let result = unlinkat(
        dir.file(),
        leaf,
        if directory {
            AtFlags::REMOVEDIR
        } else {
            AtFlags::empty()
        },
    );
    drop(file);
    result.map_err(|_| STAGE_CHANGED.into())
}

#[cfg(windows)]
fn remove_checked(dir: &DirAccess, leaf: &str, file: File, _directory: bool) -> Reply<()> {
    let expected = Identity::from_file(&file).map_err(|_| STAGE_CHANGED)?;
    drop(file);
    let delete =
        super::windows_stage::open_delete(&dir.path.join(leaf)).map_err(|_| STAGE_CHANGED)?;
    expected.same_object(&delete).map_err(|_| STAGE_CHANGED)?;
    // Mark that exact object for disposition. Directories must be empty.
    super::windows_stage::delete(&delete).map_err(|_| STAGE_CHANGED.into())
}

#[cfg(unix)]
fn remove_root(lease: &DestinationLease, name: &str, _identity: DirectoryId) -> Reply<()> {
    rustix::fs::unlinkat(&lease.parent, name, rustix::fs::AtFlags::REMOVEDIR)
        .map_err(|_| STAGE_CHANGED.into())
}

#[cfg(windows)]
fn remove_root(lease: &DestinationLease, name: &str, identity: DirectoryId) -> Reply<()> {
    let delete = super::windows_stage::open_delete(&lease.canonical_parent().join(name))
        .map_err(|_| STAGE_CHANGED)?;
    identity.verify(&delete).map_err(|_| STAGE_CHANGED)?;
    super::windows_stage::delete(&delete).map_err(|_| STAGE_CHANGED.into())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn rename_new(
    from: &File,
    _from_path: &Path,
    leaf: &OsStr,
    lease: &DestinationLease,
) -> io::Result<()> {
    use rustix::fs::{RenameFlags, renameat_with};
    renameat_with(
        from,
        leaf,
        &lease.parent,
        lease.leaf(),
        RenameFlags::NOREPLACE,
    )
    .map_err(io::Error::from)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn rename_new(
    _from: &File,
    _from_path: &Path,
    _leaf: &OsStr,
    _lease: &DestinationLease,
) -> io::Result<()> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos", windows)))]
mod tests {
    use super::super::LocalDestinationStamp;
    use super::*;
    use std::{fs, io::Write};

    fn stage(path: &Path, tree: bool) -> Reply<TreeStage> {
        TreeStage::new(LocalDestinationStamp::capture(path)?.open()?, tree)
    }

    fn put(stage: &mut TreeStage, relative: &[String], data: &[u8]) {
        stage
            .reserve_file(relative, data.len() as u64)
            .unwrap()
            .write_all(data)
            .unwrap();
    }

    #[test]
    fn does_not_replace_existing_empty_directory_at_publish() {
        let sandbox = tempfile::tempdir().unwrap();
        let final_path = sandbox.path().join("selected");
        let mut stage = stage(&final_path, true).unwrap();
        put(&mut stage, &["data.bin".into()], b"stage");
        let stage_path = stage.root_path();
        fs::create_dir(&final_path).unwrap();
        assert_eq!(stage.publish().unwrap_err(), OCCUPIED);
        assert!(final_path.is_dir());
        assert_eq!(fs::read_dir(&final_path).unwrap().count(), 0);
        assert!(!stage_path.exists());
    }

    #[test]
    fn successful_publish_and_cancel_keep_distinct_topologies() {
        let sandbox = tempfile::tempdir().unwrap();
        let final_path = sandbox.path().join("selected");
        let mut staged = stage(&final_path, true).unwrap();
        let stage_path = staged.root_path();
        staged.reserve_dir(&["empty".into()]).unwrap();
        staged.reserve_dir(&["Files".into()]).unwrap();
        put(&mut staged, &["Files".into(), "x".into()], b"one");
        assert!(!final_path.exists());
        staged.publish().unwrap();
        assert!(!stage_path.exists());
        assert!(final_path.join("empty").is_dir());
        assert_eq!(fs::read_dir(final_path.join("empty")).unwrap().count(), 0);
        assert_eq!(fs::read(final_path.join("Files/x")).unwrap(), b"one");

        let cancelled = sandbox.path().join("cancelled");
        let mut staged = stage(&cancelled, true).unwrap();
        let stage_path = staged.root_path();
        put(&mut staged, &["data.bin".into()], b"partial");
        staged.cleanup().unwrap();
        assert!(!stage_path.exists());
        assert!(!cancelled.exists());
    }

    #[test]
    fn payload_publish_and_collision_preserve_exact_file_and_stage() {
        let sandbox = tempfile::tempdir().unwrap();
        let final_path = sandbox.path().join("selected.bin");
        let mut staged = stage(&final_path, false).unwrap();
        let root = staged.root_path();
        staged
            .reserve_payload(3)
            .unwrap()
            .write_all(b"one")
            .unwrap();
        staged.publish_payload().unwrap();
        assert_eq!(fs::read(&final_path).unwrap(), b"one");
        assert!(!root.exists());

        let occupied = sandbox.path().join("occupied.bin");
        let mut staged = stage(&occupied, false).unwrap();
        let root = staged.root_path();
        staged
            .reserve_payload(3)
            .unwrap()
            .write_all(b"two")
            .unwrap();
        fs::write(&occupied, b"foreign").unwrap();
        assert_eq!(staged.publish_payload().unwrap_err(), OCCUPIED);
        assert_eq!(fs::read(&occupied).unwrap(), b"foreign");
        assert!(!root.exists());
        assert_eq!(fs::read(&final_path).unwrap(), b"one");
    }

    #[cfg(windows)]
    #[test]
    fn active_destination_parent_cannot_move_during_native_relative_publish() {
        let sandbox = tempfile::tempdir().unwrap();
        let parent = sandbox.path().join("parent");
        let relocated = sandbox.path().join("relocated");
        fs::create_dir(&parent).unwrap();
        let final_path = parent.join("selected");
        let mut staged = stage(&final_path, true).unwrap();
        put(&mut staged, &["data".into()], b"one");
        assert!(fs::rename(&parent, &relocated).is_err());
        assert!(!relocated.exists());
        staged.publish().unwrap();
        assert_eq!(fs::read(final_path.join("data")).unwrap(), b"one");
        // Dropping the active lease releases the guard; it isn't a permanent
        // restriction or a path-dependent retry.
        fs::rename(&parent, &relocated).unwrap();
        assert_eq!(fs::read(relocated.join("selected/data")).unwrap(), b"one");
    }

    #[test]
    fn preserves_preexisting_destination_file() {
        let sandbox = tempfile::tempdir().unwrap();
        let final_path = sandbox.path().join("selected");
        fs::write(&final_path, b"sentinel").unwrap();
        assert!(matches!(stage(&final_path, true), Err(reason) if reason == OCCUPIED));
        assert_eq!(fs::read(final_path).unwrap(), b"sentinel");
        assert_eq!(fs::read_dir(sandbox.path()).unwrap().count(), 1);
    }

    #[test]
    fn unplanned_stage_child_is_neither_published_nor_recursively_removed() {
        let temp = tempfile::tempdir().unwrap();
        let final_path = temp.path().join("dest");
        let mut staged = stage(&final_path, true).unwrap();
        put(&mut staged, &["own".into()], b"own");
        let root = staged.root_path();
        fs::write(root.join("external"), b"keep").unwrap();
        assert!(staged.publish().is_err());
        assert!(!final_path.exists());
        assert_eq!(fs::read(root.join("external")).unwrap(), b"keep");
        assert_eq!(fs::read(root.join("own")).unwrap(), b"own");
    }

    #[test]
    fn replaced_staged_file_is_never_reopened_or_removed() {
        let temp = tempfile::tempdir().unwrap();
        let final_path = temp.path().join("dest");
        let mut staged = stage(&final_path, true).unwrap();
        let leaf = ["own".into()];
        drop(staged.reserve_file(&leaf, 4).unwrap());
        let root = staged.root_path();
        fs::rename(root.join("own"), temp.path().join("original")).unwrap();
        fs::write(root.join("own"), b"keep").unwrap();
        assert!(staged.open_file(&leaf).is_err());
        assert!(staged.cleanup().is_err());
        assert_eq!(fs::read(root.join("own")).unwrap(), b"keep");
        assert!(temp.path().join("original").exists());
        assert!(!final_path.exists());
    }

    #[test]
    fn abandoned_file_and_tree_stage_drop_preserves_unknown_children_and_residue() {
        // Dropping an unfinished worker is NOT a cleanup authorization.
        // Actual private local fixture: no pathname destructor may recurse
        // into an unfamiliar child or claim a clean cancellation.
        for tree in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let final_path = temp.path().join("never-published");
            let mut staged = stage(&final_path, tree).unwrap();
            if tree {
                put(&mut staged, &["own".into()], b"owned");
            } else {
                staged
                    .reserve_payload(5)
                    .unwrap()
                    .write_all(b"owned")
                    .unwrap();
            }
            let root = staged.root_path();
            fs::create_dir(root.join("external")).unwrap();
            fs::write(root.join("external/keep"), b"foreign").unwrap();
            drop(staged);
            assert!(!final_path.exists());
            assert_eq!(fs::read(root.join("external/keep")).unwrap(), b"foreign");
            assert_eq!(
                fs::read(root.join(if tree { "own" } else { PAYLOAD })).unwrap(),
                b"owned"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn abandoned_stage_drop_does_not_touch_replacement_parent_or_root() {
        for replace_parent in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let parent = temp.path().join("selected-parent");
            fs::create_dir(&parent).unwrap();
            let final_path = parent.join("never-published");
            let mut staged = stage(&final_path, false).unwrap();
            staged
                .reserve_payload(5)
                .unwrap()
                .write_all(b"owned")
                .unwrap();
            let old_name = staged.root_path();
            let renamed = temp.path().join("original");
            let original_stage = if replace_parent {
                fs::rename(&parent, &renamed).unwrap();
                fs::create_dir(&parent).unwrap();
                renamed.join(old_name.file_name().unwrap())
            } else {
                fs::rename(&old_name, &renamed).unwrap();
                renamed
            };
            fs::create_dir(&old_name).unwrap();
            fs::write(old_name.join(PAYLOAD), b"foreign").unwrap();
            drop(staged); // deliberately do not call publish() or cleanup()
            assert_eq!(fs::read(old_name.join(PAYLOAD)).unwrap(), b"foreign");
            assert_eq!(fs::read(original_stage.join(PAYLOAD)).unwrap(), b"owned");
            assert!(!final_path.exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn parent_or_stage_root_replacement_is_not_cleaned_or_published() {
        for replace_parent in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let parent = temp.path().join("parent");
            fs::create_dir(&parent).unwrap();
            let final_path = parent.join("dest");
            let mut staged = stage(&final_path, false).unwrap();
            staged
                .reserve_payload(3)
                .unwrap()
                .write_all(b"own")
                .unwrap();
            let root = staged.root_path();
            if replace_parent {
                fs::rename(&parent, temp.path().join("old-parent")).unwrap();
                fs::create_dir(&parent).unwrap();
            } else {
                fs::rename(&root, temp.path().join("old-stage")).unwrap();
            }
            fs::create_dir(&root).unwrap();
            fs::write(root.join(PAYLOAD), b"external").unwrap();
            assert!(staged.publish_payload().is_err());
            assert_eq!(fs::read(root.join(PAYLOAD)).unwrap(), b"external");
            assert!(!final_path.exists());
        }
    }
}
