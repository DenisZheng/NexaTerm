//! Explicit workspace quick-search dialog. Selection is bound to the exact
//! displayed query, ranked row, live profile/group snapshot and pane epoch.
use super::*;
use crate::localization::{UiMessage as M, tr};
use crate::shortcut_runtime;
use gpui_kit::component::{
    WindowExt,
    dialog::{DialogEntrance, DialogId},
    input::{Input, InputEvent},
};
use session_core::profiles::ui_preferences::shortcuts::{ActionId, Focus, Invocation};
use session_core::profiles::{
    QuickTarget, SearchEntry, offer_quick, parse_quick, query_contains_password,
};
use std::{cell::Cell, rc::Rc};

#[derive(Clone, Eq, PartialEq)]
struct Origin {
    tab: Option<TabId>,
    pane: Option<(EntityId, u64)>,
    files_context: u64,
    close_epoch: u64,
}

#[derive(Clone, PartialEq, Eq)]
enum Candidate {
    Saved(Box<SearchEntry>),
    Temporary(QuickTarget),
}

#[derive(Clone, PartialEq, Eq)]
struct Displayed {
    query: String,
    rows: Vec<SearchEntry>,
    quick: Option<QuickTarget>,
}

impl Displayed {
    fn new(query: String, rows: Vec<SearchEntry>) -> Self {
        let quick = (!query_contains_password(&query) && offer_quick(&query, rows.len()))
            .then(|| parse_quick(&query).ok())
            .flatten();
        Self { query, rows, quick }
    }
    fn candidate(&self, index: usize) -> Option<(Candidate, Option<usize>)> {
        if self.rows.is_empty() {
            self.quick.clone().map(|q| (Candidate::Temporary(q), None))
        } else {
            self.rows
                .get(index)
                .cloned()
                .map(|r| (Candidate::Saved(Box::new(r)), Some(index)))
        }
    }
    fn verifies(&self, new: &Self, candidate: &Candidate, rank: Option<usize>) -> bool {
        if self.query != new.query || query_contains_password(&self.query) {
            return false;
        }
        match candidate {
            Candidate::Saved(saved) => rank.is_some_and(|i| {
                self.rows.get(i).is_some_and(|r| r.same_source(saved))
                    && new.rows.get(i).is_some_and(|r| r.same_source(saved))
            }),
            Candidate::Temporary(target) => {
                rank.is_none()
                    && self.quick.as_ref() == Some(target)
                    && new.quick.as_ref() == Some(target)
            }
        }
    }
}

pub(super) struct SearchDraft {
    ticket: Rc<()>,
    dialog: DialogId,
    query: Entity<InputState>,
    closed: Rc<Cell<bool>>,
    origin: Origin,
}

struct SearchView {
    owner: WeakEntity<Workspace>,
    ticket: Rc<()>,
    query: Entity<InputState>,
    scope: FocusHandle,
    scroll: ScrollHandle,
    displayed: Option<Displayed>,
    selected: usize,
    pending: Option<Pending>,
    notice: Option<M>,
    _subscription: Subscription,
}

struct Pending {
    key: String,
    snapshot: Displayed,
    choice: Option<(Candidate, Option<usize>)>,
}

