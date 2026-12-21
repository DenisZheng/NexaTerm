//! Bounded read-only preflight for a single, explicitly selected remote tree.
//! The caller must give this job its own SFTP session and release it on failure.
use std::{collections::HashSet, future::Future, time::Duration};

use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use super::{
    Error, FileAttributes, Reply, Sftp, StatusCode, canonical_path, canonicalize, child_path,
    download::ordinary_windows_leaf, valid_leaf,
};

const MAX_NODES: usize = 1_000;
const MAX_DIRS: usize = 256;
const MAX_DEPTH: usize = 24;
const MAX_REMOTE_PATH: usize = 4_096;
const MAX_PATH_BYTES: usize = 4 * 1024 * 1024;
const MAX_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const OP_TIMEOUT: Duration = Duration::from_secs(30);
const DIR_TIMEOUT: Duration = Duration::from_secs(45);
const PLAN_TIMEOUT: Duration = Duration::from_secs(120);
const TOO_MANY: &str = "远端目录树超出预检限制。";
const INVALID_KIND: &str = "目录树仅支持类型明确的普通文件和普通目录。";
const CHANGED: &str = "预检时远端目录树发生变化，请刷新后重试。";
const CANCELLED: &str = "已取消远端目录预检。";

#[derive(Clone)]
pub(super) struct TreeDir {
    pub(super) remote: String,
    pub(super) relative: Vec<String>,
    pub(super) attrs: FileAttributes,
}

pub(super) struct TreeFile {
    pub(super) remote: String,
    pub(super) relative: Vec<String>,
    pub(super) attrs: FileAttributes,
    pub(super) size: u64,
}

pub(super) struct TreeManifest {
    // Parent precedes its children. Root has an empty relative path.
    pub(super) dirs: Vec<TreeDir>,
    pub(super) files: Vec<TreeFile>,
    pub(super) total_bytes: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Dir,
    File,
}

fn kind(attrs: &FileAttributes) -> Reply<Kind> {
    let file_type = attrs.file_type();
    if file_type.is_dir() {
        Ok(Kind::Dir)
    } else if file_type.is_file() {
        Ok(Kind::File)
    } else {
        Err(INVALID_KIND.into())
    }
}

fn admit_leaf(name: &str, siblings: &mut HashSet<String>) -> Reply<()> {
    // One namespace for files and dirs. This is a conservative ASCII
    // case-insensitive filter; actual local no-clobber calls remain mandatory.
    if !valid_leaf(name) || !ordinary_windows_leaf(name) {
        return Err("远端目录树包含无法安全下载的名称。".into());
    }
    if !siblings.insert(name.to_ascii_lowercase()) {
        return Err("同一目录包含目标名称冲突（含大小写差异）。".into());
    }
    Ok(())
}

struct Budget {
    nodes: usize,
    path_bytes: usize,
    total_bytes: u64,
}

impl Budget {
    // Charge before allocating child path/components or enqueuing its directory.
    fn admit(
        &mut self,
        depth: usize,
        path_len: usize,
        relative_bytes: usize,
        name_len: usize,
    ) -> Reply<()> {
        if depth > MAX_DEPTH || path_len > MAX_REMOTE_PATH || self.nodes == MAX_NODES {
            return Err(TOO_MANY.into());
        }
        self.path_bytes = self
            .path_bytes
            .checked_add(path_len)
            .and_then(|n| n.checked_add(relative_bytes))
            .and_then(|n| n.checked_add(name_len))
            .filter(|&n| n <= MAX_PATH_BYTES)
            .ok_or(TOO_MANY)?;
        self.nodes += 1;
        Ok(())
    }

    fn file(&mut self, size: u64) -> Reply<()> {
        self.total_bytes = self
            .total_bytes
            .checked_add(size)
            .filter(|&n| n <= MAX_BYTES)
            .ok_or("远端目录树总大小超过下载限制。")?;
        Ok(())
    }
}

