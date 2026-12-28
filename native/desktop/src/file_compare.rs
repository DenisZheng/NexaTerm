//! Read-only, bounded line comparison for two complete text snapshots.
use std::{
    fs::{self, File, Metadata},
    io::Read,
    path::{Component, Path},
    time::{Duration, SystemTime},
};

use gpui_kit::component::diff::DiffFile;
use session_core::sftp::TEXT_MAX_BYTES;
use similar::{ChangeTag, TextDiff};

const MAX_LINES: usize = 16_384;
const MAX_LINE_BYTES: usize = 32 * 1024;
const ALIGN_TIMEOUT: Duration = Duration::from_millis(120);

/// Shared preflight for local reads and the complete remote snapshot. In particular,
/// no remote read needs to start for a local file which fails this validation.
pub(crate) fn validate_text(bytes: &[u8]) -> Result<&str, &'static str> {
    if bytes.len() > TEXT_MAX_BYTES {
        return Err("仅支持 1 MiB 以内的文本比较。");
    }
    let text = std::str::from_utf8(bytes).map_err(|_| "仅支持 UTF-8 文本比较。")?;
    if text.contains('\0') {
        return Err("不支持含 NUL 的文本比较。");
    }
    for (index, line) in text.split_inclusive('\n').enumerate() {
        if index >= MAX_LINES || line.len() > MAX_LINE_BYTES {
            return Err("文本比较最多支持 16,384 行、每行 32 KiB。");
        }
    }
    Ok(text)
}

const LOCAL_KIND: &str = "请选择普通本地文件（不支持符号链接、重解析点或特殊文件）。";
const LOCAL_READ: &str = "无法读取或核对本地文件。";
const LOCAL_CHANGED: &str = "读取期间本地文件发生变化，请重新选择。";

#[derive(Debug, PartialEq, Eq)]
struct LocalStamp {
    len: u64,
    modified: SystemTime,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
    #[cfg(windows)]
    created: SystemTime,
}

fn local_stamp(attrs: &Metadata) -> Result<LocalStamp, &'static str> {
    if !attrs.is_file() {
        return Err(LOCAL_KIND);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if attrs.file_attributes() & 0x400 != 0 {
            return Err(LOCAL_KIND);
        }
    }
    if attrs.len() > TEXT_MAX_BYTES as u64 {
        return Err("仅支持 1 MiB 以内的文本比较。");
    }
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    Ok(LocalStamp {
        len: attrs.len(),
        modified: attrs.modified().map_err(|_| LOCAL_READ)?,
        #[cfg(unix)]
        identity: (attrs.dev(), attrs.ino(), attrs.ctime(), attrs.ctime_nsec()),
        #[cfg(windows)]
        created: attrs.created().map_err(|_| LOCAL_READ)?,
    })
}

pub(crate) fn local_path_allowed(path: &Path) -> bool {
    if !path.is_absolute()
        || path.file_name().is_none()
        || path.components().any(|part| part == Component::ParentDir)
    {
        return false;
    }
    #[cfg(windows)]
    {
        use std::path::Prefix;
        if !matches!(
            path.components().next(),
            Some(Component::Prefix(prefix))
                if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        ) && !matches!(
            path.components().next(),
            Some(Component::Prefix(prefix))
                if matches!(prefix.kind(), Prefix::UNC(_, share) | Prefix::VerbatimUNC(_, share)
                    if !matches!(share.to_string_lossy().to_ascii_uppercase().as_str(), "PIPE" | "MAILSLOT" | "IPC$"))
        ) {
            return false;
        }
        for part in path.components() {
            if let Component::Normal(name) = part {
                // Same rejection policy as SFTP Windows download destinations:
                // no device aliases, streams or Win32-normalized trailing space/dot.
                let Some(leaf) = name.to_str() else {
                    return false;
                };
                let stem = leaf
                    .split('.')
                    .next()
                    .unwrap_or("")
                    .trim_end()
                    .to_ascii_uppercase();
                if leaf.ends_with(['.', ' '])
                    || leaf.contains(['<', '>', ':', '"', '/', '\\', '|', '?', '*'])
                    || leaf.chars().any(char::is_control)
                    || matches!(
                        stem.as_str(),
                        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
                    )
                    || stem
                        .strip_prefix("COM")
                        .or_else(|| stem.strip_prefix("LPT"))
                        .is_some_and(|tail| {
                            matches!(
                                tail,
                                "0" | "1"
                                    | "2"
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
                {
                    return false;
                }
            }
        }
    }
    true
}

#[cfg(unix)]
fn open_local(path: &Path) -> Result<File, &'static str> {
    use rustix::fs::{Mode, OFlags, open};
    open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map(File::from)
    .map_err(|_| LOCAL_READ)
}

#[cfg(windows)]
fn open_local(path: &Path) -> Result<File, &'static str> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};
    // Refuse sharing for write/delete while the selected handle is read.
    fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|_| LOCAL_READ)
}

