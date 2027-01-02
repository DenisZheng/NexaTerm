//! First operational view: fixed read-only Linux host metrics. A refresh
//! targets only the same active SSH pane + generation, never a profile name.
use super::*;
use crate::localization::{self as i18n, OpsText, UiMessage as M, tr};
use gpui_kit::component::{
    WindowExt,
    input::{Input, InputEvent},
};
use session_core::profiles::ui_preferences::Locale;
use session_core::{
    remote_exec::{Admission, ExecTask},
    remote_monitor::{
        DetailedSnapshot, DiskRate, HostSnapshot, NetworkRate, Process, filter_processes,
        from_detailed_outcome, from_outcome,
    },
};
use std::{rc::Rc, time::Instant};

#[derive(Clone, Copy, PartialEq, Eq)]
struct Target {
    tab: TabId,
    owner: EntityId,
    generation: u64,
    context: u64,
    close_epoch: u64,
}

const REFRESH_DELAY: Duration = Duration::from_secs(3);
const PAGE_ROWS: usize = 20;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DetailCategory {
    CpuGpu,
    Disk,
    Network,
    Process,
}
impl DetailCategory {
    fn label(self, locale: Locale) -> &'static str {
        match self {
            Self::CpuGpu => "CPU/GPU",
            Self::Disk => M::MonitorDisk.text(locale),
            Self::Network => M::MonitorNetwork.text(locale),
            Self::Process => M::MonitorProcess.text(locale),
        }
    }
}

struct MonitorRequest {
    task: ExecTask,
    detailed: bool,
}

pub(super) struct MonitorPanel {
    ticket: Rc<()>,
    target: Target,
    endpoint: String,
    request: Option<MonitorRequest>,
    detailed: bool,
    detail: Option<DetailedSnapshot>,
    disk_rates: Vec<DiskRate>,
    net_rates: Vec<NetworkRate>,
    category: DetailCategory,
    page: usize,
    search: Option<Entity<InputState>>,
    query: String,
    hot_only: bool,
    selected_process: Option<Process>,
    auto: Option<Instant>,
    snapshot: Option<HostSnapshot>,
    cpu_usage: Option<f64>,
    notice: Option<String>,
}

impl Workspace {
    fn monitor_target(&self, cx: &App) -> Option<(Target, String)> {
        if self.closing.is_some()
            || self.close_notice.is_some()
            || self.snapshot_panel.is_some()
            || self.forwarding.panel_open()
            || self.quick_search.is_some()
            || self.multi_exec.is_some()
            || self.group_connect.preview_open()
            || self.serial.is_some()
            || self.wsl_selecting()
            || self.grow.is_some()
            || self.moving.is_some()
            || self.shown_editor.is_some()
            || self.pending_editor.is_some()
            || self.choosing_transfer_path
            || !self.profiles.selection_idle()
        {
            return None;
        }
        let tab = self.active()?;
        let pane = self.active_pane()?;
        let (generation, user, address) = pane.read(cx).multi_exec_endpoint()?;
        Some((
            Target {
                tab: tab.id,
                owner: pane.entity_id(),
                generation,
                context: self.files_context,
                close_epoch: self.close_epoch,
            },
            format!("{}@{}", user.escape_debug(), address.escape_debug()),
        ))
    }

    pub(super) fn can_open_monitor(&self, window: &mut Window, cx: &mut App) -> bool {
        if self.macro_ui.panel_open() {
            return false;
        }
        !self.launcher_panel_open()
            && !self.ai_ui.panel_open()
            && !self.display_settings.panel_open()
            && !self.vault_ui.panel_open()
            && self.monitor_panel.is_none()
            && window.is_window_active()
            && !window.has_active_dialog(cx)
            && !cx.has_active_drag()
            && self.monitor_target(cx).is_some()
    }

