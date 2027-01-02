//! Test-only request-owned lifecycle model. No grant or dispatcher exposed.
//! Workspace must establish real saved-origin / live catalog / focus / layout
//! witnesses before adapting this model; these synthetic observations are not
//! evidence that any actual window, pane or client was authorized.
use super::*;
use crate::remote_exec::Outcome;
use crate::remote_monitor::mcp_probe::{DisclosureReview, PendingProbe, ProbeReview};

#[derive(Clone)]
struct Owner {
    incarnation: Arc<()>,
    row: Arc<()>,
    selected: String,
    layout_epoch: u64,
    focus_epoch: u64,
    close_epoch: u64,
    ready: bool,
}
impl Owner {
    fn matches(&self, other: &Self) -> bool {
        self.ready
            && other.ready
            && Arc::ptr_eq(&self.incarnation, &other.incarnation)
            && Arc::ptr_eq(&self.row, &other.row)
            && self.selected == other.selected
            && self.layout_epoch == other.layout_epoch
            && self.focus_epoch == other.focus_epoch
            && self.close_epoch == other.close_epoch
    }
}

/// The request itself is never detached from the reviewed operation.
/// Cancellation remains associated with the request after local disclosure
/// through terminal retirement of its original RequestPermit.
struct Controller {
    binding: Arc<Binding>,
    request: Option<MonitorRequest>,
    owner: Owner,
    phase: Phase,
}
enum Phase {
    DispatchReview(ProbeReview, bool),
    Running(PendingProbe),
    Disclosure(DisclosureReview, bool),
    Writer,
    Terminal,
}
/// One fake sink completion, constructed by dispatch and tied to the same
/// request allocation; cannot be injected as a bare ApprovedSnapshot.
struct FakeCompletion {
    binding: Arc<Binding>,
    outcome: Outcome,
}
impl Controller {
    fn begin(request: MonitorRequest, owner: Owner, now: Instant) -> Option<Self> {
        if !owner.ready
            || owner.selected != request.binding.selected
            || !request.binding.live_at(now)
        {
            return None;
        }
        Some(Self {
            binding: request.binding.clone(),
            request: Some(request),
            owner,
            phase: Phase::DispatchReview(ProbeReview::new(), false),
        })
    }
    fn current(&self, owner: &Owner, now: Instant) -> bool {
        self.owner.matches(owner)
            && self.binding.live_at(now)
            && !self.binding.terminal.load(Ordering::Acquire)
    }
    fn cancel(&mut self) {
        self.binding.cancel.cancel();
        self.request.take();
        self.phase = Phase::Writer;
    }
    fn poll_writer(&mut self, current: &Owner, now: Instant) -> bool {
        if self.binding.terminal.load(Ordering::Acquire) {
            self.request.take();
            self.phase = Phase::Terminal;
            return true;
        }
        if !self.current(current, now) {
            self.cancel();
        }
        false
    }
    fn dispatch_preview(&mut self, owner: &Owner, now: Instant) -> Option<&'static str> {
        if !self.current(owner, now) {
            self.cancel();
            return None;
        }
        match &mut self.phase {
            Phase::DispatchReview(review, shown) => {
                *shown = true;
                Some(review.script())
            }
            _ => None,
        }
    }
    fn dispatch(&mut self, owner: &Owner, now: Instant, confirmed: bool) -> Option<FakeCompletion> {
        if !self.current(owner, now) || !confirmed {
            self.cancel();
            return None;
        }
        let Phase::DispatchReview(review, true) = std::mem::replace(&mut self.phase, Phase::Writer)
        else {
            self.cancel();
            return None;
        };
        let Ok((_fixed_command, pending)) = review.approve(true) else {
            self.cancel();
            return None;
        };
        // Deliberately do not send anywhere. The sealed fake completion is
        // the synthetic analogue of an actually owned MonitorTask.
        self.phase = Phase::Running(pending);
        Some(FakeCompletion {
            binding: self.binding.clone(),
            outcome: sample(),
        })
    }
    fn complete(&mut self, owner: &Owner, now: Instant, completion: FakeCompletion) -> bool {
        if !self.current(owner, now) || !Arc::ptr_eq(&self.binding, &completion.binding) {
            self.cancel();
            return false;
        }
        let Phase::Running(pending) = std::mem::replace(&mut self.phase, Phase::Writer) else {
            self.cancel();
            return false;
        };
        match pending.finish(completion.outcome) {
            Ok(disclosure) => {
                self.phase = Phase::Disclosure(disclosure, false);
                true
            }
            Err(_) => {
                self.cancel();
                false
            }
        }
    }
    fn preview(&mut self, owner: &Owner, now: Instant) -> Option<&str> {
        if !self.current(owner, now) {
            self.cancel();
            return None;
        }
        match &mut self.phase {
            Phase::Disclosure(review, shown) => {
                *shown = true;
                Some(review.preview())
            }
            _ => None,
        }
    }
    fn approve(&mut self, owner: &Owner, now: Instant, confirmed: bool) -> bool {
        if !self.current(owner, now) || !confirmed {
            self.cancel();
            return false;
        }
        let Phase::Disclosure(review, true) = std::mem::replace(&mut self.phase, Phase::Writer)
        else {
            self.cancel();
            return false;
        };
        let Some(request) = self.request.take() else {
            self.cancel();
            return false;
        };
        // There is no bare snapshot parameter on this path. The only
        // snapshot comes from this controller's sealed disclosure phase.
        let approved = review
            .approve(true)
            .is_ok_and(|snapshot| request.fixture_approved_snapshot(snapshot));
        if !approved {
            self.cancel();
        }
        approved
    }
}
impl Drop for Controller {
    fn drop(&mut self) {
        if !self.binding.terminal.load(Ordering::Acquire) {
            self.binding.cancel.cancel();
        }
    }
}

