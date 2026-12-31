//! Reviewed create-new destination based on the same component-wise
//! no-follow approach as native MobaXterm import / local-tree manifest.
//! Preparation opens parent handles only, never creates a leaf or directory.
use super::{Creation, MAX_LOG_BYTES, Owner};
use std::{
    fs::File,
    io::{self, Write},
    path::{Component, Path, PathBuf},
};

const MAX_PATH_BYTES: usize = 4096;
const MAX_PATH_COMPONENTS: usize = 128;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PathError {
    Invalid,
    Unsafe,
    Exists,
    Changed,
    Unavailable(io::ErrorKind),
    ConsentRequired,
    InvalidLimit,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct CreateFailure {
    pub error: PathError,
    pub creation: Creation,
}
fn unavailable(error: impl Into<io::Error>) -> PathError {
    PathError::Unavailable(error.into().kind())
}
fn validate_path(path: &Path) -> Result<(), PathError> {
    let text = path.to_str().ok_or(PathError::Invalid)?;
    if !path.is_absolute()
        || path.file_name().is_none()
        || text.len() > MAX_PATH_BYTES
        || text.chars().any(char::is_control)
        || text.ends_with(std::path::MAIN_SEPARATOR)
        || path.components().count() > MAX_PATH_COMPONENTS
        || path
            .components()
            .any(|p| matches!(p, Component::ParentDir | Component::CurDir))
    {
        return Err(PathError::Invalid);
    }
    #[cfg(unix)]
    if text.split('/').any(|s| matches!(s, "." | "..")) {
        return Err(PathError::Invalid);
    }
    #[cfg(windows)]
    {
        use std::path::Prefix;
        // Same intentional supported subset as Moba import: normal local
        // drive path, no UNC/verbatim/device namespace or ADS.
        if !matches!(path.components().next(),Some(Component::Prefix(p)) if matches!(p.kind(),Prefix::Disk(_)))
            || text.ends_with('/')
            || text.split(['/', '\\']).any(|s| matches!(s, "." | ".."))
        {
            return Err(PathError::Invalid);
        }
        for part in path.components() {
            if let Component::Normal(leaf) = part {
                let leaf = leaf.to_str().ok_or(PathError::Invalid)?;
                let stem = leaf
                    .split('.')
                    .next()
                    .unwrap_or_default()
                    .trim_end()
                    .to_ascii_uppercase();
                if leaf.contains([':', '<', '>', '"', '|', '?', '*'])
                    || leaf.ends_with([' ', '.'])
                    || matches!(
                        stem.as_str(),
                        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
                    )
                    || ["COM", "LPT"].iter().any(|prefix| {
                        stem.strip_prefix(*prefix).is_some_and(|suffix| {
                            matches!(
                                suffix,
                                "1" | "2"
                                    | "3"
                                    | "4"
                                    | "5"
                                    | "6"
                                    | "7"
                                    | "8"
                                    | "9"
                                    | "¹"
                                    | "²"
                                    | "³"
                            )
                        })
                    })
                {
                    return Err(PathError::Invalid);
                }
            }
        }
    }
    Ok(())
}

/// Read-only preparation; invoke on a background thread. The exact selected
/// location and opened parent identities are retained for the review.
pub struct PreparedDestination {
    path: PathBuf,
    proof: ParentProof,
}
impl PreparedDestination {
    pub fn prepare(path: PathBuf) -> Result<Self, PathError> {
        validate_path(&path)?;
        let proof = ParentProof::prepare(&path)?;
        proof.verify_absent(&path)?;
        Ok(Self { path, proof })
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    /// A move-only, explicitly acknowledged path and byte limit. No new path
    /// may be substituted during admission or worker creation.
    pub fn review(
        self,
        owner: Owner,
        acknowledged: bool,
        limit: u64,
    ) -> Result<ReviewedDestination, PathError> {
        self.review_with_format(owner, acknowledged, limit, super::Format::Utf8)
    }

    /// The caller must show the exact format and byte limit in its review.
    pub fn review_with_format(
        self,
        owner: Owner,
        acknowledged: bool,
        limit: u64,
        format: super::Format,
    ) -> Result<ReviewedDestination, PathError> {
        if !acknowledged {
            return Err(PathError::ConsentRequired);
        }
        if limit == 0 || limit > MAX_LOG_BYTES {
            return Err(PathError::InvalidLimit);
        }
        Ok(ReviewedDestination {
            destination: self,
            owner,
            limit,
            format,
        })
    }
}
pub struct ReviewedDestination {
    destination: PreparedDestination,
    pub(super) owner: Owner,
    pub(super) limit: u64,
    pub(super) format: super::Format,
}
impl ReviewedDestination {
    pub fn path(&self) -> &Path {
        self.destination.path()
    }
    pub fn owner(&self) -> Owner {
        self.owner
    }
    pub fn limit(&self) -> u64 {
        self.limit
    }
    pub fn format(&self) -> super::Format {
        self.format
    }
    pub(super) fn create(self) -> Result<PinnedFile, CreateFailure> {
        let PreparedDestination { path, proof } = self.destination;
        proof.verify_absent(&path).map_err(|error| CreateFailure {
            error,
            creation: Creation::NotCreated,
        })?;
        let file = proof.create_leaf(&path)?;
        let identity = leaf_identity(&file).map_err(|error| CreateFailure {
            error,
            creation: Creation::Created,
        })?;
        let pinned = PinnedFile {
            file,
            proof,
            path,
            identity,
        };
        pinned.verify().map_err(|error| CreateFailure {
            error,
            creation: Creation::Created,
        })?;
        Ok(pinned)
    }
}
pub(super) struct PinnedFile {
    file: File,
    proof: ParentProof,
    path: PathBuf,
    identity: Identity,
}
impl PinnedFile {
    fn verify(&self) -> Result<(), PathError> {
        self.proof.verify()?;
        self.proof.verify_leaf(&self.path, self.identity)?;
        if leaf_identity(&self.file)? != self.identity {
            return Err(PathError::Changed);
        }
        Ok(())
    }
}
#[derive(Debug)]
struct PathWriteError(PathError);
impl std::fmt::Display for PathWriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "reviewed log destination invalid: {:?}", self.0)
    }
}
impl std::error::Error for PathWriteError {}
pub(super) fn write_path_error(e: &io::Error) -> Option<PathError> {
    e.get_ref()?.downcast_ref::<PathWriteError>().map(|e| e.0)
}
impl Write for PinnedFile {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        // Do not keep writing to a directory/file once changed namespace has
        // been observed. On Unix an equally privileged actor can still rename
        // the already opened inode between this check and write.
        self.verify()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, PathWriteError(e)))?;
        self.file.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.verify()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, PathWriteError(e)))?;
        self.file.flush()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Identity(u64, u64);
