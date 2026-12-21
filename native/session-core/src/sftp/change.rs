//! Same-directory SFTP namespace changes. Never use the overwriting POSIX extension.
use super::{
    Error, FileAttributes, Negotiated, Reply, StatusCode, canonical_path, canonicalize, child_path,
    open_cancellable, valid_leaf,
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

pub(super) struct Change {
    directory: String,
    source: Option<String>,
    target: String,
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
        let (state, events) = watch::channel(ChangeState::Queued);
        Ok((
            Self {
                directory: directory.to_owned(),
                source: source.map(|name| child_path(directory, name)),
                target: child_path(directory, name),
                state,
                stop: stop.clone(),
            },
            ChangeTask {
                state: events,
                stop,
            },
        ))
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
        // The preflight LSTAT catches links and permission errors, but can't close the race.
        let result = match &self.source {
            Some(source) => sftp.rename(source, &self.target).await,
            None => sftp.mkdir(&self.target, FileAttributes::default()).await,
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
                Rejected("服务器拒绝操作，请刷新并核对名称及权限。".into())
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
        if let Some(source) = &self.source {
            let attrs = sftp
                .lstat(source)
                .await
                .map_err(|_| "无法核对原文件或目录，请刷新后重试。")?
                .attrs;
            let kind = attrs.file_type();
            if !kind.is_file() && !kind.is_dir() {
                return Err("只能重命名普通文件或目录。".into());
            }
        }
        match sftp.lstat(&self.target).await {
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