async fn step<T>(stop: &CancellationToken, work: impl Future<Output = Reply<T>>) -> Reply<T> {
    tokio::select! {
        biased;
        _ = stop.cancelled() => Err(CANCELLED.into()),
        result = timeout(OP_TIMEOUT, work) => result.unwrap_or_else(|_| Err("远端目录预检请求超时。".into())),
    }
}

async fn named_attrs(sftp: &Sftp, remote: &str, stop: &CancellationToken) -> Reply<FileAttributes> {
    step(stop, async {
        sftp.lstat(remote)
            .await
            .map(|reply| reply.attrs)
            .map_err(|_| "无法核对远端目录树条目的类型。".into())
    })
    .await
}

async fn require_same_path(sftp: &Sftp, remote: &str, stop: &CancellationToken) -> Reply<()> {
    let canonical = step(stop, canonicalize(sftp, remote)).await?;
    if canonical != remote {
        return Err("远端目录解析结果已变化，未跟随链接或别名。".into());
    }
    Ok(())
}

pub(super) async fn recheck_directory(
    sftp: &Sftp,
    remote: &str,
    baseline: &FileAttributes,
    stop: &CancellationToken,
) -> Reply<()> {
    // LSTAT first rejects stable final-component symlinks without resolving them.
    let named = named_attrs(sftp, remote, stop).await?;
    if kind(&named)? != Kind::Dir
        || named.permissions != baseline.permissions
        || named.mtime != baseline.mtime
        || named.uid != baseline.uid
        || named.gid != baseline.gid
    {
        return Err(CHANGED.into());
    }
    require_same_path(sftp, remote, stop).await
}

pub(super) async fn discover(
    sftp: &Sftp,
    root: &str,
    stop: &CancellationToken,
) -> Reply<TreeManifest> {
    if root == "/" || root.len() > MAX_REMOTE_PATH || !canonical_path(root) {
        return Err("请选择一个明确的远端绝对子目录。".into());
    }
    timeout(PLAN_TIMEOUT, discover_inner(sftp, root, stop))
        .await
        .unwrap_or_else(|_| Err("远端目录树预检超时。".into()))
}

