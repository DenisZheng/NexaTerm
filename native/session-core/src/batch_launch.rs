use std::{
    sync::{Arc, Mutex},
    time::Instant,
};
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Decision {
    Pending,
    Ack(Instant),
    Cancel,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Snapshot {
    pub decision: Decision,
    pub workers: usize,
}
#[derive(Clone)]
pub struct BatchLaunch(Arc<Mutex<Snapshot>>);
impl Default for BatchLaunch {
    fn default() -> Self {
        Self::new()
    }
}
impl BatchLaunch {
    pub fn new() -> Self {
        Self(Arc::new(Mutex::new(Snapshot {
            decision: Decision::Pending,
            workers: 0,
        })))
    }
    pub fn snapshot(&self) -> Snapshot {
        *self.0.lock().expect("batch ledger")
    }
    pub fn cancel_pending(&self) -> bool {
        let mut s = self.0.lock().expect("batch ledger");
        match s.decision {
            Decision::Pending => {
                s.decision = Decision::Cancel;
                true
            }
            Decision::Cancel => true,
            Decision::Ack(_) => false,
        }
    }
    // Only transport actual channel Success may call this; keep pub(crate).
    pub(crate) fn claim_ack(&self, now: Instant) -> bool {
        let mut s = self.0.lock().expect("batch ledger");
        match s.decision {
            Decision::Pending => {
                s.decision = Decision::Ack(now);
                true
            }
            Decision::Ack(_) => true,
            Decision::Cancel => false,
        }
    }
    pub(crate) fn start_worker(&self) -> Option<WorkerGuard> {
        let mut s = self.0.lock().expect("batch ledger");
        if s.decision != Decision::Pending || s.workers != 0 {
            return None;
        }
        s.workers = 1;
        Some(WorkerGuard(self.clone()))
    }
    pub fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
pub(crate) struct WorkerGuard(BatchLaunch);
impl Drop for WorkerGuard {
    fn drop(&mut self) {
        self.0.0.lock().expect("batch ledger").workers = 0;
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ack_wins_cancel_preserves() {
        let b = BatchLaunch::new();
        let w = b.start_worker().unwrap();
        let now = Instant::now();
        assert!(b.claim_ack(now));
        assert!(!b.cancel_pending());
        assert_eq!(
            b.snapshot(),
            Snapshot {
                decision: Decision::Ack(now),
                workers: 1
            }
        );
        drop(w);
        assert_eq!(b.snapshot().workers, 0);
    }
    #[test]
    fn cancel_wins_late_ack_not_connected() {
        let b = BatchLaunch::new();
        let w = b.start_worker().unwrap();
        assert!(b.cancel_pending());
        assert!(!b.claim_ack(Instant::now()));
        assert!(b.start_worker().is_none());
        drop(w);
        assert_eq!(
            b.snapshot(),
            Snapshot {
                decision: Decision::Cancel,
                workers: 0
            }
        );
    }
    #[test]
    fn same_row_allows_credential_continuation_only_until_ack_or_cancel() {
        let b = BatchLaunch::new();
        let w = b.start_worker().unwrap();
        assert!(b.start_worker().is_none());
        drop(w);
        let w = b.start_worker().unwrap();
        assert!(b.claim_ack(Instant::now()));
        drop(w);
        assert!(b.start_worker().is_none());
    }
    #[test]
    fn concurrent_ack_cancel_single_winner() {
        for _ in 0..100 {
            let a = BatchLaunch::new();
            let b = a.clone();
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let t = barrier.clone();
            let thread = std::thread::spawn(move || {
                t.wait();
                b.claim_ack(Instant::now())
            });
            barrier.wait();
            let cancelled = a.cancel_pending();
            let acked = thread.join().unwrap();
            assert_ne!(cancelled, acked);
        }
    }
}
