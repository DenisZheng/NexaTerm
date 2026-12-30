//! One explicitly admitted typed backup operation per workspace. No scheduler,
//! retries, credential storage or raw payloads; terminal receipt remains occupied
//! until the exact task is polled. Tokio runtime lives on a dedicated worker.
use super::{
    BackupCredential, BackupObservation, BackupPublishCredentials, BackupPublishPlan, BackupScope,
    Problem, PublishOutcome, download, observe, publish,
};
use crate::profiles::portable::encrypted::UntrustedPortableEnvelope;
use std::{
    sync::mpsc::{self, Receiver},
    thread::{self, JoinHandle},
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TaskId(u64);
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Observe,
    Download,
    Publish,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Admission {
    Busy,
    Unavailable,
    Exhausted,
}
pub enum Operation {
    Observe(BackupScope, BackupCredential),
    Download(BackupObservation, BackupCredential),
    Publish(Box<BackupPublishPlan>, BackupPublishCredentials),
}
impl Operation {
    fn kind(&self) -> Kind {
        match self {
            Self::Observe(..) => Kind::Observe,
            Self::Download(..) => Kind::Download,
            Self::Publish(..) => Kind::Publish,
        }
    }
}
/// No Debug/serde: downloaded envelope is private and exact one-shot ownership
/// must not be duplicated; even valid ciphertext needs password and import review.
pub enum Outcome {
    Observed(Result<BackupObservation, Problem>),
    Downloaded(Result<UntrustedPortableEnvelope, Problem>),
    Published(PublishOutcome),
    RuntimeUnavailableBeforeDispatch(Kind),
    WorkerStoppedPotentiallySent(Kind),
}
struct Active {
    id: TaskId,
    kind: Kind,
    cancel: CancellationToken,
    result: Receiver<Outcome>,
    thread: JoinHandle<()>,
}
#[derive(Default)]
pub struct Worker {
    active: Option<Active>,
    next: u64,
}
impl Worker {
    pub fn task(&self) -> Option<TaskId> {
        self.active.as_ref().map(|a| a.id)
    }
    pub fn start(&mut self, operation: Operation) -> Result<TaskId, Admission> {
        if self.active.is_some() {
            return Err(Admission::Busy);
        }
        let next = self.next.checked_add(1).ok_or(Admission::Exhausted)?;
        let id = TaskId(next);
        let kind = operation.kind();
        let cancel = CancellationToken::new();
        let worker_cancel = cancel.clone();
        let (send, result) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("nexaterm-webdav-backup-review".into())
            .spawn(move || {
                let outcome = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => {
                        let result = runtime.block_on(async move {
                            match operation {
                                Operation::Observe(scope, auth) => {
                                    Outcome::Observed(observe(&scope, auth, &worker_cancel).await)
                                }
                                Operation::Download(observation, auth) => Outcome::Downloaded(
                                    download(observation, auth, &worker_cancel).await,
                                ),
                                Operation::Publish(plan, auth) => {
                                    Outcome::Published(publish(*plan, auth, &worker_cancel).await)
                                }
                            }
                        });
                        // Wait for the dedicated runtime's blocking work to retire
                        // before signaling done. No hidden stacked network tasks.
                        drop(runtime);
                        result
                    }
                    Err(_) => Outcome::RuntimeUnavailableBeforeDispatch(kind),
                };
                let _ = send.send(outcome);
            })
            .map_err(|_| Admission::Unavailable)?;
        self.next = next;
        self.active = Some(Active {
            id,
            kind,
            cancel,
            result,
            thread,
        });
        Ok(id)
    }
    pub fn cancel(&self, id: TaskId) -> bool {
        if let Some(active) = self.active.as_ref().filter(|a| a.id == id) {
            active.cancel.cancel();
            true
        } else {
            false
        }
    }
    /// Never blocks the UI: join only after the exact worker has finished.
    /// One terminal move, not clone/replay. Wrong/stale ID leaves it intact.
    pub fn take_finished(&mut self, id: TaskId) -> Option<Outcome> {
        if !self
            .active
            .as_ref()
            .is_some_and(|a| a.id == id && a.thread.is_finished())
        {
            return None;
        }
        let active = self.active.take()?;
        let joined = active.thread.join().is_ok();
        if joined && let Ok(outcome) = active.result.try_recv() {
            return Some(outcome);
        }
        Some(Outcome::WorkerStoppedPotentiallySent(active.kind))
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        if let Some(active) = &self.active {
            active.cancel.cancel();
        }
    }
}
