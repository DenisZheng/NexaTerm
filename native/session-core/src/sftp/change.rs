//! Same-directory SFTP namespace changes. Never use the overwriting POSIX extension.
use super::{
    Entry, Error, FileAttributes, Negotiated, OpenFlags, Reply, StatusCode, canonical_path,
    canonicalize, child_path, open_cancellable, valid_leaf,
};
use russh::client;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ChangeState {
    Queued,
    Publishing,
    Complete,
    Cancelled,
    Rejected(String),
    Unknown,
}

pub struct ChangeTask {
    state: watch::Receiver<ChangeState>,
    stop: CancellationToken,
}

impl ChangeTask {
    pub fn state(&self) -> ChangeState {
        let state = self.state.borrow();
        match *state {
            ChangeState::Queued
                if self.stop.is_cancelled() || self.state.has_changed().is_err() =>
            {
                ChangeState::Cancelled
            }
            ChangeState::Publishing if self.state.has_changed().is_err() => ChangeState::Unknown,
            _ => state.clone(),
        }
    }
}

impl Drop for ChangeTask {
    fn drop(&mut self) {
        // Serialize cancellation with the worker's publishing transition.
        let state = self.state.borrow();
        if *state == ChangeState::Queued {
            self.stop.cancel();
        }
    }
}

enum Operation {
    CreateEmpty {
        path: String,
    },
    Mkdir {
        path: String,
    },
    Rename {
        source: String,
        target: String,
    },
    Delete {
        path: String,
        is_dir: bool,
        listed_size: Option<u64>,
        listed_modified: Option<u32>,
    },
}

pub(super) struct Change {
    directory: String,
    operation: Operation,
    state: watch::Sender<ChangeState>,
    stop: CancellationToken,
}

impl Change {
    pub(super) fn new(
        directory: &str,
        source: Option<&str>,
        name: &str,
        stop: CancellationToken,
    ) -> Reply<(Self, ChangeTask)> {
        if !canonical_path(directory)
            || !valid_leaf(name)
            || source.is_some_and(|source| !valid_leaf(source) || source == name)
        {
            return Err("请在当前目录内使用有效、不同的单个名称。".into());
        }
        let target = child_path(directory, name);
        let operation = match source {
            Some(name) => Operation::Rename {
                source: child_path(directory, name),
                target,
            },
            None => Operation::Mkdir { path: target },
        };
        Ok(Self::with_operation(directory, operation, stop))
    }

    pub(super) fn create_empty(
        directory: &str,
        name: &str,
        stop: CancellationToken,
    ) -> Reply<(Self, ChangeTask)> {
        if !canonical_path(directory)
            || !valid_leaf(name)
            || directory.len().saturating_add(name.len()).saturating_add(1) > 4096
        {
            return Err("请在当前目录内使用有效的单个文件名。".into());
        }
        Ok(Self::with_operation(
            directory,
            Operation::CreateEmpty {
                path: child_path(directory, name),
            },
            stop,
        ))
    }

    pub(super) fn delete(
        directory: &str,
        confirmed: &Entry,
        stop: CancellationToken,
    ) -> Reply<(Self, ChangeTask)> {
        if !canonical_path(directory)
            || !valid_leaf(&confirmed.name)
            || !confirmed.allows_delete()
            || confirmed.path != child_path(directory, &confirmed.name)
        {
            return Err("只能删除当前目录中已确认的单个普通文件或空目录。".into());
        }
        Ok(Self::with_operation(
            directory,
            Operation::Delete {
                path: confirmed.path.clone(),
                is_dir: confirmed.is_dir,
                listed_size: confirmed.size,
                listed_modified: confirmed.modified,
            },
            stop,
        ))
    }

    fn with_operation(
        directory: &str,
        operation: Operation,
        stop: CancellationToken,
    ) -> (Self, ChangeTask) {
        let (state, events) = watch::channel(ChangeState::Queued);
        (
            Self {
                directory: directory.to_owned(),
                operation,
                state,
                stop: stop.clone(),
            },
            ChangeTask {
                state: events,
                stop,
            },
        )
    }

    pub(super) async fn run<H: client::Handler>(self, ssh: &client::Handle<H>) {
        let result = self.execute(ssh).await;
        self.finish(result);
    }

    fn finish(&self, result: ChangeState) {
        self.state.send_if_modified(|state| {
            // Match ChangeTask's read/cancel boundary: once publishing began, the
            // actual reply (or unknown) wins even if the connection was cancelled.
            *state = if *state == ChangeState::Queued && self.stop.is_cancelled() {
                ChangeState::Cancelled
            } else {
                result
            };
            true
        });
    }

