//! Workspace-level real shortcut routes. No synthetic events, implicit
//! recipient selection, direct close bypass or outbound AI confirmation.
use super::*;
use crate::shortcut_runtime;
use session_core::profiles::{
    SavedProfile,
    ui_preferences::shortcuts::{ActionId, Focus, Invocation},
};

enum NewTerminal {
    DefaultLocal,
    Saved(Box<SavedProfile>),
}

fn close_instance_target(tab: TabId, owner: EntityId, split: Option<(EntityId, usize)>) -> Close {
    match split {
        Some((split_id, count)) => Close::Pane(PaneClose {
            tab_id: tab,
            split_id,
            owner,
            count,
        }),
        None => Close::Tab(tab),
    }
}

impl Workspace {
    fn hotkey_focus(&self, window: &Window, cx: &App) -> Focus {
        if self
            .active_pane()
            .is_some_and(|p| p.read(cx).focus_handle().is_focused(window))
        {
            Focus::Terminal
        } else if self
            .profiles
            .grow_search()
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)
            || (self.active_tab.is_none() && window.focused(cx).is_none())
        {
            Focus::Workspace
        } else {
            Focus::Other
        }
    }

    fn hotkey_new_terminal(
        &self,
        pane: &Entity<SshView>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<NewTerminal> {
        if !self.launcher_surface_clear(cx)
            || !self.allows_open_connection()
            || self.local_template_commit.is_some()
            || !self.profiles_visible()
            || !self.profiles.selection_idle()
            || window.has_active_dialog(cx)
        {
            return None;
        }
        let current = pane.read(cx);
        if current.is_default_local() {
            return Some(NewTerminal::DefaultLocal);
        }
        // The advanced route may create a *new parked review*, never
        // clone a worker, generic Target, or another pane's credentials.
        if current.is_saved_advanced() {
            if self.active_pane().map(|active| active.entity_id()) != Some(pane.entity_id()) {
                return None;
            }
            let saved = current.connected_advanced_new_tab_origin()?.clone();
            if self.profiles.current_profile(&saved.id) != Some(&saved)
                || self
                    .profiles
                    .snapshot_profile_store()
                    .and_then(|store| store.review_saved_advanced(&saved))
                    .is_err()
            {
                return None;
            }
            return Some(NewTerminal::Saved(Box::new(saved)));
        }
        // No inference from title, not-SSH, friendly name or other pane.
        // Other reviewed identities must not be cloned
        // as ordinary direct login. An ordinary saved auth/proxy target still
        // uses its actual existing review/credential route.
        if !current.is_ssh() || current.is_saved_jump() || current.is_saved_x11() {
            return None;
        }
        let saved = current.saved_origin()?.clone();
        if saved.profile.target().is_err()
            || self.profiles.current_profile(&saved.id) != Some(&saved)
            || self
                .profiles
                .verify_profile_selection(std::slice::from_ref(&saved))
                .is_err()
        {
            return None;
        }
        Some(NewTerminal::Saved(Box::new(saved)))
    }

    fn hotkey_close_target(&self, pane: &Entity<SshView>, cx: &App) -> Option<Close> {
        let tab = self.active()?;
        let owner = pane.entity_id();
        if tab.active != owner
            || !self.allows_live_terminal_search(owner)
            || !self.profiles.selection_idle()
            || self.group_connect.has_active_attempt()
            || self.restore_lane.busy()
            || self.local_template_commit.is_some()
            || !pane.read(cx).quick_search_allowed()
        {
            return None;
        }
        let split = match &tab.view {
            TerminalTab::One(view) if view.entity_id() == owner && tab.panes.len() == 1 => None,
            TerminalTab::Split(view) => Some((view.entity_id(), tab.panes.len())),
            TerminalTab::Quad(view) => Some((view.entity_id(), tab.panes.len())),
            _ => return None,
        };
        let target = close_instance_target(tab.id, owner, split);
        if let Close::Pane(exact) = target {
            self.pane_close_slot(exact)?;
        }
        Some(target)
    }

    pub(super) fn workspace_shortcut(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.native_desktop_visible() {
            return;
        }
        // AI local question-only shortcut can open the existing review, never
        // confirm an outbound request. All other global routes remain blocked
        // by the existing panel guards.
        if self.ai_local_shortcut(event, window, cx) {
            cx.stop_propagation();
            return;
        }
        if !window.is_window_active()
            || window.has_active_dialog(cx)
            || cx.has_active_drag()
            || self.pane_modal.active()
            || self.ui_settings_dialog.is_some()
            || self.profiles.search_composing(cx)
        {
            return;
        }
        let focus = self.hotkey_focus(window, cx);
        // This is a metadata match, not event consumption. Recheck actual
        // route-specific owner/fresh-store/capability below before any action.
        let invocation = shortcut_runtime::decide(
            cx,
            event,
            false,
            focus,
            &[
                ActionId::NewTab,
                ActionId::CloseTab,
                ActionId::CommandSender,
                ActionId::OpenSettings,
            ],
        );
        match invocation {
            Some(Invocation::Run(ActionId::NewTab) | Invocation::Held(ActionId::NewTab)) => {
                let Some(pane) = self.active_pane().cloned() else {
                    return;
                };
                let Some(target) = self.hotkey_new_terminal(&pane, window, cx) else {
                    return;
                };
                cx.stop_propagation();
                if matches!(invocation, Some(Invocation::Run(_))) {
                    match target {
                        NewTerminal::DefaultLocal => self.open_local(window, cx),
                        NewTerminal::Saved(saved) => self.open_profile(&saved, window, cx),
                    }
                }
            }
            Some(Invocation::Run(ActionId::CloseTab) | Invocation::Held(ActionId::CloseTab)) => {
                let Some(pane) = self.active_pane().cloned() else {
                    return;
                };
                let Some(target) = self.hotkey_close_target(&pane, cx) else {
                    return;
                };
                cx.stop_propagation();
                if matches!(invocation, Some(Invocation::Run(_))) {
                    match target {
                        Close::Tab(id) => self.request_close(id, window, cx),
                        Close::Pane(exact) => {
                            // Same identity/guard path as the existing pane
                            // close button. A split shortcut closes only that
                            // instance, never the siblings or the entire tab.
                            if self.active_tab == Some(exact.tab_id)
                                && self.pane_close_slot(exact).is_some()
                                && self.guard_close(Close::Pane(exact), window, cx)
                            {
                                self.close_pane(exact, true, window, cx);
                            }
                        }
                        _ => {}
                    }
                }
            }
            Some(
                Invocation::Run(ActionId::CommandSender)
                | Invocation::Held(ActionId::CommandSender),
            ) => {
                if !self.launcher_surface_clear(cx)
                    || !self.can_open_multi_exec(window, cx)
                    || self.local_template_commit.is_some()
                {
                    return;
                }
                cx.stop_propagation();
                if matches!(invocation, Some(Invocation::Run(_))) {
                    self.open_multi_exec(window, cx);
                }
            }
            Some(
                Invocation::Run(ActionId::OpenSettings) | Invocation::Held(ActionId::OpenSettings),
            ) => {
                if !self.can_open_settings_hub(window, cx) {
                    return;
                }
                cx.stop_propagation();
                if matches!(invocation, Some(Invocation::Run(_))) {
                    self.open_settings_hub(window, cx);
                }
            }
            _ => self.global_search_shortcut(event, window, cx),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[::core::prelude::v1::test]
    fn close_shortcut_targets_only_exact_instance_in_split() {
        let tab = TabId(7);
        let pane = EntityId::from(9u64);
        let split = EntityId::from(11u64);
        assert!(matches!(close_instance_target(tab,pane,None),Close::Tab(t) if t==tab));
        let target = close_instance_target(tab, pane, Some((split, 4)));
        assert!(
            matches!(target,Close::Pane(p) if p.tab_id==tab&&p.owner==pane&&p.split_id==split&&p.count==4)
        );
        let sibling = EntityId::from(10u64);
        assert!(matches!(target,Close::Pane(p) if p.owner!=sibling));
    }
}
