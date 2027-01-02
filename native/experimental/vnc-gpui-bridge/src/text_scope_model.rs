//! Test-only contract for reviewed outbound text. No live UI or network route.
//! A future host must mint scope exclusively after checking the actual painted
//! interactive tab, with synchronous revocation on all scope-invalidating
//! transitions. Numeric model IDs are NOT a production identity constructor.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[derive(Debug)]
struct ExactFrame {
    // Unique allocation for the session, not just numeric owner counters.
    session: Arc<()>,
    generation: u64,
    attempt: u64,
    sequence: u64,
    dimensions: (u16, u16),
}

impl ExactFrame {
    fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.session, &other.session)
            && self.generation == other.generation
            && self.attempt == other.attempt
            && self.sequence == other.sequence
            && self.dimensions == other.dimensions
    }
}

#[derive(Debug, PartialEq, Eq)]
struct PaintScope {
    window: u64,
    pane: u64,
    active_tab: u64,
    host_epoch: u64,
    projection: u64,
    layout_epoch: u64,
}

// No clone, no public constructor, no conversion from an ordinary manual
// key receipt. The host's revocation half stays on the UI thread.
struct Scope {
    live: Arc<AtomicBool>,
    issued: bool,
    paint: PaintScope,
    frame: Option<ExactFrame>,
}

impl Scope {
    fn reviewed(paint: PaintScope, frame: ExactFrame) -> Self {
        Self {
            live: Arc::new(AtomicBool::new(true)),
            issued: false,
            paint,
            frame: Some(frame),
        }
    }

    fn revoke(&self) {
        self.live.store(false, Ordering::Release);
    }

    // Exactly one operation for this explicit review, even if queueing fails.
    // A paint or physical-scope mismatch consumes the review, no re-arm.
    fn issue(&mut self, current: &PaintScope, physical_interactive: bool) -> Option<Permit> {
        if self.issued || !self.live.load(Ordering::Acquire) {
            return None;
        }
        self.issued = true;
        if !physical_interactive || current != &self.paint {
            self.revoke();
            return None;
        }
        Some(Permit {
            live: Arc::clone(&self.live),
            frame: self.frame.take()?,
        })
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        self.revoke();
    }
}

// Move to exact worker queue, then into one vendor per-poll closure.
// Worker checks its own session, owner ticket, stop state, frame and
// deadline on every write/flush poll. Any mismatch permanently cancels;
// no reusable bool authorizes subsequent polls. A poll already executing
// when cancellation races cannot be recalled (unconfirmed, no retry).
struct Permit {
    live: Arc<AtomicBool>,
    frame: ExactFrame,
}

impl Permit {
    fn poll_allowed(&self, current: &ExactFrame, worker_live: bool) -> bool {
        if !worker_live || !self.frame.same(current) {
            self.live.store(false, Ordering::Release);
            return false;
        }
        self.live.load(Ordering::Acquire)
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.live.store(false, Ordering::Release);
    }
}

fn paint(tab: u64, layout: u64) -> PaintScope {
    PaintScope {
        window: 1,
        pane: 2,
        active_tab: tab,
        host_epoch: 3,
        projection: 4,
        layout_epoch: layout,
    }
}

fn frame(session: &Arc<()>, sequence: u64) -> ExactFrame {
    ExactFrame {
        session: Arc::clone(session),
        generation: 1,
        attempt: 2,
        sequence,
        dimensions: (80, 60),
    }
}

#[test]
fn exactly_one_review_and_move_only_worker_poll() {
    let owner = Arc::new(());
    let mut scope = Scope::reviewed(paint(1, 1), frame(&owner, 1));
    let permit = scope.issue(&paint(1, 1), true).unwrap();
    assert!(scope.issue(&paint(1, 1), true).is_none());
    assert!(permit.poll_allowed(&frame(&owner, 1), true));
    // Simulated write, pending/re-poll, and flush cross a revocation.
    assert!(permit.poll_allowed(&frame(&owner, 1), true));
    scope.revoke();
    assert!(!permit.poll_allowed(&frame(&owner, 1), true));
    assert!(scope.issue(&paint(1, 1), true).is_none());
}

#[test]
fn same_numeric_owner_is_not_same_session_and_mismatch_latches() {
    let owner = Arc::new(());
    let mut scope = Scope::reviewed(paint(1, 1), frame(&owner, 1));
    let permit = scope.issue(&paint(1, 1), true).unwrap();
    assert!(!permit.poll_allowed(&frame(&Arc::new(()), 1), true));
    assert!(!permit.poll_allowed(&frame(&owner, 1), true));
}

#[test]
fn frame_generation_attempt_geometry_stop_and_expiry_latch() {
    let owner = Arc::new(());
    for mismatch in 0..5 {
        let mut scope = Scope::reviewed(paint(1, 1), frame(&owner, 1));
        let permit = scope.issue(&paint(1, 1), true).unwrap();
        let mut now = frame(&owner, 1);
        match mismatch {
            0 => now.sequence += 1,
            1 => now.generation += 1,
            2 => now.attempt += 1,
            3 => now.dimensions.0 += 1,
            _ => {}
        }
        assert!(!permit.poll_allowed(&now, mismatch != 4));
        assert!(!permit.poll_allowed(&frame(&owner, 1), true));
    }
}

#[test]
fn layout_tab_view_only_and_wrong_paint_consume_review() {
    let owner = Arc::new(());
    for (current, interactive) in [
        (paint(2, 1), true),
        (paint(1, 2), true),
        (paint(1, 1), false),
    ] {
        let mut scope = Scope::reviewed(paint(1, 1), frame(&owner, 1));
        assert!(scope.issue(&current, interactive).is_none());
        assert!(scope.issue(&paint(1, 1), true).is_none());
    }
}

#[test]
fn dropping_host_and_a_b_a_review_never_rearm_old_permit() {
    let owner = Arc::new(());
    let mut old = Scope::reviewed(paint(1, 1), frame(&owner, 1));
    let old_permit = old.issue(&paint(1, 1), true).unwrap();
    drop(old);
    let mut replacement = Scope::reviewed(paint(1, 1), frame(&owner, 1));
    let new_permit = replacement.issue(&paint(1, 1), true).unwrap();
    assert!(!old_permit.poll_allowed(&frame(&owner, 1), true));
    assert!(new_permit.poll_allowed(&frame(&owner, 1), true));
    drop(new_permit);
    assert!(replacement.issue(&paint(1, 1), true).is_none());
}

#[test]
fn cross_thread_revocation_before_next_poll() {
    let owner = Arc::new(());
    let mut scope = Scope::reviewed(paint(1, 1), frame(&owner, 1));
    let permit = scope.issue(&paint(1, 1), true).unwrap();
    let (first_tx, first_rx) = std::sync::mpsc::channel();
    let (next_tx, next_rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        assert!(permit.poll_allowed(&frame(&owner, 1), true));
        first_tx.send(()).unwrap();
        next_rx.recv().unwrap();
        assert!(!permit.poll_allowed(&frame(&owner, 1), true));
    });
    first_rx.recv().unwrap();
    scope.revoke();
    next_tx.send(()).unwrap();
    worker.join().unwrap();
}
