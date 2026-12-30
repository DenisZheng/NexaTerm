//! Dedicated bounded worker for the native master vault. KDF and filesystem
//! operations never run in a UI callback. No SSH, profile or OS-key access;
//! results contain metadata/reference identities, never raw secret values.
use crate::vault::{
    MasterPassword, SecretKind, SecretMetadata, SecretRef, SecretValue, Vault, VaultError,
    VaultLease, VaultWriteGuard,
};
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError},
    },
    thread,
    time::Duration,
};

pub enum Operation {
    Create(MasterPassword),
    Unlock(MasterPassword),
    List,
    Insert {
        kind: SecretKind,
        label: String,
        value: SecretValue,
    },
    Replace {
        reference: SecretRef,
        label: String,
        value: SecretValue,
    },
    Remove(SecretRef),
    Rekey {
        old: MasterPassword,
        new: MasterPassword,
    },
}
impl Operation {
    fn allowed(&self, status: Status) -> bool {
        match self {
            Self::Create(_) | Self::Unlock(_) => status == Status::Locked,
            _ => status == Status::Unlocked,
        }
    }
    fn mutates(&self) -> bool {
        matches!(
            self,
            Self::Create(_)
                | Self::Insert { .. }
                | Self::Replace { .. }
                | Self::Remove(_)
                | Self::Rekey { .. }
        )
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    Initializing,
    Locked,
    Unlocked,
    Locking,
    Unavailable(VaultError),
    Closed,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Snapshot {
    pub epoch: u64,
    pub status: Status,
    pub busy: bool,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Admission {
    Stale,
    Busy,
    InvalidState,
    Closed,
}
pub enum Applied {
    Created,
    Unlocked,
    Listed(Vec<SecretMetadata>),
    Inserted(SecretRef),
    Replaced(SecretRef),
    Removed,
    Rekeyed,
}
pub enum Outcome {
    Completed(Applied),
    Failed(VaultError),
    CancelledBeforeExecution,
    /// User cancelled/locked or owner retired after admission. The result is
    /// not delivered as a current UI success. A completed persistent mutation
    /// cannot be undone by cancellation; this records that fact.
    Retired {
        committed: bool,
    },
    /// Worker disappeared before a receipt; do not claim no mutation occurred.
    WorkerStopped,
}
pub struct Receipt {
    pub id: u64,
    pub epoch: u64,
    pub outcome: Outcome,
}
pub struct Task {
    id: u64,
    epoch: u64,
    cancel: Arc<AtomicBool>,
    reply: Option<Receiver<Receipt>>,
}
impl Task {
    pub fn id(&self) -> u64 {
        self.id
    }
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
    }
    pub fn poll(&mut self) -> Option<Receipt> {
        match self.reply.as_ref()?.try_recv() {
            Ok(receipt) => {
                self.reply = None;
                Some(receipt)
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.reply = None;
                Some(Receipt {
                    id: self.id,
                    epoch: self.epoch,
                    outcome: Outcome::WorkerStopped,
                })
            }
        }
    }
}
impl Drop for Task {
    fn drop(&mut self) {
        self.cancel();
    }
}

struct Active {
    id: u64,
    epoch: u64,
    cancel: Arc<AtomicBool>,
    wake: Option<tokio_util::sync::CancellationToken>,
}
struct State {
    epoch: u64,
    next_id: u64,
    status: Status,
    active: Option<Active>,
}
struct Control {
    state: Mutex<State>,
    stop: AtomicBool,
    #[cfg(test)]
    auth_reads: std::sync::atomic::AtomicUsize,
}
struct Job {
    id: u64,
    epoch: u64,
    op: Operation,
    cancel: Arc<AtomicBool>,
    reply: mpsc::Sender<Receipt>,
}
struct AuthJob {
    id: u64,
    epoch: u64,
    cancel: Arc<AtomicBool>,
    reference: SecretRef,
    reply: tokio::sync::oneshot::Sender<Result<AuthMaterial, VaultError>>,
}
enum Message {
    Job(Job),
    Auth(AuthJob),
    Wake,
}
/// Only the transport can consume this non-cloneable reviewed reservation.
/// Creating it never reads a credential. No raw-secret API exists on it.
pub(crate) struct PasswordPermit {
    send: SyncSender<Message>,
    control: Arc<Control>,
    id: u64,
    epoch: u64,
    cancel: Arc<AtomicBool>,
    reference: SecretRef,
    requested: bool,
    revoke_token: tokio_util::sync::CancellationToken,
}
/// One explicit saved destination and vault reservation, sealed together.
/// No caller can substitute a different profile with the same credential.
pub struct ReviewedPasswordAttempt {
    review: crate::profiles::ReviewedVaultPassword,
    permit: PasswordPermit,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PasswordReviewError {
    ProfileChangedOrUnsupported,
    Vault(Admission),
}
impl ReviewedPasswordAttempt {
    pub fn profile(&self) -> &crate::profiles::SavedProfile {
        self.review.profile()
    }
    pub fn reference(&self) -> SecretRef {
        self.review.reference()
    }
    pub(crate) fn into_parts(self) -> (crate::profiles::ReviewedVaultPassword, PasswordPermit) {
        (self.review, self.permit)
    }
}
pub(crate) struct AuthMaterial {
    pub(crate) password: crate::SshPassword,
    // Keep the cooperating writer CAS lock until the protocol attempt ends.
    pub(crate) _guard: VaultWriteGuard,
}
impl PasswordPermit {
    pub fn reference(&self) -> SecretRef {
        self.reference
    }
    pub(crate) fn revoked(&self) -> tokio_util::sync::CancellationToken {
        self.revoke_token.clone()
    }
    fn matches(&self, state: &State) -> bool {
        auth_current(state, &self.control, self.id, self.epoch, &self.cancel)
    }
    /// Shell ACK admission: release the reservation under the same mutex as
    /// lock. A later vault lock cannot revoke an already admitted session.
    pub(crate) fn finish(self, admitted: impl FnOnce()) -> bool {
        let Ok(mut state) = self.control.state.lock() else {
            return false;
        };
        if !self.matches(&state) {
            return false;
        }
        admitted();
        state.active = None;
        true
    }
    pub(crate) fn current(&self) -> bool {
        self.control
            .state
            .lock()
            .is_ok_and(|state| self.matches(&state))
    }
    // Serialized against request_lock and worker retirement, never hold
    // this mutex across an await. A poll may enqueue an irreversible request.
    pub(crate) fn while_current<T>(&self, f: impl FnOnce() -> T) -> Option<T> {
        let state = self.control.state.lock().ok()?;
        self.matches(&state).then(f)
    }
    pub(crate) async fn after_pin(&mut self) -> Result<AuthMaterial, VaultError> {
        if self.requested {
            return Err(VaultError::Revoked);
        }
        self.requested = true;
        let (reply, receive) = tokio::sync::oneshot::channel();
        self.while_current(|| {
            self.send
                .try_send(Message::Auth(AuthJob {
                    id: self.id,
                    epoch: self.epoch,
                    cancel: self.cancel.clone(),
                    reference: self.reference,
                    reply,
                }))
                .map_err(|_| VaultError::Busy)
        })
        .ok_or(VaultError::Revoked)??;
        let material = receive.await.map_err(|_| VaultError::Revoked)??;
        if !self.current() {
            return Err(VaultError::Revoked);
        }
        Ok(material)
    }
}
impl Drop for PasswordPermit {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        if let Ok(mut state) = self.control.state.lock()
            && state
                .active
                .as_ref()
                .is_some_and(|active| active.id == self.id && active.epoch == self.epoch)
        {
            state.active = None;
        }
        let _ = self.send.try_send(Message::Wake);
    }
}
fn auth_current(
    state: &State,
    control: &Control,
    id: u64,
    epoch: u64,
    cancel: &Arc<AtomicBool>,
) -> bool {
    !control.stop.load(Ordering::Acquire)
        && state.status == Status::Unlocked
        && state.epoch == epoch
        && !cancel.load(Ordering::Acquire)
        && state.active.as_ref().is_some_and(|active| {
            active.id == id && active.epoch == epoch && Arc::ptr_eq(&active.cancel, cancel)
        })
}
/// Unique owner. Drop retires all pending input and requests lock/worker
/// shutdown without blocking the render thread on KDF/IO.
pub struct VaultWorker {
    send: SyncSender<Message>,
    control: Arc<Control>,
}

impl VaultWorker {
    pub fn start(directory: PathBuf) -> io::Result<Self> {
        Self::start_inner(directory, None)
    }
    /// Explicit native-only vault UI startup. Directory creation/validation
    /// is done on the worker, never on a render or click callback.
    pub fn start_default() -> io::Result<Self> {
        let directory = dirs::data_local_dir()
            .ok_or_else(|| io::Error::other("找不到本机用户数据目录。"))?
            .join("NexaTermNativeVault");
        Self::start_configured(directory, true, None)
    }
    fn start_inner(
        directory: PathBuf,
        after_operation: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> io::Result<Self> {
        Self::start_configured(directory, false, after_operation)
    }
    fn start_configured(
        directory: PathBuf,
        prepare_private: bool,
        after_operation: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> io::Result<Self> {
        let (send, receive) = mpsc::sync_channel(1);
        let control = Arc::new(Control {
            state: Mutex::new(State {
                epoch: 1,
                next_id: 0,
                status: Status::Initializing,
                active: None,
            }),
            stop: AtomicBool::new(false),
            #[cfg(test)]
            auth_reads: std::sync::atomic::AtomicUsize::new(0),
        });
        let worker = control.clone();
        thread::Builder::new()
            .name("nexaterm-native-vault".into())
            .spawn(move || run(directory, prepare_private, receive, worker, after_operation))?;
        Ok(Self { send, control })
    }
    #[cfg(test)]
    pub(crate) fn auth_read_count(&self) -> usize {
        self.control.auth_reads.load(Ordering::Relaxed)
    }
    pub fn snapshot(&self) -> Snapshot {
        match self.control.state.lock() {
            Ok(s) => Snapshot {
                epoch: s.epoch,
                status: s.status,
                busy: s.active.is_some(),
            },
            Err(_) => Snapshot {
                epoch: u64::MAX,
                status: Status::Closed,
                busy: false,
            },
        }
    }
    /// Freeze one exact saved direct password destination and reserve the
    /// current vault owner/epoch/reference. Caller explicitly reviews the
    /// resulting nonsecret metadata before consuming this one-shot ticket.
    pub fn review_saved_password(
        &self,
        store: &crate::profiles::ProfileStore,
        profile: &crate::profiles::SavedProfile,
        epoch: u64,
        reference: SecretRef,
    ) -> Result<ReviewedPasswordAttempt, PasswordReviewError> {
        let review = store
            .review_saved_vault_password(profile, reference)
            .map_err(|_| PasswordReviewError::ProfileChangedOrUnsupported)?;
        let permit = self
            .review_password(epoch, reference)
            .map_err(PasswordReviewError::Vault)?;
        Ok(ReviewedPasswordAttempt { review, permit })
    }
    /// Reserve one exact current password reference without retrieving it.
    /// Caller must review metadata and destination first. The transport will
    /// consume the reservation only after a successful host-key pin check.
    pub(crate) fn review_password(
        &self,
        expected_epoch: u64,
        reference: SecretRef,
    ) -> Result<PasswordPermit, Admission> {
        let mut state = self.control.state.lock().map_err(|_| Admission::Closed)?;
        if self.control.stop.load(Ordering::Acquire) {
            return Err(Admission::Closed);
        }
        if state.epoch != expected_epoch {
            return Err(Admission::Stale);
        }
        if state.active.is_some() {
            return Err(Admission::Busy);
        }
        if state.status != Status::Unlocked
            || reference.kind() != SecretKind::SshPassword
            || reference.revision() == 0
        {
            return Err(Admission::InvalidState);
        }
        let id = state.next_id.checked_add(1).ok_or(Admission::Closed)?;
        let cancel = Arc::new(AtomicBool::new(false));
        let revoke_token = tokio_util::sync::CancellationToken::new();
        state.next_id = id;
        state.active = Some(Active {
            id,
            epoch: expected_epoch,
            cancel: cancel.clone(),
            wake: Some(revoke_token.clone()),
        });
        Ok(PasswordPermit {
            send: self.send.clone(),
            control: self.control.clone(),
            id,
            epoch: expected_epoch,
            cancel,
            reference,
            requested: false,
            revoke_token,
        })
    }
    pub fn submit(&self, expected_epoch: u64, op: Operation) -> Result<Task, Admission> {
        let mut state = self.control.state.lock().map_err(|_| Admission::Closed)?;
        if self.control.stop.load(Ordering::Acquire)
            || matches!(state.status, Status::Closed | Status::Unavailable(_))
        {
            return Err(Admission::Closed);
        }
        if state.epoch != expected_epoch {
            return Err(Admission::Stale);
        }
        if state.active.is_some() {
            return Err(Admission::Busy);
        }
        if !op.allowed(state.status) {
            return Err(Admission::InvalidState);
        }
        let id = state.next_id.checked_add(1).ok_or(Admission::Closed)?;
        let cancel = Arc::new(AtomicBool::new(false));
        let (reply, receive) = mpsc::channel();
        let job = Job {
            id,
            epoch: expected_epoch,
            op,
            cancel: cancel.clone(),
            reply,
        };
        // State guard prevents another UI admission/lock until enqueue is
        // linearized; try_send cannot block on the worker.
        match self.send.try_send(Message::Job(job)) {
            Ok(()) => {
                state.next_id = id;
                state.active = Some(Active {
                    id,
                    epoch: expected_epoch,
                    cancel: cancel.clone(),
                    wake: None,
                });
            }
            Err(mpsc::TrySendError::Full(_)) => return Err(Admission::Busy),
            Err(mpsc::TrySendError::Disconnected(_)) => {
                state.status = Status::Closed;
                return Err(Admission::Closed);
            }
        }
        Ok(Task {
            id,
            epoch: expected_epoch,
            cancel,
            reply: Some(receive),
        })
    }
    /// Logical revocation is immediate under the state mutex: no new review
    /// using the old epoch can be admitted. Await snapshot Locked for worker
    /// acknowledgement; an in-flight KDF cannot be forcibly interrupted.
    pub fn request_lock(&self) {
        if let Ok(mut state) = self.control.state.lock() {
            if matches!(state.status, Status::Closed | Status::Unavailable(_)) {
                return;
            }
            retire(&mut state, &self.control);
            if state.status != Status::Closed {
                state.status = Status::Locking;
            }
        }
        let _ = self.send.try_send(Message::Wake);
    }
}
impl Drop for VaultWorker {
    fn drop(&mut self) {
        self.control.stop.store(true, Ordering::Release);
        if let Ok(mut s) = self.control.state.lock() {
            retire(&mut s, &self.control);
            s.status = Status::Closed;
        }
        let _ = self.send.try_send(Message::Wake);
    }
}
fn retire(state: &mut State, control: &Control) {
    if let Some(active) = &state.active {
        active.cancel.store(true, Ordering::Release);
        if let Some(wake) = &active.wake {
            wake.cancel();
        }
    }
    if let Some(epoch) = state.epoch.checked_add(1) {
        state.epoch = epoch;
    } else {
        // Never reuse an authorization epoch after overflow.
        state.status = Status::Closed;
        control.stop.store(true, Ordering::Release);
    }
}
fn current(state: &State, job: &Job, control: &Control) -> bool {
    !control.stop.load(Ordering::Acquire)
        && state.epoch == job.epoch
        && !job.cancel.load(Ordering::Acquire)
        && state.active.as_ref().is_some_and(|a| {
            a.id == job.id && a.epoch == job.epoch && Arc::ptr_eq(&a.cancel, &job.cancel)
        })
}
fn execute(
    vault: &Vault,
    lease: &mut Option<VaultLease>,
    op: Operation,
) -> Result<Applied, VaultError> {
    match op {
        Operation::Create(master) => {
            *lease = Some(vault.create(master)?);
            Ok(Applied::Created)
        }
        Operation::Unlock(master) => {
            *lease = Some(vault.unlock(master)?);
            Ok(Applied::Unlocked)
        }
        Operation::List => Ok(Applied::Listed(
            lease.as_ref().ok_or(VaultError::Locked)?.list()?,
        )),
        Operation::Insert { kind, label, value } => Ok(Applied::Inserted(
            lease
                .as_ref()
                .ok_or(VaultError::Locked)?
                .insert(kind, label, value)?,
        )),
        Operation::Replace {
            reference,
            label,
            value,
        } => Ok(Applied::Replaced(
            lease
                .as_ref()
                .ok_or(VaultError::Locked)?
                .replace(reference, label, value)?,
        )),
        Operation::Remove(reference) => {
            lease
                .as_ref()
                .ok_or(VaultError::Locked)?
                .remove(reference)?;
            Ok(Applied::Removed)
        }
        Operation::Rekey { old, new } => {
            lease.as_ref().ok_or(VaultError::Locked)?.rekey(old, new)?;
            *lease = None;
            Ok(Applied::Rekeyed)
        }
    }
}
fn revoke(vault: &Vault, lease: &mut Option<VaultLease>) -> Status {
    *lease = None;
    match vault.lock() {
        Ok(()) => Status::Locked,
        Err(e) => Status::Unavailable(e),
    }
}
struct WorkerExit(Arc<Control>);
impl Drop for WorkerExit {
    fn drop(&mut self) {
        self.0.stop.store(true, Ordering::Release);
        if let Ok(mut s) = self.0.state.lock() {
            if !matches!(s.status, Status::Unavailable(_)) {
                s.status = Status::Closed;
            }
            // A worker panic/exit revokes active permits immediately. Do not
            // leave an authenticated-but-unadmitted route waiting on its timeout.
            if let Some(active) = s.active.take() {
                active.cancel.store(true, Ordering::Release);
                if let Some(wake) = active.wake {
                    wake.cancel();
                }
            }
        }
    }
}
fn prepare_private_directory(dir: &Path) -> Result<(), VaultError> {
    if !dir.is_absolute() || dir.file_name().is_none() {
        return Err(VaultError::InvalidInput);
    }
    // Do not follow or chmod an unexpected pre-existing file/symlink.
    crate::profiles::ordinary_path(dir, true).map_err(|_| VaultError::InvalidFile)?;
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .recursive(true)
        .create(dir)
        .map_err(|_| VaultError::Io)?;
    crate::profiles::ordinary_path(dir, true).map_err(|_| VaultError::InvalidFile)?;
    let meta = dir.symlink_metadata().map_err(|_| VaultError::Io)?;
    if !meta.is_dir() {
        return Err(VaultError::InvalidFile);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(VaultError::InvalidFile);
        }
    }
    Ok(())
}

fn run(
    directory: PathBuf,
    prepare_private: bool,
    receive: Receiver<Message>,
    control: Arc<Control>,
    after_operation: Option<Arc<dyn Fn() + Send + Sync>>,
) {
    let _exit = WorkerExit(control.clone());
    let vault = match (if prepare_private {
        prepare_private_directory(&directory)
    } else {
        Ok(())
    })
    .and_then(|_| Vault::at(directory))
    {
        Ok(vault) => vault,
        Err(error) => {
            if let Ok(mut s) = control.state.lock()
                && s.status != Status::Closed
            {
                s.status = Status::Unavailable(error);
            }
            return;
        }
    };
    let mut lease = None;
    if let Ok(mut s) = control.state.lock()
        && s.status == Status::Initializing
    {
        s.status = Status::Locked;
    }
    loop {
        if control.stop.load(Ordering::Acquire) {
            break;
        }
        // Worker acknowledges an idle lock request promptly, before accepting
        // any further operation. A busy completion handles retirement below.
        if let Ok(mut s) = control.state.lock() {
            if s.status == Status::Locking && s.active.is_none() {
                s.status = revoke(&vault, &mut lease);
            }
        } else {
            break;
        }
        let message = match receive.recv_timeout(Duration::from_millis(30)) {
            Ok(message) => message,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let job = match message {
            Message::Job(job) => job,
            Message::Wake => continue,
            Message::Auth(job) => {
                let result = lease.as_ref().ok_or(VaultError::Locked).and_then(|lease| {
                    lease.read_for_auth(job.reference, |value, guard| {
                        // The bounded disk check just completed. Copy only
                        // under exact active/epoch guard, serial with lock.
                        let state = control.state.lock().map_err(|_| VaultError::Revoked)?;
                        if !auth_current(&state, &control, job.id, job.epoch, &job.cancel) {
                            return Err(VaultError::Revoked);
                        }
                        let text = std::str::from_utf8(value.expose())
                            .map_err(|_| VaultError::InvalidInput)?;
                        let password = crate::SshPassword::new(text.to_owned())
                            .ok_or(VaultError::InvalidInput)?;
                        #[cfg(test)]
                        control.auth_reads.fetch_add(1, Ordering::Relaxed);
                        Ok(AuthMaterial {
                            password,
                            _guard: guard,
                        })
                    })
                });
                if matches!(
                    result,
                    Err(VaultError::Stale | VaultError::InvalidFile | VaultError::Locked)
                ) && let Ok(mut state) = control.state.lock()
                    && auth_current(&state, &control, job.id, job.epoch, &job.cancel)
                {
                    retire(&mut state, &control);
                    state.status = revoke(&vault, &mut lease);
                }
                let _ = job.reply.send(result);
                continue;
            }
        };
        let admitted = control
            .state
            .lock()
            .is_ok_and(|s| current(&s, &job, &control));
        let mutates = job.op.mutates();
        let outcome = if !admitted {
            // No secret is passed to the vault when retired before admission.
            drop(job.op);
            Outcome::CancelledBeforeExecution
        } else {
            let result = execute(&vault, &mut lease, job.op);
            if let Some(after) = &after_operation {
                after();
            }
            match result {
                Ok(value) => Outcome::Completed(value),
                Err(error) => Outcome::Failed(error),
            }
        };
        let mut outcome = outcome;
        if let Ok(mut state) = control.state.lock() {
            let cancelled = control.stop.load(Ordering::Acquire)
                || state.epoch != job.epoch
                || job.cancel.load(Ordering::Acquire);
            let revoked_error = matches!(
                &outcome,
                Outcome::Failed(
                    VaultError::Stale
                        | VaultError::Revoked
                        | VaultError::Locked
                        | VaultError::InvalidFile
                )
            );
            let rekeyed = matches!(&outcome, Outcome::Completed(Applied::Rekeyed));
            if cancelled || revoked_error {
                let status = revoke(&vault, &mut lease);
                if state.epoch == job.epoch {
                    retire(&mut state, &control);
                }
                if !control.stop.load(Ordering::Acquire) {
                    state.status = status;
                } else {
                    state.status = Status::Closed;
                }
                if cancelled && admitted {
                    outcome = Outcome::Retired {
                        committed: mutates && matches!(outcome, Outcome::Completed(_)),
                    };
                }
            } else if rekeyed {
                retire(&mut state, &control);
                if state.status != Status::Closed {
                    state.status = Status::Locked;
                }
            } else {
                state.status = if lease.is_some() {
                    Status::Unlocked
                } else {
                    Status::Locked
                };
            }
            if state
                .active
                .as_ref()
                .is_some_and(|a| a.id == job.id && a.epoch == job.epoch)
            {
                state.active = None;
            }
            // Publish receipt under the logical state lock, so it cannot race
            // a new admission or a lock into being mistaken for a new epoch.
            let _ = job.reply.send(Receipt {
                id: job.id,
                epoch: job.epoch,
                outcome,
            });
        } else {
            break;
        }
    }
    let _ = revoke(&vault, &mut lease);
    if let Ok(mut s) = control.state.lock() {
        s.active = None;
        s.status = Status::Closed;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use zeroize::Zeroizing;
    fn master(v: &str) -> MasterPassword {
        MasterPassword::new(Zeroizing::new(v.as_bytes().to_vec())).unwrap()
    }
    fn secret(v: &str) -> SecretValue {
        SecretValue::new(Zeroizing::new(v.as_bytes().to_vec())).unwrap()
    }
    fn wait_status(w: &VaultWorker, expected: Status) -> Snapshot {
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            let s = w.snapshot();
            if s.status == expected && !s.busy {
                return s;
            }
            assert!(Instant::now() < until, "last status {:?}", s);
            thread::sleep(Duration::from_millis(2));
        }
    }
    fn receipt(task: &mut Task) -> Receipt {
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(r) = task.poll() {
                return r;
            }
            assert!(Instant::now() < until);
            thread::sleep(Duration::from_millis(2));
        }
    }
    #[test]
    fn worker_exit_immediately_retires_and_wakes_reserved_auth() {
        let cancel = Arc::new(AtomicBool::new(false));
        let wake = tokio_util::sync::CancellationToken::new();
        let control = Arc::new(Control {
            state: Mutex::new(State {
                epoch: 2,
                next_id: 7,
                status: Status::Unlocked,
                active: Some(Active {
                    id: 7,
                    epoch: 2,
                    cancel: cancel.clone(),
                    wake: Some(wake.clone()),
                }),
            }),
            stop: AtomicBool::new(false),
            auth_reads: std::sync::atomic::AtomicUsize::new(0),
        });
        drop(WorkerExit(control.clone()));
        assert!(control.stop.load(Ordering::Acquire));
        assert!(cancel.load(Ordering::Acquire));
        assert!(wake.is_cancelled());
        let state = control.state.lock().unwrap();
        assert_eq!(state.status, Status::Closed);
        assert!(state.active.is_none());
    }
    #[test]
    fn one_worker_creates_lists_and_retires_without_returning_secret() {
        let dir = tempfile::tempdir().unwrap();
        let w = VaultWorker::start(dir.path().to_owned()).unwrap();
        let before = wait_status(&w, Status::Locked);
        let mut create = w
            .submit(before.epoch, Operation::Create(master("fixture-master")))
            .ok()
            .unwrap();
        assert!(matches!(
            receipt(&mut create).outcome,
            Outcome::Completed(Applied::Created)
        ));
        let unlocked = wait_status(&w, Status::Unlocked);
        let mut add = w
            .submit(
                unlocked.epoch,
                Operation::Insert {
                    kind: SecretKind::SshPassword,
                    label: "fixture label".into(),
                    value: secret("local synthetic only"),
                },
            )
            .ok()
            .unwrap();
        assert!(matches!(
            receipt(&mut add).outcome,
            Outcome::Completed(Applied::Inserted(_))
        ));
        let mut list = w.submit(unlocked.epoch, Operation::List).ok().unwrap();
        match receipt(&mut list).outcome {
            Outcome::Completed(Applied::Listed(rows)) => {
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].label, "fixture label");
            }
            _ => panic!("metadata receipt missing"),
        }
        w.request_lock();
        assert!(matches!(
            w.submit(unlocked.epoch, Operation::List),
            Err(Admission::Stale)
        ));
        let locked = wait_status(&w, Status::Locked);
        assert!(locked.epoch > unlocked.epoch);
        assert!(matches!(
            w.submit(locked.epoch, Operation::List),
            Err(Admission::InvalidState)
        ));
        let mut wrong = w
            .submit(locked.epoch, Operation::Unlock(master("wrong")))
            .ok()
            .unwrap();
        assert!(matches!(
            receipt(&mut wrong).outcome,
            Outcome::Failed(VaultError::AuthenticationFailed)
        ));
        wait_status(&w, Status::Locked);
    }
    #[test]
    fn lock_while_kdf_operation_finishes_revokes_and_reports_committed_retirement() {
        let dir = tempfile::tempdir().unwrap();
        let (after_tx, after_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = after_tx.send(());
            let _ = release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(30));
        });
        let w = VaultWorker::start_inner(dir.path().to_owned(), Some(hook)).unwrap();
        let locked = wait_status(&w, Status::Locked);
        let mut task = w
            .submit(locked.epoch, Operation::Create(master("fixture-master")))
            .ok()
            .unwrap();
        after_rx.recv_timeout(Duration::from_secs(30)).unwrap(); // committed, not published
        assert!(matches!(
            w.submit(locked.epoch, Operation::List),
            Err(Admission::Busy)
        ));
        w.request_lock();
        assert!(matches!(
            w.submit(locked.epoch, Operation::List),
            Err(Admission::Stale)
        ));
        release_tx.send(()).unwrap();
        assert!(matches!(
            receipt(&mut task).outcome,
            Outcome::Retired { committed: true }
        ));
        let locked2 = wait_status(&w, Status::Locked);
        assert!(locked2.epoch > locked.epoch);
        assert!(Vault::at(dir.path().to_owned()).unwrap().exists().unwrap());
        assert!(task.poll().is_none());
    }
    #[test]
    fn rekey_revokes_old_epoch_and_requires_fresh_master_unlock() {
        let dir = tempfile::tempdir().unwrap();
        let w = VaultWorker::start(dir.path().to_owned()).unwrap();
        let locked = wait_status(&w, Status::Locked);
        let mut create = w
            .submit(locked.epoch, Operation::Create(master("fixture-master")))
            .ok()
            .unwrap();
        assert!(matches!(
            receipt(&mut create).outcome,
            Outcome::Completed(Applied::Created)
        ));
        let unlocked = wait_status(&w, Status::Unlocked);
        let mut rekey = w
            .submit(
                unlocked.epoch,
                Operation::Rekey {
                    old: master("fixture-master"),
                    new: master("fixture-new-master"),
                },
            )
            .ok()
            .unwrap();
        assert!(matches!(
            receipt(&mut rekey).outcome,
            Outcome::Completed(Applied::Rekeyed)
        ));
        let locked = wait_status(&w, Status::Locked);
        assert!(locked.epoch > unlocked.epoch);
        assert!(matches!(
            w.submit(unlocked.epoch, Operation::List),
            Err(Admission::Stale)
        ));
        let mut fresh = w
            .submit(
                locked.epoch,
                Operation::Unlock(master("fixture-new-master")),
            )
            .ok()
            .unwrap();
        assert!(matches!(
            receipt(&mut fresh).outcome,
            Outcome::Completed(Applied::Unlocked)
        ));
        wait_status(&w, Status::Unlocked);
        w.request_lock();
        wait_status(&w, Status::Locked);
    }
    #[test]
    fn explicit_private_directory_worker_setup_uses_only_fixture_path() {
        let parent = tempfile::tempdir().unwrap();
        let path = parent.path().join("native-vault-fixture");
        assert!(!path.exists());
        prepare_private_directory(&path).unwrap();
        assert!(path.is_dir());
        assert!(prepare_private_directory(&path).is_ok());
        let vault = Vault::at(path.clone()).unwrap();
        assert!(!vault.exists().unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt, symlink};
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o077, 0);
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            assert!(matches!(
                prepare_private_directory(&path),
                Err(VaultError::InvalidFile)
            ));
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o077, 0o055);
            let link = parent.path().join("link");
            symlink(&path, &link).unwrap();
            assert!(matches!(
                prepare_private_directory(&link),
                Err(VaultError::InvalidFile)
            ));
        }
    }
    #[test]
    fn string_input_consumes_validates_and_preserves_exact_utf8() {
        assert!(MasterPassword::from_string("  fixture  ".into()).is_ok());
        assert!(MasterPassword::from_string(String::new()).is_err());
        let value = SecretValue::from_string("  测试  ".into()).unwrap();
        assert_eq!(value.expose(), "  测试  ".as_bytes());
        assert!(SecretValue::from_string("x".repeat(4097)).is_err());
    }
}
