//! Read-only, thread-safe invalidation witness; never an authorization.
//! No input, client, window handle, modal payload or application data crosses
//! the thread boundary. An old snapshot can only lose validity.

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

#[derive(Clone)]
pub(crate) struct EpochState(Arc<AtomicU64>);

impl EpochState {
    pub(crate) fn invalidate(&self) {
        // Zero is terminal. Overflow intentionally retires rather than
        // wrapping to an earlier value. The previous state is never reused.
        let mut old = self.0.load(Ordering::Acquire);
        while old != 0 {
            let next = old.checked_add(1).unwrap_or(0);
            match self
                .0
                .compare_exchange_weak(old, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return,
                Err(current) => old = current,
            }
        }
    }

    pub(crate) fn retire(&self) {
        self.0.store(0, Ordering::Release);
    }

    pub(crate) fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    fn snapshot(&self) -> Option<EpochSnapshot> {
        let expected = self.0.load(Ordering::Acquire);
        (expected != 0).then(|| EpochSnapshot {
            state: self.clone(),
            expected,
        })
    }
}

/// Single owner. Dropping the actual Window/App invalidates snapshots even
/// if cloned invalidators and worker-side read-only witnesses outlive it.
pub(crate) struct EpochOwner(EpochState);

impl EpochOwner {
    pub(crate) fn new() -> Self {
        Self(EpochState(Arc::new(AtomicU64::new(1))))
    }

    pub(crate) fn state(&self) -> EpochState {
        self.0.clone()
    }

    pub(crate) fn invalidate(&self) {
        self.0.invalidate();
    }

    pub(crate) fn retire(&self) {
        self.0.retire();
    }
}

impl Drop for EpochOwner {
    fn drop(&mut self) {
        self.retire();
    }
}

struct EpochSnapshot {
    state: EpochState,
    expected: u64,
}

impl EpochSnapshot {
    fn is_current(&self) -> bool {
        self.state.0.load(Ordering::Acquire) == self.expected
    }
}

/// Opaque, read-only revocation observation for one exact window and App.
/// A current witness means only that the captured epochs are still equal:
/// it is not proof of focus, consent, input origin, painted content, modal
/// absence or authorization to send input. A caller must independently
/// validate those conditions. A concurrent operation already in flight
/// when invalidation races the check cannot be recalled.
pub struct InteractionScopeWitness {
    window: EpochSnapshot,
    app: EpochSnapshot,
}

impl InteractionScopeWitness {
    pub(crate) fn capture(window: &EpochOwner, app: &EpochOwner) -> Option<Self> {
        Some(Self {
            window: window.0.snapshot()?,
            app: app.0.snapshot()?,
        })
    }

    /// Check immediately before each separately guarded operation. Never
    /// cache a positive result as permission for a subsequent operation.
    pub fn is_current(&self) -> bool {
        self.window.is_current() && self.app.is_current()
    }
}

/// Read-only, opaque revocation observation for the explicit interaction-owner
/// transitions of one Window and App. Unlike `InteractionScopeWitness`,
/// ordinary View notifications, repaint scheduling and cursor animation do
/// not invalidate it. It does not attest that the rendered layout stays valid.
///
/// A consumer must synchronously call `Window::invalidate_interaction_scope`
/// before every application-owned recipient, layout, ownership, or overlay
/// change. An application that cannot account for all such changes must not
/// use this witness for an operation that depends on stable ownership.
/// Never use it to substitute for positive authorization or input provenance.
/// An operation that races invalidation cannot be recalled.
pub struct InteractionOwnerWitness(InteractionScopeWitness);

impl InteractionOwnerWitness {
    pub(crate) fn capture(window: &EpochOwner, app: &EpochOwner) -> Option<Self> {
        InteractionScopeWitness::capture(window, app).map(Self)
    }

    /// Check immediately before every separately guarded operation.
    pub fn is_current(&self) -> bool {
        self.0.is_current()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_window_and_app_epochs_never_rearm() {
        let window = EpochOwner::new();
        let app = EpochOwner::new();
        let stale = InteractionScopeWitness::capture(&window, &app).unwrap();
        assert!(app.state().same(&app.state()));
        assert!(!app.state().same(&EpochOwner::new().state()));
        window.invalidate();
        window.invalidate();
        assert!(!stale.is_current());
        let next = InteractionScopeWitness::capture(&window, &app).unwrap();
        app.invalidate();
        assert!(!next.is_current());
        assert!(!stale.is_current());
    }

    #[test]
    fn explicit_owner_observation_is_independent_from_paint_but_not_app() {
        let paint = EpochOwner::new();
        let owner = EpochOwner::new();
        let app = EpochOwner::new();
        let paint_witness = InteractionScopeWitness::capture(&paint, &app).unwrap();
        let owner_witness = InteractionOwnerWitness::capture(&owner, &app).unwrap();
        paint.invalidate();
        assert!(!paint_witness.is_current());
        assert!(owner_witness.is_current());
        app.invalidate();
        assert!(!owner_witness.is_current());
        let next = InteractionOwnerWitness::capture(&owner, &app).unwrap();
        drop(owner);
        assert!(!next.is_current());
    }

    #[test]
    fn exhaustion_and_drop_are_terminal_even_with_cloned_state() {
        let window = EpochOwner::new();
        let app = EpochOwner::new();
        window.0.0.store(u64::MAX, Ordering::Release);
        let old = InteractionScopeWitness::capture(&window, &app).unwrap();
        let state = window.state();
        state.invalidate();
        assert!(!old.is_current());
        state.invalidate();
        assert!(InteractionScopeWitness::capture(&window, &app).is_none());
        let fresh = EpochOwner::new();
        let worker = InteractionScopeWitness::capture(&fresh, &app).unwrap();
        let shared = fresh.state();
        drop(fresh);
        shared.invalidate();
        assert!(!worker.is_current());
    }

    #[test]
    fn witness_is_send_sync_and_revocable_on_worker() {
        fn send_sync<T: Send + Sync>() {}
        send_sync::<InteractionScopeWitness>();
        let window = EpochOwner::new();
        let app = EpochOwner::new();
        let worker = InteractionScopeWitness::capture(&window, &app).unwrap();
        let (first_tx, first_rx) = std::sync::mpsc::channel();
        let (next_tx, next_rx) = std::sync::mpsc::channel();
        let task = std::thread::spawn(move || {
            assert!(worker.is_current());
            first_tx.send(()).unwrap();
            next_rx.recv().unwrap();
            assert!(!worker.is_current());
        });
        first_rx.recv().unwrap();
        window.invalidate();
        next_tx.send(()).unwrap();
        task.join().unwrap();
    }
}
