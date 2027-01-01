//! One bounded local terminal appearance lane. Geometry uses an explicit
//! worker resize; neither operation generates terminal input or remote commands.
mod geometry;
pub(crate) use geometry::GeometryBarrier;
pub use geometry::{GeometryReceipt, GeometryTask};
use std::sync::Arc;
use terminal_runtime::{Frame, Terminal, display::VisualSettings};
use tokio::sync::{mpsc, oneshot, watch};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Stale,
    Unsupported,
    Busy,
    Closed,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Receipt {
    pub generation: u64,
    pub revision: u64,
    pub visual: VisualSettings,
}
pub struct Task {
    generation: u64,
    expected_revision: u64,
    visual: VisualSettings,
    receiver: Option<oneshot::Receiver<Result<Receipt, Error>>>,
}
impl Task {
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn revision(&self) -> u64 {
        self.expected_revision
    }
    pub fn poll(&mut self) -> Option<Result<Receipt, Error>> {
        let reply = self.receiver.as_mut()?;
        let result = match reply.try_recv() {
            Ok(Ok(r))
                if r.generation == self.generation
                    && r.revision == self.expected_revision
                    && r.visual == self.visual =>
            {
                Ok(r)
            }
            Ok(Ok(_)) => Err(Error::Stale),
            Ok(Err(e)) => Err(e),
            Err(oneshot::error::TryRecvError::Empty) => return None,
            Err(oneshot::error::TryRecvError::Closed) => Err(Error::Closed),
        };
        self.receiver = None;
        Some(result)
    }
}
pub(crate) enum Request {
    Visual(VisualRequest),
    Geometry(geometry::GeometryJob),
}
pub(crate) struct VisualRequest {
    generation: u64,
    expected: u64,
    visual: VisualSettings,
    reply: oneshot::Sender<Result<Receipt, Error>>,
}
pub(crate) fn request(
    sender: &mpsc::Sender<Request>,
    generation: u64,
    expected: u64,
    visual: VisualSettings,
) -> Result<Task, Error> {
    let revision = expected.checked_add(1).ok_or(Error::Stale)?;
    let (reply, receiver) = oneshot::channel();
    sender
        .try_send(Request::Visual(VisualRequest {
            generation,
            expected,
            visual,
            reply,
        }))
        .map_err(|e| match e {
            mpsc::error::TrySendError::Full(_) => Error::Busy,
            mpsc::error::TrySendError::Closed(_) => Error::Closed,
        })?;
    Ok(Task {
        generation,
        expected_revision: revision,
        visual,
        receiver: Some(receiver),
    })
}
impl Request {
    /// Same-grid worker path; geometry is never implicitly applied.
    pub(crate) fn apply(
        self,
        terminal: &mut Terminal,
        frames: &watch::Sender<Option<Arc<Frame>>>,
    ) -> bool {
        match self {
            Self::Visual(visual) => visual.apply(terminal, frames),
            Self::Geometry(job) => {
                job.reject(Error::Unsupported);
                false
            }
        }
    }

    pub(crate) fn apply_serial(
        self,
        terminal: &mut Terminal,
        frames: &watch::Sender<Option<Arc<Frame>>>,
    ) -> bool {
        match self {
            Self::Visual(visual) => visual.apply_serial(terminal, frames),
            Self::Geometry(job) => {
                job.reject(Error::Unsupported);
                false
            }
        }
    }
}
impl VisualRequest {
    /// Only worker calls this at a nonsynchronized frame boundary.
    /// Publish actual immutable frame before exact success receipt. Dropped
    /// caller before admission produces no change; after admission local style
    /// may apply to old pane, never to a newer connection.
    pub(crate) fn apply(
        self,
        terminal: &mut Terminal,
        frames: &watch::Sender<Option<Arc<Frame>>>,
    ) -> bool {
        self.apply_frame(terminal, frames, false)
    }

    /// Serial is display-only for remote mouse modes, including frames
    /// published by a local visual change (not just ordinary serial output).
    pub(crate) fn apply_serial(
        self,
        terminal: &mut Terminal,
        frames: &watch::Sender<Option<Arc<Frame>>>,
    ) -> bool {
        self.apply_frame(terminal, frames, true)
    }

