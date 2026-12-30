//! One bounded local terminal appearance request. No remote command or input.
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
pub(crate) struct Request {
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
        .try_send(Request {
            generation,
            expected,
            visual,
            reply,
        })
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
    /// Only worker calls this at a nonsynchronized frame boundary.
    /// Publish actual immutable frame before exact success receipt. Dropped
    /// caller before admission produces no change; after admission local style
    /// may apply to old pane, never to a newer connection.
    pub(crate) fn apply(
        self,
        terminal: &mut Terminal,
        frames: &watch::Sender<Option<Arc<Frame>>>,
    ) -> bool {
        if self.reply.is_closed() {
            return false;
        }
        let Some(revision) = terminal.set_visual(self.expected, self.visual) else {
            let _ = self.reply.send(Err(Error::Stale));
            return false;
        };
        frames.send_replace(Some(Arc::new(terminal.frame())));
        let _ = self.reply.send(Ok(Receipt {
            generation: self.generation,
            revision,
            visual: self.visual,
        }));
        true
    }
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
