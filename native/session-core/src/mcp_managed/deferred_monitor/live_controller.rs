//! Exact request controller for the actual fixed pane probe. No public constructor,
//! transport grant or Workspace activation. The trusted caller must revoke its
//! visible-owner lease on focus/layout/close/catalog loss before admitting bytes.
use super::*;
use crate::{
    MonitorDisclosure, MonitorLease, MonitorReview, MonitorTask, PaneSession,
    pane::mcp_monitor::MonitorOwnerWitness, profiles::SavedProfile,
};

/// Exact original request cancellation and live SSH shell allocation, retained
/// through permit drop. Future Workspace visibility and catalog loss must also
/// revoke this same request token before subsequent transport writes.
struct OwnerLease {
    token: CancellationToken,
    shell: MonitorOwnerWitness,
}
impl OwnerLease {
    fn current(&self, pane: &PaneSession, row: &SavedProfile) -> bool {
        !self.token.is_cancelled() && self.shell.matches(pane, row)
    }
}

enum Phase {
    Review(MonitorReview, bool),
    Running(MonitorTask),
    Disclosure(MonitorDisclosure, bool),
    Writer,
    Terminal,
}

/// Owns request, operation, and result phase. No generic snapshot parameter.
/// Keep alive until both the actual ExecTask receipt and the transport writer's
/// original RequestPermit retirement; retirement never proves peer delivery.
pub(in crate::mcp_managed) struct LiveController {
    binding: Arc<Binding>,
    request: Option<MonitorRequest>,
    owner: OwnerLease,
    phase: Phase,
}
impl LiveController {
    pub(in crate::mcp_managed) fn begin(
        request: MonitorRequest,
        pane: &PaneSession,
        row: &SavedProfile,
    ) -> Option<Self> {
        let binding = request.binding.clone();
        if !binding.scope.installed()
            || row.id.as_str() != binding.selected
            || !binding.live_at(Instant::now())
        {
            binding.cancel.cancel();
            return None;
        }
        let Ok(review) = pane.prepare_mcp_monitor(
            row,
            pane.generation(),
            MonitorLease::with_scope(&binding.cancel, binding.deadline, binding.scope.clone()),
        ) else {
            binding.cancel.cancel();
            return None;
        };
        let owner = OwnerLease {
            token: binding.cancel.clone(),
            shell: review.owner_witness(),
        };
        Some(Self {
            binding,
            request: Some(request),
            owner,
            phase: Phase::Review(review, false),
        })
    }
    pub(in crate::mcp_managed) fn current(&self, pane: &PaneSession, row: &SavedProfile) -> bool {
        self.owner.current(pane, row)
            && self.binding.live_at(Instant::now())
            && !self.binding.terminal.load(Ordering::Acquire)
    }
    pub(in crate::mcp_managed) fn script(
        &mut self,
        pane: &PaneSession,
        row: &SavedProfile,
    ) -> Option<&'static str> {
        if !self.current(pane, row) {
            self.cancel();
            return None;
        }
        match &mut self.phase {
            Phase::Review(review, shown) => {
                *shown = true;
                Some(review.script())
            }
            _ => None,
        }
    }
    pub(in crate::mcp_managed) fn dispatch(
        &mut self,
        confirmed: bool,
        pane: &PaneSession,
        row: &SavedProfile,
    ) -> bool {
        if !self.current(pane, row) {
            self.cancel();
            return false;
        }
        if !matches!(&self.phase, Phase::Review(_, true)) {
            self.cancel();
            return false;
        }
        let Phase::Review(review, true) = std::mem::replace(&mut self.phase, Phase::Writer) else {
            unreachable!("review phase checked");
        };
        if !confirmed {
            self.request.take();
            return false;
        }
        match review.dispatch(true, pane, row) {
            Ok(task) => {
                self.phase = Phase::Running(task);
                true
            }
            Err(_) => {
                self.cancel();
                false
            }
        }
    }
    /// Polls the actual owned execution, never accepts a caller-supplied outcome.
    /// Retired operations continue to poll to their actual terminal receipt.
    pub(in crate::mcp_managed) fn poll_task(
        &mut self,
        pane: &PaneSession,
        row: &SavedProfile,
    ) -> Option<bool> {
        self.poll_with_owner(Some((pane, row)))
    }

    fn poll_with_owner(&mut self, current: Option<(&PaneSession, &SavedProfile)>) -> Option<bool> {
        let current = current.filter(|(pane, row)| self.current(pane, row));
        if current.is_none() {
            self.cancel();
        }
        let Phase::Running(task) = &mut self.phase else {
            return None;
        };
        let result = task.poll(current)?;
        match result {
            Ok(disclosure) if current.is_some() => {
                self.phase = Phase::Disclosure(disclosure, false);
                Some(true)
            }
            _ => {
                self.phase = Phase::Writer;
                self.cancel();
                Some(false)
            }
        }
    }
    pub(in crate::mcp_managed) fn preview(
        &mut self,
        pane: &PaneSession,
        row: &SavedProfile,
    ) -> Option<&str> {
        if !self.current(pane, row) {
            self.cancel();
            return None;
        }
        match &mut self.phase {
            Phase::Disclosure(review, shown) => {
                let preview = review.preview(pane, row)?;
                *shown = true;
                Some(preview)
            }
            _ => None,
        }
    }
    pub(in crate::mcp_managed) fn approve_with_catalog(
        &mut self,
        confirmed: bool,
        pane: &PaneSession,
        row: &SavedProfile,
        catalog_guard: Option<crate::profiles::WriterGuard>,
    ) -> bool {
        if (confirmed && catalog_guard.is_none()) || !self.current(pane, row) {
            self.cancel();
            return false;
        }
        if !matches!(&self.phase, Phase::Disclosure(_, true)) {
            self.cancel();
            return false;
        }
        let Phase::Disclosure(review, true) = std::mem::replace(&mut self.phase, Phase::Writer)
        else {
            unreachable!("disclosure phase checked");
        };
        if !confirmed {
            self.request.take();
            return false;
        }
        let Ok(snapshot) = review
            .approve(true, pane, row)
            .and_then(|approved| approved.into_snapshot(pane, row))
        else {
            self.cancel();
            return false;
        };
        let Some(mut request) = self.request.take() else {
            self.cancel();
            return false;
        };
        // Only the actual disclosure owned by this exact request reaches Decision.
        if !self.current(pane, row) || !Arc::ptr_eq(&request.binding, &self.binding) {
            self.cancel();
            return false;
        }
        let accepted = request.response.take().is_some_and(|send| {
            send.send(Decision {
                binding: self.binding.clone(),
                approved: Some(snapshot),
                catalog_guard,
            })
            .is_ok()
        });
        if !accepted {
            self.cancel();
        }
        accepted
    }
    pub(in crate::mcp_managed) fn cancellation(&self) -> CancellationToken {
        self.binding.cancel.clone()
    }
    pub(in crate::mcp_managed) fn cancel(&mut self) {
        self.binding.cancel.cancel();
        self.request.take();
        if let Phase::Running(task) = &self.phase {
            task.cancel();
        } else if !matches!(&self.phase, Phase::Terminal) {
            self.phase = Phase::Writer;
        }
    }
    /// When the actual pane disappears, do not invent a replacement or drop
    /// an admitted task before its terminal receipt. Poll cancellation only.
    pub(in crate::mcp_managed) fn retire_without_owner(&mut self) -> bool {
        self.cancel();
        let _ = self.poll_with_owner(None);
        if matches!(&self.phase, Phase::Running(_)) {
            return false;
        }
        if self.binding.terminal.load(Ordering::Acquire) {
            self.phase = Phase::Terminal;
            return true;
        }
        false
    }
    pub(in crate::mcp_managed) fn retired(
        &mut self,
        pane: &PaneSession,
        row: &SavedProfile,
    ) -> bool {
        if matches!(&self.phase, Phase::Running(_)) {
            if !self.current(pane, row) {
                self.cancel();
            }
            return false;
        }
        if self.binding.terminal.load(Ordering::Acquire) {
            self.request.take();
            self.phase = Phase::Terminal;
            return true;
        }
        if !self.current(pane, row) {
            self.cancel();
        }
        false
    }
}
impl Drop for LiveController {
    fn drop(&mut self) {
        if !self.binding.terminal.load(Ordering::Acquire) {
            self.cancel();
        }
        if let Phase::Running(task) = &self.phase {
            task.cancel();
        }
    }
}
