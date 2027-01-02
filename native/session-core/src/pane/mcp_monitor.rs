//! Typed local bridge for the fixed MCP monitor probe. No listener, RPC
//! registration, arbitrary command, automatic dispatch or disclosure.
//! The trusted Workspace caller must independently verify the active visible
//! pane, exact saved catalog row, local consent and service request lifetime.
use super::*;
use crate::{
    profiles::SavedProfile,
    remote_exec::{Admission, ExecTask, OperationScope, Outcome},
    remote_monitor::mcp_probe::{
        ApprovedSnapshot, DisclosureReview, PendingProbe, ProbeError, ProbeReview,
    },
};
use std::sync::OnceLock;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroize;

const MAX_LEASE: Duration = Duration::from_secs(45);

/// A local child of the original request's cancellation token. Cancelling or
/// dropping this one operation never cancels its parent or another request.
pub struct MonitorLease {
    cancel: CancellationToken,
    deadline: Instant,
    scope: Option<Arc<OperationScope>>,
}

impl MonitorLease {
    pub fn new(parent: &CancellationToken, deadline: Instant) -> Self {
        Self {
            cancel: parent.child_token(),
            deadline: deadline.min(Instant::now() + MAX_LEASE),
            scope: None,
        }
    }

    pub(crate) fn with_scope(
        parent: &CancellationToken,
        deadline: Instant,
        scope: Arc<OperationScope>,
    ) -> Self {
        let mut lease = Self::new(parent, deadline);
        lease.scope = Some(scope);
        lease
    }

    fn live(&self) -> bool {
        self.scope.as_ref().is_none_or(|scope| scope.current())
            && !self.cancel.is_cancelled()
            && Instant::now() < self.deadline
    }

    fn revoke(&self) {
        self.cancel.cancel();
    }
}

impl Drop for MonitorLease {
    fn drop(&mut self) {
        self.revoke();
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum MonitorError {
    Declined,
    StaleBeforeAdmission,
    RetiredAfterAdmission { may_have_run: bool },
    Admission(Admission),
    Probe(ProbeError),
}

#[derive(Clone)]
struct Binding {
    row: SavedProfile,
    generation: u64,
    shell: Arc<OnceLock<Instant>>,
}

impl Binding {
    fn connection<'a>(&self, pane: &'a PaneSession, row: &SavedProfile) -> Option<&'a Connection> {
        if &self.row != row {
            return None;
        }
        let connection = pane.mcp_monitor_connection(row, self.generation)?;
        Arc::ptr_eq(&self.shell, connection.shell_ready.as_ref()?).then_some(connection)
    }
}

/// Exact direct live shell witness retained by the private MCP writer owner.
/// Does not grant dispatch or disclosure, and cannot survive a reconnect.
pub(crate) struct MonitorOwnerWitness(Binding);
impl MonitorOwnerWitness {
    pub(crate) fn matches(&self, pane: &PaneSession, row: &SavedProfile) -> bool {
        self.0.connection(pane, row).is_some()
    }
}

/// Inert move-only dispatch review. The only command obtainable by this
/// bridge is the existing fixed literal probe; no caller-supplied text.
pub struct MonitorReview {
    binding: Binding,
    lease: MonitorLease,
    review: ProbeReview,
}

impl PaneSession {
    fn mcp_monitor_connection(&self, row: &SavedProfile, generation: u64) -> Option<&Connection> {
        // Reuse the strict ordinary direct SSH gate (actual shell ACK, live
        // transport, no proxy/jump/vault/advanced/X11/restore/batch/local).
        let connection = self.reviewed_input_connection(generation).ok()?;
        if self.mixed_saved.is_some() || connection.exec.is_none() {
            return None;
        }
        let saved = row.profile.target().ok()?;
        let live = self.target.as_ref()?;
        let auth_matches = match (&saved.auth, &live.auth) {
            (TargetAuth::PrivateKey(a), TargetAuth::PrivateKey(b)) => a == b,
            (TargetAuth::Password, TargetAuth::Password) => true,
            _ => false,
        };
        (auth_matches
            && saved.proxy.is_none()
            && live.proxy.is_none()
            && saved.address == live.address
            && saved.user == live.user
            && saved.host_key == live.host_key)
            .then_some(connection)
    }

    /// Called by trusted local code after resolving the actual saved row.
    /// The caller still owns visible-pane and fresh catalog verification.
    pub fn prepare_mcp_monitor(
        &self,
        row: &SavedProfile,
        generation: u64,
        lease: MonitorLease,
    ) -> Result<MonitorReview, MonitorError> {
        if !lease.live() {
            return Err(MonitorError::StaleBeforeAdmission);
        }
        let connection = self
            .mcp_monitor_connection(row, generation)
            .ok_or(MonitorError::StaleBeforeAdmission)?;
        let shell = connection
            .shell_ready
            .as_ref()
            .ok_or(MonitorError::StaleBeforeAdmission)?
            .clone();
        Ok(MonitorReview {
            binding: Binding {
                row: row.clone(),
                generation,
                shell,
            },
            lease,
            review: ProbeReview::new(),
        })
    }
}

impl MonitorReview {
    pub(crate) fn owner_witness(&self) -> MonitorOwnerWitness {
        MonitorOwnerWitness(self.binding.clone())
    }

