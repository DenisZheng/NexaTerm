//! A mixed direct pair is installed parked. Neither peer acquires a launch
//! ticket from selecting the layout; the currently visible slot reviews itself.
use super::{RestoreScope, TabId, TerminalTab, Workspace};
use crate::{split_view::SplitView, ssh_view::SshView};
use gpui_kit::{component::WindowExt, *};
use session_core::{
    PaneSession,
    profiles::{MixedSavedLayout, MixedSavedSlot, ProfileStore},
};
use std::io;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct MixedPairWitness {
    tab: TabId,
    view: EntityId,
    panes: [EntityId; 2],
    layout: u128,
}

impl MixedPairWitness {
    pub(crate) fn owns(&self, owner: EntityId, selected: &MixedSavedSlot) -> bool {
        selected.count() == 2
            && selected.layout_id() == self.layout
            && self.panes.get(selected.slot()) == Some(&owner)
    }

    fn current_pair(&self, tab: TabId, view: EntityId, owners: &[EntityId]) -> bool {
        self.tab == tab && self.view == view && owners == self.panes
    }
}

impl Workspace {
    pub(crate) fn mixed_pair_scope(
        &self,
        owner: EntityId,
        witness: MixedPairWitness,
    ) -> Option<RestoreScope> {
        if !self.profiles_visible() || self.pane_modal.active() {
            return None;
        }
        let tab = self.active()?;
        let TerminalTab::Split(view) = &tab.view else {
            return None;
        };
        // Use only entity IDs here, not reads of the SshView currently
        // updating itself during admission. Slot ownership is frozen on bind.
        let owners = tab.panes.iter().map(Entity::entity_id).collect::<Vec<_>>();
        if !witness.current_pair(tab.id, view.entity_id(), &owners) {
            return None;
        }
        self.restored_scope(owner)
    }

    pub(crate) fn mixed_pair_store(
        &self,
        scope: RestoreScope,
        witness: MixedPairWitness,
    ) -> io::Result<&ProfileStore> {
        if self.mixed_pair_scope(scope.owner, witness) != Some(scope) {
            return Err(io::Error::other("混合窗格或布局已变化，请重新审核。"));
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
            return Err(io::Error::other("当前布局不可用，请重新选择。"));
        }
        let [left, right]: [MixedSavedSlot; 2] = plan
            .into_slots()
            .try_into()
            .map_err(|_| io::Error::other("仅支持双窗格混合审核。"))?;
        let layout = left.layout_id();
        if left.slot() != 0
            || right.slot() != 1
            || left.count() != 2
            || right.count() != 2
            || right.layout_id() != layout
        {
            return Err(io::Error::other("混合窗格顺序或审核身份已变化。"));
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
        let a = cx.new(|cx| {
            SshView::new_parked_mixed_ui(
                left,
                "窗格 A · ",
                true,
                ime.clone(),
                workspace.clone(),
                window,
                cx,
            )
        });
        let b = cx.new(|cx| {
            SshView::new_parked_mixed_ui(right, "窗格 B · ", false, ime, workspace, window, cx)
        });
        let split = cx.new(|cx| SplitView::from_panes(a.clone(), b.clone(), cx));
        let view = split.entity_id();
        self.add_with_dirs(
            "双窗格 SSH · 独立审核".into(),
            TerminalTab::Split(split),
            dirs,
            window,
            cx,
        );
        let tab = self.tabs.last_mut().expect("new mixed tab");
        tab.split_titles = Some(titles);
        let witness = MixedPairWitness {
            tab: tab.id,
            view,
            panes: [a.entity_id(), b.entity_id()],
            layout,
        };
        for pane in [a, b] {
            pane.update(cx, |pane, cx| pane.bind_mixed_pair(witness, cx));
        }
        cx.notify();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[::core::prelude::v1::test]
    fn mixed_pair_witness_refuses_reordered_replaced_hidden_or_pruned_layout() {
        let [a, b, c, view, replacement] = [1_u64, 2, 3, 4, 5].map(EntityId::from);
        let witness = MixedPairWitness {
            tab: TabId(7),
            view,
            panes: [a, b],
            layout: 11,
        };
        assert!(witness.current_pair(TabId(7), view, &[a, b]));
        assert!(!witness.current_pair(TabId(8), view, &[a, b]));
        assert!(!witness.current_pair(TabId(7), replacement, &[a, b]));
        assert!(!witness.current_pair(TabId(7), view, &[b, a]));
        assert!(!witness.current_pair(TabId(7), view, &[a, c]));
        assert!(!witness.current_pair(TabId(7), view, &[a]));
    }
}
