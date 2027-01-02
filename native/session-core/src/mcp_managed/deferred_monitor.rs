//! Private deferred response substrate. Only an explicitly installed local
//! grant (currently synthetic fixture only) can loan one request to its
//! bounded local lane. No command/SSH executor, public constructor or tool
//! advertisement. The future actual UI must supply the approved row/pane,
//! owner, request/result reviews, and cancellation of its own exec task.
use super::{Gateway, PolicyError, PreparedReply, RequestPermit, ResponseData, Route};
use crate::{
    mcp_protocol::{DeferredMonitorCall, RequestKey},
    profiles::WriterGuard,
    remote_exec::OperationScope,
    remote_monitor::mcp_probe::ApprovedSnapshot,
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

#[cfg(test)]
mod request_controller;

// Actual controller is reached only through the sealed worker request lane.
// The grant constructor remains fixture-only pending visible-owner proof.
pub(super) mod live_controller;

const MAX_OPERATION: Duration = Duration::from_secs(45);

pub(super) struct MonitorGrant {
    selected: String,
    generation: u64,
    claimed: AtomicBool,
    requests: mpsc::Sender<MonitorRequest>,
    limit: Duration,
}
impl MonitorGrant {
    pub(super) fn selected(&self) -> &str {
        &self.selected
    }
    pub(super) fn offer(&self, generation: u64) -> Option<super::MonitorOffer<'_>> {
        (self.generation == generation
            && !self.claimed.load(Ordering::Acquire)
            && !self.requests.is_closed())
        .then_some(super::MonitorOffer {
            selected: &self.selected,
        })
    }

    pub(super) fn claim(
        &self,
        gateway: &Gateway,
        mut permit: RequestPermit,
        call: DeferredMonitorCall,
        now: Instant,
    ) -> Result<DeferredReply, PolicyError> {
        // No Gateway mutex across a move/drop of the permit, await or
        // channel send. Validate exact authenticated request again first.
        {
            let state = gateway.control.lock()?;
            gateway.current(&state, &permit, now, true)?;
            if !matches!(&permit.route, Route::Rpc(id) if state.session.as_ref().is_some_and(|s| &s.id == id))
                || permit.generation != self.generation
                || call.selected_id() != self.selected
            {
                return Err(PolicyError::WrongOwner);
            }
            // Consumes once even if the local receiver subsequently fails.
            // Rotation cannot reset this original reviewed grant.
            self.claimed
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .map_err(|_| PolicyError::Unavailable)?;
        }
        let Route::Rpc(session) = &permit.route else {
            return Err(PolicyError::InvalidBody);
        };
        let deadline = now
            .checked_add(self.limit.min(MAX_OPERATION))
            .ok_or(PolicyError::TimedOut)?
            .min(gateway.deadline());
        if deadline <= now {
            return Err(PolicyError::TimedOut);
        }
        permit.response_deadline = Some(deadline);
        // This is the exact request cancellation token retained by the
        // eventual authorized writer (child of accepted connection/epoch).
        // Local UI can cancel only this request; not a new service owner.
        let terminal = {
            let terminal = Arc::new(AtomicBool::new(false));
            permit.terminal = Some(terminal.clone());
            terminal
        };
        let scope = Arc::new(OperationScope::new(permit.cancellation()));
        permit.monitor_scope = Some(scope.clone());
        let binding = Arc::new(Binding {
            key: call.key().ok_or(PolicyError::InvalidBody)?,
            terminal,
            generation: permit.generation,
            nonce: permit.nonce,
            session: session.clone(),
            selected: self.selected.clone(),
            deadline,
            cancel: permit.cancellation(),
            scope,
        });
        let (send, receive) = oneshot::channel();
        let request = MonitorRequest {
            binding: binding.clone(),
            response: Some(send),
        };
        // Never wait while retaining policy lock or enqueue extra work.
        // Receiver absence returns an ordinary unavailable result below.
        if !binding.live_at(Instant::now()) {
            return Err(PolicyError::Retired);
        }
        let _ = self.requests.try_send(request);
        Ok(DeferredReply {
            binding,
            permit,
            call,
            receive,
        })
    }

    /// Deliberately no production constructor. A future trusted UI-bound
    /// start must construct the exact approved selected-row grant + lane.
    #[cfg(test)]
    pub(super) fn fixture(
        selected: String,
        limit: Duration,
    ) -> (Arc<Self>, mpsc::Receiver<MonitorRequest>) {
        let (requests, rx) = mpsc::channel(1);
        (
            Arc::new(Self {
                selected,
                generation: 1,
                claimed: AtomicBool::new(false),
                requests,
                limit: limit.min(MAX_OPERATION),
            }),
            rx,
        )
    }
}

struct Binding {
    key: RequestKey,
    terminal: Arc<AtomicBool>,
    generation: u64,
    nonce: u64,
    session: String,
    selected: String,
    deadline: Instant,
    cancel: CancellationToken,
    scope: Arc<OperationScope>,
}
impl Binding {
    fn live_at(&self, now: Instant) -> bool {
        now < self.deadline && self.scope.current() && !self.cancel.is_cancelled()
    }
}

