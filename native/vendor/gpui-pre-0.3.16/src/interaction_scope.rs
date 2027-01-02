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

// Immediate input provenance transaction. This is a core-dispatch seam,
// separate from the worker-safe read-only interaction witnesses above.
// Thread-local scope deliberately covers nested dispatch across all Windows
// and Apps on the current UI thread; an inner dispatch never restores the
// older transaction. No event, pointer, witness, or token escapes publicly.
use std::{cell::RefCell, marker::PhantomData, rc::Rc};

struct OriginState {
    generation: u64,
    depth: u32,
    active: Option<OriginCandidate>,
}

impl OriginState {
    fn retire(&mut self) {
        self.active = None;
        if self.generation != 0 {
            self.generation = self.generation.checked_add(1).unwrap_or(0);
        }
    }
}

thread_local! {
    static KEY_ORIGIN: RefCell<OriginState> = const { RefCell::new(OriginState {
        generation: 1, depth: 0, active: None,
    }) };
}

/// Private dispatch registration lifetime. No public setter.
pub(crate) struct OriginDispatch {
    generation: u64,
    outermost: bool,
    same_thread: PhantomData<Rc<()>>,
}

pub(crate) struct OriginCandidate {
    generation: u64,
    window_address: usize,
    event_address: usize,
    interaction: InteractionScopeWitness,
    same_thread: PhantomData<Rc<()>>,
}

pub(crate) struct BubbleOrigin(u64, PhantomData<Rc<()>>);

impl OriginDispatch {
    pub(crate) fn enter() -> Self {
        KEY_ORIGIN.with(|state| {
            let mut state = state.borrow_mut();
            state.retire();
            let outermost = state.depth == 0;
            if let Some(depth) = state.depth.checked_add(1) {
                state.depth = depth;
            } else {
                state.generation = 0;
            }
            Self {
                generation: state.generation,
                outermost,
                same_thread: PhantomData,
            }
        })
    }

    // Only Window's private installed platform callback can supply a positive
    // origin. The caller also validates event shape and painted scope before
    // constructing this internal candidate.
    pub(crate) fn candidate(
        &self,
        window_address: usize,
        event_address: usize,
        interaction: InteractionScopeWitness,
    ) -> Option<OriginCandidate> {
        KEY_ORIGIN.with(|state| {
            let state = state.borrow();
            (self.outermost
                && self.generation != 0
                && state.depth == 1
                && state.generation == self.generation
                && interaction.is_current())
            .then_some(OriginCandidate {
                generation: self.generation,
                window_address,
                event_address,
                interaction,
                same_thread: PhantomData,
            })
        })
    }
}
impl Drop for OriginDispatch {
    fn drop(&mut self) {
        KEY_ORIGIN.with(|state| {
            let mut state = state.borrow_mut();
            state.retire();
            state.depth = state.depth.saturating_sub(1);
        });
    }
}

impl BubbleOrigin {
    pub(crate) fn enter(candidate: Option<OriginCandidate>) -> Option<Self> {
        let candidate = candidate?;
        KEY_ORIGIN.with(|state| {
            let mut state = state.borrow_mut();
            if state.depth != 1
                || state.generation != candidate.generation
                || state.generation == 0
                || state.active.is_some()
                || !candidate.interaction.is_current()
            {
                return None;
            }
            let guard = Self(candidate.generation, PhantomData);
            state.active = Some(candidate);
            Some(guard)
        })
    }
}
impl Drop for BubbleOrigin {
    fn drop(&mut self) {
        KEY_ORIGIN.with(|state| {
            let mut state = state.borrow_mut();
            if state.generation == self.0 {
                state.active = None;
            }
        });
    }
}

// Retire synchronously on nested action/IME/replay/native-view paths, even
// if they do not go through normal PlatformInput dispatch.
pub(crate) fn retire_key_origin() {
    KEY_ORIGIN.with(|state| state.borrow_mut().retire());
}