    pub(super) fn open_monitor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_open_monitor(window, cx) {
            return;
        }
        self.invalidate_owner_transition(window);
        self.advance_files_context();
        let (target, endpoint) = self.monitor_target(cx).unwrap();
        self.profiles.invalidate_organizer_drag();
        let search = cx.new(|cx| {
            InputState::new(window, cx).placeholder(match i18n::active(cx).effective {
                Locale::English => "Search PID, user, process",
                Locale::SimplifiedChinese => "搜索 PID、用户、进程",
            })
        });
        let search_id = search.entity_id();
        cx.subscribe(&search, move |this, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change)
                && let Some(p) = this.monitor_panel.as_mut().filter(|p| {
                    p.search
                        .as_ref()
                        .is_some_and(|s| s.entity_id() == search_id)
                })
            {
                p.query = input.read(cx).value().chars().take(128).collect();
                p.page = 0;
                p.selected_process = None;
                p.ticket = Rc::new(());
                cx.notify();
            }
        })
        .detach();
        self.monitor_panel = Some(MonitorPanel {
            ticket: Rc::new(()),
            target,
            endpoint,
            request: None,
            detailed: false,
            detail: None,
            disk_rates: vec![],
            net_rates: vec![],
            category: DetailCategory::CpuGpu,
            page: 0,
            search: Some(search),
            query: String::new(),
            hot_only: false,
            selected_process: None,
            auto: None,
            snapshot: None,
            cpu_usage: None,
            notice: None,
        });
        cx.notify();
    }

    fn refresh_monitor(&mut self, ticket: &Rc<()>, window: &mut Window, cx: &mut Context<Self>) {
        if !window.is_window_active() || window.has_active_dialog(cx) || cx.has_active_drag() {
            return;
        }
        let Some(panel) = self.monitor_panel.as_ref() else {
            return;
        };
        if !Rc::ptr_eq(ticket, &panel.ticket)
            || panel.request.is_some()
            || !panel.target_matches(self.monitor_target(cx).as_ref().map(|v| v.0))
        {
            return;
        }
        let result = self
            .active_pane()
            .unwrap()
            .read(cx)
            .request_host_monitor(panel.target.generation, panel.detailed);
        let panel = self.monitor_panel.as_mut().unwrap();
        panel.selected_process = None;
        match result {
            Ok(task) => {
                panel.request = Some(MonitorRequest {
                    task,
                    detailed: panel.detailed,
                });
                panel.notice = Some(tr(cx, M::MonitorReading).into());
            }
            Err(e) => {
                panel.auto = None;
                panel.notice = Some(match e {
                    Admission::Busy => tr(cx, M::MonitorBusy).into(),
                    _ => tr(cx, M::MonitorChanged).into(),
                })
            }
        }
        panel.ticket = Rc::new(());
        cx.notify();
    }

    fn set_monitor_mode(&mut self, ticket: &Rc<()>, detailed: bool, cx: &mut Context<Self>) {
        let Some(panel) = self
            .monitor_panel
            .as_mut()
            .filter(|p| Rc::ptr_eq(&p.ticket, ticket) && p.request.is_none())
        else {
            return;
        };
        if panel.detailed == detailed {
            return;
        }
        panel.detailed = detailed;
        panel.auto = None;
        panel.detail = None;
        panel.selected_process = None;
        panel.disk_rates.clear();
        panel.net_rates.clear();
        panel.page = 0;
        panel.notice = Some(tr(cx, M::MonitorScopeChanged).into());
        panel.ticket = Rc::new(());
        cx.notify();
    }

    fn toggle_monitor_auto(
        &mut self,
        ticket: &Rc<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !window.is_window_active() || window.has_active_dialog(cx) || cx.has_active_drag() {
            return;
        }
        let Some(panel) = self.monitor_panel.as_ref() else {
            return;
        };
        if !Rc::ptr_eq(&panel.ticket, ticket)
            || !panel.target_matches(self.monitor_target(cx).as_ref().map(|v| v.0))
        {
            return;
        }
        let panel = self.monitor_panel.as_mut().unwrap();
        if panel.auto.is_some() {
            panel.auto = None;
            panel.notice = Some(tr(cx, M::MonitorSamplingStopped).into());
        } else {
            panel.auto = Some(Instant::now() + REFRESH_DELAY);
            panel.notice = Some(tr(cx, M::MonitorSamplingEnabled).into());
        }
        panel.ticket = Rc::new(());
        cx.notify();
    }

    pub(super) fn poll_monitor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(panel) = self.monitor_panel.as_ref() else {
            return;
        };
        if !window.is_window_active()
            || !panel.target_matches(self.monitor_target(cx).as_ref().map(|v| v.0))
        {
            self.invalidate_owner_transition(window);
            self.monitor_panel = None;
            cx.notify();
            return;
        }
        let panel = self.monitor_panel.as_mut().unwrap();
        if let Some(outcome) = panel.request.as_mut().and_then(|r| r.task.poll()) {
            let requested = panel.request.take().unwrap().detailed;
            let result = if requested {
                from_detailed_outcome(outcome).map(|detail| (detail.host.clone(), Some(detail)))
            } else {
                from_outcome(outcome).map(|host| (host, None))
            };
            match result {
                Ok((snapshot, detail)) => {
                    panel.cpu_usage = snapshot
                        .cpu
                        .as_ref()
                        .zip(panel.snapshot.as_ref().and_then(|s| s.cpu.as_ref()))
                        .and_then(|(new, old)| new.usage_since(old));
                    if let Some(detail) = detail {
                        panel.disk_rates = detail.disk_rates(panel.detail.as_ref());
                        panel.net_rates = detail.network_rates(panel.detail.as_ref());
                        panel.detail = Some(detail);
                        let pages = panel
                            .detail_rows(i18n::active(cx).effective)
                            .len()
                            .div_ceil(PAGE_ROWS)
                            .max(1);
                        panel.page = panel.page.min(pages - 1);
                    }
                    panel.snapshot = Some(snapshot);
                    let partial = panel
                        .detail
                        .as_ref()
                        .filter(|_| requested)
                        .map(|d| d.section_errors.as_slice())
                        .unwrap_or(&[]);
                    if partial.is_empty() {
                        panel.notice = Some(tr(cx, M::MonitorReadSuccess).into());
                    } else {
                        panel.auto = None;
                        panel.notice = Some(
                            OpsText::MonitorPartial {
                                detail: &partial.join("、"),
                            }
                            .text(i18n::active(cx).effective),
                        );
                    }
                    if panel.auto.is_some() {
                        panel.auto = Some(Instant::now() + REFRESH_DELAY);
                    }
                }
                Err(_) => {
                    panel.auto = None;
                    panel.notice = Some(
                        if panel.snapshot.is_some() {
                            tr(cx, M::MonitorFailurePrevious)
                        } else {
                            tr(cx, M::MonitorFailureUnsupported)
                        }
                        .into(),
                    );
                }
            }
            panel.ticket = Rc::new(());
            cx.notify();
            return;
        }
        if panel.auto_due(Instant::now()) {
            if window.has_active_dialog(cx) || cx.has_active_drag() {
                panel.auto = None;
                panel.notice = Some(tr(cx, M::MonitorEnvironmentChanged).into());
                panel.ticket = Rc::new(());
                cx.notify();
            } else {
                let ticket = panel.ticket.clone();
                self.refresh_monitor(&ticket, window, cx);
            }
        }
    }

    pub(super) fn render_monitor(&self, panel: &MonitorPanel, cx: &Context<Self>) -> AnyElement {
        let refresh = panel.ticket.clone();
        let cancel = panel.ticket.clone();
        let close = panel.ticket.clone();
        let basic = panel.ticket.clone();
        let detailed = panel.ticket.clone();
        let auto = panel.ticket.clone();
        let unknown = tr(cx, M::Unknown);
        let mib = |n: u64| format!("{:.0} MiB", n as f64 / 1048576.);
        div()
            .id("host-monitor-panel")
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .child(div().text_sm().child(tr(cx, M::MonitorTitle)))
            .child(div().text_xs().child(panel.endpoint.clone()))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .child(
                        Button::new("monitor-basic")
                            .small()
                            .label(if panel.detailed {
                                tr(cx, M::MonitorBasic)
                            } else {
                                tr(cx, M::MonitorBasicSelected)
                            })
                            .disabled(panel.request.is_some())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_monitor_mode(&basic, false, cx)
                            })),
                    )
                    .child(
                        Button::new("monitor-detailed")
                            .small()
                            .label(if panel.detailed {
                                tr(cx, M::MonitorDetailedSelected)
                            } else {
                                tr(cx, M::MonitorDetailed)
                            })
                            .disabled(panel.request.is_some())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_monitor_mode(&detailed, true, cx)
                            })),
                    )
                    .child(
                        Button::new("monitor-auto")
                            .small()
                            .ghost()
                            .label(if panel.auto.is_some() {
                                tr(cx, M::MonitorStopAuto)
                            } else {
                                tr(cx, M::MonitorAuto)
                            })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.toggle_monitor_auto(&auto, window, cx)
                            })),
                    ),
            )
            .child(
                Button::new("monitor-refresh")
                    .small()
                    .label(tr(cx, M::MonitorRefresh))
                    .disabled(panel.request.is_some())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.refresh_monitor(&refresh, window, cx)
                    })),
            )
            .children(panel.request.as_ref().map(|_| {
                Button::new("monitor-cancel")
                    .small()
                    .ghost()
                    .label(tr(cx, M::MonitorCancelRead))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(p) = this
                            .monitor_panel
                            .as_mut()
                            .filter(|p| Rc::ptr_eq(&p.ticket, &cancel))
                            && let Some(task) = p.request.as_ref()
                        {
                            task.task.cancel();
                            p.auto = None;
                            p.notice = Some(tr(cx, M::MonitorRevoking).into());
                            cx.notify();
                        }
                    }))
            }))
            .children(
                panel
                    .notice
                    .as_ref()
                    .map(|notice| div().text_xs().child(notice.clone())),
            )
            .children(panel.snapshot.as_ref().map(|s| {
                let rows = [
                    (
                        tr(cx, M::MonitorHostname),
                        s.hostname
                            .as_deref()
                            .unwrap_or(unknown)
                            .escape_debug()
                            .to_string(),
                    ),
                    (
                        tr(cx, M::MonitorSystem),
                        s.os.as_deref()
                            .unwrap_or(unknown)
                            .escape_debug()
                            .to_string(),
                    ),
                    (
                        tr(cx, M::MonitorKernel),
                        s.kernel
                            .as_deref()
                            .unwrap_or(unknown)
                            .escape_debug()
                            .to_string(),
                    ),
                    (
                        tr(cx, M::MonitorUptime),
                        s.uptime_seconds
                            .map(|n| match i18n::active(cx).effective {
                                Locale::English => format!("{n} sec"),
                                Locale::SimplifiedChinese => format!("{n} 秒"),
                            })
                            .unwrap_or_else(|| unknown.into()),
                    ),
                    (
                        tr(cx, M::MonitorLogicalCpu),
                        s.cpu
                            .as_ref()
                            .map(|c| c.logical_cores())
                            .filter(|n| *n > 0)
                            .map(|n| n.to_string())
                            .unwrap_or_else(|| unknown.into()),
                    ),
                    (
                        tr(cx, M::MonitorCpuUtilization),
                        panel
                            .cpu_usage
                            .map(|p| format!("{p:.1}%"))
                            .unwrap_or_else(|| tr(cx, M::MonitorTwoSamples).into()),
                    ),
                    (
                        tr(cx, M::MonitorLoad),
                        s.load_avg
                            .map(|a| format!("{:.2} / {:.2} / {:.2}", a[0], a[1], a[2]))
                            .unwrap_or_else(|| unknown.into()),
                    ),
                    (
                        tr(cx, M::MonitorMemoryTotal),
                        s.memory
                            .as_ref()
                            .map(|m| mib(m.total_bytes))
                            .unwrap_or_else(|| unknown.into()),
                    ),
                    (
                        tr(cx, M::MonitorMemoryAvailable),
                        s.memory
                            .as_ref()
                            .and_then(|m| m.available_bytes)
                            .map(mib)
                            .unwrap_or_else(|| unknown.into()),
                    ),
                    (
                        tr(cx, M::MonitorMemoryUsed),
                        s.memory
                            .as_ref()
                            .and_then(|m| m.used_bytes())
                            .map(mib)
                            .unwrap_or_else(|| unknown.into()),
                    ),
                    (
                        tr(cx, M::MonitorSwap),
                        s.memory
                            .as_ref()
                            .and_then(|m| m.swap_used_bytes.zip(m.swap_total_bytes))
                            .map(|(u, t)| format!("{} / {}", mib(u), mib(t)))
                            .unwrap_or_else(|| unknown.into()),
                    ),
                ];
                div().flex().flex_col().gap_1().children(
                    rows.into_iter()
                        .map(|(name, value)| div().text_xs().child(format!("{name}：{value}"))),
                )
            }))
            .children(
                panel
                    .detail
                    .as_ref()
                    .map(|_| self.render_monitor_details(panel, cx)),
            )
            .child(
                Button::new("monitor-close")
                    .small()
                    .ghost()
                    .label(tr(cx, M::MonitorClose))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if this
                            .monitor_panel
                            .as_ref()
                            .is_some_and(|p| Rc::ptr_eq(&p.ticket, &close))
                        {
                            this.invalidate_owner_transition(window);
                            this.monitor_panel = None;
                            cx.notify();
                        }
                    })),
            )
            .into_any_element()
    }

    fn render_monitor_details(&self, panel: &MonitorPanel, cx: &Context<Self>) -> AnyElement {
        let rows = panel.detail_rows(i18n::active(cx).effective);
        let pages = rows.len().div_ceil(PAGE_ROWS).max(1);
        let current = panel.page.min(pages - 1);
        let prev = panel.ticket.clone();
        let next = panel.ticket.clone();
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(div().text_sm().child(tr(cx, M::MonitorDetailed)))
            .child(
                div().flex().flex_wrap().gap_1().children(
                    [
                        DetailCategory::CpuGpu,
                        DetailCategory::Disk,
                        DetailCategory::Network,
                        DetailCategory::Process,
                    ]
                    .into_iter()
                    .enumerate()
                    .map(|(i, c)| {
                        let ticket = panel.ticket.clone();
                        Button::new(("monitor-detail-category", i))
                            .xsmall()
                            .label(format!(
                                "{}{}",
                                if c == panel.category { "✓ " } else { "" },
                                c.label(i18n::active(cx).effective)
                            ))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(p) = this
                                    .monitor_panel
                                    .as_mut()
                                    .filter(|p| Rc::ptr_eq(&p.ticket, &ticket))
                                {
                                    p.category = c;
                                    p.page = 0;
                                    p.selected_process = None;
                                    p.ticket = Rc::new(());
                                    cx.notify();
                                }
                            }))
                    }),
                ),
            )
            .children(if panel.category == DetailCategory::Process {
                Some(self.render_monitor_processes(panel, current, cx))
            } else {
                None
            })
            .children(
                rows.into_iter()
                    .skip(current * PAGE_ROWS)
                    .take(PAGE_ROWS)
                    .filter(|_| panel.category != DetailCategory::Process)
                    .map(|(name, value)| div().text_xs().child(format!("{name}：{value}"))),
            )
            .child(
                div()
                    .flex()
                    .gap_1()
                    .child(
                        Button::new("monitor-detail-prev")
                            .xsmall()
                            .label(tr(cx, M::PreviousPage))
                            .disabled(current == 0)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(p) = this
                                    .monitor_panel
                                    .as_mut()
                                    .filter(|p| Rc::ptr_eq(&p.ticket, &prev))
                                {
                                    p.page = p.page.saturating_sub(1);
                                    p.selected_process = None;
                                    p.ticket = Rc::new(());
                                    cx.notify();
                                }
                            })),
                    )
                    .child(div().text_xs().child(format!("{}/{}", current + 1, pages)))
                    .child(
                        Button::new("monitor-detail-next")
                            .xsmall()
                            .label(tr(cx, M::NextPage))
                            .disabled(current + 1 >= pages)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(p) = this
                                    .monitor_panel
                                    .as_mut()
                                    .filter(|p| Rc::ptr_eq(&p.ticket, &next))
                                {
                                    let n = p
                                        .detail_rows(i18n::active(cx).effective)
                                        .len()
                                        .div_ceil(PAGE_ROWS)
                                        .max(1);
                                    p.page = p.page.saturating_add(1).min(n - 1);
                                    p.selected_process = None;
                                    p.ticket = Rc::new(());
                                    cx.notify();
                                }
                            })),
                    ),
            )
            .into_any_element()
    }

    fn render_monitor_processes(
        &self,
        panel: &MonitorPanel,
        current: usize,
        cx: &Context<Self>,
    ) -> AnyElement {
        let locale = i18n::active(cx).effective;
        let label = |en, zh| match locale {
            Locale::English => en,
            Locale::SimplifiedChinese => zh,
        };
        let hot_ticket = panel.ticket.clone();
        let close_ticket = panel.ticket.clone();
        let processes = panel.filtered_processes();
        div()
            .flex()
            .flex_col()
            .gap_1()
            .children(panel.search.as_ref().map(Input::new))
            .child(
                Button::new("monitor-process-hot")
                    .xsmall()
                    .label(if panel.hot_only {
                        label("Show all", "显示全部")
                    } else {
                        label("Hot only", "只看热点")
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(p) = this
                            .monitor_panel
                            .as_mut()
                            .filter(|p| Rc::ptr_eq(&p.ticket, &hot_ticket))
                        {
                            p.hot_only = !p.hot_only;
                            p.page = 0;
                            p.selected_process = None;
                            p.ticket = Rc::new(());
                            cx.notify();
                        }
                    })),
            )
            .child(div().text_xs().child(label(
                "Captured top 80 processes; no arguments or signals",
                "已采集前 80 个进程；不读取参数或发送信号",
            )))
            .children(processes.is_empty().then(|| {
                div().text_xs().child(label(
                    "No matching captured processes",
                    "采集结果中无匹配进程",
                ))
            }))
            .children(
                processes
                    .into_iter()
                    .skip(current * PAGE_ROWS)
                    .take(PAGE_ROWS)
                    .map(|p| {
                        let ticket = panel.ticket.clone();
                        let target = panel.target;
                        let selected = p.clone();
                        div()
                            .flex()
                            .gap_1()
                            .items_center()
                            .child(div().flex_1().text_xs().child(format!(
                                "PID {} · {} · {} · CPU {:.1}% · MEM {:.1}%",
                                p.pid,
                                p.command.escape_debug(),
                                p.user.escape_debug(),
                                p.cpu_percent,
                                p.memory_percent
                            )))
                            .child(
                                Button::new(("monitor-process-detail", p.pid as usize))
                                    .xsmall()
                                    .label(label("Details", "详情"))
                                    .disabled(panel.request.is_some())
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if !window.is_window_active()
                                            || window.has_active_dialog(cx)
                                            || cx.has_active_drag()
                                            || this.monitor_target(cx).as_ref().map(|v| v.0)
                                                != Some(target)
                                        {
                                            return;
                                        }
                                        if let Some(p) = this.monitor_panel.as_mut().filter(|p| {
                                            Rc::ptr_eq(&p.ticket, &ticket)
                                                && p.request.is_none()
                                                && p.category == DetailCategory::Process
                                                && p.filtered_processes()
                                                    .into_iter()
                                                    .any(|row| row == &selected)
                                        }) {
                                            p.selected_process = Some(selected.clone());
                                            p.ticket = Rc::new(());
                                            cx.notify();
                                        }
                                    })),
                            )
                    }),
            )
            .children(panel.selected_process.as_ref().map(|p| {
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().text_xs().child(label(
                        "Captured process details (not a live identity)",
                        "已采集进程详情（非实时身份凭证）",
                    )))
                    .child(div().text_xs().child(format!(
                        "PID {} · PPID {} · {} · {}",
                        p.pid,
                        p.ppid,
                        p.user.escape_debug(),
                        p.command.escape_debug()
                    )))
                    .child(div().text_xs().child(format!(
                        "CPU {:.1}% · MEM {:.1}% · RSS {} KiB · {}",
                        p.cpu_percent,
                        p.memory_percent,
                        p.rss_bytes / 1024,
                        p.state.escape_debug()
                    )))
                    .child(div().text_xs().child(format!(
                        "{}: {}",
                        label("Observed start (seconds)", "采集启动时间（秒级）"),
                        p.observed_start
                    )))
                    .child(
                        Button::new("monitor-process-close-detail")
                            .xsmall()
                            .label(label("Close details", "关闭详情"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(p) = this
                                    .monitor_panel
                                    .as_mut()
                                    .filter(|p| Rc::ptr_eq(&p.ticket, &close_ticket))
                                {
                                    p.selected_process = None;
                                    p.ticket = Rc::new(());
                                    cx.notify();
                                }
                            })),
                    )
            }))
            .into_any_element()
    }
}