    async fn execute<H: client::Handler>(&self, ssh: &client::Handle<H>) -> ChangeState {
        use ChangeState::{Cancelled, Complete, Publishing, Rejected, Unknown};
        if self.stop.is_cancelled() {
            return Cancelled;
        }

        let sftp = match open_cancellable(ssh, Some(&self.stop)).await {
            _ if self.stop.is_cancelled() => return Cancelled,
            Err(error) => return Rejected(error),
            Ok(sftp) => sftp,
        };
        let prepared = tokio::select! {
            biased;
            _ = self.stop.cancelled() => return Cancelled,
            result = self.preflight(&sftp) => result,
        };
        if let Err(error) = prepared {
            return Rejected(error);
        }
        if !self.state.send_if_modified(|state| {
            if self.stop.is_cancelled() {
                return false;
            }
            *state = Publishing;
            true
        }) {
            return Cancelled;
        }

        // Standard SFTP v3 RENAME refuses an existing destination on a conforming server.
        // RMDIR checks emptiness server-side; don't list or delete any children.
        // SFTP v3 can't atomically bind preflight LSTAT to a pathname operation.
        let result = match &self.operation {
            Operation::CreateEmpty { path } => {
                let opened = sftp
                    .open(
                        path,
                        OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE,
                        FileAttributes {
                            permissions: Some(0o600),
                            ..Default::default()
                        },
                    )
                    .await;
                // Once written to the wire, neither a generic OPEN error nor
                // a failed CLOSE establishes that creation had no side effect.
                return match opened {
                    Ok(handle) => {
                        if sftp.close(handle.handle).await.is_ok() {
                            Complete
                        } else {
                            Unknown
                        }
                    }
                    Err(_) => Unknown,
                };
            }
            Operation::Rename { source, target } => sftp.rename(source, target).await,
            Operation::Mkdir { path } => sftp.mkdir(path, FileAttributes::default()).await,
            Operation::Delete {
                path, is_dir: true, ..
            } => sftp.rmdir(path).await,
            Operation::Delete {
                path,
                is_dir: false,
                ..
            } => sftp.remove(path).await,
        };
        match result {
            Ok(_) => Complete,
            Err(Error::Status(status))
                if matches!(
                    status.status_code,
                    StatusCode::Failure
                        | StatusCode::PermissionDenied
                        | StatusCode::OpUnsupported
                        | StatusCode::NoSuchFile
                ) =>
            {
                Rejected(if matches!(self.operation, Operation::Delete { .. }) {
                    "服务器拒绝删除，请刷新并核对权限；文件夹必须为空。".into()
                } else {
                    "服务器拒绝操作，请刷新并核对名称及权限。".into()
                })
            }
            // No conclusive protocol result: an error or disconnect may follow a successful
            // mutation. Don't retry or try to reverse it with a second mutating operation.
            Err(_) => Unknown,
        }
    }

    async fn preflight(&self, sftp: &Negotiated) -> Reply<()> {
        if canonicalize(sftp, &self.directory).await? != self.directory {
            return Err("远端目录已变化，请刷新后重试。".into());
        }
        let target = match &self.operation {
            Operation::Mkdir { path } | Operation::CreateEmpty { path } => path,
            Operation::Rename { source, target } => {
                let attrs = sftp
                    .lstat(source)
                    .await
                    .map_err(|_| "无法核对原文件或目录，请刷新后重试。")?
                    .attrs;
                let kind = attrs.file_type();
                if !kind.is_file() && !kind.is_dir() {
                    return Err("只能重命名普通文件或目录。".into());
                }
                target
            }
            Operation::Delete {
                path,
                is_dir,
                listed_size,
                listed_modified,
            } => {
                let attrs = sftp
                    .lstat(path)
                    .await
                    .map_err(|_| "无法核对删除目标，请刷新；未发出删除请求。")?
                    .attrs;
                let kind = attrs.file_type();
                if (*is_dir && !kind.is_dir()) || (!*is_dir && !kind.is_file()) {
                    return Err("目标类型已变化，或为符号链接、特殊文件；未发出删除请求。".into());
                }
                if (!*is_dir && listed_size.is_some() && attrs.size != *listed_size)
                    || (listed_modified.is_some() && attrs.mtime != *listed_modified)
                {
                    return Err("目标属性与列表不符，请刷新后重新确认；未发出删除请求。".into());
                }
                return Ok(());
            }
        };
        match sftp.lstat(target).await {
            Ok(_) => Err("远端存在同名文件、目录或链接，未覆盖。".into()),
            Err(Error::Status(status)) if status.status_code == StatusCode::NoSuchFile => Ok(()),
            Err(_) => Err("无法确认目标不存在，操作未发出。".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_wins_only_before_remote_publication() {
        for (started, expected) in [
            (false, ChangeState::Cancelled),
            (true, ChangeState::Rejected("refused".into())),
        ] {
            let stop = CancellationToken::new();
            let (change, task) = Change::new("/", None, "dir", stop.clone()).unwrap();
            if started {
                change.state.send_replace(ChangeState::Publishing);
            }
            stop.cancel();
            change.finish(ChangeState::Rejected("refused".into()));
            assert_eq!(task.state(), expected);
        }
    }
}