#[cfg(windows)]
fn windows_identity(file: &File) -> Result<(u64, u64), &'static str> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_TYPE_DISK, GetFileInformationByHandle, GetFileType,
    };
    let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // Same handle query as the session-core directory manifest. The File keeps
    // the handle alive, and a successful query initializes the output.
    if unsafe { GetFileType(file.as_raw_handle()) } != FILE_TYPE_DISK
        || unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0
    {
        return Err(LOCAL_KIND);
    }
    let info = unsafe { info.assume_init() };
    let inode = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    if inode == 0 {
        return Err(LOCAL_READ);
    }
    Ok((u64::from(info.dwVolumeSerialNumber), inode))
}

/// Read only a user-selected ordinary file. A bounded read and both handle and
/// path metadata checks prevent accepting a different object on path replacement.
/// The selected leaf is never followed as a link. This is not a filesystem lock
/// on Unix, nor a guarantee against deliberate concurrent mutation spoofing all
/// metadata; compare the complete captured bytes, never reopen for the diff.
pub(crate) fn read_local_text(path: &Path) -> Result<String, String> {
    if !local_path_allowed(path) {
        return Err(LOCAL_KIND.into());
    }
    let before = local_stamp(&fs::symlink_metadata(path).map_err(|_| LOCAL_READ)?)?;
    let file = open_local(path)?;
    let opened = local_stamp(&file.metadata().map_err(|_| LOCAL_READ)?)?;
    if before != opened {
        return Err(LOCAL_CHANGED.into());
    }
    #[cfg(windows)]
    let identity = windows_identity(&file)?;
    let mut bytes = Vec::with_capacity(opened.len as usize);
    (&file)
        .take(TEXT_MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| LOCAL_READ)?;
    if bytes.len() > TEXT_MAX_BYTES {
        return Err("仅支持 1 MiB 以内的文本比较。".into());
    }
    if local_stamp(&file.metadata().map_err(|_| LOCAL_READ)?)? != opened
        || local_stamp(&fs::symlink_metadata(path).map_err(|_| LOCAL_READ)?)? != opened
        || bytes.len() as u64 != opened.len
    {
        return Err(LOCAL_CHANGED.into());
    }
    #[cfg(windows)]
    {
        // Reopen the path while the first handle is still pinned; detecting an
        // ancestor rename/reparse substitution requires an actual object ID.
        let current = open_local(path)?;
        if local_stamp(&current.metadata().map_err(|_| LOCAL_READ)?)? != opened
            || windows_identity(&current)? != identity
        {
            return Err(LOCAL_CHANGED.into());
        }
    }
    validate_text(&bytes)
        .map(str::to_owned)
        .map_err(str::to_owned)
}

/// Produce one complete, read-only GPUI document. The actual source names are
/// shown separately by the caller; patch headers never contain untrusted paths.
/// The deadline may yield a non-minimal alignment, so callers must not present
/// the hunk counts as an exact shortest edit script. Byte equality is exact.
pub(crate) fn build_diff(left: &str, right: &str) -> Result<DiffFile, &'static str> {
    let patch = comparison_patch(left, right)?;
    let mut files = DiffFile::parse(&patch).map_err(|_| "无法生成文本比较视图。")?;
    if files.len() != 1 || files[0].is_truncated() || files[0].is_binary() {
        return Err("无法生成完整的文本比较视图。");
    }
    Ok(files.remove(0))
}

fn comparison_patch(left: &str, right: &str) -> Result<String, &'static str> {
    let left = validate_text(left.as_bytes())?;
    let right = validate_text(right.as_bytes())?;
    let old_lines: Vec<_> = left.split_inclusive('\n').collect();
    let new_lines: Vec<_> = right.split_inclusive('\n').collect();
    let mut patch =
        String::with_capacity(left.len() + right.len() + old_lines.len() + new_lines.len() + 256);
    patch.push_str("--- a/comparison.txt\n+++ b/comparison.txt\n");
    if old_lines.is_empty() && new_lines.is_empty() {
        return Ok(patch);
    }
    patch.push_str(&format!(
        "@@ -{},{} +{},{} @@\n",
        usize::from(!old_lines.is_empty()),
        old_lines.len(),
        usize::from(!new_lines.is_empty()),
        new_lines.len()
    ));
    // Use complete lines including LF or CRLF. A conventional unified writer
    // may normalize endings; here literal source bytes are retained and the
    // final incomplete line is represented with Git's newline marker.
    // Equal snapshots never enter the deadline-limited aligner: they must
    // remain unchanged even on a heavily loaded workstation.
    if left == right {
        for line in old_lines {
            append_patch_line(&mut patch, ' ', line);
        }
    } else {
        let diff = TextDiff::configure()
            .timeout(ALIGN_TIMEOUT)
            .diff_slices(&old_lines, &new_lines);
        for change in diff.iter_all_changes() {
            let tag = match change.tag() {
                ChangeTag::Equal => ' ',
                ChangeTag::Delete => '-',
                ChangeTag::Insert => '+',
            };
            append_patch_line(&mut patch, tag, change.value());
        }
    }
    Ok(patch)
}

