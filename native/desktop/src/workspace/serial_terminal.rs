use super::TabId;
use gpui_kit::{
    component::{
        Disableable, Selectable, Sizable, WindowExt,
        button::{Button, ButtonVariants},
        input::{Input, InputState},
    },
    *,
};
use session_core::profiles::protocol_templates::{
    PreparedProtocolTemplate, ProtocolDraft, ProtocolKind, ProtocolStore, ProtocolTemplate,
};
use session_core::serial::{
    self, DataBits, FlowControl, Parity, SerialBackspace, SerialConfig, StopBits,
};
use std::{cell::Cell, rc::Rc, sync::Arc};

use super::{TerminalTab, Workspace};
use crate::ssh_view::{SshView, reviewed_serial_summary};

pub(super) struct SerialPanel {
    ticket: Arc<()>,
    ports: Option<Result<Vec<String>, String>>,
    selected: Option<String>,
    baud: Entity<InputState>,
    // Index into the static choice table below; initialized to Tauri's defaults.
    settings: [usize; 5],
    error: Option<String>,
    scope: FocusHandle,
    _focus: Subscription,
    saved: Option<SavedSetup>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct SavedOwner {
    tab: Option<TabId>,
    pane: Option<(EntityId, u64)>,
    context: u64,
    close_epoch: u64,
    window: WindowId,
}
struct SavedSetup {
    alive: Rc<Cell<bool>>,
    owner: SavedOwner,
    phase: SavedPhase,
}
enum SavedPhase {
    Loading,
    Directory(ProtocolStore),
    Checking,
    Choose {
        label: String,
        config: SerialConfig,
        prepared: Box<PreparedProtocolTemplate>,
        listed: Vec<String>,
        selected: bool,
    },
    Failed,
}
fn exact_listed(config: &SerialConfig, listed: &[String], selected: &str) -> bool {
    selected == config.port && listed.iter().any(|name| name == selected)
}

const SETTINGS: [(&str, &[&str]); 5] = [
    ("数据位", &["8", "7", "6", "5"]),
    ("校验", &["无", "奇", "偶"]),
    ("停止位", &["1", "2"]),
    ("流控", &["无", "软件", "硬件"]),
    ("退格", &["DEL", "Ctrl+H"]),
];

impl Workspace {
    pub(super) fn serial_button(&self, cx: &Context<Self>) -> AnyElement {
        Button::new("native-serial")
            .label("串口")
            .small()
            .ghost()
            .selected(self.serial.is_some())
            .disabled(!self.allows_open_connection())
            .on_click(cx.listener(|this, _, window, cx| this.detect_serial(window, cx)))
            .into_any_element()
    }

