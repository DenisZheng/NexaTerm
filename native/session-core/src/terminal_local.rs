//! Bounded, same-owner local terminal jobs. No job can produce PTY input.
use crate::SendError;
use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};
use terminal_runtime::{
    Frame, SelectAllError, SelectAllText, Terminal, Viewport,
    search::{GridStamp, SearchError, SearchPlan, SearchQuery},
};
use tokio::sync::{mpsc, oneshot, watch};

const PENDING: u8 = 0;
const CLAIMED: u8 = 1;
const CANCELLED: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Stale,
    Closed,
    Search(SearchError),
    SelectAll(SelectAllError),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NavigationReceipt {
    pub stamp: GridStamp,
    pub index: usize,
    pub display_offset: usize,
}
pub type SearchTask = Task<Arc<SearchPlan>>;
pub type NavigationTask = Task<NavigationReceipt>;
pub type SelectAllTask = Task<SelectAllText>;
pub type VerifyCopyTask = Task<CopyReceipt>;

/// Worker-local validation at a specific instant, never clipboard authority.
/// The GUI must still check its exact selection nonce, focus, generation and
/// observed frame before performing the separately requested copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CopyReceipt {
    stamp: GridStamp,
}
impl CopyReceipt {
    pub fn stamp(self) -> GridStamp {
        self.stamp
    }
}

/// Dropping a pending job cancels it. Once claimed, a local scroll can finish
/// in the original terminal only; a late result must not be retargeted.
pub struct Task<T> {
    generation: u64,
    claim: Arc<AtomicU8>,
    receiver: Option<oneshot::Receiver<Result<T, Error>>>,
}
impl<T> Task<T> {
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn poll(&mut self) -> Option<Result<T, Error>> {
        let result = match self.receiver.as_mut()?.try_recv() {
            Ok(result) => result,
            Err(oneshot::error::TryRecvError::Empty) => return None,
            Err(oneshot::error::TryRecvError::Closed) => Err(Error::Closed),
        };
        self.receiver = None;
        Some(result)
    }
}
impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        let _ =
            self.claim
                .compare_exchange(PENDING, CANCELLED, Ordering::AcqRel, Ordering::Acquire);
    }
}