impl Workspace {
    fn search_origin(&self, cx: &App) -> Origin {
        Origin {
            tab: self.active_tab,
            pane: self
                .active_pane()
                .map(|p| (p.entity_id(), p.read(cx).quick_search_generation())),
            files_context: self.files_context,
            close_epoch: self.close_epoch,
        }
    }
    fn search_surface_clear(&self, cx: &App) -> bool {
        if self.macro_ui.panel_open() {
            return false;
        }
        self.profiles_visible()
            && self.multi_exec.is_none()
            && self.profiles.selection_idle()
            && self.allows_open_connection()
            && self.shown_editor.is_none()
            && self.pending_editor.is_none()
            && self.close_notice.is_none()
            && !self.choosing_transfer_path
            && !self.profiles.search_composing(cx)
            && self
                .active_pane()
                .is_none_or(|p| p.read(cx).quick_search_allowed())
    }
    pub(super) fn can_open_global_search(&self, window: &mut Window, cx: &mut App) -> bool {
        self.quick_search.is_none()
            && !cx.has_active_drag()
            && window.is_window_active()
            && self.search_surface_clear(cx)
            && !window.has_active_dialog(cx)
    }
    pub(super) fn global_search_shortcut(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_open_global_search(window, cx) {
            return;
        }
        // Narrow actual focus: exact current terminal, the ordinary organizer
        // search input, or unfocused empty workspace. Other widget/editor/
        // menu focus is not treated as a generic workspace shortcut target.
        let focus = if self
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
            return;
        };
        match shortcut_runtime::decide(
            cx,
            event,
            self.profiles.search_composing(cx),
            focus,
            &[ActionId::QuickOpen],
        ) {
            Some(Invocation::Run(ActionId::QuickOpen)) => {
                // The exact same live gates were checked before consuming.
                cx.stop_propagation();
                self.open_global_search(window, cx);
            }
            Some(Invocation::Held(ActionId::QuickOpen)) => cx.stop_propagation(),
            _ => {}
        }
    }

    pub(super) fn open_global_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_open_global_search(window, cx) {
            return;
        }
        self.invalidate_owner_transition(window);
        self.profiles.invalidate_organizer_drag();
        let ticket = Rc::new(());
        let origin = self.search_origin(cx);
        let query =
            cx.new(|cx| InputState::new(window, cx).placeholder(tr(cx, M::QuickSearchPlaceholder)));
        let owner = cx.weak_entity();
        let child = cx.new(|cx| {
            let subscription = cx.subscribe(
                &query,
                |this: &mut SearchView, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.pending = None;
                        this.selected = 0;
                        this.notice = None;
                        cx.notify();
                    }
                },
            );
            SearchView {
                owner,
                ticket: ticket.clone(),
                query: query.clone(),
                scope: cx.focus_handle(),
                scroll: ScrollHandle::new(),
                displayed: None,
                selected: 0,
                pending: None,
                notice: None,
                _subscription: subscription,
            }
        });
        let closed = Rc::new(Cell::new(false));
        let on_closed = closed.clone();
        let initial = Cell::new(true);
        let query_for_dialog = query.clone();
        let dialog = window.open_dialog(cx, move |dialog, window, cx| {
            if initial.replace(false) {
                let focus = query_for_dialog.read(cx).focus_handle(cx);
                focus.focus(window, cx);
            }
            let on_closed = on_closed.clone();
            dialog
                .title(tr(cx, M::QuickOpen))
                .width(px(560.))
                .entrance(DialogEntrance::None)
                .overlay_closable(false)
                .close_button(false)
                .keyboard(false)
                .child(div().h(px(425.)).child(child.clone()))
                .on_close(move |_, _, _| on_closed.set(true))
        });
        self.quick_search = Some(SearchDraft {
            ticket,
            dialog,
            query,
            closed,
            origin,
        });
        cx.notify();
    }
    fn close_global_search(&mut self, window: &mut Window, cx: &mut Context<Self>, restore: bool) {
        if self.quick_search.is_some() {
            self.invalidate_owner_transition(window);
        }
        if let Some(draft) = self.quick_search.take() {
            let query = draft.query.clone();
            window.defer(cx, move |window, cx| {
                query.update(cx, |input, cx| input.set_value("", window, cx))
            });
            if !draft.closed.get() {
                window.close_dialog_by_id(draft.dialog, cx);
            }
            if !restore && !window.has_active_dialog(cx) {
                window.blur(cx);
            }
            cx.notify();
        }
    }
    pub(super) fn poll_global_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(draft) = self.quick_search.as_ref() else {
            return;
        };
        let same = self.search_origin(cx) == draft.origin && self.search_surface_clear(cx);
        if draft.closed.get() || !same || !window.is_window_active() {
            self.close_global_search(window, cx, same && window.is_window_active());
        }
    }
    pub(super) fn close_global_search_on_window_close(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_global_search(window, cx, false);
    }
    fn finish_global_search(
        &mut self,
        ticket: &Rc<()>,
        displayed: &Displayed,
        choice: Option<(Candidate, Option<usize>)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(draft) = self
            .quick_search
            .as_ref()
            .filter(|d| Rc::ptr_eq(&d.ticket, ticket))
        else {
            return false;
        };
        let same = self.search_origin(cx) == draft.origin
            && self.search_surface_clear(cx)
            && window.is_window_active();
        if choice.is_none() {
            self.close_global_search(window, cx, same);
            return true;
        }
        if !same {
            self.close_global_search(window, cx, false);
            return true;
        }
        let Some((candidate, rank)) = choice else {
            return false;
        };
        let query = draft.query.read(cx).value().to_string();
        let live = Displayed::new(query.clone(), self.profiles.connection_search(&query));
        if !displayed.verifies(&live, &candidate, rank) {
            return false;
        }
        if let Candidate::Saved(row) = &candidate
            && self.profiles.verify_search_entry(row).is_err()
        {
            return false;
        }
        self.close_global_search(window, cx, true);
        match candidate {
            Candidate::Saved(row) => self.open_profile(&row.saved, window, cx),
            Candidate::Temporary(target) => self.begin_temporary(Some(target), window, cx),
        }
        true
    }
}

