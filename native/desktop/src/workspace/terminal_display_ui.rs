//! Process-wide terminal appearance preferences; explicitly saved for the next
//! launch. Existing panes, selecting/IME and PTY geometry are not mutated.
use super::*;
use gpui_kit::component::WindowExt;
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
fn cursor_label(cursor: CursorSetting) -> &'static str {
    match cursor {
        CursorSetting::Block => "方块",
        CursorSetting::Bar => "竖线",
        CursorSetting::Underline => "下划线",
    }
}
fn scheme_label(scheme: SchemeSetting) -> &'static str {
    match scheme {
        SchemeSetting::Native => "原生预览默认",
        SchemeSetting::NexaTerm => "NexaTerm Default（Tauri）",
    }
}
fn summary(s: DisplaySettings) -> String {
    let metrics = s.runtime().expect("valid settings").metrics();
    format!(
        "{}px · {}×{} 网格 · {} · {}",
        s.font_size,
        metrics.width,
        metrics.height,
        cursor_label(s.cursor),
        scheme_label(s.scheme)
    )
}
fn active_settings() -> DisplaySettings {
    use terminal_runtime::display::{CursorMode, Scheme};
    let d = terminal_runtime::display::process_display();
    DisplaySettings {
        font_size: d.font_size(),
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
            notice: (!readable)
                .then_some("本地显示设置无法读取或损坏，保留原文件。请修复后重新读取。"),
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
            Ok(()) => "已保存。新的设置将在下次启动生效；当前终端不变。",
            Err(_) => "无法确认保存（设置可能已经变化）；草稿保留，请重新读取并核对。",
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
            "已重新读取。已有草稿保留；保存前请核对当前磁盘设置。"
        } else {
            "读取失败，保留原文件和草稿；无法保存。"
        });
        cx.notify();
    }
    fn close_display(&mut self, ticket: &Rc<()>, cx: &mut Context<Self>) {
        if self
            .display_settings
            .panel
            .as_ref()
            .is_some_and(|p| Rc::ptr_eq(&p.ticket, ticket))
        {
            self.display_settings.panel = None;
            cx.notify();
        }
    }
    pub(super) fn guard_display_settings_close(&mut self, cx: &mut Context<Self>) -> bool {
        if let Some(p) = self.display_settings.panel.as_mut()
            && p.dirty()
        {
            p.notice = Some("存在未保存的显示设置。请保存或明确取消后关闭窗口。");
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
        Some(div().id("terminal-display-settings").flex_1().min_h(px(0.)).overflow_y_scroll().flex().flex_col().gap_2().p_2().track_focus(&p.scope)
            .child(div().text_sm().child("终端显示 · 下次启动生效"))
            .child(div().text_xs().child(format!("当前运行：{}",summary(active_settings()))))
            .child(div().text_xs().child(p.store.as_ref().map_or_else(||"磁盘设置：读取失败".into(),|s|format!("已保存：{}",summary(s.settings())))))
            .child(div().text_xs().child("本页仅修改下次启动的全局终端显示。不会断开、重排或清除当前连接。字体族保持现有 Consolas/系统 fallback。"))
            .child(div().text_xs().child("字号（px）"))
            .child(div().flex().flex_wrap().gap_1().children((12u8..=16).map(|size|{
                let ticket=p.ticket.clone();
                Button::new(("display-font-size",size as usize)).small().selected(p.draft.font_size==size).label(size.to_string()).disabled(!p.readable)
                    .on_click(cx.listener(move|this,_,w,cx|{
                        if this.display_live(&ticket,w,cx)&&let Some(p)=this.display_settings.panel.as_mut()&&p.readable{
                            p.draft.font_size=size;p.notice=None;cx.notify();
                        }
                    }))
            })))
            .child(div().text_xs().child("默认光标形状（静态；远端控制仍可改变形状或隐藏）"))
            .child(div().flex().flex_wrap().gap_1().children([CursorSetting::Block,CursorSetting::Bar,CursorSetting::Underline].into_iter().enumerate().map(|(i,cursor)|{
                let ticket=p.ticket.clone();
                Button::new(("display-cursor",i)).small().selected(p.draft.cursor==cursor).label(cursor_label(cursor)).disabled(!p.readable)
                    .on_click(cx.listener(move|this,_,w,cx|{
                        if this.display_live(&ticket,w,cx)&&let Some(p)=this.display_settings.panel.as_mut()&&p.readable{
                            p.draft.cursor=cursor;p.notice=None;cx.notify();
                        }
                    }))
            })))
            .child(div().text_xs().child("终端配色"))
            .child(div().flex().flex_col().gap_1().children([SchemeSetting::Native,SchemeSetting::NexaTerm].into_iter().enumerate().map(|(i,scheme)|{
                let ticket=p.ticket.clone();
                Button::new(("display-scheme",i)).small().selected(p.draft.scheme==scheme).label(scheme_label(scheme)).disabled(!p.readable)
                    .on_click(cx.listener(move|this,_,w,cx|{
                        if this.display_live(&ticket,w,cx)&&let Some(p)=this.display_settings.panel.as_mut()&&p.readable{
                            p.draft.scheme=scheme;p.notice=None;cx.notify();
                        }
                    }))
            })))
            .child(div().text_xs().child(format!("待保存：{}{}",summary(p.draft),if p.dirty(){" · 有未保存修改"}else{""})))
            .children(p.notice.map(|notice|div().text_xs().child(notice)))
            .child(Button::new("display-save").small().primary().label("保存（下次启动生效）").disabled(!p.readable)
                .on_click(cx.listener(move|this,_,w,cx|this.save_display(&save,w,cx))))
            .child(Button::new("display-reset").small().label("恢复原生默认（尚未保存）").disabled(!p.readable)
                .on_click(cx.listener(move|this,_,w,cx|{
                    if this.display_live(&reset,w,cx)&&let Some(p)=this.display_settings.panel.as_mut()&&p.readable{
                        p.draft=DisplaySettings::default();p.notice=Some("已恢复默认草稿；保存后下次启动生效。");cx.notify();
                    }
                })))
            .child(Button::new("display-reload").small().ghost().label("重新读取（保留已有草稿）")
                .on_click(cx.listener(move|this,_,w,cx|this.reload_display(&reload,w,cx))))
            .child(Button::new("display-cancel").small().ghost().label("关闭（放弃未保存修改）")
                .on_click(cx.listener(move|this,_,_,cx|this.close_display(&cancel,cx))))
            .into_any_element())
    }
}
