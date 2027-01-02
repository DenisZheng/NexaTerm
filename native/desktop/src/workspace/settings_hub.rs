//! Real Preferences gateway. One modal or a one-shot retired-modal handoff at
//! a time. No service, process, credential or terminal action is started by
//! category selection.
use super::*;
use crate::localization::{UiMessage as M, tr};
use gpui_kit::component::dialog::{DialogEntrance, DialogId};
use std::{cell::Cell, rc::Rc, time::Instant};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Category {
    Language,
    Shortcuts,
    TerminalDisplay,
    FileTransfers,
    WorkspaceStartup,
}

#[derive(Default)]
struct ChoiceGate {
    requested: Cell<Option<Category>>,
    retired: Cell<bool>,
}
impl ChoiceGate {
    fn choose(&self, category: Category) -> bool {
        if self.retired.get() || self.requested.get().is_some() {
            return false;
        }
        self.requested.set(Some(category));
        true
    }
    fn retire(&self) {
        self.retired.set(true);
        self.requested.set(None);
    }
    fn take(&self) -> Option<Category> {
        if self.retired.get() {
            return None;
        }
        let selected = self.requested.take()?;
        self.retire();
        Some(selected)
    }
}

struct HubPanel {
    owner: WindowId,
    scope: FocusHandle,
    gate: Rc<ChoiceGate>,
    _lifecycle: [Subscription; 2],
}
impl HubPanel {
    fn current(&self, window: &mut Window, cx: &mut App) -> bool {
        !self.gate.retired.get()
            && window.window_handle().window_id() == self.owner
            && window.is_window_active()
            && window.has_active_dialog(cx)
            && !cx.has_active_drag()
            && self.scope.contains_focused(window, cx)
    }
}
impl Render for HubPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let disabled = self.gate.retired.get() || self.gate.requested.get().is_some();
        div()
            .flex()
            .flex_col()
            .gap_3()
            .p_2()
            .track_focus(&self.scope)
            .child(div().text_xs().child(tr(cx, M::PreferencesPolicy)))
            .children(
                [
                    (
                        Category::Language,
                        tr(cx, M::Language),
                        tr(cx, M::PreferencesLanguage),
                    ),
                    (
                        Category::Shortcuts,
                        crate::shortcut_ui::toolbar_label(cx),
                        tr(cx, M::PreferencesShortcuts),
                    ),
                    (
                        Category::TerminalDisplay,
                        tr(cx, M::TerminalDisplay),
                        tr(cx, M::PreferencesDisplay),
                    ),
                    (
                        Category::FileTransfers,
                        tr(cx, M::TransferSettings),
                        tr(cx, M::TransferSettingsSummary),
                    ),
                    (
                        Category::WorkspaceStartup,
                        tr(cx, M::StartupPolicyTitle),
                        tr(cx, M::StartupPolicySummary),
                    ),
                ]
                .into_iter()
                .enumerate()
                .map(|(i, (category, label, description))| {
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            Button::new(("preferences-category", i))
                                .small()
                                .label(label)
                                .disabled(disabled)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if this.current(window, cx) && this.gate.choose(category) {
                                        cx.notify();
                                    }
                                })),
                        )
                        .child(div().text_xs().child(description))
                }),
            )
            .child(
                Button::new("preferences-close")
                    .small()
                    .ghost()
                    .label(tr(cx, M::PreferencesClose))
                    .on_click(cx.listener(|this, _, window, cx| {
                        if this.current(window, cx) {
                            this.gate.retire();
                            cx.notify();
                        }
                    })),
            )
    }
}

