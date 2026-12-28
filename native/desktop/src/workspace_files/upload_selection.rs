use super::UPLOAD_SELECTION_MAX;
use crate::file_compare::local_path_allowed as supported_path;
use session_core::sftp::LocalSourceStamp;
use std::{collections::HashSet, fs, path::PathBuf};

#[derive(Clone, Copy)]
pub(super) enum SelectionKind {
    Files,
    Directories,
    Mixed,
}

#[derive(Debug)]
pub(super) struct ClassifiedUpload {
    pub source: LocalSourceStamp,
    pub name: String,
    pub tree: bool,
}

pub(super) struct UploadSelection {
    pub requested: usize,
    pub items: Vec<ClassifiedUpload>,
    pub first_error: Option<String>,
}

fn classify(path: PathBuf, selection: SelectionKind) -> Result<ClassifiedUpload, String> {
    if !supported_path(&path) {
        return Err("请选择支持的本地绝对文件或目录路径。".into());
    }
    // Remove trailing slash/dot without resolving symlinks: symlink followed
    // by slash would otherwise bypass lstat.
    let path: PathBuf = path.components().collect();
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| {
            !name.contains(['\u{fffd}', '\u{2028}', '\u{2029}', '\\'])
                && !name.chars().any(char::is_control)
        })
        .ok_or("不支持该本地文件或目录名称。")?
        .to_owned();
    let attrs = fs::symlink_metadata(&path).map_err(|_| "无法核对本地文件或目录。")?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if attrs.file_attributes() & 0x400 != 0 {
            return Err("不支持上传重解析点。".into());
        }
    }
    let tree = attrs.is_dir();
    if attrs.file_type().is_symlink() || (!tree && !attrs.is_file()) {
        return Err("不支持上传链接或特殊文件。".into());
    }
    match (selection, tree) {
        (SelectionKind::Files, true) => return Err("文件选择器只接受普通文件。".into()),
        (SelectionKind::Directories, false) => return Err("目录选择器只接受普通目录。".into()),
        _ => {}
    }
    let source = LocalSourceStamp::capture(&path, tree)?;
    Ok(ClassifiedUpload { source, name, tree })
}

/// Runs off the UI thread. Worker safety checks must still repeat at actual open.
pub(super) fn classify_selection(
    paths: Vec<PathBuf>,
    selection: SelectionKind,
) -> Result<UploadSelection, String> {
    let requested = paths.len();
    if requested > UPLOAD_SELECTION_MAX {
        return Err("本次最多上传 32 项（文件或目录），整批未入队。".into());
    }
    let mut names = HashSet::new();
    let mut items = Vec::with_capacity(requested);
    let mut first_error = None;
    for path in paths {
        let label = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "本地项目".into());
        match classify(path, selection) {
            Ok(item) if names.insert(item.name.to_ascii_lowercase()) => items.push(item),
            Ok(_) => {
                first_error
                    .get_or_insert_with(|| format!("{label}：本批目标名称重复（含大小写差异）。"));
            }
            Err(error) => {
                first_error.get_or_insert_with(|| format!("{label}：{error}"));
            }
        }
    }
    Ok(UploadSelection {
        requested,
        items,
        first_error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[::core::prelude::v1::test]
    fn selects_mixed_and_keeps_explicit_picker_kind() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("file.txt");
        let dir = temp.path().join("empty-directory");
        fs::write(&file, b"file").unwrap();
        fs::create_dir(&dir).unwrap();
        let chosen = vec![file, dir];
        let mixed = classify_selection(chosen.clone(), SelectionKind::Mixed).unwrap();
        assert_eq!(mixed.requested, 2);
        assert_eq!(
            mixed.items.iter().map(|item| item.tree).collect::<Vec<_>>(),
            [false, true]
        );
        assert!(mixed.first_error.is_none());
        let files = classify_selection(chosen.clone(), SelectionKind::Files).unwrap();
        assert_eq!(files.items.len(), 1);
        assert!(!files.items[0].tree);
        assert!(files.first_error.is_some());
        let directories = classify_selection(chosen, SelectionKind::Directories).unwrap();
        assert_eq!(directories.items.len(), 1);
        assert!(directories.items[0].tree);
        assert!(directories.first_error.is_some());
    }

    #[::core::prelude::v1::test]
    fn enforces_selection_limit_and_deduplicates_target_names() {
        assert!(
            classify_selection(vec![PathBuf::from("ignored"); 33], SelectionKind::Mixed).is_err()
        );
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("a");
        let second = temp.path().join("b");
        fs::create_dir(&first).unwrap();
        fs::create_dir(&second).unwrap();
        fs::write(first.join("same"), b"first").unwrap();
        fs::create_dir(second.join("SAME")).unwrap();
        let result = classify_selection(
            vec![first.join("same"), second.join("SAME")],
            SelectionKind::Mixed,
        )
        .unwrap();
        assert_eq!(result.requested, 2);
        assert_eq!(result.items.len(), 1);
        assert!(result.first_error.is_some());
        assert!(
            classify_selection(vec![PathBuf::from("relative")], SelectionKind::Mixed)
                .unwrap()
                .items
                .is_empty()
        );
    }

    #[cfg(unix)]
    #[::core::prelude::v1::test]
    fn refuses_directory_link_even_with_trailing_separator() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("directory");
        let link = temp.path().join("link");
        fs::create_dir(&dir).unwrap();
        std::os::unix::fs::symlink(dir, &link).unwrap();
        assert!(classify(link.clone(), SelectionKind::Mixed).is_err());
        assert!(classify(link.join("."), SelectionKind::Mixed).is_err());
    }

    #[::core::prelude::v1::test]
    fn accepts_exactly_32_named_items_in_order() {
        let temp = tempfile::tempdir().unwrap();
        let paths: Vec<_> = (0..32)
            .map(|i| {
                let path = temp.path().join(format!("项目{i}"));
                if i % 2 == 0 {
                    fs::write(&path, b"data").unwrap();
                } else {
                    fs::create_dir(&path).unwrap();
                }
                path
            })
            .collect();
        let result = classify_selection(paths, SelectionKind::Mixed).unwrap();
        assert_eq!(result.requested, 32);
        assert_eq!(result.items.len(), 32);
        assert!(result.first_error.is_none());
        for (i, item) in result.items.iter().enumerate() {
            assert_eq!(item.name, format!("项目{i}"));
            assert_eq!(item.tree, i % 2 != 0);
        }
    }

    #[cfg(target_os = "linux")]
    #[::core::prelude::v1::test]
    fn fifo_preflight_rejects_without_opening_pipe() {
        use rustix::fs::{CWD, Mode, mkfifoat};
        let temp = tempfile::tempdir().unwrap();
        let pipe = temp.path().join("pipe");
        mkfifoat(CWD, &pipe, Mode::RUSR | Mode::WUSR).unwrap();
        assert!(classify(pipe, SelectionKind::Mixed).is_err());
    }

    #[cfg(windows)]
    #[::core::prelude::v1::test]
    fn refuses_special_names_before_metadata() {
        for path in [
            r"\\.\NUL",
            r"C:\temp\CON.txt",
            r"C:\temp\file.txt:stream",
            r"\\server\PIPE\name",
        ] {
            assert!(!supported_path(std::path::Path::new(path)));
        }
    }
}
