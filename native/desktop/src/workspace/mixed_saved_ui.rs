//! A mixed direct layout is installed parked. No peer acquires a launch
//! ticket from selecting the layout; the currently visible slot reviews itself.
use super::{RestoreScope, TabId, TerminalTab, Workspace};
use crate::{
    localization::{UiMessage as M, active, tr},
    split_view::{QuadView, SplitView},
    ssh_view::SshView,
};
use gpui_kit::{component::WindowExt, *};
use session_core::{
    PaneSession,
    profiles::{MixedSavedLayout, MixedSavedSlot, ProfileStore, ui_preferences::Locale},
};
use std::io;

// Launch-time presentation only; the slot, entity and layout identities are
// still bound independently by MixedLayoutWitness.
fn mixed_pane_labels(locale: Locale) -> [&'static str; 4] {
    [M::MixedPaneA, M::MixedPaneB, M::MixedPaneC, M::MixedPaneD].map(|message| message.text(locale))
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct MixedLayoutWitness {
    tab: TabId,
    view: EntityId,
    panes: MixedRoster,
    layout: u128,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum MixedRoster {
    Pair([EntityId; 2]),
    Quad([EntityId; 4]),
}

impl MixedRoster {
    fn as_slice(&self) -> &[EntityId] {
        match self {
            Self::Pair(panes) => panes,
            Self::Quad(panes) => panes,
        }
    }
}

impl MixedLayoutWitness {
    pub(crate) fn owns(&self, owner: EntityId, selected: &MixedSavedSlot) -> bool {
        selected.count() == self.panes.as_slice().len()
            && selected.layout_id() == self.layout
            && self.panes.as_slice().get(selected.slot()) == Some(&owner)
    }

    fn current_layout(&self, tab: TabId, view: EntityId, owners: &[EntityId]) -> bool {
        self.tab == tab && self.view == view && owners == self.panes.as_slice()
    }

    fn current_quad(
        &self,
        tab: TabId,
        view: EntityId,
        owners: &[EntityId],
        slots: [Option<EntityId>; 4],
    ) -> bool {
        matches!(self.panes, MixedRoster::Quad(expected) if slots == expected.map(Some))
            && self.current_layout(tab, view, owners)
    }
}

impl Workspace {
    pub(crate) fn mixed_layout_scope(
        &self,
        owner: EntityId,
        witness: MixedLayoutWitness,
        cx: &App,
    ) -> Option<RestoreScope> {
        if !self.profiles_visible() || self.pane_modal.active() {
            return None;
        }
        let tab = self.active()?;
        // Do not read the SshView currently updating itself. Quad slot
        // identity comes from the original sparse view slots, never a dense
        // list after prune. Any missing/replaced slot retires all reviews.
        let owners = tab.panes.iter().map(Entity::entity_id).collect::<Vec<_>>();
        let valid = match (&tab.view, witness.panes) {
            (TerminalTab::Split(view), MixedRoster::Pair(_)) => {
                witness.current_layout(tab.id, view.entity_id(), &owners)
            }
            (TerminalTab::Quad(view), MixedRoster::Quad(_)) => {
                let (slots, _) = view.read(cx).snapshot_layout();
                witness.current_quad(tab.id, view.entity_id(), &owners, slots)
            }
            _ => false,
        };
        if !valid {
            return None;
        }
        self.restored_scope(owner)
    }

    pub(crate) fn mixed_layout_store(
        &self,
        scope: RestoreScope,
        witness: MixedLayoutWitness,
        cx: &App,
    ) -> io::Result<&ProfileStore> {
        if self.mixed_layout_scope(scope.owner, witness, cx) != Some(scope) {
            return Err(io::Error::other(tr(cx, M::MixedLayoutChanged)));
        }
        self.profiles.snapshot_profile_store()
    }

    pub(crate) fn open_parked_mixed_pair(
        &mut self,
        plan: MixedSavedLayout,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> io::Result<()> {
        if !window.is_window_active()
            || window.has_active_dialog(cx)
            || cx.has_active_drag()
            || !self.profiles_visible()
            || !self.allows_open_connection()
            || self.pane_modal.active()
        {
            return Err(io::Error::other(tr(cx, M::MixedLayoutUnavailable)));
        }
        let [left, right]: [MixedSavedSlot; 2] = plan
            .into_slots()
            .try_into()
            .map_err(|_| io::Error::other(tr(cx, M::MixedPairRequired)))?;
        let layout = left.layout_id();
        if left.slot() != 0
            || right.slot() != 1
            || left.count() != 2
            || right.count() != 2
            || right.layout_id() != layout
        {
            return Err(io::Error::other(tr(cx, M::MixedReviewIdentityChanged)));
        }
        let titles = [
            left.row().profile.address.clone(),
            right.row().profile.address.clone(),
        ];
        let dirs = [
            left.row().profile.initial_dir.clone(),
            right.row().profile.initial_dir.clone(),
        ];
        // Construct both inert sessions before installing either in the UI.
        let left = PaneSession::new_parked_mixed_saved(left)?;
        let right = PaneSession::new_parked_mixed_saved(right)?;
        self.cancel_pending_jump_reviews(cx);
        let workspace = cx.weak_entity();
        let ime = crate::ssh_view::SharedIme::default();
        let labels = mixed_pane_labels(active(cx).effective);
        let title = tr(cx, M::MixedPairTitle);
        let a = cx.new(|cx| {
            SshView::new_parked_mixed_ui(
                left,
                labels[0],
                true,
                ime.clone(),
                workspace.clone(),
                window,
                cx,
            )
        });
        let b = cx.new(|cx| {
            SshView::new_parked_mixed_ui(right, labels[1], false, ime, workspace, window, cx)
        });
        let split = cx.new(|cx| SplitView::from_panes(a.clone(), b.clone(), cx));
        let view = split.entity_id();
        self.add_with_dirs(title.into(), TerminalTab::Split(split), dirs, window, cx);
        let tab = self.tabs.last_mut().expect("new mixed tab");
        tab.split_titles = Some(titles);
        let witness = MixedLayoutWitness {
            tab: tab.id,
            view,
            panes: MixedRoster::Pair([a.entity_id(), b.entity_id()]),
            layout,
        };
        for pane in [a, b] {
            pane.update(cx, |pane, cx| pane.bind_mixed_layout(witness, cx));
        }
        cx.notify();
        Ok(())
    }

    pub(crate) fn open_parked_mixed_quad(
        &mut self,
        plan: MixedSavedLayout,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> io::Result<()> {
        if !window.is_window_active()
            || window.has_active_dialog(cx)
            || cx.has_active_drag()
            || !self.profiles_visible()
            || !self.allows_open_connection()
            || self.pane_modal.active()
        {
            return Err(io::Error::other(tr(cx, M::MixedLayoutUnavailable)));
        }
        let slots: [MixedSavedSlot; 4] = plan
            .into_slots()
            .try_into()
            .map_err(|_| io::Error::other(tr(cx, M::MixedQuadRequired)))?;
        let layout = slots[0].layout_id();
        if slots.iter().enumerate().any(|(index, slot)| {
            slot.slot() != index || slot.count() != 4 || slot.layout_id() != layout
        }) {
            return Err(io::Error::other(tr(cx, M::MixedReviewIdentityChanged)));
        }
        let titles = slots
            .each_ref()
            .map(|slot| slot.row().profile.address.clone());
        let dirs = slots
            .each_ref()
            .map(|slot| slot.row().profile.initial_dir.clone());
        // Construct the entire inert plan before creating any UI entities.
        let [a, b, c, d] = slots.map(PaneSession::new_parked_mixed_saved);
        let sessions = [a?, b?, c?, d?];
        self.cancel_pending_jump_reviews(cx);
        let workspace = cx.weak_entity();
        let ime = crate::ssh_view::SharedIme::default();
        let labels = mixed_pane_labels(active(cx).effective);
        let title = tr(cx, M::MixedQuadTitle);
        let mut index = 0;
        let panes = sessions.map(|session| {
            let label = labels[index];
            let focused = index == 0;
            index += 1;
            cx.new(|cx| {
                SshView::new_parked_mixed_ui(
                    session,
                    label,
                    focused,
                    ime.clone(),
                    workspace.clone(),
                    window,
                    cx,
                )
            })
        });
        let quad_slots = panes.each_ref().map(|pane| Some(pane.clone()));
        let quad = cx.new(|cx| QuadView::from_parked_slots(quad_slots, [0.5; 3], cx));
        let view = quad.entity_id();
        self.add_with_dirs(title.into(), TerminalTab::Quad(quad), dirs, window, cx);
        let tab = self.tabs.last_mut().expect("new mixed tab");
        tab.quad_addresses = Some(titles);
        let witness = MixedLayoutWitness {
            tab: tab.id,
            view,
            panes: MixedRoster::Quad(panes.each_ref().map(Entity::entity_id)),
            layout,
        };
        for pane in panes {
            pane.update(cx, |pane, cx| pane.bind_mixed_layout(witness, cx));
        }
        cx.notify();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[::core::prelude::v1::test]
    fn mixed_labels_follow_same_slot_order_in_both_locales() {
        assert_eq!(
            mixed_pane_labels(Locale::English),
            ["Pane A · ", "Pane B · ", "Pane C · ", "Pane D · "]
        );
        assert_eq!(
            mixed_pane_labels(Locale::SimplifiedChinese),
            ["窗格 A · ", "窗格 B · ", "窗格 C · ", "窗格 D · "]
        );
    }

    #[::core::prelude::v1::test]
    fn mixed_pair_witness_refuses_reordered_replaced_hidden_or_pruned_layout() {
        let [a, b, c, view, replacement] = [1_u64, 2, 3, 4, 5].map(EntityId::from);
        let witness = MixedLayoutWitness {
            tab: TabId(7),
            view,
            panes: MixedRoster::Pair([a, b]),
            layout: 11,
        };
        assert!(witness.current_layout(TabId(7), view, &[a, b]));
        assert!(!witness.current_layout(TabId(8), view, &[a, b]));
        assert!(!witness.current_layout(TabId(7), replacement, &[a, b]));
        assert!(!witness.current_layout(TabId(7), view, &[b, a]));
        assert!(!witness.current_layout(TabId(7), view, &[a, c]));
        assert!(!witness.current_layout(TabId(7), view, &[a]));
    }

    #[::core::prelude::v1::test]
    fn mixed_quad_witness_refuses_reordered_replaced_or_pruned_slots() {
        let [a, b, c, d, view, replacement] = [1_u64, 2, 3, 4, 5, 6].map(EntityId::from);
        let witness = MixedLayoutWitness {
            tab: TabId(7),
            view,
            panes: MixedRoster::Quad([a, b, c, d]),
            layout: 11,
        };
        assert!(witness.current_quad(TabId(7), view, &[a, b, c, d], [a, b, c, d].map(Some)));
        assert!(!witness.current_quad(TabId(7), view, &[a, b, c, d], [a, c, b, d].map(Some)));
        assert!(!witness.current_quad(
            TabId(7),
            view,
            &[a, b, c, d],
            [Some(a), None, Some(c), Some(d)]
        ));
        assert!(!witness.current_layout(TabId(8), view, &[a, b, c, d]));
        assert!(!witness.current_layout(TabId(7), replacement, &[a, b, c, d]));
        assert!(!witness.current_layout(TabId(7), view, &[a, c, b, d]));
        assert!(!witness.current_layout(TabId(7), view, &[a, c, d]));
        assert!(!witness.current_layout(TabId(7), view, &[a, replacement, c, d]));
    }
}
