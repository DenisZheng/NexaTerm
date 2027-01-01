//! Bounded exact geometry job and per-connection ordinary-size barrier.
//! No transport success can be manufactured here; the owning worker must
//! prepare on its live Terminal, complete its real size operation, then
//! publish the committed frame before returning a local receipt.
use super::{Error, Request};
use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};
use terminal_runtime::{
    Frame, GeometryError, GeometryRequest, PreparedGeometry, Terminal, Viewport,
    display::{CellGeometry, FontFamilyId},
};
use tokio::sync::{mpsc, oneshot, watch};

const QUEUED: u8 = 0;
const ADMITTED: u8 = 1;
const CANCELLED: u8 = 2;
const SETTLED: u8 = 3;
const COMMITTED: u8 = 4;
const STOPPED: u8 = 5;

struct Flight(AtomicU8);
impl Flight {
    fn new() -> Self {
        Self(AtomicU8::new(QUEUED))
    }
    fn cancel(&self) {
        let _ = self
            .0
            .compare_exchange(QUEUED, CANCELLED, Ordering::AcqRel, Ordering::Acquire);
    }
    fn claim(&self) -> bool {
        self.0
            .compare_exchange(QUEUED, ADMITTED, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
    fn stop(&self) {
        let mut state = self.state();
        while matches!(state, QUEUED | ADMITTED) {
            match self
                .0
                .compare_exchange_weak(state, STOPPED, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => break,
                Err(current) => state = current,
            }
        }
    }

    fn finish(&self) -> bool {
        self.0
            .compare_exchange(ADMITTED, COMMITTED, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    fn state(&self) -> u8 {
        self.0.load(Ordering::Acquire)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GeometryReceipt {
    pub generation: u64,
    pub revision: u64,
    pub viewport: Viewport,
    pub font_size: u8,
    pub font_family: Option<FontFamilyId>,
    pub geometry: CellGeometry,
}

fn expected(generation: u64, request: GeometryRequest) -> Option<GeometryReceipt> {
    Some(GeometryReceipt {
        generation,
        revision: request.expected_revision().checked_add(1)?,
        viewport: request.viewport(),
        font_size: request.font_size(),
        font_family: request.font_family(),
        geometry: request.geometry(),
    })
}

pub struct GeometryTask {
    expected: GeometryReceipt,
    flight: Arc<Flight>,
    receiver: Option<oneshot::Receiver<Result<GeometryReceipt, Error>>>,
}
impl GeometryTask {
    pub fn generation(&self) -> u64 {
        self.expected.generation
    }

    /// A reviewed canvas may become invalid before the worker claims it.
    /// After admission the isolated worker completes its transaction; this
    /// does not promise cancellation of a resize already submitted.
    pub fn cancel_before_admission(&self) {
        self.flight.cancel();
    }

    pub fn poll(&mut self) -> Option<Result<GeometryReceipt, Error>> {
        let reply = self.receiver.as_mut()?;
        let result = match reply.try_recv() {
            Ok(Ok(actual)) if actual == self.expected => Ok(actual),
            Ok(Ok(_)) => Err(Error::Stale),
            Ok(Err(error)) => Err(error),
            Err(oneshot::error::TryRecvError::Empty) => return None,
            Err(oneshot::error::TryRecvError::Closed) => Err(Error::Closed),
        };
        self.receiver = None;
        Some(result)
    }
}

impl Drop for GeometryTask {
    fn drop(&mut self) {
        // A lost review before claim cannot authorize any worker resize.
        // A claim that already won remains confined to its old connection.
        self.flight.cancel();
    }
}

/// The Connection serializes posting ordinary sizes and submitting geometry
/// under the same short local mutex. Keep old-size paint suppressed until a
/// success frame has actually been consumed by that client. A cancelled or
/// rejected request can release without a new frame.
#[derive(Default)]
pub(crate) struct GeometryBarrier(Option<Pending>);
struct Pending {
    request: GeometryRequest,
    expected: GeometryReceipt,
    flight: Arc<Flight>,
    observed: bool,
}
impl GeometryBarrier {
    pub(crate) fn busy(&self) -> bool {
        self.0.is_some()
    }

    pub(crate) fn suppress_resize(&self, viewport: Viewport) -> bool {
        let Some(pending) = &self.0 else {
            return false;
        };
        if viewport != pending.request.expected_viewport() {
            // Canvas changed since review; cancel if worker has not claimed.
            // After admission, consume the new frame before accepting later
            // ordinary viewport updates using its geometry.
            pending.flight.cancel();
        }
        true
    }

    pub(crate) fn cancel(&self) {
        if let Some(pending) = &self.0 {
            pending.flight.stop();
        }
    }

    pub(crate) fn observe(&mut self, frame: Option<&Frame>) -> Option<Viewport> {
        let pending = self.0.as_mut()?;
        if let Some(frame) = frame
            && frame.display_revision >= pending.expected.revision
            && frame.display.font_size() == pending.expected.font_size
            && frame.display.font_family() == pending.expected.font_family
            && frame.display.measured_geometry() == Some(pending.expected.geometry)
        {
            pending.observed = true;
        }
        if pending.flight.state() == COMMITTED && pending.observed {
            let viewport = pending.expected.viewport;
            self.0 = None;
            return Some(viewport);
        }
        if matches!(pending.flight.state(), CANCELLED | SETTLED) {
            self.0 = None;
        }
        None
    }

    pub(crate) fn request(
        &mut self,
        sender: &mpsc::Sender<Request>,
        generation: u64,
        request: GeometryRequest,
    ) -> Result<GeometryTask, Error> {
        if self.busy() {
            return Err(Error::Busy);
        }
        let expected = expected(generation, request).ok_or(Error::Stale)?;
        let flight = Arc::new(Flight::new());
        let (reply, receiver) = oneshot::channel();
        sender
            .try_send(Request::Geometry(GeometryJob {
                generation,
                request,
                flight: flight.clone(),
                reply: Some(reply),
            }))
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => Error::Busy,
                mpsc::error::TrySendError::Closed(_) => Error::Closed,
            })?;
        self.0 = Some(Pending {
            request,
            expected,
            flight: flight.clone(),
            observed: false,
        });
        Ok(GeometryTask {
            expected,
            flight,
            receiver: Some(receiver),
        })
    }
}

pub(crate) struct GeometryJob {
    generation: u64,
    request: GeometryRequest,
    flight: Arc<Flight>,
    reply: Option<oneshot::Sender<Result<GeometryReceipt, Error>>>,
}
impl Drop for GeometryJob {
    fn drop(&mut self) {
        if self.flight.state() != COMMITTED {
            self.flight.0.store(SETTLED, Ordering::Release);
        }
    }
}

fn rejection(error: GeometryError) -> Error {
    match error {
        GeometryError::StaleDisplayRevision
        | GeometryError::StaleViewport
        | GeometryError::RevisionExhausted => Error::Stale,
        GeometryError::Synchronizing | GeometryError::MousePressed => Error::Busy,
        GeometryError::InvalidFontSize
        | GeometryError::InvalidCanvas
        | GeometryError::UnmeasuredDisplay
        | GeometryError::UnchangedFontSize => Error::Unsupported,
    }
}

impl GeometryJob {
    pub(crate) fn reject(mut self, error: Error) {
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(Err(error));
        }
    }

    pub(crate) fn admit<'a>(
        self,
        terminal: &'a mut Terminal,
        sizes: &watch::Receiver<Viewport>,
    ) -> Option<AdmittedGeometry<'a>> {
        if self.reply.as_ref().is_none_or(oneshot::Sender::is_closed) {
            return None;
        }
        // An ordinary window resize already queued invalidates the review.
        // No new ordinary resize may enter while the Connection's barrier
        // holds this request; user layout changes may cancel before claim.
        if self.flight.state() != QUEUED
            || sizes.has_changed().unwrap_or(true) && *sizes.borrow() != terminal.viewport()
        {
            self.reject(Error::Stale);
            return None;
        }
        let old_viewport = terminal.viewport();
        let prepared = match terminal.prepare_geometry(self.request) {
            Ok(prepared) => prepared,
            Err(error) => {
                self.reject(rejection(error));
                return None;
            }
        };
        if !self.flight.claim() {
            self.reject(Error::Stale);
            return None;
        }
        Some(AdmittedGeometry {
            job: self,
            old_viewport,
            prepared,
        })
    }
}

pub(crate) struct AdmittedGeometry<'a> {
    job: GeometryJob,
    old_viewport: Viewport,
    prepared: PreparedGeometry<'a>,
}
impl AdmittedGeometry<'_> {
    pub(crate) fn viewport(&self) -> Viewport {
        self.prepared.viewport()
    }

    /// Existing PTY/SSH protocols use rows/columns (pixel fields are zero) and
    /// Telnet uses NAWS. Equal protocol dimensions need no new wire resize.
    pub(crate) fn dimensions_changed(&self) -> bool {
        self.old_viewport != self.viewport()
    }

    /// Only after the real worker completes its resize or verifies that its
    /// protocol dimensions did not change. A dropped admission reports no
    /// success and leaves local Terminal untouched. Serial has no wire size.
    pub(crate) fn publish_after_resize(
        mut self,
        frames: &watch::Sender<Option<Arc<Frame>>>,
        mask_remote_mouse: bool,
    ) -> bool {
        // Linearize local success against Connection::cancel/drop. If
        // stop won after actual transport resize, retire this connection
        // without exposing a fabricated success frame or receipt.
        if !self.job.flight.finish() {
            return false;
        }
        let viewport = self.viewport();
        let mut frame = self.prepared.apply_after_worker_resize();
        if mask_remote_mouse {
            frame.remote_mouse = false;
        }
        let receipt = GeometryReceipt {
            generation: self.job.generation,
            revision: frame.display_revision,
            viewport,
            font_size: frame.display.font_size(),
            font_family: frame.display.font_family(),
            geometry: frame.display.geometry(),
        };
        // This is a local frame publication and resize submission receipt,
        // not a remote peer acknowledgement (SSH window_change has no ACK).
        frames.send_replace(Some(Arc::new(frame)));
        if let Some(reply) = self.job.reply.take() {
            let _ = reply.send(Ok(receipt));
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dropped_or_replaced_review_cannot_claim_worker() {
        let old = Viewport::new(12, 4);
        let request = GeometryRequest::new(
            0,
            old,
            12,
            CellGeometry::new(7.5, 18.25).unwrap(),
            90.0,
            73.0,
        )
        .unwrap();
        let (tx, mut rx) = mpsc::channel(1);
        let mut barrier = GeometryBarrier::default();
        let task = barrier.request(&tx, 1, request).unwrap();
        assert!(barrier.suppress_resize(Viewport::new(13, 4)));
        let Request::Geometry(job) = rx.try_recv().unwrap() else {
            panic!("expected geometry")
        };
        let (_, sizes) = watch::channel(old);
        let mut terminal = Terminal::new(old);
        assert!(job.admit(&mut terminal, &sizes).is_none());
        let mut task = task;
        assert_eq!(task.poll(), Some(Err(Error::Stale)));
        assert_eq!(terminal.viewport(), old);
        assert_eq!(barrier.observe(None), None);
        assert!(!barrier.busy());

        let task = barrier.request(&tx, 1, request).unwrap();
        drop(task);
        let Request::Geometry(job) = rx.try_recv().unwrap() else {
            panic!("expected geometry")
        };
        assert!(job.admit(&mut terminal, &sizes).is_none());
        assert_eq!(barrier.observe(None), None);
        assert!(!barrier.busy());
    }
    #[test]
    fn stop_or_cancel_wins_before_commit() {
        let flight = Flight::new();
        flight.cancel();
        assert!(!flight.claim());
        assert!(!flight.finish());
        let flight = Flight::new();
        assert!(flight.claim());
        flight.stop();
        assert!(!flight.finish());
        let flight = Flight::new();
        assert!(flight.claim());
        assert!(flight.finish());
        flight.stop();
        assert_eq!(flight.state(), COMMITTED);
    }
}
