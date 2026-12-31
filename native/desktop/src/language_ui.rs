//! Independent, exact-window language settings dialog. Workspace owns modal
//! exclusion and lifetime; this dialog never calls a terminal worker.
use crate::localization::{self as i18n, LoadStatus, UiMessage as M, tr};
use gpui_kit::component::{
    Disableable, Selectable, Sizable, WindowExt,
    button::{Button, ButtonVariants},
    dialog::{DialogEntrance, DialogId},
};
use gpui_kit::*;
use session_core::profiles::ui_preferences::{LocalePreference, UiPreferencesStore};
use std::{cell::Cell, rc::Rc};

struct Draft {
    store: Option<UiPreferencesStore>,
    preference: LocalePreference,
    notice: Option<M>,
}
impl Draft {
    fn new(store: Option<UiPreferencesStore>, active: LocalePreference) -> Self {
        let preference = store.as_ref().map_or(active, |s| s.settings().locale);
        let notice = store.is_none().then_some(M::ReadFailed);
        Self {
            store,
            preference,
            notice,
        }
    }
    fn replace_store(&mut self, store: Option<UiPreferencesStore>, active: LocalePreference) {
        *self = Self::new(store, active);
        if self.store.is_some() {
            self.notice = Some(M::Reloaded);
        }
    }
    fn save(&mut self) -> Option<&UiPreferencesStore> {
        let store = self.store.as_mut()?;
        let mut settings = store.settings();
        settings.locale = self.preference;
        if store.save(settings).is_err() {
            self.store = None;
            self.notice = Some(M::SaveUnknown);
            return None;
        }
        self.notice = Some(M::Applied);
        self.store.as_ref()
    }
}

pub(crate) struct LanguageDialog {
    owner: WindowId,
    id: DialogId,
    retired: Rc<Cell<bool>>,
    externally_closed: Rc<Cell<bool>>,
}
impl LanguageDialog {
    /// Caller must first establish workspace exclusivity and retire stale
    /// unadmitted pane/file actions. Caller retains this handle until close.
    pub(crate) fn open(window: &mut Window, cx: &mut App) -> Option<Self> {
        if !window.is_window_active() || window.has_active_dialog(cx) || cx.has_active_drag() {
            return None;
        }
        let owner = window.window_handle().window_id();
        let retired = Rc::new(Cell::new(false));
        let externally_closed = Rc::new(Cell::new(false));
        let runtime = i18n::active(cx);
        let draft = Draft::new(UiPreferencesStore::open().ok(), runtime.preference);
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
                .title(tr(cx, M::Language))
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
    /// Call only from the owner window, after revoking workspace scope.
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
        let runtime = i18n::active(cx);
        let readable = self.draft.store.is_some();
        let disk = self.draft.store.as_ref().map_or_else(
            || tr(cx, M::ReadFailed),
            |s| {
                if s.revision().is_some() {
                    i18n::preference_label(cx, s.settings().locale)
                } else {
                    tr(cx, M::Default)
                }
            },
        );
        div()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .track_focus(&self.scope)
            .child(div().text_sm().child(tr(cx, M::ChooseLanguage)))
            .child(div().text_xs().child(format!(
                "{}: {}",
                tr(cx, M::Running),
                i18n::preference_label(cx, runtime.preference)
            )))
            .child(div().text_xs().child(format!(
                "{}: {}",
                tr(cx, M::Effective),
                i18n::locale_label(cx, runtime.effective)
            )))
            .children(
                (runtime.status == LoadStatus::Unavailable)
                    .then(|| div().text_xs().child(tr(cx, M::Unavailable))),
            )
            .child(
                div()
                    .text_xs()
                    .child(format!("{}: {}", tr(cx, M::Disk), disk)),
            )
            .child(div().text_xs().child(tr(cx, M::Partial)))
            .child(div().text_xs().child(tr(cx, M::SystemTiming)))
            .child(div().text_xs().child(tr(cx, M::Draft)))
            .child(
                div().flex().flex_wrap().gap_1().children(
                    [
                        LocalePreference::System,
                        LocalePreference::English,
                        LocalePreference::SimplifiedChinese,
                    ]
                    .into_iter()
                    .enumerate()
                    .map(|(i, preference)| {
                        Button::new(("language-choice", i))
                            .small()
                            .selected(self.draft.preference == preference)
                            .disabled(!readable)
                            .label(i18n::preference_label(cx, preference))
                            .on_click(cx.listener(move |this, _, w, cx| {
                                if this.live(w, cx) && this.draft.store.is_some() {
                                    this.draft.preference = preference;
                                    this.draft.notice = None;
                                    cx.notify();
                                }
                            }))
                    }),
                ),
            )
            .children(
                self.draft
                    .notice
                    .map(|message| div().text_xs().child(tr(cx, message))),
            )
            .child(
                Button::new("language-apply")
                    .small()
                    .primary()
                    .label(tr(cx, M::Apply))
                    .disabled(!readable)
                    .on_click(cx.listener(|this, _, w, cx| {
                        if this.live(w, cx) {
                            if let Some(store) = this.draft.save() {
                                i18n::apply_saved(store, w, cx);
                            }
                            cx.notify();
                        }
                    })),
            )
            .child(
                Button::new("language-reload")
                    .small()
                    .label(tr(cx, M::Reload))
                    .on_click(cx.listener(|this, _, w, cx| {
                        if this.live(w, cx) {
                            this.draft.replace_store(
                                UiPreferencesStore::open().ok(),
                                i18n::active(cx).preference,
                            );
                            cx.notify();
                        }
                    })),
            )
            .child(
                Button::new("language-close")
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
    fn draft_cancel_and_stale_cas_preserve_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir
            .path()
            .canonicalize()
            .unwrap()
            .join("ui-preferences.json");
        let open = || UiPreferencesStore::at(path.clone()).unwrap();
        let mut draft = Draft::new(Some(open()), LocalePreference::System);
        draft.preference = LocalePreference::English;
        drop(draft);
        assert!(open().revision().is_none());
        let mut draft = Draft::new(Some(open()), LocalePreference::System);
        draft.preference = LocalePreference::English;
        let mut external = open();
        let mut settings = external.settings();
        settings.locale = LocalePreference::SimplifiedChinese;
        use session_core::profiles::ui_preferences::shortcuts::{ActionId, Chord};
        settings
            .shortcuts
            .edit(
                ActionId::QuickOpen,
                Some(Chord::parse("Ctrl+Shift+Q").unwrap()),
                &[ActionId::QuickOpen],
            )
            .unwrap();
        external.save(settings.clone()).unwrap();
        assert!(draft.save().is_none());
        assert!(draft.store.is_none());
        assert_eq!(draft.notice, Some(M::SaveUnknown));
        assert_eq!(open().settings(), settings);
        draft.replace_store(Some(open()), LocalePreference::System);
        assert_eq!(draft.preference, LocalePreference::SimplifiedChinese);
        draft.preference = LocalePreference::English;
        assert!(draft.save().is_some());
        assert_eq!(open().settings().locale, LocalePreference::English);
        assert_eq!(open().settings().shortcuts, settings.shortcuts);
    }
}