    pub fn script(&self) -> &'static str {
        self.review.script()
    }

    /// Consumes even a declined or stale review. Actual execution goes into
    /// the existing independent bounded exec queue, with the original
    /// request cancellation/deadline carried to the worker.
    pub fn dispatch(
        self,
        confirmed: bool,
        pane: &PaneSession,
        row: &SavedProfile,
    ) -> Result<MonitorTask, MonitorError> {
        if !confirmed {
            return Err(MonitorError::Declined);
        }
        if !self.lease.live() {
            return Err(MonitorError::StaleBeforeAdmission);
        }
        let connection = self
            .binding
            .connection(pane, row)
            .ok_or(MonitorError::StaleBeforeAdmission)?;
        let (command, pending) = self.review.approve(true).map_err(MonitorError::Probe)?;
        let client = connection
            .exec
            .as_ref()
            .ok_or(MonitorError::StaleBeforeAdmission)?;
        let exec = match &self.lease.scope {
            Some(scope) => client.request_with_scope(
                command,
                &self.lease.cancel,
                self.lease.deadline,
                scope.clone(),
            ),
            None => client.request_with_lease(command, &self.lease.cancel, self.lease.deadline),
        }
        .map_err(MonitorError::Admission)?;
        Ok(MonitorTask {
            active: Some(Active {
                binding: self.binding,
                lease: self.lease,
                pending,
                exec,
            }),
        })
    }
}

struct Active {
    binding: Binding,
    lease: MonitorLease,
    pending: PendingProbe,
    exec: ExecTask,
}

pub struct MonitorTask {
    active: Option<Active>,
}

impl MonitorTask {
    pub fn cancel(&self) {
        if let Some(active) = &self.active {
            active.lease.revoke();
            active.exec.cancel();
        }
    }

    /// The caller supplies its independently resolved current pane and row
    /// (None on loss of visibility/authorization). Cancel before polling if
    /// they no longer match; retain the task until its actual terminal
    /// receipt. Never disclose a completed-but-retired sample.
    pub fn poll(
        &mut self,
        current: Option<(&PaneSession, &SavedProfile)>,
    ) -> Option<Result<MonitorDisclosure, MonitorError>> {
        let active = self.active.as_mut()?;
        if !active.lease.live()
            || current.is_none_or(|(pane, row)| active.binding.connection(pane, row).is_none())
        {
            active.lease.revoke();
            active.exec.cancel();
        }
        let mut outcome = active.exec.poll()?;
        let active = self.active.take().expect("monitor receipt owner");
        if !active.lease.live()
            || current.is_none_or(|(pane, row)| active.binding.connection(pane, row).is_none())
        {
            return Some(Err(MonitorError::RetiredAfterAdmission {
                may_have_run: discard_sample(&mut outcome),
            }));
        }
        Some(
            active
                .pending
                .finish(outcome)
                .map(|review| MonitorDisclosure {
                    binding: active.binding,
                    lease: active.lease,
                    review,
                })
                .map_err(MonitorError::Probe),
        )
    }
}

fn discard_sample(outcome: &mut Outcome) -> bool {
    match outcome {
        Outcome::Completed { stdout, stderr, .. } => {
            stdout.zeroize();
            stderr.zeroize();
            true
        }
        Outcome::Rejected => false,
        Outcome::Incomplete { may_have_run, .. } => *may_have_run,
    }
}

/// Exact bounded result for an independent local disclosure review.
pub struct MonitorDisclosure {
    binding: Binding,
    lease: MonitorLease,
    review: DisclosureReview,
}

impl MonitorDisclosure {
    pub fn preview(&self, pane: &PaneSession, row: &SavedProfile) -> Option<&str> {
        (self.lease.live() && self.binding.connection(pane, row).is_some())
            .then(|| self.review.preview())
    }

    pub fn approve(
        self,
        confirmed: bool,
        pane: &PaneSession,
        row: &SavedProfile,
    ) -> Result<MonitorApproved, MonitorError> {
        if !confirmed {
            return Err(MonitorError::Declined);
        }
        if !self.lease.live() || self.binding.connection(pane, row).is_none() {
            return Err(MonitorError::RetiredAfterAdmission { may_have_run: true });
        }
        let snapshot = self.review.approve(true).map_err(MonitorError::Probe)?;
        Ok(MonitorApproved {
            binding: self.binding,
            lease: self.lease,
            snapshot,
        })
    }
}

pub struct MonitorApproved {
    binding: Binding,
    lease: MonitorLease,
    snapshot: ApprovedSnapshot,
}

impl MonitorApproved {
    /// Last local recheck before handing the typed snapshot to an eventual
    /// exact managed request writer. The transport still must verify its own
    /// session, permit, selected row and cancellation before writing bytes.
    pub fn into_snapshot(
        self,
        pane: &PaneSession,
        row: &SavedProfile,
    ) -> Result<ApprovedSnapshot, MonitorError> {
        if !self.lease.live() || self.binding.connection(pane, row).is_none() {
            return Err(MonitorError::RetiredAfterAdmission { may_have_run: true });
        }
        Ok(self.snapshot)
    }
}
