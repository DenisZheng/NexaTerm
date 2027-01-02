//! Move-only one-attempt revocation guard. The caller must independently
//! authorize the exact V6 route, bytes and current visible owner; a true
//! witness is never an authorization by itself. Receipt phases are
//! conservative *possibly* transferred, never delivery acknowledgements.
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    time::Duration,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransferPhase {
    NotDispatched,
    ProxyPossiblySubmitted,
    SshPossiblySubmitted,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TransferSnapshot {
    pub phase: TransferPhase,
    pub revoked: bool,
}

struct State {
    witness: Box<dyn Fn() -> bool + Send + Sync>,
    revoked: AtomicBool,
    phase: AtomicU8,
}
impl State {
    fn current(&self) -> bool {
        if self.revoked.load(Ordering::Acquire) {
            return false;
        }
        if !(self.witness)() {
            self.revoked.store(true, Ordering::Release);
            return false;
        }
        !self.revoked.load(Ordering::Acquire)
    }
}

/// No Clone, Debug, serialization or credentials. A false observation is
/// terminal; a new witness cannot rearm the same attempt.
pub struct EphemeralProxyTransfer(Arc<State>);
impl EphemeralProxyTransfer {
    pub fn new(witness: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self(Arc::new(State {
            witness: Box::new(witness),
            revoked: AtomicBool::new(false),
            phase: AtomicU8::new(0),
        }))
    }

    pub fn receipt(&self) -> TransferReceipt {
        TransferReceipt(self.0.clone())
    }

    pub(crate) fn current(&self) -> bool {
        self.0.current()
    }

    fn mark(&self, phase: u8) -> bool {
        if !self.current() {
            return false;
        }
        // Mark BEFORE the protocol operation. A cancellation racing the
        // write/handoff can never be reported as definitely unsent.
        self.0.phase.fetch_max(phase, Ordering::AcqRel);
        self.current()
    }

    pub(crate) fn admit_proxy_write(&self) -> bool {
        self.mark(1)
    }

    pub(crate) fn admit_ssh_handoff(&self) -> bool {
        self.mark(2)
    }
}

/// Read-only phase and revocation receipt. Polling can discover revocation
/// but grants no authority to construct or send a request.
#[derive(Clone)]
pub struct TransferReceipt(Arc<State>);
impl TransferReceipt {
    pub fn snapshot(&self) -> TransferSnapshot {
        let revoked = self.0.revoked.load(Ordering::Acquire);
        let phase = match self.0.phase.load(Ordering::Acquire) {
            0 => TransferPhase::NotDispatched,
            1 => TransferPhase::ProxyPossiblySubmitted,
            _ => TransferPhase::SshPossiblySubmitted,
        };
        TransferSnapshot { phase, revoked }
    }

    pub(crate) fn revoke(&self) {
        self.0.revoked.store(true, Ordering::Release);
    }

    pub(crate) async fn wait_revoked(&self) {
        while self.0.current() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
}