// dev_t differs across native Unix targets (including signed macOS dev_t).
#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
fn stat_identity(meta: &rustix::fs::Stat) -> Identity {
    Identity(meta.st_dev as u64, meta.st_ino as u64)
}

#[cfg(unix)]
struct ParentProof {
    root: File,
    children: Vec<(std::ffi::OsString, File, Identity)>,
}
#[cfg(unix)]
impl ParentProof {
    fn parent(&self) -> &File {
        self.children.last().map_or(&self.root, |(_, f, _)| f)
    }
    fn prepare(path: &Path) -> Result<Self, PathError> {
        use rustix::fs::{AtFlags, FileType, Mode, OFlags, fstat, open, openat, statat};
        let flags = OFlags::RDONLY
            | OFlags::DIRECTORY
            | OFlags::NOFOLLOW
            | OFlags::NONBLOCK
            | OFlags::CLOEXEC;
        let root = File::from(open("/", flags, Mode::empty()).map_err(unavailable)?);
        let mut proof = Self {
            root,
            children: vec![],
        };
        for component in path.parent().ok_or(PathError::Invalid)?.components() {
            let Component::Normal(name) = component else {
                continue;
            };
            let parent = proof.parent();
            let before = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW).map_err(unavailable)?;
            if FileType::from_raw_mode(before.st_mode) != FileType::Directory {
                return Err(PathError::Unsafe);
            }
            let file = File::from(openat(parent, name, flags, Mode::empty()).map_err(unavailable)?);
            let after = fstat(&file).map_err(unavailable)?;
            if FileType::from_raw_mode(after.st_mode) != FileType::Directory
                || (before.st_dev, before.st_ino) != (after.st_dev, after.st_ino)
            {
                return Err(PathError::Changed);
            }
            let identity = stat_identity(&after);
            proof.children.push((name.to_owned(), file, identity));
        }
        proof.verify()?;
        Ok(proof)
    }
    fn verify(&self) -> Result<(), PathError> {
        use rustix::fs::{AtFlags, FileType, statat};
        let mut parent = &self.root;
        for (name, file, expected) in &self.children {
            let found =
                statat(parent, name, AtFlags::SYMLINK_NOFOLLOW).map_err(|_| PathError::Changed)?;
            if FileType::from_raw_mode(found.st_mode) != FileType::Directory
                || stat_identity(&found) != *expected
            {
                return Err(PathError::Changed);
            }
            parent = file;
        }
        Ok(())
    }
    fn verify_absent(&self, path: &Path) -> Result<(), PathError> {
        use rustix::{
            fs::{AtFlags, statat},
            io::Errno,
        };
        self.verify()?;
        match statat(
            self.parent(),
            path.file_name().ok_or(PathError::Invalid)?,
            AtFlags::SYMLINK_NOFOLLOW,
        ) {
            Ok(_) => Err(PathError::Exists),
            Err(Errno::NOENT) => Ok(()),
            Err(e) => Err(unavailable(e)),
        }
    }
    fn create_leaf(&self, path: &Path) -> Result<File, CreateFailure> {
        use rustix::{
            fs::{Mode, OFlags, fchmod, openat},
            io::Errno,
        };
        let leaf = path.file_name().ok_or(CreateFailure {
            error: PathError::Invalid,
            creation: Creation::NotCreated,
        })?;
        let flags = OFlags::WRONLY
            | OFlags::CREATE
            | OFlags::EXCL
            | OFlags::NOFOLLOW
            | OFlags::NONBLOCK
            | OFlags::CLOEXEC;
        let mode = Mode::RUSR | Mode::WUSR;
        let file =
            File::from(
                openat(self.parent(), leaf, flags, mode).map_err(|e| CreateFailure {
                    error: if e == Errno::EXIST {
                        PathError::Exists
                    } else {
                        unavailable(e)
                    },
                    creation: if e == Errno::EXIST {
                        Creation::NotCreated
                    } else {
                        Creation::MayHaveCreated
                    },
                })?,
            );
        // Exact restrictive mode; initial create cannot be broader even
        // under a permissive umask. No modification of preexisting files.
        fchmod(&file, mode).map_err(|e| CreateFailure {
            error: unavailable(e),
            creation: Creation::Created,
        })?;
        Ok(file)
    }
    fn verify_leaf(&self, path: &Path, identity: Identity) -> Result<(), PathError> {
        use rustix::fs::{AtFlags, FileType, statat};
        let meta = statat(
            self.parent(),
            path.file_name().ok_or(PathError::Invalid)?,
            AtFlags::SYMLINK_NOFOLLOW,
        )
        .map_err(|_| PathError::Changed)?;
        if FileType::from_raw_mode(meta.st_mode) != FileType::RegularFile
            || stat_identity(&meta) != identity
            || meta.st_nlink != 1
            || meta.st_mode & 0o777 != 0o600
        {
            return Err(PathError::Changed);
        }
        Ok(())
    }
}
#[cfg(unix)]
fn leaf_identity(file: &File) -> Result<Identity, PathError> {
    use rustix::fs::{FileType, fstat};
    let meta = fstat(file).map_err(unavailable)?;
    if FileType::from_raw_mode(meta.st_mode) != FileType::RegularFile
        || meta.st_nlink != 1
        || meta.st_mode & 0o777 != 0o600
    {
        return Err(PathError::Unsafe);
    }
    Ok(stat_identity(&meta))
}