pub(super) struct SettingsHubDialog {
    owner: WindowId,
    scope: FocusHandle,
    id: DialogId,
    gate: Rc<ChoiceGate>,
    shown: Rc<Cell<bool>>,
    externally_closed: Rc<Cell<bool>>,
}
impl SettingsHubDialog {
    fn open(window: &mut Window, cx: &mut App) -> Option<Self> {
        if !window.is_window_active() || window.has_active_dialog(cx) || cx.has_active_drag() {
            return None;
        }
        let owner = window.window_handle().window_id();
        let gate = Rc::new(ChoiceGate::default());
        let shown = Rc::new(Cell::new(false));
        let externally_closed = Rc::new(Cell::new(false));
        let child = cx.new(|cx| {
            let scope = cx.focus_handle();
            let focus = cx.on_focus_out(&scope, window, |this: &mut HubPanel, _, _, cx| {
                this.gate.retire();
                cx.notify();
            });
            let activation =
                cx.observe_window_activation(window, |this: &mut HubPanel, window, cx| {
                    if !window.is_window_active() {
                        this.gate.retire();
                        cx.notify();
                    }
                });
            HubPanel {
                owner,
                scope,
                gate: gate.clone(),
                _lifecycle: [focus, activation],
            }
        });
        let scope = child.read(cx).scope.clone();
        let initial = shown.clone();
        let on_closed = externally_closed.clone();
        let on_retire = gate.clone();
        let id = window.open_dialog(cx, move |dialog, window, cx| {
            if !initial.replace(true) {
                let focus = child.read(cx).scope.clone();
                focus.focus(window, cx);
            }
            let on_closed = on_closed.clone();
            let on_retire = on_retire.clone();
            // Pinned GPUI DialogEntrance::None closes in one frame as well.
            dialog
                .title(tr(cx, M::Preferences))
                .width(px(500.))
                .entrance(DialogEntrance::None)
                .overlay_closable(false)
                .close_button(false)
                .keyboard(false)
                .child(child.clone())
                .on_close(move |_, _, _| {
                    on_closed.set(true);
                    on_retire.retire();
                })
        });
        Some(Self {
            owner,
            scope,
            id,
            gate,
            shown,
            externally_closed,
        })
    }
    fn take_choice(&self, window: &mut Window, cx: &mut App) -> Option<Category> {
        if self.externally_closed.get()
            || !self.shown.get()
            || self.owner != window.window_handle().window_id()
            || !window.is_window_active()
            || !window.has_active_dialog(cx)
            || cx.has_active_drag()
            || !self.scope.contains_focused(window, cx)
        {
            return None;
        }
        self.gate.take()
    }
    fn should_close(&self, window: &mut Window, cx: &mut App) -> bool {
        self.gate.retired.get()
            || self.externally_closed.get()
            || !window.is_window_active()
            || self.owner != window.window_handle().window_id()
            || (self.shown.get()
                && (!window.has_active_dialog(cx) || !self.scope.contains_focused(window, cx)))
    }
    fn close(self, window: &mut Window, cx: &mut App) {
        self.gate.retire();
        if self.owner == window.window_handle().window_id() && !self.externally_closed.get() {
            window.close_dialog_by_id(self.id, cx);
        }
    }
}

#[derive(Clone, Eq, PartialEq)]
pub(super) struct SettingsOrigin {
    window: WindowId,
    tab: Option<TabId>,
    view: Option<EntityId>,
    owner: Option<EntityId>,
    members: Vec<(EntityId, u64)>,
    files_context: u64,
    close_epoch: u64,
}
pub(super) struct PendingSettings {
    nonce: Rc<()>,
    expected: SettingsOrigin,
    category: Category,
    expires: Instant,
}
impl PendingSettings {
    fn matches(&self, nonce: &Rc<()>, origin: &SettingsOrigin, now: Instant) -> bool {
        Rc::ptr_eq(&self.nonce, nonce) && self.expected == *origin && now < self.expires
    }
}
/// Hub/Handoff retain the same single Workspace-owned exclusion as leaves.
/// A pending handoff is not an active dialog or a reusable user grant.
pub(super) enum UiSettingsDialog {
    Hub {
        dialog: SettingsHubDialog,
        origin: SettingsOrigin,
    },
    Handoff(PendingSettings),
    Language(crate::language_ui::LanguageDialog),
    Shortcuts(crate::shortcut_ui::ShortcutDialog),
    FileTransfers(crate::transfer_settings_ui::TransferSettingsDialog),
    WorkspaceStartup(super::startup_settings::WorkspaceStartupDialog),
}
impl UiSettingsDialog {
    fn close(self, window: &mut Window, cx: &mut App) {
        match self {
            Self::Hub { dialog, .. } => dialog.close(window, cx),
            Self::Handoff(_) => {} // dropping the exact token revokes deferred open
            Self::Language(dialog) => dialog.close(window, cx),
            Self::Shortcuts(dialog) => dialog.close(window, cx),
            Self::FileTransfers(dialog) => dialog.close(window, cx),
            Self::WorkspaceStartup(dialog) => dialog.close(window, cx),
        }
    }
}

