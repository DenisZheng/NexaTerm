//! Private transport receive-output capability. There is no public input/key
//! hook, history replay, or automatic file opening. The sole admission is a
//! reviewed destination on an exact live PaneSession generation.
use super::{Admission, CaptureSlot, OutputTap, Owner, ReviewedDestination, Ticket};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct State {
    closed: bool,
    tap: Option<OutputTap>,
}
#[derive(Clone, Default)]
pub(crate) struct Router(Arc<Mutex<State>>);
impl Router {
    pub(crate) fn start(
        &self,
        slot: &mut CaptureSlot,
        owner: Owner,
        reviewed: ReviewedDestination,
    ) -> Result<Ticket, Admission> {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed {
            return Err(Admission::Stale);
        }
        if state.tap.is_some() {
            return Err(Admission::Busy);
        }
        let tap = slot.start(owner, reviewed)?;
        let ticket = tap.ticket();
        state.tap = Some(tap);
        Ok(ticket)
    }
    pub(crate) fn emit(&self, bytes: &[u8]) {
        let state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tap) = state.tap.as_ref() {
            let _ = tap.output(tap.ticket().owner, bytes);
        }
    }
    pub(crate) fn retire(&self, ticket: Ticket) {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.tap.as_ref().is_some_and(|tap| tap.ticket() == ticket)
            && let Some(tap) = state.tap.take()
        {
            tap.entry.stop();
        }
    }
    pub(crate) fn close(&self) {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        state.closed = true;
        if let Some(tap) = state.tap.take() {
            tap.entry.stop();
        }
    }
}

/// Kept by the transport worker itself; closes the admission even on unwind
/// or on an early return before a status watch update.
pub(crate) struct ReceiveScope(pub(crate) Router);
impl Drop for ReceiveScope {
    fn drop(&mut self) {
        self.0.close();
    }
}