    pub(super) fn serial_panel(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let state = self.serial.as_ref()?;
        if let Some(saved) = &state.saved {
            return Some(self.render_saved_serial(state, saved, cx));
        }
        let mut body = div()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .child("仅在选择串口并点击连接后打开。")
            .child({
                let ticket = state.ticket.clone();
                Button::new("serial-saved-catalog")
                    .small()
                    .label("选择本机串口模板")
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.open_saved_serial_catalog(&ticket, w, cx)
                    }))
            })
            .child(
                Button::new("serial-refresh")
                    .label("刷新串口")
                    .small()
                    .disabled(state.ports.is_none() || !self.allows_open_connection())
                    .on_click(cx.listener(|this, _, window, cx| this.detect_serial(window, cx))),
            );
        match &state.ports {
            None => body = body.child("正在读取串口列表…"),
            Some(Err(error)) => body = body.child(error.clone()),
            Some(Ok(ports)) if ports.is_empty() => body = body.child("未找到可选串口。"),
            Some(Ok(ports)) => {
                body = body.children(ports.iter().enumerate().map(|(index, port)| {
                    let name = port.clone();
                    let ticket = state.ticket.clone();
                    Button::new(("serial-select", index))
                        .label(name.clone())
                        .small()
                        .selected(state.selected.as_ref() == Some(port))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(state) = &mut this.serial
                                && Arc::ptr_eq(&state.ticket, &ticket)
                                && state.saved.is_none()
                                && let Some(Ok(ports)) = &state.ports
                                && ports.contains(&name)
                            {
                                state.selected = Some(name.clone());
                                state.error = None;
                                cx.notify();
                            }
                        }))
                }));
            }
        }
        body =
            body.child("波特率")
                .child(Input::new(&state.baud).small())
                .children(
                    SETTINGS
                        .iter()
                        .enumerate()
                        .map(|(index, (label, choices))| {
                            let ticket = state.ticket.clone();
                            Button::new(("serial-settings", index))
                                .label(format!("{label}：{}", choices[state.settings[index]]))
                                .small()
                                .ghost()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(state) = &mut this.serial
                                        && Arc::ptr_eq(&state.ticket, &ticket)
                                        && state.saved.is_none()
                                    {
                                        state.settings[index] =
                                            (state.settings[index] + 1) % choices.len();
                                        state.error = None;
                                        cx.notify();
                                    }
                                }))
                        }),
                )
                .children(state.error.clone())
                .child("部分设备在打开串口时可能复位。")
                .child({
                    let ticket = state.ticket.clone();
                    Button::new("serial-connect")
                        .label("连接选定串口")
                        .small()
                        .disabled(state.selected.is_none() || !self.allows_open_connection())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_serial(&ticket, window, cx)
                        }))
                });
        Some(
            div()
                .id("serial-panel")
                .track_focus(&state.scope)
                .min_h(px(0.))
                .flex_1()
                .overflow_y_scroll()
                .child(body)
                .into_any_element(),
        )
    }

    fn detect_serial(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.allows_open_connection()
            || self
                .serial
                .as_ref()
                .is_some_and(|state| state.ports.is_none() || state.saved.is_some())
        {
            return;
        }
        self.invalidate_owner_transition(window);
        #[cfg(windows)]
        {
            self.wsl = None;
        }
        self.grow = None;
        self.moving = None;
        self.show_files = false;
        self.advance_files_context();
        let ticket = Arc::new(());
        let old = self.serial.take();
        let scope = cx.focus_handle();
        let focus_ticket = ticket.clone();
        let focus = cx.on_focus_out(&scope, window, move |this, _, _, cx| {
            if let Some(state) = this.serial.as_ref()
                && Arc::ptr_eq(&state.ticket, &focus_ticket)
                && let Some(saved) = &state.saved
            {
                saved.alive.set(false);
                cx.notify();
            }
        });
        self.serial = Some(SerialPanel {
            ticket: ticket.clone(),
            ports: None,
            selected: None,
            baud: old
                .as_ref()
                .map(|old| old.baud.clone())
                .unwrap_or_else(|| cx.new(|cx| InputState::new(window, cx).default_value("9600"))),
            settings: old.map_or([0; 5], |old| old.settings),
            error: None,
            scope,
            _focus: focus,
            saved: None,
        });
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = executor
                .spawn(async {
                    std::panic::catch_unwind(serial::list_ports)
                        .unwrap_or_else(|_| Err("操作系统未能返回串口列表。".into()))
                })
                .await;
            let _ = this.update_in(cx, |this, _, cx| {
                if let Some(state) = &mut this.serial
                    && Arc::ptr_eq(&state.ticket, &ticket)
                {
                    state.ports = Some(result);
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn open_serial(&mut self, ticket: &Arc<()>, window: &mut Window, cx: &mut Context<Self>) {
        if !self.allows_open_connection() {
            return;
        }
        let Some(state) = &mut self.serial else {
            return;
        };
        if !Arc::ptr_eq(&state.ticket, ticket) || state.saved.is_some() {
            return;
        }
        let (Some(port), Some(Ok(ports))) = (&state.selected, &state.ports) else {
            return;
        };
        if !ports.contains(port) {
            return;
        }
        let value = state.baud.read(cx).value();
        let value = value.trim();
        let Ok(baud_rate) = value.parse::<u32>() else {
            state.error = Some("请输入有效的波特率。".into());
            cx.notify();
            return;
        };
        let [bits, parity, stop, flow, backspace] = state.settings;
        let config = SerialConfig {
            port: port.clone(),
            baud_rate,
            data_bits: [
                DataBits::Eight,
                DataBits::Seven,
                DataBits::Six,
                DataBits::Five,
            ][bits],
            parity: [Parity::None, Parity::Odd, Parity::Even][parity],
            stop_bits: [StopBits::One, StopBits::Two][stop],
            flow_control: [
                FlowControl::None,
                FlowControl::Software,
                FlowControl::Hardware,
            ][flow],
            backspace: [SerialBackspace::Delete, SerialBackspace::Backspace][backspace],
        };
        if let Err(error) = config.validate() {
            state.error = Some(error);
            cx.notify();
            return;
        }
        let title = format!("串口 · {} · {}", config.port, config.baud_rate);
        let pane = cx.new(|cx| SshView::new_serial(config, window, cx));
        self.add(title, TerminalTab::One(pane), None, window, cx);
    }
    fn saved_serial_owner(&self, w: &Window, cx: &App) -> SavedOwner {
        SavedOwner {
            tab: self.active_tab,
            pane: self
                .active_pane()
                .map(|p| (p.entity_id(), p.read(cx).quick_search_generation())),
            context: self.files_context,
            close_epoch: self.close_epoch,
            window: w.window_handle().window_id(),
        }
    }
    fn saved_serial_surface_clear(&self, w: &mut Window, cx: &mut App) -> bool {
        self.allows_open_connection()
            && !self.show_files
            && !self.pane_modal.active()
            && self.close_notice.is_none()
            && self.quick_search.is_none()
            && self.multi_exec.is_none()
            && !self.group_connect.preview_open()
            && !self.group_connect.has_active_attempt()
            && !self.restore_lane.busy()
            && !self.wsl_selecting()
            && self.grow.is_none()
            && self.moving.is_none()
            && self.shown_editor.is_none()
            && self.pending_editor.is_none()
            && !self.choosing_transfer_path
            && self.profiles.selection_idle()
            && !self.profiles.search_composing(cx)
            && self
                .active_pane()
                .is_none_or(|p| p.read(cx).quick_search_allowed())
            && w.is_window_active()
            && !w.has_active_dialog(cx)
            && !cx.has_active_drag()
    }
    fn saved_serial_live(
        &self,
        panel: &Arc<()>,
        alive: &Rc<Cell<bool>>,
        w: &mut Window,
        cx: &mut App,
    ) -> bool {
        self.saved_serial_surface_clear(w, cx)
            && self.serial.as_ref().is_some_and(|state| {
                Arc::ptr_eq(&state.ticket, panel)
                    && state.scope.contains_focused(w, cx)
                    && state.saved.as_ref().is_some_and(|saved| {
                        Rc::ptr_eq(&saved.alive, alive)
                            && alive.get()
                            && saved.owner == self.saved_serial_owner(w, cx)
                    })
            })
    }
    // Called by existing shared parked review teardown on tab/window/layout
    // changes. Retire saved setup even if it still has an async read pending.
    // Explicit detach is required; never silently fall through to manual.
    pub(super) fn revoke_saved_serial_setup(&self) {
        if let Some(saved) = self.serial.as_ref().and_then(|state| state.saved.as_ref()) {
            saved.alive.set(false);
        }
    }
    fn open_saved_serial_catalog(
        &mut self,
        panel: &Arc<()>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.saved_serial_surface_clear(w, cx) {
            return;
        }
        let owner = self.saved_serial_owner(w, cx);
        let Some(state) = self
            .serial
            .as_mut()
            .filter(|s| Arc::ptr_eq(&s.ticket, panel) && s.saved.is_none() && s.ports.is_some())
        else {
            return;
        };
        state.scope.focus(w, cx);
        let alive = Rc::new(Cell::new(true));
        state.selected = None;
        state.saved = Some(SavedSetup {
            alive: alive.clone(),
            owner,
            phase: SavedPhase::Loading,
        });
        let panel = panel.clone();
        let executor = cx.background_executor().clone();
        cx.spawn_in(w, async move |this, cx| {
            let result = executor.spawn(async { ProtocolStore::open() }).await;
            let _ = this.update_in(cx, |this, w, cx| {
                if !this.saved_serial_live(&panel, &alive, w, cx) {
                    alive.set(false);
                    cx.notify();
                    return;
                }
                if let Some(saved) = this.serial.as_mut().and_then(|s| s.saved.as_mut())
                    && matches!(saved.phase, SavedPhase::Loading)
                {
                    saved.phase = match result {
                        Ok(store) => SavedPhase::Directory(store),
                        Err(_) => SavedPhase::Failed,
                    };
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }
    fn select_saved_serial(
        &mut self,
        panel: &Arc<()>,
        alive: &Rc<Cell<bool>>,
        row: &ProtocolTemplate,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.saved_serial_live(panel, alive, w, cx) {
            return;
        }
        let Some(saved) = self.serial.as_mut().and_then(|s| s.saved.as_mut()) else {
            return;
        };
        let SavedPhase::Directory(store) = &saved.phase else {
            return;
        };
        let Ok(prepared) = store.prepare(row) else {
            saved.phase = SavedPhase::Failed;
            cx.notify();
            return;
        };
        let ProtocolDraft::Serial(config) = prepared.draft() else {
            return;
        };
        let config = config.clone();
        let label = row.label().to_owned();
        saved.phase = SavedPhase::Checking;
        let (panel, alive) = (panel.clone(), alive.clone());
        let executor = cx.background_executor().clone();
        // New enumeration starts only after a specific saved record chosen.
        cx.spawn_in(w, async move |this, cx| {
            let result = executor
                .spawn(async {
                    std::panic::catch_unwind(serial::list_ports)
                        .unwrap_or_else(|_| Err("操作系统未能返回串口列表。".into()))
                })
                .await;
            let _ = this.update_in(cx, |this, w, cx| {
                if !this.saved_serial_live(&panel, &alive, w, cx) {
                    alive.set(false);
                    cx.notify();
                    return;
                }
                if let Some(saved) = this.serial.as_mut().and_then(|s| s.saved.as_mut())
                    && matches!(saved.phase, SavedPhase::Checking)
                {
                    saved.phase = match result {
                        Ok(listed) => SavedPhase::Choose {
                            label,
                            config,
                            prepared: Box::new(prepared),
                            listed,
                            selected: false,
                        },
                        Err(_) => SavedPhase::Failed,
                    };
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }
    fn park_saved_serial(
        &mut self,
        panel: &Arc<()>,
        alive: &Rc<Cell<bool>>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.saved_serial_live(panel, alive, w, cx) {
            return;
        }
        let Some(saved) = self.serial.as_mut().and_then(|s| s.saved.as_mut()) else {
            return;
        };
        let SavedPhase::Choose {
            config,
            listed,
            selected: true,
            ..
        } = &saved.phase
        else {
            return;
        };
        if !exact_listed(config, listed, &config.port) {
            return;
        }
        let session = match session_core::PaneSession::new_parked_reviewed_serial(config.clone()) {
            Ok(session) => session,
            Err(_) => {
                saved.phase = SavedPhase::Failed;
                cx.notify();
                return;
            }
        };
        let Some(saved) = self.serial.as_mut().and_then(|s| s.saved.take()) else {
            return;
        };
        let SavedPhase::Choose {
            label,
            config,
            prepared,
            ..
        } = saved.phase
        else {
            return;
        };
        saved.alive.set(false);
        // The new parked pane is built only from immutable typed config.
        // The actual device still cannot open until its layout confirmation.
        let workspace = cx.weak_entity();
        let title = format!("串口 · {} · {}", config.port, config.baud_rate);
        let pane = cx.new(|cx| {
            SshView::new_parked_saved_serial(session, workspace, label, *prepared, w, cx)
        });
        self.add(title, TerminalTab::One(pane.clone()), None, w, cx);
        let scope = self.jump_scope(pane.entity_id());
        pane.update(cx, |pane, cx| pane.bind_reviewed_serial_scope(scope, cx));
    }
    fn render_saved_serial(
        &self,
        state: &SerialPanel,
        saved: &SavedSetup,
        cx: &Context<Self>,
    ) -> AnyElement {
        let (panel, alive) = (state.ticket.clone(), saved.alive.clone());
        let mut body = div()
            .id("serial-saved-panel")
            .track_focus(&state.scope)
            .min_h(px(0.))
            .flex_1()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .child("本机串口模板：不会自动打开设备；管理模板请使用会话模板。")
            .child({
                let (panel, alive) = (panel.clone(), alive.clone());
                Button::new("serial-saved-detach")
                    .small()
                    .label("取消模板，返回手工选择")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(state) = this.serial.as_mut()
                            && Arc::ptr_eq(&state.ticket, &panel)
                            && state
                                .saved
                                .as_ref()
                                .is_some_and(|s| Rc::ptr_eq(&s.alive, &alive))
                        {
                            alive.set(false);
                            state.saved = None;
                            state.selected = None;
                            cx.notify();
                        }
                    }))
            });
        if !alive.get() {
            return body
                .child("模板选择已失效；请取消后重新选择，未打开串口。")
                .into_any_element();
        }
        body = match &saved.phase {
            SavedPhase::Loading => body.child("读取本机模板目录…"),
            SavedPhase::Failed => body.child("模板读取、版本核对或串口检查失败；未打开设备。"),
            SavedPhase::Directory(store) => {
                let rows: Vec<_> = store
                    .templates()
                    .iter()
                    .filter(|row| row.kind() == ProtocolKind::Serial)
                    .collect();
                if rows.is_empty() {
                    body = body.child("尚无本机串口模板。");
                }
                for (i, row) in rows.into_iter().enumerate() {
                    let (panel, alive, row) = (panel.clone(), alive.clone(), row.clone());
                    let text = match row.preview() {
                        Ok(ProtocolDraft::Serial(c)) => {
                            format!("{} · {}", row.label(), reviewed_serial_summary(&c))
                        }
                        _ => continue,
                    };
                    body = body.child(
                        Button::new(("serial-saved-template", i))
                            .label(text)
                            .small()
                            .on_click(cx.listener(move |this, _, w, cx| {
                                this.select_saved_serial(&panel, &alive, &row, w, cx)
                            })),
                    );
                }
                body
            }
            SavedPhase::Checking => body.child("按所选模板重新读取系统串口列表…"),
            SavedPhase::Choose {
                label,
                config,
                listed,
                selected,
                ..
            } => {
                body = body
                    .child(format!(
                        "模板：{label} · {}",
                        reviewed_serial_summary(config)
                    ))
                    .child(
                        "系统名称相同不保证硬件相同；请确认实际接入设备。打开串口可能使设备复位。",
                    );
                if exact_listed(config, listed, &config.port) {
                    let (choose_panel, choose_alive, port) =
                        (panel.clone(), alive.clone(), config.port.clone());
                    body = body
                        .child(
                            Button::new("serial-saved-select-port")
                                .small()
                                .selected(*selected)
                                .label(format!("明确选定当前串口 {}", config.port))
                                .on_click(cx.listener(move |this, _, w, cx| {
                                    if this.saved_serial_live(&choose_panel, &choose_alive, w, cx)
                                        && let Some(saved) =
                                            this.serial.as_mut().and_then(|s| s.saved.as_mut())
                                        && let SavedPhase::Choose {
                                            config,
                                            listed,
                                            selected,
                                            ..
                                        } = &mut saved.phase
                                        && exact_listed(config, listed, &port)
                                    {
                                        *selected = true;
                                        cx.notify();
                                    }
                                })),
                        )
                        .child(
                            Button::new("serial-saved-park")
                                .small()
                                .primary()
                                .label("创建待确认串口窗格")
                                .disabled(!*selected)
                                .on_click(cx.listener(move |this, _, w, cx| {
                                    this.park_saved_serial(&panel, &alive, w, cx)
                                })),
                        );
                } else {
                    body = body.child(
                        "本次系统列表没有模板中的确切串口名；不会选择其他设备。请取消后重新选择。",
                    );
                }
                body
            }
        };
        body.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[::core::prelude::v1::test]
    fn saved_serial_never_falls_back_to_other_or_missing_port() {
        let config = SerialConfig {
            port: if cfg!(windows) {
                "COM42"
            } else {
                "/dev/ttySynthetic42"
            }
            .into(),
            ..Default::default()
        };
        let other = if cfg!(windows) {
            "COM43"
        } else {
            "/dev/ttySynthetic43"
        }
        .to_owned();
        assert!(!exact_listed(&config, std::slice::from_ref(&other), &other));
        assert!(!exact_listed(&config, &[], &config.port));
        assert!(exact_listed(
            &config,
            &[other, config.port.clone()],
            &config.port
        ));
    }
}
