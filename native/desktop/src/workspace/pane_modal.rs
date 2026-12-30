//! Window-bound, pane-owned modal liveness. Review authorization and an
//! admitted operation's receipt are independent of this Files admission gate.
use gpui_kit::{EntityId, WindowId};
use std::{cell::Cell, rc::Rc};

#[derive(Clone)]
pub(crate) struct PaneModalToken {
    owner: EntityId,
    window: WindowId,
    closed: Rc<Cell<bool>>,
}

impl PaneModalToken {
    pub(crate) fn is_closed(&self) -> bool {
        self.closed.get()
    }

    pub(crate) fn matches(&self, owner: EntityId, window: WindowId) -> bool {
        self.owner == owner && self.window == window
    }

    /// Identical clones release only this modal, never its replacement.
    pub(crate) fn close(&self) {
        self.closed.set(true);
    }
}

#[derive(Default)]
pub(super) struct PaneModalGate {
    current: Option<PaneModalToken>,
}

impl PaneModalGate {
    pub(super) fn active(&self) -> bool {
        self.current.as_ref().is_some_and(|m| !m.is_closed())
    }

    pub(super) fn begin(&mut self, owner: EntityId, window: WindowId) -> Option<PaneModalToken> {
        if self.active() {
            return None;
        }
        let token = PaneModalToken {
            owner,
            window,
            closed: Rc::new(Cell::new(false)),
        };
        self.current = Some(token.clone());
        Some(token)
    }

    /// Programmatic GPUI close-by-id/close-all need not call on_close.
    /// Only the actual absence of dialogs in this exact window can retire a
    /// still-live token. Losing focus or closing a pane alone is insufficient.
    pub(super) fn reconcile(&mut self, window: WindowId, no_active_dialog: bool) -> bool {
        if self
            .current
            .as_ref()
            .is_some_and(|m| m.is_closed() || (m.window == window && no_active_dialog))
        {
            if let Some(token) = self.current.take() {
                token.close();
            }
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_close_cannot_release_successor_even_for_same_owner_and_window() {
        let mut gate = PaneModalGate::default();
        let owner = EntityId::from(1_u64);
        let window = WindowId::from(1);
        let first = gate.begin(owner, window).unwrap();
        assert!(gate.active());
        assert!(gate.begin(owner, window).is_none());
        first.close();
        assert!(!gate.active());
        let second = gate.begin(owner, window).unwrap();
        first.close();
        assert!(!second.is_closed());
        assert!(!gate.reconcile(window, false));
        assert!(gate.active());
        second.close();
        assert!(gate.reconcile(window, false));
        assert!(!gate.active());
    }

    #[test]
    fn only_same_window_actual_dialog_absence_retires_live_token() {
        let mut gate = PaneModalGate::default();
        let [owner, other] = [1_u64, 2].map(EntityId::from);
        let [window, wrong_window] = [1, 2].map(WindowId::from);
        let token = gate.begin(owner, window).unwrap();
        assert!(token.matches(owner, window));
        assert!(!token.matches(other, window));
        assert!(!token.matches(owner, wrong_window));
        assert!(!gate.reconcile(wrong_window, true));
        assert!(!gate.reconcile(window, false));
        assert!(gate.active());
        assert!(gate.reconcile(window, true));
        assert!(token.is_closed()); // late draft callback has no authority
        let successor = gate.begin(other, window).unwrap();
        token.close();
        assert!(gate.active());
        assert!(!successor.is_closed());
    }

    #[test]
    fn review_revocation_is_not_modal_close_or_receipt_cancellation() {
        let mut gate = PaneModalGate::default();
        let token = gate
            .begin(EntityId::from(1_u64), WindowId::from(1))
            .unwrap();
        let review_revoked = Rc::new(Cell::new(false));
        // Blur, session change or admitted special-byte request revokes
        // review, but the live modal still excludes new Files admission.
        review_revoked.set(true);
        assert!(review_revoked.get());
        assert!(gate.active());
        assert!(!token.is_closed());
        token.close();
        assert!(!gate.active());
    }
}