fn append_patch_line(patch: &mut String, tag: char, line: &str) {
    patch.push(tag);
    patch.push_str(line);
    if !line.ends_with('\n') {
        patch.push_str("\n\\ No newline at end of file\n");
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_LINE_BYTES, MAX_LINES, build_diff, comparison_patch, validate_text};

    #[test]
    fn local_source_reads_exact_bytes_and_rejects_nontext() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("source.txt");
        let fixture = "\u{feff}中文\r\n末行";
        std::fs::write(&path, fixture).unwrap();
        assert_eq!(super::read_local_text(&path).unwrap(), fixture);
        for invalid in [b"\xFF".as_slice(), b"x\0".as_slice()] {
            std::fs::write(&path, invalid).unwrap();
            assert!(super::read_local_text(&path).is_err());
        }
        std::fs::write(&path, vec![b'x'; super::TEXT_MAX_BYTES + 1]).unwrap();
        assert!(super::read_local_text(&path).is_err());
        assert!(super::read_local_text(temp.path()).is_err());
        assert!(super::read_local_text(std::path::Path::new("relative.txt")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn local_source_rejects_symbolic_link() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source.txt");
        std::fs::write(&source, b"ordinary").unwrap();
        let link = temp.path().join("link.txt");
        symlink(source, &link).unwrap();
        assert!(super::read_local_text(&link).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn local_source_rejects_fifo_without_waiting_for_writer() {
        use rustix::fs::{CWD, Mode, mkfifoat};
        let temp = tempfile::tempdir().unwrap();
        let fifo = temp.path().join("fifo");
        mkfifoat(CWD, &fifo, Mode::RUSR | Mode::WUSR).unwrap();
        assert!(super::read_local_text(&fifo).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn local_source_rejects_device_namespaces_and_streams() {
        use std::path::Path;
        for path in [
            r"\\.\NUL",
            r"\\?\GLOBALROOT\Device\HarddiskVolume1\file",
            r"C:\temp\CON.txt",
            r"C:\temp\valid.txt:stream",
            r"\\server\PIPE\name",
        ] {
            assert!(!super::local_path_allowed(Path::new(path)));
        }
        assert!(super::local_path_allowed(Path::new(
            r"C:\temp\普通文本.txt"
        )));
    }

    #[test]
    fn compare_preflight_rejects_invalid_or_excessive_text() {
        assert!(validate_text(b"x\xFF").is_err());
        assert!(validate_text(b"x\0").is_err());
        assert!(validate_text(&vec![b'x'; super::TEXT_MAX_BYTES + 1]).is_err());
        assert!(validate_text(&vec![b'x'; MAX_LINE_BYTES + 1]).is_err());
        assert!(validate_text(&vec![b'\n'; MAX_LINES + 1]).is_err());
        assert_eq!(validate_text("中文\r\n末行".as_bytes()), Ok("中文\r\n末行"));
        assert!(validate_text(&vec![b'\n'; MAX_LINES]).is_ok());
        assert!(validate_text(&vec![b'x'; MAX_LINE_BYTES]).is_ok());
    }

    #[test]
    fn compare_preserves_crlf_bom_and_final_newline() {
        let old = "\u{feff}中文\r\n末行\n";
        let new = "中文\n末行";
        let patch = comparison_patch(old, new).expect("valid patch");
        assert!(patch.contains("-\u{feff}中文\r\n"));
        assert!(patch.contains("+中文\n"));
        assert!(patch.contains("+末行\n\\ No newline at end of file\n"));
        let file = build_diff(old, new).expect("GPUI should parse the patch");
        assert_eq!((file.additions(), file.deletions()), (2, 2));
        assert!(file.has_changes());
        assert!(!file.is_truncated());
    }

    #[test]
    fn compare_equal_empty_and_one_empty_side() {
        for text in ["", "同样\r\n", "同样", "\n\n"] {
            assert!(!build_diff(text, text).expect("equal text").has_changes());
        }
        let file = build_diff("", "new\nline").expect("empty old");
        assert_eq!((file.additions(), file.deletions()), (2, 0));
        let file = build_diff("old\nline", "").expect("empty new");
        assert_eq!((file.additions(), file.deletions()), (0, 2));
    }

    #[test]
    fn compare_patch_like_content_stays_one_document() {
        let old = "-- fake\n++ fake\n@@ -1,1 +1,1 @@\n";
        let new = "--- /other\n+++ /secret\n\\ No newline at end of file\n";
        let file = build_diff(old, new).expect("literal patch-looking source");
        assert_eq!((file.additions(), file.deletions()), (3, 3));
        assert_eq!(file.path().as_ref(), "comparison.txt");
        assert_eq!(file.source_lines().count(), 6);
    }
}