pub(crate) struct Claim<T> {
    state: Arc<AtomicU8>,
    reply: oneshot::Sender<Result<T, Error>>,
}
impl<T> Claim<T> {
    fn new(generation: u64) -> (Self, Task<T>) {
        let state = Arc::new(AtomicU8::new(PENDING));
        let (reply, receiver) = oneshot::channel();
        (
            Self {
                state: state.clone(),
                reply,
            },
            Task {
                generation,
                claim: state,
                receiver: Some(receiver),
            },
        )
    }
    fn admit(&self) -> bool {
        !self.reply.is_closed()
            && self
                .state
                .compare_exchange(PENDING, CLAIMED, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
    }
}
pub(crate) enum Request {
    History(oneshot::Sender<Option<terminal_runtime::HistoryText>>),
    VerifyCopy {
        expected: GridStamp,
        claim: Claim<CopyReceipt>,
    },
    SelectAll {
        expected: GridStamp,
        claim: Claim<SelectAllText>,
    },
    Search {
        expected: GridStamp,
        query: SearchQuery,
        claim: Claim<Arc<SearchPlan>>,
    },
    Navigate {
        plan: Arc<SearchPlan>,
        index: usize,
        claim: Claim<NavigationReceipt>,
    },
}
fn send(sender: &mpsc::Sender<Request>, request: Request) -> Result<(), SendError> {
    sender.try_send(request).map_err(|e| match e {
        mpsc::error::TrySendError::Full(_) => SendError::Full,
        mpsc::error::TrySendError::Closed(_) => SendError::Closed,
    })
}
pub(crate) fn search(
    sender: &mpsc::Sender<Request>,
    generation: u64,
    expected: GridStamp,
    query: SearchQuery,
) -> Result<SearchTask, SendError> {
    let (claim, task) = Claim::new(generation);
    send(
        sender,
        Request::Search {
            expected,
            query,
            claim,
        },
    )?;
    Ok(task)
}
pub(crate) fn verify_copy(
    sender: &mpsc::Sender<Request>,
    generation: u64,
    expected: GridStamp,
) -> Result<VerifyCopyTask, SendError> {
    let (claim, task) = Claim::new(generation);
    send(sender, Request::VerifyCopy { expected, claim })?;
    Ok(task)
}

pub(crate) fn select_all(
    sender: &mpsc::Sender<Request>,
    generation: u64,
    expected: GridStamp,
) -> Result<SelectAllTask, SendError> {
    let (claim, task) = Claim::new(generation);
    send(sender, Request::SelectAll { expected, claim })?;
    Ok(task)
}
pub(crate) fn navigate(
    sender: &mpsc::Sender<Request>,
    generation: u64,
    plan: Arc<SearchPlan>,
    index: usize,
) -> Result<NavigationTask, SendError> {
    let (claim, task) = Claim::new(generation);
    send(sender, Request::Navigate { plan, index, claim })?;
    Ok(task)
}
impl Request {
    /// True only when navigation publishes a frame. History keeps its
    /// existing behavior. Pending resize invalidates search, navigation, and select-all.
    pub(crate) fn apply(
        self,
        terminal: &mut Terminal,
        sizes: &watch::Receiver<Viewport>,
        frames: &watch::Sender<Option<Arc<Frame>>>,
        mask_remote_mouse: bool,
    ) -> bool {
        match self {
            Self::History(reply) => {
                if !reply.is_closed() {
                    let _ = reply.send(terminal.history_text());
                }
            }
            Self::VerifyCopy { expected, claim } => {
                if !claim.admit() {
                    return false;
                }
                let result = if sizes.has_changed().unwrap_or(true) {
                    Err(Error::Stale)
                } else if terminal.synchronizing() {
                    Err(Error::SelectAll(SelectAllError::Synchronizing))
                } else if terminal.grid_stamp() != Some(expected) {
                    Err(Error::SelectAll(SelectAllError::Stale))
                } else {
                    Ok(CopyReceipt { stamp: expected })
                };
                let result = if sizes.has_changed().unwrap_or(true) {
                    Err(Error::Stale)
                } else {
                    result
                };
                let _ = claim.reply.send(result);
            }
            Self::SelectAll { expected, claim } => {
                if !claim.admit() {
                    return false;
                }
                let result = if sizes.has_changed().unwrap_or(true) {
                    Err(Error::Stale)
                } else {
                    terminal.select_all(expected).map_err(Error::SelectAll)
                };
                let result = if sizes.has_changed().unwrap_or(true) {
                    Err(Error::Stale)
                } else {
                    result
                };
                let _ = claim.reply.send(result);
            }
            Self::Search {
                expected,
                query,
                claim,
            } => {
                if !claim.admit() {
                    return false;
                }
                let result = if sizes.has_changed().unwrap_or(true) {
                    Err(Error::Stale)
                } else {
                    terminal
                        .search_view(expected, &query)
                        .map(Arc::new)
                        .map_err(Error::Search)
                };
                // A resize posted during the scan must not publish a plan as current.
                let result = if sizes.has_changed().unwrap_or(true) {
                    Err(Error::Stale)
                } else {
                    result
                };
                let _ = claim.reply.send(result);
            }
            Self::Navigate { plan, index, claim } => {
                if !claim.admit() {
                    return false;
                }
                // Admission and this check are ordered before local scrolling;
                // a new resize after this check invalidates the next grid stamp.
                let stamp = plan.stamp();
                let result = if sizes.has_changed().unwrap_or(true) {
                    Err(Error::Stale)
                } else {
                    terminal
                        .navigate_search(stamp, &plan, index)
                        .map(|display_offset| NavigationReceipt {
                            stamp,
                            index,
                            display_offset,
                        })
                        .map_err(Error::Search)
                };
                let published = result.is_ok();
                if published {
                    let mut frame = terminal.frame();
                    if mask_remote_mouse {
                        frame.remote_mouse = false;
                    }
                    frames.send_replace(Some(Arc::new(frame)));
                }
                let _ = claim.reply.send(result);
                return published;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    type Fixture = (
        Terminal,
        watch::Sender<Viewport>,
        watch::Receiver<Viewport>,
        watch::Sender<Option<Arc<Frame>>>,
    );
    fn fixture() -> Fixture {
        let viewport = Viewport::new(12, 2);
        let mut terminal = Terminal::new(viewport);
        terminal.feed(b"marker\r\nsecond\r\nmarker");
        let (size_tx, size_rx) = watch::channel(viewport);
        let (frames, _) = watch::channel(Some(Arc::new(terminal.frame())));
        (terminal, size_tx, size_rx, frames)
    }
    #[test]
    fn same_lane_capacity_and_cancelled_search_or_navigation_never_scroll() {
        let (mut terminal, _size_tx, sizes, frames) = fixture();
        let (tx, mut rx) = mpsc::channel(1);
        let stamp = terminal.grid_stamp().unwrap();
        let query = SearchQuery::new("marker", true).unwrap();
        let cancelled = search(&tx, 42, stamp, query.clone()).unwrap();
        assert!(matches!(
            search(&tx, 42, stamp, query.clone()),
            Err(SendError::Full)
        ));
        drop(cancelled);
        assert!(
            !rx.try_recv()
                .unwrap()
                .apply(&mut terminal, &sizes, &frames, false)
        );
        let mut task = search(&tx, 42, stamp, query).unwrap();
        assert_eq!(task.generation(), 42);
        assert!(
            !rx.try_recv()
                .unwrap()
                .apply(&mut terminal, &sizes, &frames, false)
        );
        let plan = task.poll().unwrap().unwrap();
        assert_eq!(plan.count(), 2);
        let nav = navigate(&tx, 42, plan.clone(), 0).unwrap();
        drop(nav);
        assert!(
            !rx.try_recv()
                .unwrap()
                .apply(&mut terminal, &sizes, &frames, false)
        );
        assert_eq!(terminal.frame().display_offset, 0);
        let mut nav = navigate(&tx, 42, plan, 0).unwrap();
        assert!(
            rx.try_recv()
                .unwrap()
                .apply(&mut terminal, &sizes, &frames, false)
        );
        let receipt = nav.poll().unwrap().unwrap();
        let frame = frames.borrow();
        assert_eq!(frame.as_ref().unwrap().grid_stamp(), Some(receipt.stamp));
        assert_eq!(
            frame.as_ref().unwrap().display_offset,
            receipt.display_offset
        );
        assert_eq!(receipt.display_offset, 1);
        assert_eq!(terminal.grid_stamp(), Some(stamp));
    }
    #[test]
    fn pending_resize_and_same_geometry_mutation_or_other_owner_reject_navigation() {
        let (mut terminal, size_tx, mut sizes, frames) = fixture();
        let (tx, mut rx) = mpsc::channel(1);
        let stamp = terminal.grid_stamp().unwrap();
        let query = SearchQuery::new("marker", true).unwrap();
        let plan = Arc::new(terminal.search_view(stamp, &query).unwrap());
        let mut nav = navigate(&tx, 1, plan.clone(), 0).unwrap();
        size_tx.send_replace(Viewport::new(13, 2));
        assert!(
            !rx.try_recv()
                .unwrap()
                .apply(&mut terminal, &sizes, &frames, false)
        );
        assert_eq!(nav.poll().unwrap(), Err(Error::Stale));
        sizes.borrow_and_update();
        terminal.feed(b"!");
        let mut nav = navigate(&tx, 1, plan.clone(), 0).unwrap();
        assert!(
            !rx.try_recv()
                .unwrap()
                .apply(&mut terminal, &sizes, &frames, false)
        );
        assert_eq!(nav.poll().unwrap(), Err(Error::Search(SearchError::Stale)));
        let (mut other, _size_tx, other_sizes, other_frames) = fixture();
        let mut nav = navigate(&tx, 1, plan, 0).unwrap();
        assert!(
            !rx.try_recv()
                .unwrap()
                .apply(&mut other, &other_sizes, &other_frames, false)
        );
        assert_eq!(nav.poll().unwrap(), Err(Error::Search(SearchError::Stale)));
        assert_eq!(other.frame().display_offset, 0);
    }
    #[test]
    fn static_history_still_uses_original_reply_and_never_scrolls() {
        let (mut terminal, _size_tx, sizes, frames) = fixture();
        let (reply, mut receiver) = oneshot::channel();
        let expected = terminal.history_text();
        assert!(!Request::History(reply).apply(&mut terminal, &sizes, &frames, false));
        assert_eq!(receiver.try_recv().unwrap(), expected);
        assert_eq!(terminal.frame().display_offset, 0);
    }
    #[test]
    fn select_all_uses_same_bounded_lane_cancellation_and_exact_stamp() {
        use terminal_runtime::{BufferKind, CopyCompleteness};
        let (mut terminal, size_tx, mut sizes, frames) = fixture();
        let (tx, mut rx) = mpsc::channel(1);
        let stamp = terminal.grid_stamp().unwrap();
        let dropped = select_all(&tx, 7, stamp).unwrap();
        let request = rx.try_recv().unwrap();
        drop(dropped);
        if let Request::SelectAll { claim, .. } = &request {
            assert_eq!(claim.state.load(Ordering::Acquire), CANCELLED);
        } else {
            panic!("wrong local request");
        }
        assert!(!request.apply(&mut terminal, &sizes, &frames, false));
        let mut task = select_all(&tx, 7, stamp).unwrap();
        assert_eq!(task.generation(), 7);
        assert!(matches!(
            search(&tx, 7, stamp, SearchQuery::new("marker", true).unwrap()),
            Err(SendError::Full)
        ));
        assert!(
            !rx.try_recv()
                .unwrap()
                .apply(&mut terminal, &sizes, &frames, false)
        );
        let selected = task.poll().unwrap().unwrap();
        assert_eq!(selected.as_str(), "marker\nsecond\nmarker");
        assert_eq!(selected.stamp(), stamp);
        assert_eq!(selected.buffer(), BufferKind::Primary);
        assert_eq!(selected.completeness(), CopyCompleteness::Complete);
        assert_eq!(terminal.frame().display_offset, 0);
        let mut task = select_all(&tx, 7, stamp).unwrap();
        size_tx.send_replace(Viewport::new(13, 2));
        assert!(
            !rx.try_recv()
                .unwrap()
                .apply(&mut terminal, &sizes, &frames, false)
        );
        assert!(matches!(task.poll().unwrap(), Err(Error::Stale)));
        sizes.borrow_and_update();
        terminal.feed(b"!");
        let mut task = select_all(&tx, 7, stamp).unwrap();
        assert!(
            !rx.try_recv()
                .unwrap()
                .apply(&mut terminal, &sizes, &frames, false)
        );
        assert!(matches!(
            task.poll().unwrap(),
            Err(Error::SelectAll(SelectAllError::Stale))
        ));
        let (mut other, _size_tx, other_sizes, other_frames) = fixture();
        let mut task = select_all(&tx, 7, stamp).unwrap();
        assert!(
            !rx.try_recv()
                .unwrap()
                .apply(&mut other, &other_sizes, &other_frames, false)
        );
        assert!(matches!(
            task.poll().unwrap(),
            Err(Error::SelectAll(SelectAllError::Stale))
        ));
        assert_eq!(other.frame().display_offset, 0);
    }
    #[test]
    fn copy_verification_is_exact_read_only_and_cancelled_before_claim() {
        let (mut terminal, size_tx, mut sizes, frames) = fixture();
        let (tx, mut rx) = mpsc::channel(1);
        let stamp = terminal.grid_stamp().unwrap();
        let before = terminal.frame();
        let dropped = verify_copy(&tx, 12, stamp).unwrap();
        drop(dropped);
        let request = rx.try_recv().unwrap();
        if let Request::VerifyCopy { claim, .. } = &request {
            assert_eq!(claim.state.load(Ordering::Acquire), CANCELLED);
        } else {
            panic!("wrong request");
        }
        assert!(!request.apply(&mut terminal, &sizes, &frames, false));
        let mut task = verify_copy(&tx, 12, stamp).unwrap();
        assert_eq!(task.generation(), 12);
        assert!(matches!(select_all(&tx, 12, stamp), Err(SendError::Full)));
        assert!(
            !rx.try_recv()
                .unwrap()
                .apply(&mut terminal, &sizes, &frames, false)
        );
        assert_eq!(task.poll().unwrap().unwrap().stamp(), stamp);
        assert_eq!(terminal.frame(), before);
        let mut task = verify_copy(&tx, 12, stamp).unwrap();
        size_tx.send_replace(Viewport::new(13, 2));
        assert!(
            !rx.try_recv()
                .unwrap()
                .apply(&mut terminal, &sizes, &frames, false)
        );
        assert_eq!(task.poll().unwrap(), Err(Error::Stale));
        sizes.borrow_and_update();
        terminal.feed(b"!");
        let mut task = verify_copy(&tx, 12, stamp).unwrap();
        assert!(
            !rx.try_recv()
                .unwrap()
                .apply(&mut terminal, &sizes, &frames, false)
        );
        assert_eq!(
            task.poll().unwrap(),
            Err(Error::SelectAll(SelectAllError::Stale))
        );
        let (mut other, _size_tx, other_sizes, other_frames) = fixture();
        let mut task = verify_copy(&tx, 12, stamp).unwrap();
        assert!(
            !rx.try_recv()
                .unwrap()
                .apply(&mut other, &other_sizes, &other_frames, false)
        );
        assert_eq!(
            task.poll().unwrap(),
            Err(Error::SelectAll(SelectAllError::Stale))
        );
        let current = terminal.grid_stamp().unwrap();
        terminal.feed(b"\x1b[?2026hbuffered");
        let mut task = verify_copy(&tx, 12, current).unwrap();
        assert!(
            !rx.try_recv()
                .unwrap()
                .apply(&mut terminal, &sizes, &frames, false)
        );
        assert_eq!(
            task.poll().unwrap(),
            Err(Error::SelectAll(SelectAllError::Synchronizing))
        );
    }
}