    fn apply_frame(
        self,
        terminal: &mut Terminal,
        frames: &watch::Sender<Option<Arc<Frame>>>,
        mask_remote_mouse: bool,
    ) -> bool {
        if self.reply.is_closed() {
            return false;
        }
        let Some(revision) = terminal.set_visual(self.expected, self.visual) else {
            let _ = self.reply.send(Err(Error::Stale));
            return false;
        };
        let mut frame = terminal.frame();
        if mask_remote_mouse {
            frame.remote_mouse = false;
        }
        frames.send_replace(Some(Arc::new(frame)));
        let _ = self.reply.send(Ok(Receipt {
            generation: self.generation,
            revision,
            visual: self.visual,
        }));
        true
    }
}

#[cfg(test)]
pub(crate) fn fixture_visual(before: &Frame) -> VisualSettings {
    use terminal_runtime::display::{CursorMode, Scheme};
    VisualSettings {
        cursor: if before.display.cursor == CursorMode::Bar {
            CursorMode::Underline
        } else {
            CursorMode::Bar
        },
        cursor_blink: !before.display.cursor_blink,
        scheme: if before.display.scheme == Scheme::Native {
            Scheme::NexaTerm
        } else {
            Scheme::Native
        },
    }
}
#[cfg(test)]
pub(crate) fn assert_fixture_visual(before: &Frame, after: &Frame, visual: VisualSettings) {
    use terminal_runtime::{
        CellPoint,
        display::{CursorMode, RenderCursorShape},
    };
    assert_eq!(after.display_revision, before.display_revision + 1);
    assert_eq!(after.display.visual(), visual);
    assert_eq!(after.display.metrics(), before.display.metrics());
    assert_eq!(after.grid_stamp(), before.grid_stamp());
    assert_eq!(after.grid_dimensions(), before.grid_dimensions());
    assert_eq!(after.display_offset, before.display_offset);
    assert_eq!(after.cursor_cell, before.cursor_cell);
    assert_ne!(after.default_foreground, before.default_foreground);
    let rgb = after.display.foreground().to_be_bytes();
    assert_eq!(after.default_foreground, [rgb[1], rgb[2], rgb[3]]);
    let expected_cursor = match visual.cursor {
        CursorMode::Block => RenderCursorShape::Block,
        CursorMode::Bar => RenderCursorShape::Beam,
        CursorMode::Underline => RenderCursorShape::Underline,
    };
    assert_eq!(after.cursor_shape, expected_cursor);
    assert_eq!(after.cursor_blinking, visual.cursor_blink);
    let (cols, rows) = before.grid_dimensions();
    let first = CellPoint { row: 0, col: 0 };
    let last = CellPoint {
        row: rows - 1,
        col: cols - 1,
    };
    assert_eq!(
        after.selected_text(first, last),
        before.selected_text(first, last)
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use terminal_runtime::{
        Viewport,
        display::{CursorMode, Scheme},
    };
    #[tokio::test]
    async fn dropped_review_has_no_effect_and_exact_worker_frame_precedes_reply() {
        let (tx, mut rx) = mpsc::channel(1);
        let (frames, shown) = watch::channel(None);
        let mut t = Terminal::new(Viewport::new(20, 5));
        let visual = VisualSettings {
            cursor: CursorMode::Bar,
            cursor_blink: true,
            scheme: Scheme::NexaTerm,
        };
        let dropped = request(&tx, 9, 0, visual).unwrap();
        assert!(matches!(request(&tx, 9, 0, visual), Err(Error::Busy)));
        drop(dropped);
        assert!(!rx.recv().await.unwrap().apply(&mut t, &frames));
        assert_eq!(t.frame().display_revision, 0);
        assert!(shown.borrow().is_none());
        let mut valid = request(&tx, 9, 0, visual).unwrap();
        assert!(rx.recv().await.unwrap().apply(&mut t, &frames));
        assert_eq!(shown.borrow().as_ref().unwrap().display_revision, 1);
        assert_eq!(
            valid.poll(),
            Some(Ok(Receipt {
                generation: 9,
                revision: 1,
                visual
            }))
        );
        assert!(valid.poll().is_none());
        let mut stale = request(&tx, 9, 0, visual).unwrap();
        assert!(!rx.recv().await.unwrap().apply(&mut t, &frames));
        assert_eq!(stale.poll(), Some(Err(Error::Stale)));
    }
}
