use gpui_kit::{
    component::{
        Disableable, Selectable, Sizable,
        button::{Button, ButtonVariants},
        input::{Input, InputState},
    },
    *,
};
use session_core::serial::{
    self, DataBits, FlowControl, Parity, SerialBackspace, SerialConfig, StopBits,
};
use std::sync::Arc;

use super::{Tab, TerminalTab, Workspace};
use crate::ssh_view::SshView;

pub(super) struct SerialPanel {
    ticket: Arc<()>,
    ports: Option<Result<Vec<String>, String>>,
    selected: Option<String>,
    baud: Entity<InputState>,
    // Index into the static choice table below; initialized to Tauri's defaults.
    settings: [usize; 5],
    error: Option<String>,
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
        let mut body = div()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .child("仅在选择串口并点击连接后打开。")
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
                .is_some_and(|state| state.ports.is_none())
        {
            return;
        }
        #[cfg(windows)]
        {
            self.wsl = None;
        }
        self.show_files = false;
        self.files_context += 1;
        let ticket = Arc::new(());
        let old = self.serial.take();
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
        if !Arc::ptr_eq(&state.ticket, ticket) {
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
        self.add(
            Tab {
                title,
                panes: vec![pane.clone()],
                active: 0,
                view: TerminalTab::One(pane),
                focus_hooks: Vec::new(),
            },
            None,
            window,
            cx,
        );
    }
}
