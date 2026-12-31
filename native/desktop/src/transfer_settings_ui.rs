//! File transfer dispatch preferences. Reuses the exact-CAS UI preference
//! store and existing independently scoped Preferences modal pattern.
use crate::localization::{UiMessage as M, tr};
use gpui_kit::component::{
    Disableable, Selectable, Sizable, WindowExt,
    button::{Button, ButtonVariants},
    dialog::{DialogEntrance, DialogId},
};
use gpui_kit::*;
use session_core::profiles::ui_preferences::{TransferConcurrency, UiPreferencesStore};
use std::{cell::Cell, rc::Rc};

struct Runtime(TransferConcurrency);
impl Global for Runtime {}
pub(crate) fn active(cx: &App) -> TransferConcurrency {
    cx.try_global::<Runtime>()
        .map_or_else(TransferConcurrency::default, |r| r.0)
}
pub(crate) fn publish(store: Option<&UiPreferencesStore>, cx: &mut App) {
    let limit = store.map_or_else(TransferConcurrency::default, |store| {
        store.settings().transfer_concurrency
    });
    cx.set_global(Runtime(limit));
    cx.refresh_windows();
}

struct Draft {
    store: Option<UiPreferencesStore>,
    limit: TransferConcurrency,
    notice: Option<M>,
}
impl Draft {
    fn new(store: Option<UiPreferencesStore>, running: TransferConcurrency) -> Self {
        let limit = store
            .as_ref()
            .map_or(running, |s| s.settings().transfer_concurrency);
        let notice = store.is_none().then_some(M::ReadFailed);
        Self {
            store,
            limit,
            notice,
        }
    }
    fn reload(&mut self, store: Option<UiPreferencesStore>, running: TransferConcurrency) {
        *self = Self::new(store, running);
        if self.store.is_some() {
            self.notice = Some(M::Reloaded);
        }
    }
    fn save(&mut self) -> Option<&UiPreferencesStore> {
        let store = self.store.as_mut()?;
        let mut settings = store.settings();
        settings.transfer_concurrency = self.limit;
        if store.save(settings).is_err() {
            self.store = None;
            self.notice = Some(M::TransferSettingsUnknown);
            return None;
        }
        self.notice = Some(M::TransferSettingsApplied);
        self.store.as_ref()
    }
}