impl Workspace {
    fn settings_origin(&self, window: &Window, cx: &App) -> SettingsOrigin {
        let tab = self.active();
        SettingsOrigin {
            window: window.window_handle().window_id(),
            tab: tab.map(|t| t.id),
            view: tab.map(|t| match &t.view {
                TerminalTab::One(v) => v.entity_id(),
                TerminalTab::Split(v) => v.entity_id(),
                TerminalTab::Quad(v) => v.entity_id(),
            }),
            owner: tab.map(|t| t.active),
            members: tab.map_or_else(Vec::new, |t| {
                t.panes
                    .iter()
                    .map(|p| (p.entity_id(), p.read(cx).quick_search_generation()))
                    .collect()
            }),
            files_context: self.files_context,
            close_epoch: self.close_epoch,
        }
    }
    pub(super) fn can_open_settings_hub(&self, window: &mut Window, cx: &mut App) -> bool {
        self.ui_settings_dialog.is_none()
            && !self.pane_modal.active()
            && self.local_template_commit.is_none()
            && self.protocol_template_commit.is_none()
            && self.launcher_surface_clear(cx)
            && self.can_open_display_settings(window, cx)
    }
    fn prepare_settings_surface(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.invalidate_owner_transition(window);
        self.profiles.invalidate_organizer_drag();
        self.advance_files_context();
        self.cancel_pending_jump_reviews(cx);
        self.cancel_pending_telnet_reviews(cx);
        self.cancel_pending_x11_reviews(cx);
    }
    pub(super) fn open_settings_hub(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_open_settings_hub(window, cx) {
            return;
        }
        self.settings_notice = None;
        self.prepare_settings_surface(window, cx);
        let origin = self.settings_origin(window, cx);
        self.ui_settings_dialog = SettingsHubDialog::open(window, cx)
            .map(|dialog| UiSettingsDialog::Hub { dialog, origin });
        if self.ui_settings_dialog.is_none() {
            self.settings_notice = Some(M::PreferencesExpired);
        }
        cx.notify();
    }
    fn open_settings_leaf(
        &mut self,
        category: Category,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.can_open_settings_hub(window, cx) {
            return false;
        }
        self.prepare_settings_surface(window, cx);
        match category {
            Category::Language => {
                self.ui_settings_dialog = crate::language_ui::LanguageDialog::open(window, cx)
                    .map(UiSettingsDialog::Language);
                self.ui_settings_dialog.is_some()
            }
            Category::Shortcuts => {
                self.ui_settings_dialog = crate::shortcut_ui::ShortcutDialog::open(window, cx)
                    .map(UiSettingsDialog::Shortcuts);
                self.ui_settings_dialog.is_some()
            }
            Category::TerminalDisplay => {
                self.open_display_settings(window, cx);
                self.display_settings.panel_open()
            }
            Category::FileTransfers => {
                self.ui_settings_dialog =
                    crate::transfer_settings_ui::TransferSettingsDialog::open(window, cx)
                        .map(UiSettingsDialog::FileTransfers);
                self.ui_settings_dialog.is_some()
            }
            Category::WorkspaceStartup => {
                let store = self
                    .profiles
                    .snapshot_profile_store()
                    .and_then(|profiles| profiles.workspace_policy_store())
                    .ok();
                let record_retirement = self.snapshot_policy_retirement(store.as_ref());
                self.ui_settings_dialog = super::startup_settings::WorkspaceStartupDialog::open(
                    store,
                    record_retirement,
                    window,
                    cx,
                )
                .map(UiSettingsDialog::WorkspaceStartup);
                self.ui_settings_dialog.is_some()
            }
        }
    }
    fn begin_settings_handoff(
        &mut self,
        category: Category,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.ui_settings_dialog, Some(UiSettingsDialog::Hub { .. })) {
            return;
        }
        self.invalidate_owner_transition(window);
        let Some(UiSettingsDialog::Hub { dialog, origin }) = self.ui_settings_dialog.take() else {
            return;
        };
        // Retire before closing the exact hub ID. Never open a leaf while
        // the old modal is still active. Keep the normal Workspace exclusion
        // under a new one-shot handoff token until the deferred callback.
        dialog.close(window, cx);
        self.advance_files_context();
        let mut expected = origin;
        let next = expected.files_context.checked_add(1);
        if next != Some(self.files_context)
            || window.has_active_dialog(cx)
            || !window.is_window_active()
            || cx.has_active_drag()
        {
            self.settings_notice = Some(M::PreferencesExpired);
            cx.notify();
            return;
        }
        expected.files_context = self.files_context;
        if self.settings_origin(window, cx) != expected {
            self.settings_notice = Some(M::PreferencesExpired);
            cx.notify();
            return;
        }
        let nonce = Rc::new(());
        self.ui_settings_dialog = Some(UiSettingsDialog::Handoff(PendingSettings {
            nonce: nonce.clone(),
            expected,
            category,
            expires: Instant::now() + Duration::from_secs(2),
        }));
        let weak = cx.weak_entity();
        window.defer(cx, move |window, app| {
            let _ = weak.update(app, |this, cx| {
                this.finish_settings_handoff(&nonce, window, cx)
            });
        });
        cx.notify();
    }
    fn finish_settings_handoff(
        &mut self,
        nonce: &Rc<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(UiSettingsDialog::Handoff(pending)) = self.ui_settings_dialog.as_ref() else {
            return;
        };
        // A stale callback cannot close/replace a newer pending handoff.
        if !Rc::ptr_eq(&pending.nonce, nonce) {
            return;
        }
        let category = pending.category;
        let exact = pending.matches(nonce, &self.settings_origin(window, cx), Instant::now())
            && window.is_window_active()
            && !window.has_active_dialog(cx)
            && !cx.has_active_drag();
        let _ = self.ui_settings_dialog.take(); // consume exact token before leaf gate
        if exact && self.open_settings_leaf(category, window, cx) {
            self.settings_notice = None;
        } else {
            self.settings_notice = Some(M::PreferencesExpired);
        }
        cx.notify();
    }
    pub(super) fn poll_ui_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let choice = match self.ui_settings_dialog.as_ref() {
            Some(UiSettingsDialog::Hub { dialog, origin })
                if *origin == self.settings_origin(window, cx) =>
            {
                dialog.take_choice(window, cx)
            }
            _ => None,
        };
        if let Some(category) = choice {
            self.begin_settings_handoff(category, window, cx);
            return;
        }
        let close = match self.ui_settings_dialog.as_ref() {
            Some(UiSettingsDialog::Hub { dialog, origin }) => {
                *origin != self.settings_origin(window, cx) || dialog.should_close(window, cx)
            }
            Some(UiSettingsDialog::Handoff(pending)) => {
                !pending.matches(
                    &pending.nonce,
                    &self.settings_origin(window, cx),
                    Instant::now(),
                ) || !window.is_window_active()
            }
            Some(UiSettingsDialog::Language(dialog)) => dialog.should_close(window),
            Some(UiSettingsDialog::Shortcuts(dialog)) => dialog.should_close(window),
            Some(UiSettingsDialog::FileTransfers(dialog)) => dialog.should_close(window),
            Some(UiSettingsDialog::WorkspaceStartup(dialog)) => dialog.should_close(window),
            None => false,
        };
        if close {
            if matches!(self.ui_settings_dialog, Some(UiSettingsDialog::Handoff(_))) {
                self.settings_notice = Some(M::PreferencesExpired);
            }
            self.close_ui_settings(window, cx);
        }
    }
    pub(super) fn close_ui_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.ui_settings_dialog.is_some() {
            self.invalidate_owner_transition(window);
        }
        if let Some(dialog) = self.ui_settings_dialog.take() {
            dialog.close(window, cx);
            self.advance_files_context();
            cx.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn origin() -> SettingsOrigin {
        SettingsOrigin {
            window: WindowId::from(1),
            tab: Some(TabId(7)),
            view: Some(EntityId::from(3u64)),
            owner: Some(EntityId::from(4u64)),
            members: vec![(EntityId::from(4u64), 10)],
            files_context: 20,
            close_epoch: 8,
        }
    }
    #[::core::prelude::v1::test]
    fn category_selection_is_single_and_retired_without_revival() {
        let gate = ChoiceGate::default();
        assert!(gate.choose(Category::Language));
        assert!(!gate.choose(Category::Shortcuts));
        assert_eq!(gate.take(), Some(Category::Language));
        assert_eq!(gate.take(), None);
        assert!(!gate.choose(Category::TerminalDisplay));
        let cancelled = ChoiceGate::default();
        assert!(cancelled.choose(Category::Shortcuts));
        cancelled.retire();
        assert_eq!(cancelled.take(), None);
        assert!(!cancelled.choose(Category::Language));
    }
    #[::core::prelude::v1::test]
    fn handoff_matches_only_exact_window_owner_generation_layout_context_epoch_and_nonce() {
        let expected = origin();
        let nonce = Rc::new(());
        let now = Instant::now();
        let pending = PendingSettings {
            nonce: nonce.clone(),
            expected: expected.clone(),
            category: Category::TerminalDisplay,
            expires: now + Duration::from_secs(2),
        };
        assert!(pending.matches(&nonce, &expected, now));
        assert!(!pending.matches(&Rc::new(()), &expected, now));
        assert!(!pending.matches(&nonce, &expected, pending.expires));
        let mut alternatives = vec![];
        let mut changed = expected.clone();
        changed.window = WindowId::from(2);
        alternatives.push(changed);
        let mut changed = expected.clone();
        changed.tab = Some(TabId(9));
        alternatives.push(changed);
        let mut changed = expected.clone();
        changed.owner = Some(EntityId::from(6u64));
        alternatives.push(changed);
        let mut changed = expected.clone();
        changed.members[0].1 += 1;
        alternatives.push(changed);
        let mut changed = expected.clone();
        changed.view = Some(EntityId::from(8u64));
        alternatives.push(changed);
        let mut changed = expected.clone();
        changed.files_context += 1;
        alternatives.push(changed);
        let mut changed = expected.clone();
        changed.close_epoch += 1;
        alternatives.push(changed);
        for changed in alternatives {
            assert!(!pending.matches(&nonce, &changed, now));
        }
    }
}