fn fixture(now: Instant, key: RequestKey) -> (Controller, Owner, oneshot::Receiver<Decision>) {
    let owner = Owner {
        incarnation: Arc::new(()),
        row: Arc::new(()),
        selected: "fixture-a".into(),
        layout_epoch: 1,
        focus_epoch: 1,
        close_epoch: 1,
        ready: true,
    };
    let cancel = CancellationToken::new();
    let scope = Arc::new(crate::remote_exec::OperationScope::new(cancel.clone()));
    let binding = Arc::new(Binding {
        key,
        terminal: Arc::new(AtomicBool::new(false)),
        generation: 1,
        nonce: 1,
        session: "fixture-session".into(),
        selected: owner.selected.clone(),
        deadline: now + Duration::from_secs(2),
        cancel,
        scope,
    });
    let (send, receive) = oneshot::channel();
    let controller = Controller::begin(
        MonitorRequest {
            binding,
            response: Some(send),
        },
        owner.clone(),
        now,
    )
    .unwrap();
    (controller, owner, receive)
}

fn sample() -> Outcome {
    Outcome::Completed {
        stdout: b"MXBEGIN\thost\nhostname\tsynthetic-host\nuptime\t123\nMXEND\thost\nMXBEGIN\tos_release\nMXEND\tos_release\nMXBEGIN\tcpu_stat\nMXEND\tcpu_stat\nMXBEGIN\tloadavg\nMXEND\tloadavg\nMXBEGIN\tmeminfo\nMXEND\tmeminfo\nMXBEGIN\tdf\nMXDFSTATUS\t1\nMXEND\tdf\n".to_vec(),
        stderr: Vec::new(),
        exit_status: 0,
    }
}

#[test]
fn request_owned_completion_rejects_matching_numeric_identity_from_other_request() {
    let now = Instant::now();
    let (mut a, owner_a, _) = fixture(now, RequestKey::Text("same".into()));
    let (mut b, owner_b, mut result_b) = fixture(now, RequestKey::Text("same".into()));
    assert!(a.dispatch_preview(&owner_a, now).is_some());
    assert!(b.dispatch_preview(&owner_b, now).is_some());
    let completion_a = a.dispatch(&owner_a, now, true).unwrap();
    let _completion_b = b.dispatch(&owner_b, now, true).unwrap();
    assert!(!b.complete(&owner_b, now, completion_a));
    assert!(b.binding.cancel.is_cancelled());
    assert!(!a.binding.cancel.is_cancelled());
    assert!(result_b.try_recv().unwrap().approved.is_none());
}