async fn discover_inner(sftp: &Sftp, root: &str, stop: &CancellationToken) -> Reply<TreeManifest> {
    let baseline = named_attrs(sftp, root, stop).await?;
    if kind(&baseline)? != Kind::Dir {
        return Err(INVALID_KIND.into());
    }
    let mut manifest = TreeManifest {
        dirs: vec![TreeDir {
            remote: root.into(),
            relative: Vec::new(),
            attrs: baseline,
        }],
        files: Vec::new(),
        total_bytes: 0,
    };
    let mut budget = Budget {
        nodes: 1,
        path_bytes: root.len(),
        total_bytes: 0,
    };
    let mut visited = 0;
    while visited < manifest.dirs.len() {
        let directory = manifest.dirs[visited].clone();
        visited += 1;
        timeout(DIR_TIMEOUT, async {
            recheck_directory(sftp, &directory.remote, &directory.attrs, stop).await?;
            let handle = step(stop, async {
                sftp.opendir(&directory.remote)
                    .await
                    .map(|reply| reply.handle)
                    .map_err(|_| "无法打开远端子目录。".into())
            })
            .await?;
            let mut siblings = HashSet::new();
            let (mut dot_seen, mut dot_dot_seen) = (false, false);
            let parent_relative_bytes: usize = directory.relative.iter().map(String::len).sum();
            loop {
                let batch = step(stop, async {
                    match sftp.readdir(&handle).await {
                        Ok(names) if !names.files.is_empty() => Ok(Some(names.files)),
                        Err(Error::Status(status)) if status.status_code == StatusCode::Eof => {
                            Ok(None)
                        }
                        _ => Err("无法完整读取远端子目录。".into()),
                    }
                })
                .await?;
                let Some(batch) = batch else { break };
                for entry in batch {
                    let name = entry.filename;
                    if name == "." || name == ".." {
                        let seen = if name == "." {
                            &mut dot_seen
                        } else {
                            &mut dot_dot_seen
                        };
                        if std::mem::replace(seen, true) {
                            return Err("远端目录返回了重复的保留条目。".into());
                        }
                        continue;
                    }
                    let path_len = directory
                        .remote
                        .len()
                        .checked_add(1)
                        .and_then(|n| n.checked_add(name.len()))
                        .ok_or(TOO_MANY)?;
                    budget.admit(
                        directory.relative.len() + 1,
                        path_len,
                        parent_relative_bytes
                            .checked_add(name.len())
                            .ok_or(TOO_MANY)?,
                        name.len(),
                    )?;
                    admit_leaf(&name, &mut siblings)?;
                    let reported = kind(&entry.attrs)?;
                    let remote = child_path(&directory.remote, &name);
                    let named = named_attrs(sftp, &remote, stop).await?;
                    if kind(&named)? != reported
                        || entry
                            .attrs
                            .mtime
                            .is_some_and(|mtime| named.mtime != Some(mtime))
                    {
                        return Err(CHANGED.into());
                    }
                    let mut relative = directory.relative.clone();
                    relative.push(name);
                    match reported {
                        Kind::Dir => {
                            if manifest.dirs.len() == MAX_DIRS {
                                return Err(TOO_MANY.into());
                            }
                            manifest.dirs.push(TreeDir {
                                remote,
                                relative,
                                attrs: named,
                            });
                        }
                        Kind::File => {
                            let size = named.size.ok_or("服务器未提供远端文件的长度。")?;
                            if entry.attrs.size.is_some_and(|reported| reported != size) {
                                return Err(CHANGED.into());
                            }
                            budget.file(size)?;
                            manifest.files.push(TreeFile {
                                remote,
                                relative,
                                attrs: named,
                                size,
                            });
                        }
                    }
                }
            }
            step(stop, async {
                sftp.close(handle)
                    .await
                    .map_err(|_| "远端未确认关闭子目录。".into())
            })
            .await?;
            recheck_directory(sftp, &directory.remote, &directory.attrs, stop).await?;
            Ok::<(), String>(())
        })
        .await
        .map_err(|_| "单个远端目录预检超时。")??;
    }
    manifest.total_bytes = budget.total_bytes;
    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sibling_names_use_the_same_namespace_and_portable_filter() {
        let mut same_parent = HashSet::new();
        admit_leaf("Logs", &mut same_parent).unwrap();
        assert!(admit_leaf("logs", &mut same_parent).is_err());
        admit_leaf("Report", &mut same_parent).unwrap();
        assert!(admit_leaf("report", &mut same_parent).is_err());
        for name in ["..", "a/b", "a\\b", "file:ads", "AUX.txt", "trailing."] {
            assert!(admit_leaf(name, &mut same_parent).is_err(), "{name}");
        }
        assert!(admit_leaf("Logs", &mut HashSet::new()).is_ok());
    }

    #[test]
    fn limits_charge_before_admission_and_handle_overflow() {
        let mut budget = Budget {
            nodes: MAX_NODES - 1,
            path_bytes: 0,
            total_bytes: MAX_BYTES,
        };
        assert!(budget.admit(MAX_DEPTH + 1, 1, 1, 1).is_err());
        assert!(budget.admit(MAX_DEPTH, MAX_REMOTE_PATH + 1, 1, 1).is_err());
        assert!(
            budget
                .admit(MAX_DEPTH, MAX_REMOTE_PATH, usize::MAX, 1)
                .is_err()
        );
        budget.admit(MAX_DEPTH, MAX_REMOTE_PATH, 1, 1).unwrap();
        assert!(budget.admit(1, 1, 1, 1).is_err());
        assert!(budget.file(1).is_err());
        assert!(budget.file(u64::MAX).is_err());
    }

    #[test]
    fn absent_type_and_special_types_are_refused() {
        assert!(kind(&FileAttributes::default()).is_err());
        for permissions in [0o120777, 0o140777, 0o060644] {
            assert!(
                kind(&FileAttributes {
                    permissions: Some(permissions),
                    ..Default::default()
                })
                .is_err()
            );
        }
    }
}