pub(crate) struct TransferSettingsDialog {
    owner: WindowId,
    id: DialogId,
    retired: Rc<Cell<bool>>,
    externally_closed: Rc<Cell<bool>>,
}
impl TransferSettingsDialog {
    pub(crate) fn open(window: &mut Window, cx: &mut App) -> Option<Self> {
        if !window.is_window_active() || window.has_active_dialog(cx) || cx.has_active_drag() {
            return None;
        }
        let owner = window.window_handle().window_id();
        let retired = Rc::new(Cell::new(false));
        let externally_closed = Rc::new(Cell::new(false));
        let draft = Draft::new(UiPreferencesStore::open().ok(), active(cx));
        let child = cx.new(|cx| {
            let scope = cx.focus_handle();
            let focus = cx.on_focus_out(&scope, window, |this: &mut Panel, _, _, cx| {
                this.retired.set(true);
                cx.notify();
            });
            let activation =
                cx.observe_window_activation(window, |this: &mut Panel, window, cx| {
                    if !window.is_window_active() {
                        this.retired.set(true);
                        cx.notify();
                    }
                });
            Panel {
                owner,
                scope,
                retired: retired.clone(),
                draft,
                _lifecycle: [focus, activation],
            }
        });
        let initial = Cell::new(true);
        let closed = externally_closed.clone();
        let on_retired = retired.clone();
        let id = window.open_dialog(cx, move |dialog, window, cx| {
            if initial.replace(false) {
                let scope = child.read(cx).scope.clone();
                scope.focus(window, cx);
            }
            let closed = closed.clone();
            let on_retired = on_retired.clone();
            dialog
                .title(tr(cx, M::TransferSettings))
                .width(px(570.))
                .entrance(DialogEntrance::None)
                .overlay_closable(false)
                .close_button(false)
                .keyboard(false)
                .child(child.clone())
                .on_close(move |_, _, _| {
                    closed.set(true);
                    on_retired.set(true);
                })
        });
        Some(Self {
            owner,
            id,
            retired,
            externally_closed,
        })
    }
    pub(crate) fn should_close(&self, window: &Window) -> bool {
        self.retired.get()
            || self.externally_closed.get()
            || !window.is_window_active()
            || window.window_handle().window_id() != self.owner
    }
    pub(crate) fn close(self, window: &mut Window, cx: &mut App) {
        self.retired.set(true);
        if window.window_handle().window_id() == self.owner && !self.externally_closed.get() {
            window.close_dialog_by_id(self.id, cx);
        }
    }
}
struct Panel {
    owner: WindowId,
    scope: FocusHandle,
    retired: Rc<Cell<bool>>,
    draft: Draft,
    _lifecycle: [Subscription; 2],
}
impl Panel {
    fn live(&self, window: &mut Window, cx: &mut App) -> bool {
        !self.retired.get()
            && window.window_handle().window_id() == self.owner
            && window.is_window_active()
            && window.has_active_dialog(cx)
            && !cx.has_active_drag()
            && self.scope.contains_focused(window, cx)
    }
}
impl Render for Panel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let readable = self.draft.store.is_some();
        let disk = self.draft.store.as_ref().map_or_else(
            || tr(cx, M::ReadFailed).to_owned(),
            |s| s.settings().transfer_concurrency.get().to_string(),
        );
        div()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .track_focus(&self.scope)
            .child(div().text_sm().child(tr(cx, M::TransferSettingsPolicy)))
            .child(div().text_xs().child(format!(
                "{}: {}",
                tr(cx, M::TransferSettingsRunning),
                active(cx).get()
            )))
            .child(
                div()
                    .text_xs()
                    .child(format!("{}: {}", tr(cx, M::TransferSettingsDisk), disk)),
            )
            .child(div().text_xs().child(tr(cx, M::TransferSettingsDraft)))
            .child(div().flex().flex_wrap().gap_1().children(
                (TransferConcurrency::MIN..=TransferConcurrency::MAX).map(|value| {
                    let limit = TransferConcurrency::try_from(value).expect("bounded choices");
                    Button::new(("transfer-limit", usize::from(value)))
                        .small()
                        .selected(self.draft.limit == limit)
                        .disabled(!readable)
                        .label(value.to_string())
                        .on_click(cx.listener(move |this, _, w, cx| {
                            if this.live(w, cx) && this.draft.store.is_some() {
                                this.draft.limit = limit;
                                this.draft.notice = None;
                                cx.notify();
                            }
                        }))
                }),
            ))
            .children(
                self.draft
                    .notice
                    .map(|message| div().text_xs().child(tr(cx, message))),
            )
            .child(
                Button::new("transfer-limit-apply")
                    .small()
                    .primary()
                    .label(tr(cx, M::Apply))
                    .disabled(!readable)
                    .on_click(cx.listener(|this, _, w, cx| {
                        if this.live(w, cx) {
                            if let Some(store) = this.draft.save() {
                                publish(Some(store), cx);
                            }
                            cx.notify();
                        }
                    })),
            )
            .child(
                Button::new("transfer-limit-reload")
                    .small()
                    .label(tr(cx, M::Reload))
                    .on_click(cx.listener(|this, _, w, cx| {
                        if this.live(w, cx) {
                            this.draft
                                .reload(UiPreferencesStore::open().ok(), active(cx));
                            cx.notify();
                        }
                    })),
            )
            .child(
                Button::new("transfer-limit-close")
                    .small()
                    .ghost()
                    .label(tr(cx, M::Close))
                    .on_click(cx.listener(|this, _, w, cx| {
                        if this.live(w, cx) {
                            this.retired.set(true);
                            cx.notify();
                        }
                    })),
            )
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[::core::prelude::v1::test]
    fn draft_never_changes_disk_on_cancel_or_stale_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir
            .path()
            .canonicalize()
            .unwrap()
            .join("ui-preferences.json");
        let open = || UiPreferencesStore::at(path.clone()).unwrap();
        let mut draft = Draft::new(Some(open()), TransferConcurrency::default());
        draft.limit = TransferConcurrency::try_from(9).unwrap();
        drop(draft);
        assert!(open().revision().is_none());
        let mut draft = Draft::new(Some(open()), TransferConcurrency::default());
        draft.limit = TransferConcurrency::try_from(9).unwrap();
        let mut external = open();
        let mut settings = external.settings();
        settings.locale = session_core::profiles::ui_preferences::LocalePreference::English;
        external.save(settings).unwrap();
        let exact = std::fs::read(&path).unwrap();
        assert!(draft.save().is_none());
        assert_eq!(draft.notice, Some(M::TransferSettingsUnknown));
        assert_eq!(std::fs::read(&path).unwrap(), exact);
        draft.reload(Some(open()), TransferConcurrency::default());
        draft.limit = TransferConcurrency::try_from(9).unwrap();
        let saved = draft.save().unwrap().settings();
        assert_eq!(saved.transfer_concurrency.get(), 9);
        assert_eq!(
            saved.locale,
            session_core::profiles::ui_preferences::LocalePreference::English
        );
    }
}