#[test]
fn request_owned_stale_owner_and_expiry_cannot_dispatch() {
    let now = Instant::now();
    for mode in 0..5 {
        let (mut c, mut owner, mut result) = fixture(now, RequestKey::Integer(1));
        assert!(c.dispatch_preview(&owner, now).is_some());
        let mut then = now;
        match mode {
            0 => owner.row = Arc::new(()),
            1 => owner.focus_epoch += 1,
            2 => owner.layout_epoch += 1,
            3 => owner.close_epoch += 1,
            _ => then += Duration::from_secs(2),
        }
        assert!(c.dispatch(&owner, then, true).is_none());
        assert!(result.try_recv().unwrap().approved.is_none());
    }
}

#[test]
fn request_owned_drop_decline_cancel_and_replay_are_consuming() {
    let now = Instant::now();
    for mode in 0..4 {
        let (mut c, owner, mut result) = fixture(now, RequestKey::Integer(1));
        let cancellation = c.binding.cancel.clone();
        assert!(c.dispatch_preview(&owner, now).is_some());
        match mode {
            0 => drop(c),
            1 => {
                assert!(c.dispatch(&owner, now, false).is_none());
            }
            2 => {
                let completion = c.dispatch(&owner, now, true).unwrap();
                cancellation.cancel();
                assert!(!c.complete(&owner, now, completion));
            }
            _ => {
                let _completion = c.dispatch(&owner, now, true).unwrap();
                assert!(c.dispatch(&owner, now, true).is_none());
            }
        }
        assert!(cancellation.is_cancelled());
        assert!(result.try_recv().unwrap().approved.is_none());
    }
}

#[test]
fn request_owned_approved_data_still_revocable_until_terminal() {
    let now = Instant::now();
    let (mut c, mut owner, mut result) = fixture(now, RequestKey::Integer(7));
    assert!(c.dispatch_preview(&owner, now).is_some());
    let completion = c.dispatch(&owner, now, true).unwrap();
    assert!(c.complete(&owner, now, completion));
    let shown = c.preview(&owner, now).unwrap().to_owned();
    assert!(c.approve(&owner, now, true));
    let decision = result.try_recv().unwrap();
    assert_eq!(decision.approved.unwrap().json(), shown);
    assert!(Arc::ptr_eq(&c.binding, &decision.binding));
    assert!(!c.poll_writer(&owner, now));
    owner.ready = false;
    assert!(!c.poll_writer(&owner, now));
    assert!(c.binding.cancel.is_cancelled());
    c.binding.terminal.store(true, Ordering::Release);
    assert!(c.poll_writer(&owner, now));
    assert!(!c.approve(&owner, now, true));
}

#[test]
fn request_owned_requires_both_previews_and_fresh_disclosure_owner() {
    let now = Instant::now();
    for mode in 0..4 {
        let (mut c, mut owner, mut result) = fixture(now, RequestKey::Integer(1));
        if mode == 0 {
            assert!(c.dispatch(&owner, now, true).is_none());
        } else {
            assert!(c.dispatch_preview(&owner, now).is_some());
            let completion = c.dispatch(&owner, now, true).unwrap();
            assert!(c.complete(&owner, now, completion));
            if mode != 1 {
                assert!(c.preview(&owner, now).is_some());
            }
            if mode == 2 {
                owner.incarnation = Arc::new(());
            }
            let then = if mode == 3 {
                now + Duration::from_secs(2)
            } else {
                now
            };
            assert!(!c.approve(&owner, then, true));
        }
        assert!(c.binding.cancel.is_cancelled());
        assert!(result.try_recv().unwrap().approved.is_none());
    }
}