impl MonitorPanel {
    fn target_matches(&self, target: Option<Target>) -> bool {
        target == Some(self.target)
    }
    fn auto_due(&self, now: Instant) -> bool {
        self.request.is_none() && self.auto.is_some_and(|due| now >= due)
    }

    fn filtered_processes(&self) -> Vec<&Process> {
        self.detail.as_ref().map_or_else(Vec::new, |d| {
            filter_processes(&d.processes, &self.query, self.hot_only)
        })
    }

    fn detail_rows(&self, locale: Locale) -> Vec<(String, String)> {
        let Some(d) = self.detail.as_ref() else {
            return vec![];
        };
        let mib = |n: u64| format!("{:.0} MiB", n as f64 / 1048576.);
        let optional_num = |v: Option<f64>, unit: &str| {
            v.map(|n| format!("{n:.1} {unit}"))
                .unwrap_or_else(|| M::Unknown.text(locale).into())
        };
        let rate = |v: Option<f64>| {
            v.map(|n| format!("{:.1} KiB/s", n / 1024.))
                .unwrap_or_else(|| M::Unknown.text(locale).into())
        };
        let safe = |v: &str| v.escape_debug().to_string();
        let mut rows = Vec::new();
        match self.category {
            DetailCategory::CpuGpu => {
                rows.push((
                    M::MonitorCpuModel.text(locale).into(),
                    d.cpu_model
                        .as_deref()
                        .map(safe)
                        .unwrap_or_else(|| M::Unknown.text(locale).into()),
                ));
                rows.push((
                    M::MonitorPhysicalCores.text(locale).into(),
                    d.physical_cores
                        .map(|n| n.to_string())
                        .unwrap_or_else(|| M::MonitorUnknownVirtual.text(locale).into()),
                ));
                rows.push((
                    M::MonitorVirtualization.text(locale).into(),
                    if d.virtualized {
                        M::MonitorIdentified.text(locale)
                    } else {
                        M::MonitorNotIdentified.text(locale)
                    }
                    .into(),
                ));
                rows.push((
                    M::MonitorSockets.text(locale).into(),
                    d.cpu_sockets
                        .map(|n| n.to_string())
                        .unwrap_or_else(|| M::Unknown.text(locale).into()),
                ));
                rows.push((
                    M::MonitorCurrentFrequency.text(locale).into(),
                    optional_num(d.current_frequency_mhz, "MHz"),
                ));
                rows.push((
                    M::MonitorBaseFrequency.text(locale).into(),
                    optional_num(d.base_frequency_mhz, "MHz"),
                ));
                rows.push((
                    M::MonitorMaxFrequency.text(locale).into(),
                    optional_num(d.max_frequency_mhz, "MHz"),
                ));
                rows.push((
                    M::MonitorHighestSensor.text(locale).into(),
                    optional_num(d.highest_sensor_celsius, "°C"),
                ));
                if d.gpus.is_empty() {
                    rows.push((
                        "NVIDIA GPU".into(),
                        M::MonitorNoDataUnsupported.text(locale).into(),
                    ));
                }
                for g in &d.gpus {
                    rows.push((
                        format!("GPU {}", g.index),
                        format!(
                            "{} · {} {} · {} {} / {} · {} {} · {} {}",
                            safe(&g.name),
                            M::MonitorUtilization.text(locale),
                            optional_num(g.usage_percent, "%"),
                            M::MonitorGpuMemory.text(locale),
                            g.memory_used_bytes
                                .map(mib)
                                .unwrap_or_else(|| M::Unknown.text(locale).into()),
                            g.memory_total_bytes
                                .map(mib)
                                .unwrap_or_else(|| M::Unknown.text(locale).into()),
                            M::MonitorTemperature.text(locale),
                            optional_num(g.temperature_celsius, "°C"),
                            M::MonitorPower.text(locale),
                            optional_num(g.power_watts, "W")
                        ),
                    ));
                }
            }
            DetailCategory::Disk => {
                for m in &d.mounts {
                    rows.push((
                        format!("{} {}", M::MonitorMount.text(locale), safe(&m.mount_point)),
                        format!(
                            "{} · {} / {} · {} {} · {}%",
                            safe(&m.filesystem),
                            mib(m.used_bytes),
                            mib(m.total_bytes),
                            M::MonitorAvailable.text(locale),
                            mib(m.available_bytes),
                            m.usage_percent
                        ),
                    ));
                }
                for dev in &d.devices {
                    rows.push((
                        format!("{} {}", M::MonitorDevice.text(locale), safe(&dev.name)),
                        format!(
                            "{} · {} · {}",
                            safe(&dev.kind),
                            dev.size_bytes
                                .map(mib)
                                .unwrap_or_else(|| M::Unknown.text(locale).into()),
                            dev.model.as_deref().map(safe).unwrap_or_default()
                        ),
                    ));
                }
                for r in &self.disk_rates {
                    rows.push((
                        format!("I/O {}", safe(&r.name)),
                        format!(
                            "{} {} · {} {} · {} {}",
                            M::MonitorRead.text(locale),
                            rate(r.read_bytes_per_sec),
                            M::MonitorWrite.text(locale),
                            rate(r.write_bytes_per_sec),
                            M::MonitorBusyRate.text(locale),
                            optional_num(r.busy_percent, "%")
                        ),
                    ));
                }
            }
            DetailCategory::Network => {
                rows.push((
                    M::MonitorDefaultRoute.text(locale).into(),
                    d.primary_interface
                        .as_deref()
                        .map(safe)
                        .unwrap_or_else(|| M::Unknown.text(locale).into()),
                ));
                for (i, iface) in d.network.iter().enumerate() {
                    let r = self.net_rates.get(i).filter(|r| r.name == iface.name);
                    rows.push((
                        safe(&iface.name),
                        format!(
                            "{} · {} · {} · {} {} · {} {}",
                            iface
                                .state
                                .as_deref()
                                .map(safe)
                                .unwrap_or_else(|| M::Unknown.text(locale).into()),
                            iface
                                .speed_mbps
                                .map(|n| format!("{n} Mbps"))
                                .unwrap_or_else(|| M::Unknown.text(locale).into()),
                            if iface.addresses.is_empty() {
                                M::MonitorAddressUnknown.text(locale).into()
                            } else {
                                iface
                                    .addresses
                                    .iter()
                                    .map(|a| safe(a))
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            },
                            M::MonitorRx.text(locale),
                            rate(r.and_then(|r| r.rx_bytes_per_sec)),
                            M::MonitorTx.text(locale),
                            rate(r.and_then(|r| r.tx_bytes_per_sec))
                        ),
                    ));
                }
            }
            DetailCategory::Process => {
                for p in self.filtered_processes() {
                    rows.push((
                        format!("PID {} · {}", p.pid, safe(&p.command)),
                        format!(
                            "PPID {} · {} · CPU {:.1}% · MEM {:.1}% · RSS {} · {}",
                            p.ppid,
                            safe(&p.user),
                            p.cpu_percent,
                            p.memory_percent,
                            mib(p.rss_bytes),
                            safe(&p.state)
                        ),
                    ));
                }
            }
        }
        if rows.is_empty() {
            rows.push((
                M::OpsStatus.text(locale).into(),
                M::MonitorTargetUnsupported.text(locale).into(),
            ));
        }
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[::core::prelude::v1::test]
    fn monitor_exact_recipient_and_explicit_timer_stop() {
        let target = Target {
            tab: TabId(1),
            owner: EntityId::from(2),
            generation: 3,
            context: 4,
            close_epoch: 5,
        };
        let now = Instant::now();
        let mut p = MonitorPanel {
            ticket: Rc::new(()),
            target,
            endpoint: "fixture".into(),
            request: None,
            detailed: false,
            detail: None,
            disk_rates: vec![],
            net_rates: vec![],
            category: DetailCategory::CpuGpu,
            page: 0,
            search: None,
            query: String::new(),
            hot_only: false,
            selected_process: None,
            auto: None,
            snapshot: None,
            cpu_usage: None,
            notice: None,
        };
        assert!(p.target_matches(Some(target)));
        for stale in [
            Target {
                tab: TabId(6),
                ..target
            },
            Target {
                owner: EntityId::from(7),
                ..target
            },
            Target {
                generation: 8,
                ..target
            },
            Target {
                context: 9,
                ..target
            },
            Target {
                close_epoch: 10,
                ..target
            },
        ] {
            assert!(!p.target_matches(Some(stale)));
        }
        assert!(!p.target_matches(None));
        assert!(!p.auto_due(now + REFRESH_DELAY));
        p.auto = Some(now + REFRESH_DELAY);
        assert!(!p.auto_due(now));
        assert!(p.auto_due(now + REFRESH_DELAY));
        p.auto = None;
        assert!(!p.auto_due(now + REFRESH_DELAY));
    }
}