// Exact pointer equality only (addresses are never dereferenced); a cloned,
// replayed, identical-value or wrong-window event has no authority. A failed
// consumer call also consumes the available scope, a denial-only behavior.
pub(crate) fn consume_key_origin(window_address: usize, event_address: usize) -> bool {
    KEY_ORIGIN.with(|state| {
        let mut state = state.borrow_mut();
        let Some(candidate) = state.active.take() else {
            return false;
        };
        state.depth == 1
            && state.generation == candidate.generation
            && candidate.window_address == window_address
            && candidate.event_address == event_address
            && candidate.interaction.is_current()
    })
}

#[cfg(test)]
mod origin_dispatch_tests {
    use super::*;

    #[test]
    fn origin_exact_immediate_once_and_no_capture_authority() {
        let window = EpochOwner::new();
        let app = EpochOwner::new();
        let dispatch = OriginDispatch::enter();
        let candidate = dispatch.candidate(
            1,
            2,
            InteractionScopeWitness::capture(&window, &app).unwrap(),
        );
        assert!(!consume_key_origin(1, 2));
        let _bubble = BubbleOrigin::enter(candidate).unwrap();
        assert!(consume_key_origin(1, 2));
        assert!(!consume_key_origin(1, 2));
    }

    #[test]
    fn origin_wrong_event_window_and_epoch_are_denial_only() {
        let window = EpochOwner::new();
        let app = EpochOwner::new();
        for (win, event) in [(2, 2), (1, 3)] {
            let dispatch = OriginDispatch::enter();
            let candidate = dispatch.candidate(
                1,
                2,
                InteractionScopeWitness::capture(&window, &app).unwrap(),
            );
            let _bubble = BubbleOrigin::enter(candidate).unwrap();
            assert!(!consume_key_origin(win, event));
            assert!(!consume_key_origin(1, 2));
        }
        let dispatch = OriginDispatch::enter();
        let candidate = dispatch.candidate(
            1,
            2,
            InteractionScopeWitness::capture(&window, &app).unwrap(),
        );
        let _bubble = BubbleOrigin::enter(candidate).unwrap();
        app.invalidate();
        assert!(!consume_key_origin(1, 2));
    }

    #[test]
    fn origin_nested_dispatch_never_restores_outer_or_grants_inner() {
        let window = EpochOwner::new();
        let app = EpochOwner::new();
        let outer = OriginDispatch::enter();
        let candidate = outer.candidate(
            1,
            2,
            InteractionScopeWitness::capture(&window, &app).unwrap(),
        );
        let _bubble = BubbleOrigin::enter(candidate).unwrap();
        {
            let inner = OriginDispatch::enter();
            // Other window, direct platform route still cannot grant nested.
            assert!(
                inner
                    .candidate(
                        3,
                        4,
                        InteractionScopeWitness::capture(&window, &app).unwrap()
                    )
                    .is_none()
            );
            assert!(!consume_key_origin(1, 2));
        }
        assert!(!consume_key_origin(1, 2));
        assert!(
            outer
                .candidate(
                    1,
                    2,
                    InteractionScopeWitness::capture(&window, &app).unwrap()
                )
                .is_none()
        );
    }

    #[test]
    fn origin_capture_reentry_and_unwind_destroy_candidate_without_restore() {
        let window = EpochOwner::new();
        let app = EpochOwner::new();
        let outer = OriginDispatch::enter();
        let candidate = outer.candidate(
            1,
            2,
            InteractionScopeWitness::capture(&window, &app).unwrap(),
        );
        let _ = std::panic::catch_unwind(|| {
            let _nested = OriginDispatch::enter();
            panic!("synthetic unwind in capture");
        });
        assert!(BubbleOrigin::enter(candidate).is_none());
        drop(outer);
        let fresh = OriginDispatch::enter();
        let candidate = fresh.candidate(
            1,
            2,
            InteractionScopeWitness::capture(&window, &app).unwrap(),
        );
        let _bubble = BubbleOrigin::enter(candidate).unwrap();
        retire_key_origin();
        assert!(!consume_key_origin(1, 2));
    }
}
