//! Strict explicitly selected ordinary local file paths. Shared by MobaXterm
//! preview and sealed metadata backup; no default path discovery.
use std::{
    fs::{File, Metadata},
    io::Read,
    path::{Component, Path},
};
use zeroize::Zeroizing;

const MAX_PATH: usize = 4096;
const MAX_PATH_COMPONENTS: usize = 128;
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SelectedFileError {
    InvalidPath,
    UnsafeFile,
    Unavailable,
    FileChanged,
    Limit,
}

pub(crate) struct OpenedPath {
    pub(crate) file: File,
    // Windows: keep ancestors opened without sharing delete during path-based creation.
    _ancestors: Vec<File>,
}
pub(crate) fn read_regular(
    path: &Path,
    extensions: &[&str],
    max: usize,
) -> Result<Zeroizing<Vec<u8>>, SelectedFileError> {
    validate_path(path, extensions)?;
    let parent_path = path.parent().ok_or(SelectedFileError::InvalidPath)?;
    let parent = open_path(parent_path, true)?;
    let parent_id = crate::external_desktop::object_identity(&parent.file)
        .map_err(|_| SelectedFileError::Unavailable)?;
    #[cfg(unix)]
    let mut opened = open_child(
        &parent.file,
        path.file_name().ok_or(SelectedFileError::InvalidPath)?,
        false,
    )?;
    // The Windows parent and ancestor handles remain open without sharing
    // delete until the chosen leaf was read and both identities rechecked.
    #[cfg(windows)]
    let mut opened = open_path(path, false)?.file;
    let file_id = crate::external_desktop::object_identity(&opened)
        .map_err(|_| SelectedFileError::Unavailable)?;
    let bytes = read_open_regular(&mut opened, max)?;
    let current_parent =
        open_path(parent_path, true).map_err(|_| SelectedFileError::FileChanged)?;
    let current_file = open_path(path, false).map_err(|_| SelectedFileError::FileChanged)?;
    if crate::external_desktop::object_identity(&current_parent.file)
        .map_err(|_| SelectedFileError::FileChanged)?
        != parent_id
        || crate::external_desktop::object_identity(&current_file.file)
            .map_err(|_| SelectedFileError::FileChanged)?
            != file_id
    {
        return Err(SelectedFileError::FileChanged);
    }
    Ok(bytes)
}
pub(crate) fn read_open_regular(
    file: &mut File,
    max: usize,
) -> Result<Zeroizing<Vec<u8>>, SelectedFileError> {
    let before = file
        .metadata()
        .map_err(|_| SelectedFileError::Unavailable)?;
    let size = usize::try_from(before.len()).map_err(|_| SelectedFileError::Limit)?;
    if size > max {
        return Err(SelectedFileError::Limit);
    }
    let mut bytes = Zeroizing::new(Vec::new());
    bytes
        .try_reserve_exact(size + 1)
        .map_err(|_| SelectedFileError::Limit)?;
    (&mut *file)
        .take(size as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| SelectedFileError::Unavailable)?;
    if bytes.len() != size
        || !same_read_metadata(
            &before,
            &file
                .metadata()
                .map_err(|_| SelectedFileError::Unavailable)?,
        )
    {
        return Err(SelectedFileError::FileChanged);
    }
    Ok(bytes)
}
pub(crate) fn validate_path(path: &Path, extensions: &[&str]) -> Result<(), SelectedFileError> {
    let text = path.to_str().ok_or(SelectedFileError::InvalidPath)?;
    if !path.is_absolute()
        || path.file_name().is_none()
        || text.len() > MAX_PATH
        || text.chars().any(char::is_control)
        || text.ends_with(std::path::MAIN_SEPARATOR)
        || text
            .split(['/', '\\'])
            .any(|part| matches!(part, "." | ".."))
        || path.components().count() > MAX_PATH_COMPONENTS
        || path.components().any(|part| part == Component::ParentDir)
        || !path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|ext| {
                extensions
                    .iter()
                    .any(|allowed| ext.eq_ignore_ascii_case(allowed))
            })
    {
        return Err(SelectedFileError::InvalidPath);
    }
    #[cfg(windows)]
    {
        use std::path::Prefix;
        if !matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
            || text.ends_with('/')
        {
            return Err(SelectedFileError::InvalidPath);
        }
        for part in path.components() {
            if let Component::Normal(leaf) = part {
                let leaf = leaf.to_str().ok_or(SelectedFileError::InvalidPath)?;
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
                    return Err(SelectedFileError::InvalidPath);
                }
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn open_path(
    path: &Path,
    leaf_directory: bool,
) -> Result<OpenedPath, SelectedFileError> {
    // 与 local_tree_manifest 相同的逐段 no-follow 策略，直接使用打开的父目录
    // 描述符，避免父目录和叶子被替换成 symlink/FIFO 后打开其目标。
    use rustix::fs::{Mode, OFlags, open};
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let mut parent = File::from(
        open("/", flags | OFlags::DIRECTORY, Mode::empty())
            .map_err(|_| SelectedFileError::Unavailable)?,
    );
    let mut parts = path
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .peekable();
    while let Some(name) = parts.next() {
        let last = parts.peek().is_none();
        let directory = leaf_directory || !last;
        let file = open_child(&parent, name, directory)?;
        if last {
            return Ok(OpenedPath {
                file,
                _ancestors: Vec::new(),
            });
        }
        parent = file;
    }
    if leaf_directory {
        Ok(OpenedPath {
            file: parent,
            _ancestors: Vec::new(),
        })
    } else {
        Err(SelectedFileError::InvalidPath)
    }
}

#[cfg(unix)]
fn open_child(
    parent: &File,
    name: &std::ffi::OsStr,
    directory: bool,
) -> Result<File, SelectedFileError> {
    use rustix::fs::{AtFlags, FileType, Mode, OFlags, fstat, openat, statat};
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let expected = if directory {
        FileType::Directory
    } else {
        FileType::RegularFile
    };
    let before = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|_| SelectedFileError::Unavailable)?;
    if FileType::from_raw_mode(before.st_mode) != expected {
        return Err(SelectedFileError::UnsafeFile);
    }
    let file = File::from(
        openat(
            parent,
            name,
            if directory {
                flags | OFlags::DIRECTORY
            } else {
                flags
            },
            Mode::empty(),
        )
        .map_err(|_| SelectedFileError::UnsafeFile)?,
    );
    let after = fstat(&file).map_err(|_| SelectedFileError::Unavailable)?;
    if FileType::from_raw_mode(after.st_mode) != expected
        || (before.st_dev, before.st_ino) != (after.st_dev, after.st_ino)
    {
        return Err(SelectedFileError::FileChanged);
    }
    Ok(file)
}
#[cfg(windows)]
pub(crate) fn open_path(
    path: &Path,
    leaf_directory: bool,
) -> Result<OpenedPath, SelectedFileError> {
    use std::{
        fs,
        os::windows::{
            fs::{MetadataExt, OpenOptionsExt},
            io::AsRawHandle,
        },
        path::PathBuf,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_TYPE_DISK,
        GetFileType,
    };
    // 逐段拒绝重解析点，保留目录句柄且不共享删除，避免路径替换。
    let mut directory_handles = Vec::new();
    let mut prefix = PathBuf::new();
    let mut components = path.components().peekable();
    while let Some(component) = components.next() {
        prefix.push(component.as_os_str());
        if matches!(component, Component::Prefix(_)) {
            continue;
        }
        let last = components.peek().is_none();
        let directory = leaf_directory || !last;
        let before = fs::symlink_metadata(&prefix).map_err(|_| SelectedFileError::Unavailable)?;
        let valid = |meta: &Metadata| {
            meta.file_attributes() & 0x400 == 0
                && if directory {
                    meta.is_dir()
                } else {
                    meta.is_file()
                }
        };
        if !valid(&before) {
            return Err(SelectedFileError::UnsafeFile);
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(
                FILE_FLAG_OPEN_REPARSE_POINT
                    | if directory {
                        FILE_FLAG_BACKUP_SEMANTICS
                    } else {
                        0
                    },
            )
            .open(&prefix)
            .map_err(|_| SelectedFileError::UnsafeFile)?;
        // SAFETY: File 持有句柄直至调用结束；仅查询对象类型。
        if unsafe { GetFileType(file.as_raw_handle()) } != FILE_TYPE_DISK
            || !valid(
                &file
                    .metadata()
                    .map_err(|_| SelectedFileError::Unavailable)?,
            )
        {
            return Err(SelectedFileError::UnsafeFile);
        }
        if !directory {
            if !same_read_metadata(
                &before,
                &file
                    .metadata()
                    .map_err(|_| SelectedFileError::Unavailable)?,
            ) {
                return Err(SelectedFileError::FileChanged);
            }
        }
        if last {
            return Ok(OpenedPath {
                file,
                _ancestors: directory_handles,
            });
        }
        directory_handles.push(file);
    }
    Err(SelectedFileError::InvalidPath)
}

fn same_read_metadata(before: &Metadata, after: &Metadata) -> bool {
    if !before.is_file()
        || !after.is_file()
        || before.len() != after.len()
        || !matches!((before.modified(), after.modified()), (Ok(a), Ok(b)) if a == b)
    {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (
            before.dev(),
            before.ino(),
            before.ctime(),
            before.ctime_nsec(),
        ) == (after.dev(), after.ino(), after.ctime(), after.ctime_nsec())
    }
    #[cfg(windows)]
    {
        matches!((before.created(), after.created()), (Ok(a), Ok(b)) if a == b)
    }
}
