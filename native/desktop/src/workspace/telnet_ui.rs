//! Manual Telnet setup. Review creates only an inert pane; that pane's own
//! exact current measured-layout confirmation is the sole TCP admission.
use super::*;
use gpui_kit::component::{
    WindowExt,
    input::{Input, InputEvent},
};
use session_core::profiles::protocol_templates::PreparedProtocolTemplate;
use session_core::{
    telnet::Config,
    telnet_protocol::{BackspaceMode, EnterMode},
};
use std::rc::Rc;
mod catalog;

#[derive(Clone, Copy, Eq, PartialEq)]
struct Owner {
    tab: Option<TabId>,
    pane: Option<(EntityId, u64)>,
    context: u64,
    close_epoch: u64,
    window: WindowId,
}
#[derive(Clone, Eq, PartialEq)]
struct Raw {
    host: String,
    port: String,
    enter: EnterMode,
    backspace: BackspaceMode,
}
impl Raw {
    fn config(&self) -> Option<Config> {
        if self.port.is_empty() || !self.port.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let port = self.port.parse().ok()?;
        Config::new(&self.host, port, self.enter, self.backspace).ok()
    }
}
struct Review {
    ticket: Rc<()>,
    raw: Raw,
    config: Config,
}
fn same_review(
    expected: &Rc<()>,
    actual: &Rc<()>,
    raw: &Raw,
    current: &Raw,
    composing: bool,
) -> bool {
    !composing && Rc::ptr_eq(expected, actual) && raw == current
}
pub(super) struct TelnetSetup {
    ticket: Rc<()>,
    owner: Owner,
    scope: FocusHandle,
    host: Entity<InputState>,
    port: Entity<InputState>,
    enter: EnterMode,
    backspace: BackspaceMode,
    review: Option<Review>,
    catalog: Option<catalog::Catalog>,
    saved: Option<(String, Config, PreparedProtocolTemplate)>,
    notice: Option<&'static str>,
    _subscriptions: Vec<Subscription>,
}
impl TelnetSetup {
    fn raw(&self, cx: &App) -> Raw {
        if let Some((_, config, _)) = &self.saved {
            return Raw {
                host: config.host().into(),
                port: config.port().to_string(),
                enter: config.enter(),
                backspace: config.backspace(),
            };
        }
        Raw {
            host: self.host.read(cx).value().to_string(),
            port: self.port.read(cx).value().to_string(),
            enter: self.enter,
            backspace: self.backspace,
        }
    }
    fn composing(&self, cx: &App) -> bool {
        self.host.read(cx).is_composing() || self.port.read(cx).is_composing()
    }
}
fn enter_label(mode: EnterMode) -> &'static str {
    match mode {
        EnterMode::Cr => "CR",
        EnterMode::Lf => "LF",
        EnterMode::CrLf => "CRLF",
    }
}
fn backspace_label(mode: BackspaceMode) -> &'static str {
    match mode {
        BackspaceMode::Del => "DEL",
        BackspaceMode::CtrlH => "Ctrl+H",
    }
}
impl Workspace {
    fn telnet_owner(&self, window: &Window, cx: &App) -> Owner {
        Owner {
            tab: self.active_tab,
            pane: self
                .active_pane()
                .map(|p| (p.entity_id(), p.read(cx).quick_search_generation())),
            context: self.files_context,
            close_epoch: self.close_epoch,
            window: window.window_handle().window_id(),
        }
    }
    pub(super) fn launcher_surface_clear(&self, cx: &App) -> bool {
        if self.native_desktop_visible() || self.macro_ui.panel_open() {
            return false;
        }
        !(self.ai_ui.panel_open()
            || self.vault_ui.panel_open()
            || self.display_settings.panel_open()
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
            || self.restore_lane.busy()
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
    pub(super) fn can_open_telnet(&self, w: &mut Window, cx: &mut App) -> bool {
        !self.launcher_panel_open()
            && self.launcher_surface_clear(cx)
            && w.is_window_active()
            && !w.has_active_dialog(cx)
            && !cx.has_active_drag()
    }
    pub(super) fn open_telnet_setup(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if !self.can_open_telnet(w, cx) {
            return;
        }
        self.invalidate_owner_transition(w);
        self.cancel_pending_jump_reviews(cx);
        self.cancel_pending_telnet_reviews(cx);
        self.profiles.invalidate_organizer_drag();
        let owner = self.telnet_owner(w, cx);
        let ticket = Rc::new(());
        let scope = cx.focus_handle();
        let host = cx.new(|cx| InputState::new(w, cx).placeholder("主机名 / IP"));
        let port = cx.new(|cx| InputState::new(w, cx).default_value("23"));
        let mut subscriptions = Vec::new();
        for field in [&host, &port] {
            let token = ticket.clone();
            subscriptions.push(cx.subscribe(field, move |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) && this.telnet_setup_matches(&token) {
                    this.invalidate_telnet_setup_review(cx);
                }
            }));
        }
        let focus_token = ticket.clone();
        subscriptions.push(cx.on_focus_out(&scope, w, move |this, _, _, cx| {
            if this.telnet_setup_matches(&focus_token) {
                this.invalidate_telnet_setup_review(cx);
                this.invalidate_saved_picker(cx);
            }
        }));
        self.telnet_setup = Some(TelnetSetup {
            ticket: ticket.clone(),
            owner,
            scope: scope.clone(),
            host,
            port,
            enter: EnterMode::CrLf,
            backspace: BackspaceMode::Del,
            review: None,
            catalog: None,
            saved: None,
            notice: None,
            _subscriptions: subscriptions,
        });
        let weak = cx.weak_entity();
        w.defer(cx, move |w, cx| {
            if w.is_window_active()
                && weak
                    .upgrade()
                    .is_some_and(|v| v.read(cx).telnet_setup_matches(&ticket))
            {
                scope.focus(w, cx);
            }
        });
        cx.notify();
    }
    fn telnet_setup_matches(&self, ticket: &Rc<()>) -> bool {
        self.telnet_setup
            .as_ref()
            .is_some_and(|p| Rc::ptr_eq(&p.ticket, ticket))
    }
    fn telnet_setup_live(&self, ticket: &Rc<()>, w: &mut Window, cx: &mut App) -> bool {
        self.telnet_setup.as_ref().is_some_and(|p| {
            Rc::ptr_eq(&p.ticket, ticket)
                && p.owner == self.telnet_owner(w, cx)
                && p.scope.contains_focused(w, cx)
                && !p.composing(cx)
                && self.external_desktop.is_none()
                && self.launcher_surface_clear(cx)
                && w.is_window_active()
                && !w.has_active_dialog(cx)
                && !cx.has_active_drag()
        })
    }
    fn invalidate_telnet_setup_review(&mut self, cx: &mut Context<Self>) {
        if let Some(p) = self.telnet_setup.as_mut()
            && p.review.take().is_some()
        {
            p.notice = Some("审核已失效；尚未连接。");
            cx.notify();
        }
    }
    pub(super) fn poll_telnet_setup(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some(p) = self.telnet_setup.as_ref() else {
            return;
        };
        if p.owner != self.telnet_owner(w, cx)
            || self.external_desktop.is_some()
            || !self.launcher_surface_clear(cx)
            || !w.is_window_active()
            || w.has_active_dialog(cx)
            || cx.has_active_drag()
        {
            self.invalidate_owner_transition(w);
            self.telnet_setup = None;
            cx.notify();
            return;
        }
        if p.composing(cx) || !p.scope.contains_focused(w, cx) {
            self.invalidate_telnet_setup_review(cx);
            self.invalidate_saved_picker(cx);
        }
        self.poll_catalog(cx);
    }
    fn prepare_telnet_setup(&mut self, ticket: &Rc<()>, w: &mut Window, cx: &mut Context<Self>) {
        if !self.telnet_setup_live(ticket, w, cx) || self.protocol_template_commit.is_some() {
            return;
        }
        let p = self.telnet_setup.as_mut().unwrap();
        if p.review.is_some() || p.catalog.is_some() || self.protocol_template_commit.is_some() {
            return;
        }
        let raw = p.raw(cx);
        let Some(config) = raw.config() else {
            p.notice = Some("主机、端口或模式无效；未连接。");
            cx.notify();
            return;
        };
        p.scope.focus(w, cx);
        p.review = Some(Review {
            ticket: Rc::new(()),
            raw,
            config,
        });
        p.notice = None;
        cx.notify();
    }
    fn park_telnet(
        &mut self,
        panel: &Rc<()>,
        review: &Rc<()>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.telnet_setup_matches(panel) {
            return;
        }
        let current_matches = self
            .telnet_setup
            .as_ref()
            .and_then(|p| p.review.as_ref())
            .is_some_and(|r| Rc::ptr_eq(&r.ticket, review));
        if !current_matches {
            return;
        }
        if !self.telnet_setup_live(panel, w, cx)
            || self.telnet_setup.as_ref().is_none_or(|p| {
                p.review.as_ref().is_none_or(|r| {
                    !same_review(&r.ticket, review, &r.raw, &p.raw(cx), p.composing(cx))
                })
            })
        {
            self.invalidate_telnet_setup_review(cx);
            return;
        }
        let Some(mut panel) = self.telnet_setup.take() else {
            return;
        };
        let Some(review) = panel.review.take() else {
            return;
        };
        // Clearing the setup surface allows the standard single-pane layout
        // gate to validate the newly registered owner.
        let title = format!("Telnet · {}", review.config.authority());
        let workspace = cx.weak_entity();
        let saved = panel.saved.take().map(|(_, _, prepared)| prepared);
        let pane = cx.new(|cx| {
            let mut pane = SshView::new_parked_telnet(review.config, workspace, w, cx);
            pane.bind_telnet_template(saved);
            pane
        });
        self.add(title, TerminalTab::One(pane.clone()), None, w, cx);
        let scope = self.jump_scope(pane.entity_id());
        pane.update(cx, |pane, cx| pane.bind_telnet_scope(scope, cx));
    }
    pub(super) fn cancel_pending_telnet_reviews(&self, cx: &mut Context<Self>) {
        self.revoke_saved_serial_setup();
        for pane in self.panes() {
            pane.update(cx, |pane, cx| {
                pane.cancel_pending_telnet(cx);
                // Shared parked visible-launch teardown, never an admitted worker.
                pane.cancel_pending_reviewed_local(cx);
                pane.cancel_pending_reviewed_serial(cx);
            });
        }
    }
    pub(super) fn render_telnet_setup(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let p = self.telnet_setup.as_ref()?;
        let ticket = p.ticket.clone();
        let close = ticket.clone();
        let mut d=div().id("telnet-setup").flex_1().min_h(px(0.)).overflow_y_scroll().flex().flex_col().gap_2().p_2().track_focus(&p.scope)
            .child(div().text_sm().child("新建 Telnet（实验性）"))
            .child(div().text_xs().child("Telnet 为明文 TCP，不核验主机身份、不提供 SSH 文件/凭据/命令发送功能。请勿输入敏感信息。"));
        if let Some(r) = p.review.as_ref() {
            let token = r.ticket.clone();
            let cancel = token.clone();
            let source = ticket.clone();
            let cancel_panel = ticket.clone();
            d = d
                .child(div().text_xs().child(format!(
                    "审核目标：{} · Enter {} · Backspace {}",
                    r.config.authority(),
                    enter_label(r.config.enter()),
                    backspace_label(r.config.backspace())
                )))
                .child(
                    div().text_xs().child(
                        "下一步只创建尚未连接的窗格；在窗格内核对实际布局并明确确认明文连接。",
                    ),
                )
                .child(
                    Button::new("telnet-park")
                        .small()
                        .primary()
                        .label("创建待确认窗格")
                        .on_click(cx.listener(move |this, _, w, cx| {
                            this.park_telnet(&source, &token, w, cx)
                        })),
                )
                .child(
                    Button::new("telnet-review-edit")
                        .small()
                        .label("撤销审核，修改配置")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.telnet_setup_matches(&cancel_panel)
                                && this
                                    .telnet_setup
                                    .as_ref()
                                    .and_then(|p| p.review.as_ref())
                                    .is_some_and(|r| Rc::ptr_eq(&r.ticket, &cancel))
                            {
                                this.invalidate_telnet_setup_review(cx);
                            }
                        })),
                );
        } else if p.catalog.is_some() {
            d = d.child(self.render_catalog(p, cx));
        } else if let Some((label, config, _)) = &p.saved {
            let detach = ticket.clone();
            let confirm = ticket.clone();
            d = d
                .child(div().text_xs().child(format!(
                    "已选本机模板：{label} · {} · Enter {} · Backspace {}",
                    config.authority(),
                    enter_label(config.enter()),
                    backspace_label(config.backspace())
                )))
                .child("实际连接前再次核对目录；修改，请先脱离模板。")
                .child(
                    Button::new("telnet-template-detach")
                        .small()
                        .label("脱离模板，返回手工配置")
                        .on_click(cx.listener(move |this, _, w, cx| {
                            if this.telnet_setup_live(&detach, w, cx)
                                && let Some(p) = this.telnet_setup.as_mut()
                                && p.review.is_none()
                            {
                                p.saved = None;
                                p.notice = None;
                                cx.notify();
                            }
                        })),
                )
                .child(
                    Button::new("telnet-template-review")
                        .small()
                        .primary()
                        .label("审核连接参数")
                        .on_click(cx.listener(move |this, _, w, cx| {
                            this.prepare_telnet_setup(&confirm, w, cx)
                        })),
                );
        } else {
            let confirm = ticket.clone();
            d = d
                .child(self.render_catalog(p, cx))
                .child(div().text_xs().child("主机 / 端口"))
                .child(Input::new(&p.host))
                .child(Input::new(&p.port))
                .child(div().text_xs().child("Enter"))
                .child(
                    div().flex().flex_wrap().gap_1().children(
                        [EnterMode::CrLf, EnterMode::Cr, EnterMode::Lf]
                            .into_iter()
                            .enumerate()
                            .map(|(i, mode)| {
                                let ticket = ticket.clone();
                                Button::new(("telnet-enter", i))
                                    .small()
                                    .label(enter_label(mode))
                                    .selected(mode == p.enter)
                                    .on_click(cx.listener(move |this, _, w, cx| {
                                        if this.telnet_setup_live(&ticket, w, cx)
                                            && let Some(p) = this.telnet_setup.as_mut()
                                            && p.review.is_none()
                                            && p.saved.is_none()
                                            && p.catalog.is_none()
                                        {
                                            p.enter = mode;
                                            p.notice = None;
                                            cx.notify();
                                        }
                                    }))
                            }),
                    ),
                )
                .child(div().text_xs().child("Backspace"))
                .child(
                    div().flex().gap_1().children(
                        [BackspaceMode::Del, BackspaceMode::CtrlH]
                            .into_iter()
                            .enumerate()
                            .map(|(i, mode)| {
                                let ticket = ticket.clone();
                                Button::new(("telnet-backspace", i))
                                    .small()
                                    .label(backspace_label(mode))
                                    .selected(mode == p.backspace)
                                    .on_click(cx.listener(move |this, _, w, cx| {
                                        if this.telnet_setup_live(&ticket, w, cx)
                                            && let Some(p) = this.telnet_setup.as_mut()
                                            && p.review.is_none()
                                            && p.saved.is_none()
                                            && p.catalog.is_none()
                                        {
                                            p.backspace = mode;
                                            p.notice = None;
                                            cx.notify();
                                        }
                                    }))
                            }),
                    ),
                )
                .child(
                    Button::new("telnet-review")
                        .small()
                        .primary()
                        .label("审核连接参数")
                        .on_click(cx.listener(move |this, _, w, cx| {
                            this.prepare_telnet_setup(&confirm, w, cx)
                        })),
                );
        }
        Some(
            d.children(p.notice.map(|s| div().text_xs().child(s)))
                .child(
                    Button::new("telnet-setup-close")
                        .small()
                        .label("取消新建")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if this.telnet_setup_matches(&close) {
                                this.invalidate_owner_transition(window);
                                this.telnet_setup = None;
                                cx.notify();
                            }
                        })),
                )
                .into_any_element(),
        )
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[::core::prelude::v1::test]
    fn reviewed_raw_is_exact_and_rejects_stale_token_or_composition() {
        let raw = Raw {
            host: "[::1]".into(),
            port: "23".into(),
            enter: EnterMode::CrLf,
            backspace: BackspaceMode::CtrlH,
        };
        let c = raw.config().unwrap();
        assert_eq!(c.authority(), "[::1]:23");
        assert_eq!(c.backspace(), BackspaceMode::CtrlH);
        let token = Rc::new(());
        assert!(same_review(&token, &token, &raw, &raw, false));
        assert!(!same_review(&token, &Rc::new(()), &raw, &raw, false));
        assert!(!same_review(&token, &token, &raw, &raw, true));
        let mut different = raw.clone();
        different.enter = EnterMode::Cr;
        assert!(!same_review(&token, &token, &raw, &different, false));
        different.port = " +23".into();
        assert!(different.config().is_none());
    }
}