struct Decision {
    binding: Arc<Binding>,
    approved: Option<ApprovedSnapshot>,
    catalog_guard: Option<WriterGuard>,
}

/// Move-only private receiver payload. No arbitrary command/rpc parameters,
/// raw client body, credentials, or generic JSON response authority.
pub(super) struct MonitorRequest {
    binding: Arc<Binding>,
    response: Option<oneshot::Sender<Decision>>,
}
impl Drop for MonitorRequest {
    fn drop(&mut self) {
        // An unavailable receiver or abandoned review can only yield a
        // generic unavailable response, never approved bytes or a retry.
        if let Some(response) = self.response.take() {
            let _ = response.send(Decision {
                binding: self.binding.clone(),
                approved: None,
                catalog_guard: None,
            });
        }
    }
}
impl MonitorRequest {
    pub(super) fn selected(&self) -> &str {
        &self.binding.selected
    }
    pub(super) fn generation(&self) -> u64 {
        self.binding.generation
    }
    pub(super) fn cancellation(&self) -> CancellationToken {
        self.binding.cancel.clone()
    }
    pub(super) fn install_scope(&self, proof: impl Fn() -> bool + Send + Sync + 'static) -> bool {
        self.binding.scope.install(proof)
    }
}

#[cfg(test)]
impl MonitorRequest {
    pub(super) fn fixture_identity(&self) -> (u64, u64, &str, &str, Instant) {
        (
            self.binding.generation,
            self.binding.nonce,
            &self.binding.session,
            &self.binding.selected,
            self.binding.deadline,
        )
    }
    // Transport fixture escape hatch only; production must never accept a
    // detached snapshot. The test-only request controller owns all phases.
    pub(super) fn fixture_approved_snapshot(mut self, snapshot: ApprovedSnapshot) -> bool {
        if !self.binding.live_at(Instant::now()) {
            return false;
        }
        self.response.take().is_some_and(|response| {
            response
                .send(Decision {
                    binding: self.binding.clone(),
                    approved: Some(snapshot),
                    catalog_guard: None,
                })
                .is_ok()
        })
    }
}

/// Owns the original cap-one exact request until validated decision and
/// onward through PreparedReply/AuthorizedReply. Never store arbitrary
/// response bytes or a public "bound" / "approved" caller flag here.
pub(super) struct DeferredReply {
    binding: Arc<Binding>,
    permit: RequestPermit,
    call: DeferredMonitorCall,
    receive: oneshot::Receiver<Decision>,
}
impl DeferredReply {
    pub(super) fn deadline(&self) -> Instant {
        self.binding.deadline
    }
    pub(super) fn cancellation(&self) -> CancellationToken {
        self.binding.cancel.clone()
    }
    pub(super) async fn finish(mut self, gateway: &Gateway) -> Result<PreparedReply, PolicyError> {
        let decision = loop {
            if !self.binding.live_at(Instant::now()) {
                return Err(PolicyError::Retired);
            }
            tokio::select! {
                biased;
                received = &mut self.receive => break received.map_err(|_| PolicyError::Unavailable)?,
                _ = tokio::time::sleep(Duration::from_millis(5)) => {}
            }
        };
        #[cfg(not(test))]
        if decision.approved.is_some()
            && (decision.catalog_guard.is_none() || !self.binding.scope.installed())
        {
            return Err(PolicyError::Retired);
        }
        // Recheck exact response identity and same authenticated current
        // session/permit with both cancellation and response deadline.
        // This lock is scoped before bytes are prepared or permit moved.
        {
            let state = gateway.control.lock()?;
            gateway.current(&state, &self.permit, Instant::now(), false)?;
            if !Arc::ptr_eq(&self.binding, &decision.binding)
                || self.binding.generation != self.permit.generation
                || self.binding.nonce != self.permit.nonce
                || self.call.key().as_ref() != Some(&self.binding.key)
                || self.binding.selected != self.call.selected_id()
                || !state
                    .session
                    .as_ref()
                    .is_some_and(|s| s.id == self.binding.session)
                || self.binding.cancel.is_cancelled()
                || Instant::now() >= self.binding.deadline
            {
                return Err(PolicyError::Retired);
            }
        }
        let data = self
            .call
            .response(decision.approved.as_ref())
            .map_err(|_| PolicyError::Unavailable)?;
        if !self.binding.live_at(Instant::now()) {
            return Err(PolicyError::Retired);
        }
        {
            let state = gateway.control.lock()?;
            gateway.current(&state, &self.permit, Instant::now(), false)?;
        }
        // Cooperative catalog writers use the same file lock. Retain it
        // through the actual HTTP writer receipt, not just JSON preparation.
        self.permit._monitor_catalog_guard = decision.catalog_guard;
        Ok(PreparedReply {
            permit: self.permit,
            data: ResponseData::rpc(Some(data), None),
        })
    }
}
