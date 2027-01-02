//! Process-wide terminal appearance preferences; explicitly saved for the next
//! launch. Existing panes, selecting/IME and PTY geometry are not mutated.
use super::*;
use crate::localization::{self as i18n, UiMessage as M, tr};
use gpui_kit::component::WindowExt;
use session_core::profiles::ui_preferences::Locale;
use session_core::terminal_display::{CursorSetting, DisplaySettings, DisplayStore, SchemeSetting};
use std::rc::Rc;

#[derive(Default)]
pub(super) struct DisplayUi {
    panel: Option<Panel>,
}
struct Panel {
    ticket: Rc<()>,
    scope: FocusHandle,
    store: Option<DisplayStore>,
    readable: bool,
    draft: DisplaySettings,
    notice: Option<&'static str>,
}
impl Panel {
    fn dirty(&self) -> bool {
        self.store
            .as_ref()
            .is_some_and(|s| s.settings() != self.draft)
    }
}
impl DisplayUi {
    pub(super) fn panel_open(&self) -> bool {
        self.panel.is_some()
    }
}
fn cursor_label(cursor: CursorSetting, locale: Locale) -> &'static str {
    match cursor {
        CursorSetting::Block => M::DisplayBlock.text(locale),
        CursorSetting::Bar => M::DisplayBar.text(locale),
        CursorSetting::Underline => M::DisplayUnderline.text(locale),
    }
}
fn scheme_label(scheme: SchemeSetting, locale: Locale) -> &'static str {
    match scheme {
        SchemeSetting::Native => M::DisplayNative.text(locale),
        SchemeSetting::NexaTerm => M::DisplayTauri.text(locale),
    }
}
fn blink_label(blink: bool, locale: Locale) -> &'static str {
    (if blink {
        M::DisplayBlinkOn
    } else {
        M::DisplayBlinkOff
    })
    .text(locale)
}
fn summary(s: DisplaySettings, locale: Locale) -> String {
    let metrics = s.runtime().expect("valid settings").nominal_metrics();
    format!(
        "{}px · {}×{} {} · {} · {} · {}",
        s.font_size,
        metrics.width,
        metrics.height,
        M::DisplayNominalGrid.text(locale),
        cursor_label(s.cursor, locale),
        blink_label(s.cursor_blink, locale),
        scheme_label(s.scheme, locale)
    )
}
fn active_settings() -> DisplaySettings {
    use terminal_runtime::display::{CursorMode, Scheme};
    let d = terminal_runtime::display::process_display();
    DisplaySettings {
        font_size: d.font_size(),
        cursor_blink: d.cursor_blink,
        cursor: match d.cursor {
            CursorMode::Block => CursorSetting::Block,
            CursorMode::Bar => CursorSetting::Bar,
            CursorMode::Underline => CursorSetting::Underline,
        },
        scheme: match d.scheme {
            Scheme::Native => SchemeSetting::Native,
            Scheme::NexaTerm => SchemeSetting::NexaTerm,
        },
    }
}
fn running_summary(locale: Locale) -> String {
    let d = terminal_runtime::display::process_display();
    let geometry = d.geometry();
    let settings = active_settings();
    let font = crate::terminal_font_geometry::measured_family()
        .filter(|_| d.measured_geometry().is_some());
    let status = font.map_or_else(
        || M::DisplayUnverifiedFont.text(locale).to_owned(),
        |family| format!("{} · {family}", M::DisplayMeasuredGrid.text(locale)),
    );
    format!(
        "{}px · {:.3}×{:.3} · {} · {} · {} · {}",
        settings.font_size,
        geometry.width(),
        geometry.height(),
        status,
        cursor_label(settings.cursor, locale),
        blink_label(settings.cursor_blink, locale),
        scheme_label(settings.scheme, locale)
    )
}
impl Workspace {
    fn display_surface_clear(&self, cx: &App) -> bool {
        if self.macro_ui.panel_open() {
            return false;
        }
        !(self.launcher_panel_open()
            || self.ai_ui.panel_open()
            || self.vault_ui.panel_open()
            || self.show_files
            || self.closing.is_some()
            || self.close_notice.is_some()
            || self.monitor_panel.is_some()
            || self.snapshot_panel.is_some()
            || self.command_panel.is_some()
            || self.network_diagnostic.panel_open()
            || self.docker_inventory.panel_open()
            || self.scheduled_inventory.panel_open()
            || self.forwarding.panel_open()
            || self.quick_search.is_some()
            || self.multi_exec.is_some()
            || self.group_connect.preview_open()
            || self.group_connect.has_active_attempt()
            || self.serial.is_some()
            || self.wsl_selecting()
            || self.grow.is_some()
            || self.moving.is_some()
            || self.shown_editor.is_some()
            || self.pending_editor.is_some()
            || self.choosing_transfer_path
            || !self.profiles.selection_idle()
            || self.profiles.search_composing(cx)
            || self
                .active_pane()
                .is_some_and(|p| !p.read(cx).quick_search_allowed()))
    }
    pub(super) fn can_open_display_settings(&self, window: &mut Window, cx: &mut App) -> bool {
        !self.display_settings.panel_open()
            && self.display_surface_clear(cx)
            && window.is_window_active()
            && !window.has_active_dialog(cx)
            && !cx.has_active_drag()
    }
    pub(super) fn open_display_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_open_display_settings(window, cx) {
            return;
        }
        self.invalidate_owner_transition(window);
        self.profiles.invalidate_organizer_drag();
        self.cancel_pending_jump_reviews(cx);
        let store = DisplayStore::open().ok();
        let readable = store.is_some();
        let draft = store
            .as_ref()
            .map_or_else(active_settings, DisplayStore::settings);
        let ticket = Rc::new(());
        let scope = cx.focus_handle();
        self.display_settings.panel = Some(Panel {
            ticket: ticket.clone(),
            scope: scope.clone(),
            store,
            readable,
            draft,
            notice: (!readable).then_some(tr(cx, M::DisplayUnreadable)),
        });
        let weak = cx.weak_entity();
        window.defer(cx, move |window, cx| {
            if window.is_window_active()
                && weak.upgrade().is_some_and(|w| {
                    w.read(cx)
                        .display_settings
                        .panel
                        .as_ref()
                        .is_some_and(|p| Rc::ptr_eq(&p.ticket, &ticket))
                })
            {
                scope.focus(window, cx);
            }
        });
        cx.notify();
    }
    fn display_live(&self, ticket: &Rc<()>, window: &mut Window, cx: &mut App) -> bool {
        self.display_settings.panel.as_ref().is_some_and(|p| {
            Rc::ptr_eq(&p.ticket, ticket)
                && window.is_window_active()
                && !window.has_active_dialog(cx)
                && !cx.has_active_drag()
                && p.scope.contains_focused(window, cx)
                && self.display_surface_clear(cx)
        })
    }
    fn save_display(&mut self, ticket: &Rc<()>, window: &mut Window, cx: &mut Context<Self>) {
        if !self.display_live(ticket, window, cx) {
            return;
        }
        let p = self.display_settings.panel.as_mut().unwrap();
        if !p.readable {
            return;
        }
        let Some(store) = &mut p.store else {
            return;
        };
        p.notice = Some(match store.save(p.draft) {
            Ok(()) => tr(cx, M::DisplaySavedNextLaunch),
            Err(_) => tr(cx, M::DisplaySaveUnconfirmed),
        });
        cx.notify();
    }
    fn reload_display(&mut self, ticket: &Rc<()>, window: &mut Window, cx: &mut Context<Self>) {
        if !self.display_live(ticket, window, cx) {
            return;
        }
        let p = self.display_settings.panel.as_mut().unwrap();
        let had_store = p.store.is_some();
        let result = match &mut p.store {
            Some(s) => s.reload(),
            None => DisplayStore::open().map(|s| p.store = Some(s)),
        };
        p.readable = result.is_ok();
        if p.readable && !had_store {
            p.draft = p.store.as_ref().unwrap().settings();
        }
        p.notice = Some(if p.readable {
            tr(cx, M::DisplayReloadedDraft)
        } else {
            tr(cx, M::DisplayReloadFailed)
        });
        cx.notify();
    }
    fn close_display(&mut self, ticket: &Rc<()>, window: &Window, cx: &mut Context<Self>) {
        if self
            .display_settings
            .panel
            .as_ref()
            .is_some_and(|p| Rc::ptr_eq(&p.ticket, ticket))
        {
            self.invalidate_owner_transition(window);
            self.display_settings.panel = None;
            cx.notify();
        }
    }
    pub(super) fn guard_display_settings_close(&mut self, cx: &mut Context<Self>) -> bool {
        if let Some(p) = self.display_settings.panel.as_mut()
            && p.dirty()
        {
            p.notice = Some(tr(cx, M::DisplayDirtyClose));
            cx.notify();
            false
        } else {
            true
        }
    }
    pub(super) fn render_display_settings(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let p = self.display_settings.panel.as_ref()?;
        let save = p.ticket.clone();
        let reload = p.ticket.clone();
        let cancel = p.ticket.clone();
        let reset = p.ticket.clone();
        Some(
            div()
                .id("terminal-display-settings")
                .flex_1()
                .min_h(px(0.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap_2()
                .p_2()
                .track_focus(&p.scope)
                .child(div().text_sm().child(tr(cx, M::DisplayTitle)))
                .child(div().text_xs().child(format!(
                    "{}: {}",
                    tr(cx, M::Running),
                    running_summary(i18n::active(cx).effective)
                )))
                .child(div().text_xs().child(p.store.as_ref().map_or_else(
                    || tr(cx, M::DisplayDiskReadFailed).into(),
                    |s| {
                        format!(
                            "{}: {}",
                            tr(cx, M::DisplaySaved),
                            summary(s.settings(), i18n::active(cx).effective)
                        )
                    },
                )))
                .child(div().text_xs().child(tr(cx, M::DisplayPolicy)))
                .child(div().text_xs().child(tr(cx, M::DisplayFontSize)))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_1()
                        .children((12u8..=16).map(|size| {
                            let ticket = p.ticket.clone();
                            Button::new(("display-font-size", size as usize))
                                .small()
                                .selected(p.draft.font_size == size)
                                .label(size.to_string())
                                .disabled(!p.readable)
                                .on_click(cx.listener(move |this, _, w, cx| {
                                    if this.display_live(&ticket, w, cx)
                                        && let Some(p) = this.display_settings.panel.as_mut()
                                        && p.readable
                                    {
                                        p.draft.font_size = size;
                                        p.notice = None;
                                        cx.notify();
                                    }
                                }))
                        })),
                )
                .child(div().text_xs().child(tr(cx, M::DisplayCursorPolicy)))
                .child(
                    div().flex().flex_wrap().gap_1().children(
                        [
                            CursorSetting::Block,
                            CursorSetting::Bar,
                            CursorSetting::Underline,
                        ]
                        .into_iter()
                        .enumerate()
                        .map(|(i, cursor)| {
                            let ticket = p.ticket.clone();
                            Button::new(("display-cursor", i))
                                .small()
                                .selected(p.draft.cursor == cursor)
                                .label(cursor_label(cursor, i18n::active(cx).effective))
                                .disabled(!p.readable)
                                .on_click(cx.listener(move |this, _, w, cx| {
                                    if this.display_live(&ticket, w, cx)
                                        && let Some(p) = this.display_settings.panel.as_mut()
                                        && p.readable
                                    {
                                        p.draft.cursor = cursor;
                                        p.notice = None;
                                        cx.notify();
                                    }
                                }))
                        }),
                    ),
                )
                .child(div().text_xs().child(tr(cx, M::DisplayBlink)))
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .children([false, true].into_iter().enumerate().map(|(i, enabled)| {
                            let ticket = p.ticket.clone();
                            Button::new(("global-display-blink", i))
                                .small()
                                .selected(p.draft.cursor_blink == enabled)
                                .label(blink_label(enabled, i18n::active(cx).effective))
                                .disabled(!p.readable)
                                .on_click(cx.listener(move |this, _, w, cx| {
                                    if this.display_live(&ticket, w, cx)
                                        && let Some(p) = this.display_settings.panel.as_mut()
                                        && p.readable
                                    {
                                        p.draft.cursor_blink = enabled;
                                        p.notice = None;
                                        cx.notify();
                                    }
                                }))
                        })),
                )
                .child(div().text_xs().child(tr(cx, M::DisplayScheme)))
                .child(
                    div().flex().flex_col().gap_1().children(
                        [SchemeSetting::Native, SchemeSetting::NexaTerm]
                            .into_iter()
                            .enumerate()
                            .map(|(i, scheme)| {
                                let ticket = p.ticket.clone();
                                Button::new(("display-scheme", i))
                                    .small()
                                    .selected(p.draft.scheme == scheme)
                                    .label(scheme_label(scheme, i18n::active(cx).effective))
                                    .disabled(!p.readable)
                                    .on_click(cx.listener(move |this, _, w, cx| {
                                        if this.display_live(&ticket, w, cx)
                                            && let Some(p) = this.display_settings.panel.as_mut()
                                            && p.readable
                                        {
                                            p.draft.scheme = scheme;
                                            p.notice = None;
                                            cx.notify();
                                        }
                                    }))
                            }),
                    ),
                )
                .child(div().text_xs().child(format!(
                    "{}: {}{}",
                    tr(cx, M::DisplayPending),
                    summary(p.draft, i18n::active(cx).effective),
                    if p.dirty() {
                        tr(cx, M::DisplayDirtySuffix)
                    } else {
                        ""
                    }
                )))
                .children(p.notice.map(|notice| div().text_xs().child(notice)))
                .child(
                    Button::new("display-save")
                        .small()
                        .primary()
                        .label(tr(cx, M::DisplaySave))
                        .disabled(!p.readable)
                        .on_click(
                            cx.listener(move |this, _, w, cx| this.save_display(&save, w, cx)),
                        ),
                )
                .child(
                    Button::new("display-reset")
                        .small()
                        .label(tr(cx, M::DisplayReset))
                        .disabled(!p.readable)
                        .on_click(cx.listener(move |this, _, w, cx| {
                            if this.display_live(&reset, w, cx)
                                && let Some(p) = this.display_settings.panel.as_mut()
                                && p.readable
                            {
                                p.draft = DisplaySettings::default();
                                p.notice = Some(tr(cx, M::DisplayResetNotice));
                                cx.notify();
                            }
                        })),
                )
                .child(
                    Button::new("display-reload")
                        .small()
                        .ghost()
                        .label(tr(cx, M::DisplayReload))
                        .on_click(
                            cx.listener(move |this, _, w, cx| this.reload_display(&reload, w, cx)),
                        ),
                )
                .child(
                    Button::new("display-cancel")
                        .small()
                        .ghost()
                        .label(tr(cx, M::DisplayDiscardClose))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.close_display(&cancel, window, cx)
                        })),
                )
                .into_any_element(),
        )
    }
}