#[cfg(windows)]
struct ParentProof {
    directories: Vec<(PathBuf, File, Identity)>,
}
#[cfg(windows)]
fn windows_identity(file: &File, directory: bool) -> Result<Identity, PathError> {
    use std::{
        mem::MaybeUninit,
        os::windows::{fs::MetadataExt, io::AsRawHandle},
    };
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_TYPE_DISK, GetFileInformationByHandle, GetFileType,
    };
    // SAFETY: the owned File handle remains valid throughout these calls.
    if unsafe { GetFileType(file.as_raw_handle()) } != FILE_TYPE_DISK {
        return Err(PathError::Unsafe);
    }
    let metadata = file.metadata().map_err(unavailable)?;
    if metadata.file_attributes() & 0x400 != 0
        || if directory {
            !metadata.is_dir()
        } else {
            !metadata.is_file()
        }
    {
        return Err(PathError::Unsafe);
    }
    let mut info = MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
        return Err(unavailable(io::Error::last_os_error()));
    }
    // SAFETY: successful GetFileInformationByHandle initialized info.
    let info = unsafe { info.assume_init() };
    let id = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    if id == 0 || (!directory && info.nNumberOfLinks != 1) {
        return Err(PathError::Unsafe);
    }
    Ok(Identity(u64::from(info.dwVolumeSerialNumber), id))
}
#[cfg(windows)]
fn open_directory(path: &Path) -> Result<File, PathError> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
    };
    // Existing native Moba import approach: hold ancestor handles, deny
    // share-delete/write so ancestors cannot be renamed or converted to
    // reparse points while this review/capture owns them.
    std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(unavailable)
}
#[cfg(windows)]
impl ParentProof {
    fn prepare(path: &Path) -> Result<Self, PathError> {
        let mut directories = vec![];
        let mut prefix = PathBuf::new();
        for component in path.parent().ok_or(PathError::Invalid)?.components() {
            prefix.push(component.as_os_str());
            if matches!(component, Component::Prefix(_)) {
                continue;
            }
            let opened = open_directory(&prefix)?;
            let id = windows_identity(&opened, true)?;
            directories.push((prefix.clone(), opened, id));
        }
        let proof = Self { directories };
        proof.verify()?;
        Ok(proof)
    }
    fn verify(&self) -> Result<(), PathError> {
        for (path, held, expected) in &self.directories {
            if windows_identity(held, true)? != *expected
                || windows_identity(&open_directory(path)?, true)? != *expected
            {
                return Err(PathError::Changed);
            }
        }
        Ok(())
    }
    fn verify_absent(&self, path: &Path) -> Result<(), PathError> {
        self.verify()?;
        match std::fs::symlink_metadata(path) {
            Ok(_) => Err(PathError::Exists),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(unavailable(e)),
        }
    }
    fn create_leaf(&self, path: &Path) -> Result<File, CreateFailure> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
        };
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .map_err(|e| CreateFailure {
                error: if e.kind() == io::ErrorKind::AlreadyExists {
                    PathError::Exists
                } else {
                    PathError::Unavailable(e.kind())
                },
                creation: if e.kind() == io::ErrorKind::AlreadyExists {
                    Creation::NotCreated
                } else {
                    Creation::MayHaveCreated
                },
            })
    }
    fn verify_leaf(&self, path: &Path, identity: Identity) -> Result<(), PathError> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        // Reopen for read-only identity verification while sharing the
        // existing writer's write access. Its original share mode still
        // prevents other writers/deleters.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .map_err(unavailable)?;
        if windows_identity(&file, false)? != identity {
            return Err(PathError::Changed);
        }
        Ok(())
    }
}
#[cfg(windows)]
fn leaf_identity(file: &File) -> Result<Identity, PathError> {
    windows_identity(file, false)
}