impl SearchView {
    fn owns_keys(&self, window: &Window, cx: &App) -> bool {
        window.is_window_active()
            && self.scope.contains_focused(window, cx)
            && !self.query.read(cx).is_composing()
    }
    fn key_down(&mut self, e: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.owns_keys(window, cx) || e.prefer_character_input {
            return;
        }
        let key = &e.keystroke.key;
        let m = &e.keystroke.modifiers;
        let plain = !m.control && !m.alt && !m.platform && !m.shift;
        if plain && matches!(key.as_str(), "up" | "down") {
            cx.stop_propagation();
            if let Some(d) = &self.displayed {
                self.selected = if key == "up" {
                    self.selected.saturating_sub(1)
                } else {
                    (self.selected + 1).min(d.rows.len().saturating_sub(1))
                };
            }
            self.pending = None;
            self.scroll.scroll_to_item(self.selected);
            cx.notify();
            return;
        }
        let digit = (!m.alt && !m.shift && (m.control ^ m.platform) && key.len() == 1)
            .then(|| key.parse::<usize>().ok())
            .flatten()
            .filter(|n| (1..=9).contains(n));
        let cancel = plain && key == "escape";
        if !(cancel || plain && key == "enter" || digit.is_some()) {
            return;
        }
        cx.stop_propagation();
        if e.is_held || self.pending.is_some() {
            return;
        }
        let Some(d) = self.displayed.clone() else {
            return;
        };
        let choice = if cancel {
            None
        } else if let Some(n) = digit {
            d.rows
                .get(n - 1)
                .cloned()
                .map(|r| (Candidate::Saved(Box::new(r)), Some(n - 1)))
        } else {
            d.candidate(self.selected)
        };
        if !cancel && choice.is_none() {
            return;
        }
        self.pending = Some(Pending {
            key: key.clone(),
            snapshot: d,
            choice,
        });
    }
    fn key_up(&mut self, e: &KeyUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .pending
            .as_ref()
            .is_none_or(|p| p.key != e.keystroke.key)
        {
            return;
        }
        cx.stop_propagation();
        let Some(p) = self.pending.take() else {
            return;
        };
        if !self.owns_keys(window, cx) {
            return;
        }
        self.finish(&p.snapshot, p.choice, window, cx);
    }
    fn finish(
        &mut self,
        displayed: &Displayed,
        choice: Option<(Candidate, Option<usize>)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.owns_keys(window, cx) {
            return;
        }
        let Some(owner) = self.owner.upgrade() else {
            return;
        };
        let ticket = self.ticket.clone();
        if !owner.update(cx, |workspace, cx| {
            workspace.finish_global_search(&ticket, displayed, choice, window, cx)
        }) {
            self.notice = Some(M::QuickSearchStale);
            cx.notify();
        }
    }
}
impl Render for SearchView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let query = self.query.read(cx).value().to_string();
        let rows = self
            .owner
            .upgrade()
            .map(|w| w.read(cx).profiles.connection_search(&query))
            .unwrap_or_default();
        let current = Displayed::new(query.clone(), rows);
        let previous_index = self.selected;
        if self
            .displayed
            .as_ref()
            .is_some_and(|old| old.query != query)
        {
            self.selected = 0;
            self.pending = None;
        } else if let Some(old) = &self.displayed
            && let Some(saved) = old.rows.get(self.selected)
        {
            self.selected = current
                .rows
                .iter()
                .position(|r| r.saved.id == saved.saved.id)
                .unwrap_or(0);
        }
        if previous_index != self.selected
            || self.displayed.as_ref().is_none_or(|d| d.query != query)
        {
            self.scroll.scroll_to_item(self.selected);
        }
        self.displayed = Some(current.clone());
        let snapshot = current.clone();
        div()
            .id("global-quick-search")
            .size_full()
            .flex()
            .flex_col()
            .gap_2()
            .track_focus(&self.scope)
            .capture_key_down(cx.listener(|this, e, window, cx| this.key_down(e, window, cx)))
            .capture_key_up(cx.listener(|this, e, window, cx| this.key_up(e, window, cx)))
            .child(Input::new(&self.query))
            .child(div().text_xs().child(tr(cx, M::QuickSearchKeys)))
            .when(query_contains_password(&query), |r| {
                r.child(div().text_sm().child(tr(cx, M::QuickSearchNoPasswords)))
            })
            .children(self.notice.map(|n| div().text_xs().child(tr(cx, n))))
            .child(
                div()
                    .id("global-quick-results")
                    .track_scroll(&self.scroll)
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(current.rows.iter().enumerate().map(|(i, row)| {
                        let selected = i == self.selected;
                        let saved = row.clone();
                        let shown = snapshot.clone();
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                Button::new(SharedString::from(format!(
                                    "global-pick-{}",
                                    row.saved.id.as_str()
                                )))
                                .small()
                                .ghost()
                                .selected(selected)
                                .label(if i < 9 {
                                    format!("{} · {}", i + 1, row.saved.profile.label)
                                } else {
                                    row.saved.profile.label.clone()
                                })
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.finish(
                                            &shown,
                                            Some((
                                                Candidate::Saved(Box::new(saved.clone())),
                                                Some(i),
                                            )),
                                            window,
                                            cx,
                                        )
                                    },
                                )),
                            )
                            .child(div().text_xs().truncate().child(format!(
                                "{}@{} · {}",
                                row.saved.profile.user,
                                row.saved.profile.address,
                                if row.path.is_empty() {
                                    tr(cx, M::Ungrouped).into()
                                } else {
                                    row.group_label()
                                }
                            )))
                    }))
                    .children(current.quick.clone().map(|target| {
                        let shown = snapshot.clone();
                        let title = target.user.as_ref().map_or_else(
                            || target.address.clone(),
                            |u| format!("{u}@{}", target.address),
                        );
                        Button::new("global-pick-temporary")
                            .small()
                            .ghost()
                            .label(format!("{} · {title}", tr(cx, M::TemporarySsh)))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.finish(
                                    &shown,
                                    Some((Candidate::Temporary(target.clone()), None)),
                                    window,
                                    cx,
                                )
                            }))
                    })),
            )
            .child(
                Button::new("global-search-cancel")
                    .small()
                    .ghost()
                    .label(tr(cx, M::Cancel))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.finish(&snapshot, None, window, cx)
                    })),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{Candidate, Displayed};
    use session_core::{
        Fingerprint,
        profiles::{Profile, ProfileAuth, ProfileStore},
    };
    #[test]
    fn exact_rank_query_and_temporary_candidate_are_not_retargeted() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = ProfileStore::at(tmp.path().join("profiles.json")).unwrap();
        for name in ["fixture a", "fixture b"] {
            store
                .insert(Profile {
                    label: name.into(),
                    address: "host.invalid:22".into(),
                    user: "tester".into(),
                    auth: ProfileAuth::Password,
                    identity: None,
                    host_key: Fingerprint::Sha256([2; 32]).to_string(),
                    proxy: None,
                    jump_profile_id: None,
                    vault_password_ref: None,
                    advanced: None,
                    initial_dir: None,
                })
                .unwrap();
        }
        let shown = Displayed::new("fixture".into(), store.connection_search("fixture"));
        let (candidate, rank) = shown.candidate(0).unwrap();
        let mut swapped = shown.clone();
        swapped.rows.swap(0, 1);
        assert!(shown.verifies(&shown, &candidate, rank));
        assert!(!shown.verifies(&swapped, &candidate, rank));
        assert!(!shown.verifies(&Displayed::new("other".into(), vec![]), &candidate, rank));
        let quick = Displayed::new("tester@host.invalid".into(), vec![]);
        let (target, rank) = quick.candidate(0).unwrap();
        assert!(matches!(target, Candidate::Temporary(_)));
        assert!(quick.verifies(&quick, &target, rank));
        assert!(!quick.verifies(
            &Displayed::new("tester@other.invalid".into(), vec![]),
            &target,
            rank
        ));
        assert!(
            Displayed::new("tester:fake@host.invalid".into(), vec![])
                .candidate(0)
                .is_none()
        );
    }
}
