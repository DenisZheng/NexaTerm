//! Experimental, explicit external RDP/VNC launcher. This surface never
//! creates a terminal pane, an SSH connection or credential. Saved templates
//! remain inert metadata until a fresh explicit runner review.
use super::*;
mod saved;
use gpui_kit::component::{
    WindowExt,
    input::{Input, InputEvent},
};
use saved::{Saved, confirmed_saved};
use session_core::external_desktop::{
    LaunchError, LaunchPlan, Protocol, ReviewedLaunch, RunnerKind, RunnerProbe, RunnerProcess,
    RunnerState, TigerVncVersion, prepare_launch, probe_runners,
};
use std::{
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
        mpsc::{self, Receiver, Sender, TryRecvError},
    },
    thread,
};

#[derive(Clone, Copy, Eq, PartialEq)]
struct Owner {
    tab: Option<TabId>,
    pane: Option<(EntityId, u64)>,
    files_context: u64,
    close_epoch: u64,
    window: WindowId,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Raw {
    protocol: Option<Protocol>,
    selected: Option<usize>,
    tiger_version: Option<TigerVncVersion>,
    host: String,
    port: String,
}

impl Raw {
    fn port(&self) -> Option<u16> {
        if self.port.is_empty()
            || self.port.len() > 5
            || !self.port.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        self.port.parse::<u16>().ok().filter(|value| *value != 0)
    }
}

struct Review {
    ticket: Rc<()>,
    raw: Raw,
    plan: LaunchPlan,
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

const PENDING_ADMISSION: u8 = 0;
const ADMITTED: u8 = 1;
const CANCELLED_ADMISSION: u8 = 2;

#[derive(Default)]
struct Admission {
    state: AtomicU8,
    cancel_revision: AtomicU64,
    abandoned: AtomicBool,
}
impl Admission {
    fn admit(&self) -> bool {
        self.state
            .compare_exchange(
                PENDING_ADMISSION,
                ADMITTED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }
    fn request_cancel(&self) -> u64 {
        let revision = self.cancel_revision.fetch_add(1, Ordering::AcqRel) + 1;
        let _ = self.state.compare_exchange(
            PENDING_ADMISSION,
            CANCELLED_ADMISSION,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        revision
    }
    fn cancel_revision(&self) -> u64 {
        self.cancel_revision.load(Ordering::Acquire)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Receipt {
    Admitting,
    CancelRequested,
    CancelledBeforeStart,
    StartFailed(LaunchError),
    Process(RunnerState),
    ControlError(LaunchError),
    WorkerLost,
}
impl Receipt {
    fn terminal(self) -> bool {
        matches!(self, Self::CancelledBeforeStart | Self::StartFailed(_))
            || matches!(self, Self::Process(state) if process_finished(state))
    }
}
fn process_finished(state: RunnerState) -> bool {
    !matches!(
        state,
        RunnerState::ProcessRunning | RunnerState::HandoffPending
    )
}

#[derive(Clone, Copy)]
struct Event {
    receipt: Receipt,
    cancel_ack: u64,
}

trait ChildOwner {
    fn poll(&mut self) -> Result<RunnerState, LaunchError>;
    fn cancel(&mut self) -> Result<RunnerState, LaunchError>;
}
impl ChildOwner for RunnerProcess {
    fn poll(&mut self) -> Result<RunnerState, LaunchError> {
        RunnerProcess::poll(self)
    }
    fn cancel(&mut self) -> Result<RunnerState, LaunchError> {
        RunnerProcess::cancel(self)
    }
}

// No spawning in the renderer. The consumed approval and exact child are
// exclusively held by this worker, not GPUI. Closing before the admission CAS
// provably cannot start the launcher. After admission, cancelling only requests
// cancellation of this one child; an external handoff might already happen.
fn drive_worker<P: ChildOwner>(
    gate: Arc<Admission>,
    receipts: Sender<Event>,
    start: impl FnOnce() -> Result<P, LaunchError>,
) {
    if !gate.admit() || gate.cancel_revision() != 0 {
        let _ = receipts.send(Event {
            receipt: Receipt::CancelledBeforeStart,
            cancel_ack: gate.cancel_revision(),
        });
        return;
    }
    let mut child = match start() {
        Ok(child) => child,
        Err(error) => {
            let _ = receipts.send(Event {
                receipt: Receipt::StartFailed(error),
                cancel_ack: gate.cancel_revision(),
            });
            return;
        }
    };
    let mut previous = None;
    let mut cancel_ack = 0;
    loop {
        if gate.abandoned.load(Ordering::Acquire) {
            // Drop/forced window exit: best-effort stop exact child only. Normal
            // window close waits for a definitive receipt (or explicit Unknown
            // acknowledgement); never deliberately abandon a pending child.
            let _ = child.cancel();
            break;
        }
        let revision = gate.cancel_revision();
        let cancelling = revision != cancel_ack;
        let result = if cancelling {
            cancel_ack = revision;
            child.cancel()
        } else {
            child.poll()
        };
        let receipt = match result {
            Ok(state) => Receipt::Process(state),
            Err(error) => Receipt::ControlError(error),
        };
        if cancelling || previous != Some(receipt) {
            if receipts
                .send(Event {
                    receipt,
                    cancel_ack,
                })
                .is_err()
            {
                let _ = child.cancel();
                break;
            }
            previous = Some(receipt);
        }
        if receipt.terminal() {
            break;
        }
        // No automatic relaunch or cancel retry. After an OS control error,
        // continue observing; a fresh user cancel can explicitly retry.
        thread::sleep(Duration::from_millis(80));
    }
}

struct Worker {
    gate: Arc<Admission>,
    receipts: Receiver<Event>,
    receipt: Receipt,
    pending_cancel: Option<u64>,
}
impl Worker {
    fn start(plan: ReviewedLaunch) -> std::io::Result<Self> {
        Self::spawn(move || plan.start())
    }
    fn spawn<P: ChildOwner + 'static>(
        start: impl FnOnce() -> Result<P, LaunchError> + Send + 'static,
    ) -> std::io::Result<Self> {
        let gate = Arc::new(Admission::default());
        let worker_gate = gate.clone();
        let (tx, receipts) = mpsc::channel();
        thread::Builder::new()
            .name("nexaterm-external-desktop".into())
            .spawn(move || drive_worker(worker_gate, tx, start))?;
        Ok(Self {
            gate,
            receipts,
            receipt: Receipt::Admitting,
            pending_cancel: None,
        })
    }
    fn poll(&mut self) -> bool {
        let old = self.receipt;
        loop {
            match self.receipts.try_recv() {
                Ok(Event {
                    receipt,
                    cancel_ack,
                }) => {
                    // Exact cancel acknowledgement: an observation queued for
                    // the preceding request cannot hide the current pending
                    // cancellation or a failed stop. Natural terminal results
                    // remain sufficient to prove the owned launcher ended.
                    if receipt.terminal() {
                        self.pending_cancel = None;
                        self.receipt = receipt;
                    } else if let Some(revision) = self.pending_cancel {
                        if cancel_ack >= revision {
                            self.pending_cancel = None;
                            self.receipt = receipt;
                        }
                    } else if !matches!(self.receipt, Receipt::ControlError(_))
                        || matches!(receipt, Receipt::ControlError(_))
                    {
                        self.receipt = receipt;
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if !self.receipt.terminal() {
                        self.receipt = Receipt::WorkerLost;
                        self.pending_cancel = None;
                    }
                    break;
                }
            }
        }
        old != self.receipt
    }
    fn request_cancel(&mut self) {
        if !self.receipt.terminal()
            && self.receipt != Receipt::WorkerLost
            && self.receipt != Receipt::CancelRequested
        {
            self.pending_cancel = Some(self.gate.request_cancel());
            self.receipt = Receipt::CancelRequested;
        }
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.gate.abandoned.store(true, Ordering::Release);
        self.gate.request_cancel();
    }
}

struct Run {
    ticket: Rc<()>,
    endpoint: String,
    runner: RunnerKind,
    executable: String,
    application: Option<String>,
    worker: Option<Worker>,
    local_error: bool,
}
impl Run {
    fn receipt(&self) -> Receipt {
        self.worker
            .as_ref()
            .map_or(Receipt::WorkerLost, |worker| worker.receipt)
    }
    fn can_dismiss(&self) -> bool {
        self.local_error || self.receipt().terminal() || self.receipt() == Receipt::WorkerLost
    }
    fn request_cancel(&mut self) {
        if let Some(worker) = &mut self.worker {
            worker.request_cancel();
        }
    }
}

pub(super) struct ExternalDesktopPanel {
    ticket: Rc<()>,
    owner: Owner,
    choice_epoch: Rc<()>,
    saved: Option<Saved>,
    scope: FocusHandle,
    host: Entity<InputState>,
    port: Entity<InputState>,
    protocol: Option<Protocol>,
    selected: Option<usize>,
    tiger_version: Option<TigerVncVersion>,
    probing: Option<Receiver<Vec<RunnerProbe>>>,
    probes: Vec<RunnerProbe>,
    review: Option<Review>,
    run: Option<Run>,
    notice: Option<String>,
    _subscriptions: Vec<Subscription>,
}
impl ExternalDesktopPanel {
    fn raw(&self, cx: &App) -> Raw {
        if let Some(draft) = self.saved.as_ref().and_then(Saved::draft) {
            return Raw {
                protocol: Some(draft.protocol()),
                selected: self.selected,
                tiger_version: self.tiger_version,
                host: draft.host().into(),
                port: draft.port().to_string(),
            };
        }
        Raw {
            protocol: self.protocol,
            selected: self.selected,
            tiger_version: self.tiger_version,
            host: self.host.read(cx).value().to_string(),
            port: self.port.read(cx).value().to_string(),
        }
    }
    fn composing(&self, cx: &App) -> bool {
        if self.saved.is_some() {
            return false;
        }
        self.host.read(cx).is_composing() || self.port.read(cx).is_composing()
    }
}

fn path_reviewable(path: &std::path::Path) -> bool {
    path.is_absolute()
        && path
            .to_str()
            .is_some_and(|s| !s.chars().any(char::is_control))
}
fn reviewable_runner(runner: &RunnerProbe) -> bool {
    runner.present()
        && path_reviewable(runner.executable())
        && runner.application().is_none_or(path_reviewable)
}

fn runner_label(kind: RunnerKind) -> &'static str {
    match kind {
        RunnerKind::WindowsMstsc => "Windows MSTSC（外部）",
        RunnerKind::MacWindowsApp => "macOS Windows App（交接）",
        RunnerKind::MacMicrosoftRemoteDesktop => "macOS Microsoft Remote Desktop（交接）",
        RunnerKind::LinuxFreeRdpX11 => "Linux FreeRDP（X11）",
        RunnerKind::LinuxFreeRdpWayland => "Linux FreeRDP（Wayland）",
        RunnerKind::TigerVnc => "TigerVNC（人工确认版本及来源）",
    }
}
fn security_label(kind: RunnerKind) -> &'static str {
    match kind {
        RunnerKind::WindowsMstsc => {
            "独立客户端由系统提示凭据；严格服务端认证、启用 CredSSP、禁资源共享。不会将 NexaTerm 凭据交给客户端。"
        }
        RunnerKind::MacWindowsApp | RunnerKind::MacMicrosoftRemoteDesktop => {
            "仅向明确安装的 App 交接无密码 .rdp，认证及窗口由外部 App 控制。open 成功不是已连接；无法从 NexaTerm 关闭该 App 的会话。"
        }
        RunnerKind::LinuxFreeRdpX11 | RunnerKind::LinuxFreeRdpWayland => {
            "固定 NLA、证书不匹配即拒绝、禁剪贴板/驱动器/音频。不提供 GUI 凭据提示；必须有有效图形 DISPLAY/Wayland 及真实本地控制台，否则拒绝启动。"
        }
        RunnerKind::TigerVnc => {
            "只允许已确认的 TigerVNC 1.15/1.16，固定 X509Vnc / X509Plain、禁低安全认证回退、禁剪贴板/主选择/自动重连。旧 VNC 服务器若不支持则不可用；非通用 RealVNC 参数。"
        }
    }
}

fn version_label(version: TigerVncVersion) -> &'static str {
    match version {
        TigerVncVersion::V1_15 => "已确认 1.15.x",
        TigerVncVersion::V1_16 => "已确认 1.16.x",
    }
}

fn error_label(error: LaunchError) -> &'static str {
    match error {
        LaunchError::InvalidHost => {
            "主机无效或该 runner 的地址格式暂不支持（TigerVNC 首版仅 DNS/IPv4）。"
        }
        LaunchError::InvalidPort => "端口必须为 1–65535 的十进制数字。",
        LaunchError::UnsupportedPlatform => "当前平台不支持该外部 runner。",
        LaunchError::UnsupportedTigerVncVersion => {
            "必须明确确认 TigerVNC 安装来源与 1.15/1.16 版本。"
        }
        LaunchError::RunnerUnavailable => "未找到明确选择的外部客户端；没有自动回退。",
        LaunchError::RunnerChanged => "客户端路径或文件身份已变化；取消本计划，重新探测并审核。",
        LaunchError::LocalDisplayUnavailable => {
            "缺少该客户端的本地图形 DISPLAY / Wayland 环境；未启动。"
        }
        LaunchError::CredentialPromptUnavailable => {
            "FreeRDP 此版本不支持无本地控制台的 GUI 凭据提示；未启动。"
        }
        LaunchError::ConfigCreationFailed => "无法安全创建临时 RDP 配置；未启动。",
        LaunchError::SpawnFailed => "外部客户端启动失败；不会自动重试或回退。",
        LaunchError::ProcessStatusFailed => "无法取得所持有子进程状态；连接及退出情况未知。",
        LaunchError::ProcessCloseFailed => {
            "无法关闭所持有子进程；仍保留所有权，请重试取消或等待其退出。"
        }
    }
}
fn receipt_label(receipt: Receipt) -> String {
    match receipt {
        Receipt::Admitting => "提交启动请求中；尚未确认外部进程存在。".into(),
        Receipt::CancelRequested => {
            "已请求取消；若已进入启动阶段，外部程序可能已经打开，等待准确回执。".into()
        }
        Receipt::CancelledBeforeStart => "启动前已取消；未创建外部进程。".into(),
        Receipt::StartFailed(e) => error_label(e).into(),
        Receipt::ControlError(e) => error_label(e).into(),
        Receipt::WorkerLost => "启动管理回执丢失，外部客户端状态未知；请在外部客户端检查。".into(),
        Receipt::Process(RunnerState::ProcessRunning) => {
            "所持有的本地外部进程仍在运行；不代表远端已连接或认证。".into()
        }
        Receipt::Process(RunnerState::ProcessExited { code, success }) => format!(
            "所持有的本地启动/客户端进程已退出（{}，退出码 {}）；无法据此判断远端认证/连接/断开或其后代进程。",
            if success { "正常" } else { "异常" },
            code.map_or("无".into(), |v| v.to_string())
        ),
        Receipt::Process(RunnerState::ProcessCancelled) => {
            "仅已取消并回收所持有的本地子进程；可能已交接到独立客户端，远端状态未知。".into()
        }
        Receipt::Process(RunnerState::HandoffPending) => {
            "正在向所选 macOS 外部 App 交接；尚未得到 open 结果。".into()
        }
        Receipt::Process(RunnerState::HandoffSubmitted) => {
            "open 已正常退出，交接已提交；不代表 App 已连通或认证。请在外部 App 操作与关闭。".into()
        }
        Receipt::Process(RunnerState::HandoffFailed { code }) => format!(
            "open 子进程失败（退出码 {}）；不切换其他 App。远端状态未知。",
            code.map_or("无".into(), |v| v.to_string())
        ),
        Receipt::Process(RunnerState::HandoffUnknown) => {
            "已取消所持有的 open 子进程；交接可能已发生。不会终止整个 Mac App，请在外部 App 检查。"
                .into()
        }
    }
}

impl Workspace {
    pub(super) fn launcher_panel_open(&self) -> bool {
        self.telnet_setup.is_some()
            || self.protocol_catalog.is_some()
            || self.external_desktop.is_some()
            || self.x11_setup_open()
            || self.ui_settings_dialog.is_some()
            || self.local_profiles_setup.is_some()
    }
    fn external_owner(&self, w: &Window, cx: &App) -> Owner {
        Owner {
            tab: self.active_tab,
            pane: self
                .active_pane()
                .map(|p| (p.entity_id(), p.read(cx).quick_search_generation())),
            files_context: self.files_context,
            close_epoch: self.close_epoch,
            window: w.window_handle().window_id(),
        }
    }
    pub(super) fn can_open_external_desktop(&self, w: &mut Window, cx: &mut App) -> bool {
        !self.launcher_panel_open()
            && self.launcher_surface_clear(cx)
            && w.is_window_active()
            && !w.has_active_dialog(cx)
            && !cx.has_active_drag()
    }
    pub(super) fn open_external_desktop(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if !self.can_open_external_desktop(w, cx) {
            return;
        }
        self.cancel_pending_jump_reviews(cx);
        self.cancel_pending_telnet_reviews(cx);
        self.profiles.invalidate_organizer_drag();
        let owner = self.external_owner(w, cx);
        let ticket = Rc::new(());
        let scope = cx.focus_handle();
        let host = cx
            .new(|cx| InputState::new(w, cx).placeholder("主机名 / IP（不含用户名、URL 或端口）"));
        let port = cx.new(|cx| InputState::new(w, cx).placeholder("先选择协议"));
        let mut subscriptions = Vec::new();
        for field in [&host, &port] {
            let token = ticket.clone();
            subscriptions.push(cx.subscribe(field, move |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) && this.external_matches(&token) {
                    this.invalidate_external_review(cx);
                }
            }));
        }
        let focus_token = ticket.clone();
        subscriptions.push(cx.on_focus_out(&scope, w, move |this, _, _, cx| {
            if this.external_matches(&focus_token) {
                this.invalidate_external_review(cx);
                this.invalidate_saved_external(cx);
            }
        }));
        let (tx, rx) = mpsc::channel();
        let probe_started = thread::Builder::new()
            .name("nexaterm-runner-probe".into())
            .spawn(move || {
                let _ = tx.send(probe_runners());
            })
            .is_ok();
        self.external_desktop = Some(ExternalDesktopPanel {
            ticket: ticket.clone(),
            owner,
            choice_epoch: Rc::new(()),
            saved: None,
            scope: scope.clone(),
            host,
            port,
            protocol: None,
            selected: None,
            tiger_version: None,
            probing: probe_started.then_some(rx),
            probes: Vec::new(),
            review: None,
            run: None,
            notice: (!probe_started)
                .then(|| "无法启动客户端路径探测；没有启动任何外部程序。".into()),
            _subscriptions: subscriptions,
        });
        let weak = cx.weak_entity();
        w.defer(cx, move |w, cx| {
            if w.is_window_active()
                && weak
                    .upgrade()
                    .is_some_and(|v| v.read(cx).external_matches(&ticket))
            {
                scope.focus(w, cx);
            }
        });
        cx.notify();
    }
    fn external_matches(&self, ticket: &Rc<()>) -> bool {
        self.external_desktop
            .as_ref()
            .is_some_and(|p| Rc::ptr_eq(&p.ticket, ticket))
    }
    fn external_setup_live(&self, ticket: &Rc<()>, w: &mut Window, cx: &mut App) -> bool {
        self.external_desktop.as_ref().is_some_and(|panel| {
            Rc::ptr_eq(&panel.ticket, ticket)
                && panel.run.is_none()
                && panel.owner == self.external_owner(w, cx)
                && panel.scope.contains_focused(w, cx)
                && !panel.composing(cx)
                && self.telnet_setup.is_none()
                && self.launcher_surface_clear(cx)
                && w.is_window_active()
                && !w.has_active_dialog(cx)
                && !cx.has_active_drag()
        })
    }
    fn invalidate_external_review(&mut self, cx: &mut Context<Self>) {
        if let Some(panel) = self.external_desktop.as_mut()
            && panel.review.take().is_some()
        {
            panel.notice = Some("审核已失效；未启动任何外部客户端。".into());
            cx.notify();
        }
    }
    pub(super) fn retire_external_setup(&mut self, cx: &mut Context<Self>) {
        // Focus/tab changes before admission retire the plan; once the user
        // explicitly consumed it, external client focus is expected and the
        // exact process/receipt must remain available independently.
        if self
            .external_desktop
            .as_ref()
            .is_some_and(|p| p.run.is_none())
        {
            self.external_desktop = None;
            cx.notify();
        }
    }
    pub(super) fn poll_external_desktop(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some(panel) = self.external_desktop.as_mut() else {
            return;
        };
        if let Some(run) = &mut panel.run {
            if let Some(worker) = &mut run.worker
                && worker.poll()
            {
                cx.notify();
            }
            return;
        }
        if let Some(receiver) = &panel.probing {
            match receiver.try_recv() {
                Ok(probes) => {
                    panel.probing = None;
                    panel.probes = probes;
                    cx.notify();
                }
                Err(TryRecvError::Disconnected) => {
                    panel.probing = None;
                    panel.notice = Some("路径探测未完成；未启动。".into());
                    cx.notify();
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        let Some(panel) = self.external_desktop.as_ref() else {
            return;
        };
        if panel.owner != self.external_owner(w, cx)
            || self.telnet_setup.is_some()
            || !self.launcher_surface_clear(cx)
            || !w.is_window_active()
            || w.has_active_dialog(cx)
            || cx.has_active_drag()
        {
            self.retire_external_setup(cx);
            return;
        }
        if panel.composing(cx) || !panel.scope.contains_focused(w, cx) {
            self.invalidate_external_review(cx);
            self.invalidate_saved_external(cx);
            return;
        }
        self.poll_saved_external(cx);
    }
    fn prepare_external_review(&mut self, ticket: &Rc<()>, w: &mut Window, cx: &mut Context<Self>) {
        if !self.external_setup_live(ticket, w, cx) {
            return;
        }
        let panel = self.external_desktop.as_mut().unwrap();
        if panel.review.is_some() || panel.probing.is_some() || !panel.saved_ready() {
            return;
        }
        let raw = panel.raw(cx);
        let result = raw.port().ok_or(LaunchError::InvalidPort).and_then(|port| {
            let runner = raw
                .selected
                .and_then(|i| panel.probes.get(i))
                .filter(|runner| {
                    Some(runner.kind().protocol()) == raw.protocol
                        && reviewable_runner(runner)
                        && panel.accepts_saved_runner(runner.kind())
                })
                .ok_or(LaunchError::RunnerUnavailable)?;
            prepare_launch(runner, &raw.host, port, raw.tiger_version)
        });
        match result {
            Ok(plan)
                if path_reviewable(plan.executable())
                    && plan.application().is_none_or(path_reviewable) =>
            {
                panel.scope.focus(w, cx);
                panel.review = Some(Review {
                    ticket: Rc::new(()),
                    raw,
                    plan,
                });
                panel.notice = None;
            }
            Ok(_) => {
                panel.notice = Some("客户端实际路径无法无损审核；未启动。".into());
            }
            Err(e) => {
                panel.notice = Some(error_label(e).into());
            }
        }
        cx.notify();
    }
    fn start_reviewed_external(
        &mut self,
        ticket: &Rc<()>,
        review: &Rc<()>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.external_matches(ticket)
            || !self
                .external_desktop
                .as_ref()
                .and_then(|panel| panel.review.as_ref())
                .is_some_and(|r| Rc::ptr_eq(&r.ticket, review))
        {
            return;
        }
        if !self.external_setup_live(ticket, w, cx)
            || self.external_desktop.as_ref().is_none_or(|p| {
                p.review.as_ref().is_none_or(|r| {
                    !same_review(&r.ticket, review, &r.raw, &p.raw(cx), p.composing(cx))
                })
            })
        {
            self.invalidate_external_review(cx);
            return;
        }
        let panel = self.external_desktop.as_mut().unwrap();
        let review = panel.review.take().unwrap();
        let endpoint = review.plan.endpoint();
        let executable = review.plan.executable().display().to_string();
        let application = review
            .plan
            .application()
            .map(|path| path.display().to_string());
        let runner = review.plan.kind();
        if let Some(saved) = panel.saved.take() {
            let valid = match saved {
                Saved::Selected { prepared, .. } => confirmed_saved(prepared, &review.raw, runner),
                _ => false,
            };
            if !valid {
                panel.saved = Some(Saved::Failed);
                panel.reset_choices();
                panel.probing = None;
                panel.probes.clear();
                panel.notice =
                    Some("保存模板已变化或不可核对；未启动外部客户端，请重新选择。".into());
                cx.notify();
                return;
            }
        }
        let worker = Worker::start(review.plan.confirm()).ok();
        panel.run = Some(Run {
            ticket: Rc::new(()),
            endpoint,
            runner,
            executable,
            application,
            local_error: worker.is_none(),
            worker,
        });
        panel.notice = None;
        cx.notify();
    }
    fn external_run_matches(&self, panel: &Rc<()>, run: &Rc<()>) -> bool {
        self.external_desktop.as_ref().is_some_and(|p| {
            Rc::ptr_eq(&p.ticket, panel)
                && p.run.as_ref().is_some_and(|r| Rc::ptr_eq(&r.ticket, run))
        })
    }
    fn cancel_external_run(&mut self, panel: &Rc<()>, run: &Rc<()>, cx: &mut Context<Self>) {
        if !self.external_run_matches(panel, run) {
            return;
        }
        let run = self
            .external_desktop
            .as_mut()
            .unwrap()
            .run
            .as_mut()
            .unwrap();
        run.request_cancel();
        cx.notify();
    }
    fn dismiss_external_run(&mut self, panel: &Rc<()>, run: &Rc<()>, cx: &mut Context<Self>) {
        if self.external_run_matches(panel, run)
            && self
                .external_desktop
                .as_ref()
                .and_then(|p| p.run.as_ref())
                .is_some_and(Run::can_dismiss)
        {
            self.external_desktop = None;
            cx.notify();
        }
    }
    pub(super) fn guard_external_desktop_close(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(panel) = self.external_desktop.as_mut() else {
            return true;
        };
        if let Some(run) = &mut panel.run {
            if let Some(worker) = &mut run.worker {
                worker.poll();
            }
            // Unknown worker ownership must be explicitly acknowledged, rather
            // than clearing the panel and treating it as safely cancelled.
            if !run.local_error && run.receipt() == Receipt::WorkerLost {
                cx.notify();
                return false;
            }
            if !run.can_dismiss() {
                run.request_cancel();
                cx.notify();
                return false;
            }
        }
        self.external_desktop = None;
        cx.notify();
        true
    }

    pub(super) fn render_external_desktop(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let p = self.external_desktop.as_ref()?;
        let ticket = p.ticket.clone();
        let mut d=div().id("experimental-external-desktop").flex_1().min_h(px(0.)).overflow_y_scroll().flex().flex_col().gap_2().p_2().track_focus(&p.scope)
            .child(div().text_sm().child("外部远程桌面（实验性）"))
            .child(div().text_xs().whitespace_normal().child("只启动明确选择的本机外部客户端；不是内置 RDP/VNC、终端窗格或 SSH。无密码/私钥/任意命令参数，不自动回退。"));
        if let Some(run) = &p.run {
            let cancel_panel = ticket.clone();
            let cancel_run = run.ticket.clone();
            let close_panel = ticket.clone();
            let close_run = run.ticket.clone();
            d = d
                .child(
                    div()
                        .text_xs()
                        .whitespace_normal()
                        .child(format!("已审核目标：{}", run.endpoint)),
                )
                .child(
                    div()
                        .text_xs()
                        .whitespace_normal()
                        .child(runner_label(run.runner)),
                )
                .child(
                    div()
                        .text_xs()
                        .whitespace_normal()
                        .child(run.executable.clone()),
                )
                .children(
                    run.application
                        .as_ref()
                        .map(|app| div().text_xs().whitespace_normal().child(app.clone())),
                )
                .child(
                    div()
                        .text_xs()
                        .whitespace_normal()
                        .child(if run.local_error {
                            "无法创建后台启动 worker；未启动。".into()
                        } else {
                            receipt_label(run.receipt())
                        }),
                );
            if run.can_dismiss() {
                d = d.child(
                    Button::new("external-desktop-dismiss")
                        .small()
                        .label(
                            if !run.local_error && run.receipt() == Receipt::WorkerLost {
                                "确认状态未知并关闭记录"
                            } else {
                                "关闭启动记录"
                            },
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.dismiss_external_run(&close_panel, &close_run, cx)
                        })),
                );
            } else {
                d = d.child(
                    Button::new("external-desktop-cancel-owned")
                        .small()
                        .label("取消所持有的启动/客户端进程")
                        .disabled(run.receipt() == Receipt::CancelRequested)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.cancel_external_run(&cancel_panel, &cancel_run, cx)
                        })),
                );
            }
            return Some(d.into_any_element());
        }
        if let Some(r) = &p.review {
            if let Some(Saved::Selected { label, .. }) = &p.saved {
                d = d.child(
                    div()
                        .text_xs()
                        .child(format!("本机模板：{label}；启动前再次核对目录。")),
                );
            }
            let confirm_panel = ticket.clone();
            let confirm = r.ticket.clone();
            let edit_panel = ticket.clone();
            let edit = r.ticket.clone();
            d=d.child(div().text_xs().whitespace_normal().child(format!("审核目标：{}",r.plan.endpoint())))
                .child(div().text_xs().whitespace_normal().child(runner_label(r.plan.kind())))
                .child(div().text_xs().whitespace_normal().child(format!("绝对程序：{}",r.plan.executable().display())))
                .children(r.plan.application().map(|app|div().text_xs().whitespace_normal().child(format!("绝对 App：{}",app.display()))))
                .children(r.plan.tiger_version().map(|version|div().text_xs().whitespace_normal().child(version_label(version))))
                .child(div().text_xs().whitespace_normal().child(security_label(r.plan.kind())))
                .child(div().text_xs().whitespace_normal().child("请确认客户端来源可信、绝对路径及目标正确；认证由外部客户端负责。本应用无法验证远端是否真的连接。"))
                .child(Button::new("external-desktop-confirm").small().primary().label("确认并启动此外部客户端")
                    .on_click(cx.listener(move|this,_,w,cx|this.start_reviewed_external(&confirm_panel,&confirm,w,cx))))
                .child(Button::new("external-desktop-edit").small().label("撤销审核，修改参数")
                    .on_click(cx.listener(move|this,_,_,cx|{
                        if this.external_matches(&edit_panel) && this.external_desktop.as_ref().and_then(|p|p.review.as_ref()).is_some_and(|r|Rc::ptr_eq(&r.ticket,&edit)){this.invalidate_external_review(cx);}
                    })));
        } else {
            d = d.child(self.render_saved_external(p, cx));
            if p.saved.is_none() {
                d = d
                    .child(
                        div()
                            .text_xs()
                            .whitespace_normal()
                            .child("协议（必须再明确选择 runner）"),
                    )
                    .child(div().flex().gap_1().children(
                        [Protocol::Rdp, Protocol::Vnc].into_iter().enumerate().map(
                            |(i, protocol)| {
                                let token = ticket.clone();
                                let epoch = p.choice_epoch.clone();
                                Button::new(("external-desktop-protocol", i))
                                    .small()
                                    .label(if protocol == Protocol::Rdp {
                                        "RDP"
                                    } else {
                                        "VNC"
                                    })
                                    .selected(p.protocol == Some(protocol))
                                    .on_click(cx.listener(move |this, _, w, cx| {
                                        if this.external_setup_live(&token, w, cx)
                                            && let Some(p) = &mut this.external_desktop
                                            && p.review.is_none()
                                            && p.saved.is_none()
                                            && Rc::ptr_eq(&p.choice_epoch, &epoch)
                                            && p.protocol != Some(protocol)
                                        {
                                            p.protocol = Some(protocol);
                                            p.reset_choices();
                                            p.notice = None;
                                            p.port.update(cx, |field, cx| {
                                                field.set_value(
                                                    if protocol == Protocol::Rdp {
                                                        "3389"
                                                    } else {
                                                        "5900"
                                                    },
                                                    w,
                                                    cx,
                                                )
                                            });
                                            cx.notify();
                                        }
                                    }))
                            },
                        ),
                    ))
                    .child(div().text_xs().whitespace_normal().child("主机 / 端口"))
                    .child(Input::new(&p.host))
                    .child(Input::new(&p.port));
            }
            if p.saved_ready() {
                if p.probing.is_some() {
                    d = d.child(
                        div()
                            .text_xs()
                            .whitespace_normal()
                            .child("正在探测固定安装路径（不会执行任何客户端）。"),
                    );
                }
                let mut listed = false;
                for (i, runner) in p
                    .probes
                    .iter()
                    .enumerate()
                    .filter(|(_, runner)| Some(runner.kind().protocol()) == p.protocol)
                {
                    listed = true;
                    let token = ticket.clone();
                    let epoch = p.choice_epoch.clone();
                    d = d.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(div().text_xs().whitespace_normal().child(format!(
                                "{}：{}",
                                runner_label(runner.kind()),
                                if reviewable_runner(runner) {
                                    "路径存在，尚未验证版本/连通性"
                                } else {
                                    "未找到 / 路径不可完整审核"
                                }
                            )))
                            .child(
                                div()
                                    .text_xs()
                                    .whitespace_normal()
                                    .child(runner.executable().display().to_string()),
                            )
                            .children(runner.application().map(|app| {
                                div()
                                    .text_xs()
                                    .whitespace_normal()
                                    .child(app.display().to_string())
                            }))
                            .child(
                                Button::new(("external-desktop-runner", i))
                                    .small()
                                    .label("选择此已知类型及路径")
                                    .disabled(
                                        !reviewable_runner(runner)
                                            || !p.accepts_saved_runner(runner.kind()),
                                    )
                                    .selected(p.selected == Some(i))
                                    .on_click(cx.listener(move |this, _, w, cx| {
                                        if this.external_setup_live(&token, w, cx)
                                            && let Some(p) = &mut this.external_desktop
                                            && p.review.is_none()
                                            && p.probing.is_none()
                                            && Rc::ptr_eq(&p.choice_epoch, &epoch)
                                            && p.probes.get(i).is_some_and(|r| {
                                                Some(r.kind().protocol()) == p.protocol
                                                    && reviewable_runner(r)
                                                    && p.accepts_saved_runner(r.kind())
                                            })
                                        {
                                            p.selected = Some(i);
                                            p.tiger_version = None;
                                            p.notice = None;
                                            cx.notify();
                                        }
                                    })),
                            ),
                    );
                }
                if p.probing.is_none()
                    && p.saved
                        .as_ref()
                        .and_then(Saved::draft)
                        .is_some_and(|draft| draft.desired_runner().is_some())
                    && !p.probes.iter().any(|runner| {
                        p.accepts_saved_runner(runner.kind()) && reviewable_runner(runner)
                    })
                {
                    d = d.child("模板指定的客户端不可用；不会改选其他客户端。");
                }
                if !listed && p.probing.is_none() && p.protocol.is_some() {
                    d = d.child(
                        div()
                            .text_xs()
                            .whitespace_normal()
                            .child("此平台没有可列出的已知 runner 路径；不会启动其他程序。"),
                    );
                }
                if p.selected
                    .and_then(|i| p.probes.get(i))
                    .is_some_and(|r| r.kind() == RunnerKind::TigerVnc)
                {
                    d=d.child(div().text_xs().whitespace_normal().child("请自行确认安装的确实是 TigerVNC（非其他同名程序），且版本为以下系列。本应用不会自动执行 --version。"))
                    .child(div().flex().flex_wrap().gap_1().children([TigerVncVersion::V1_15,TigerVncVersion::V1_16].into_iter().enumerate().map(|(i,v)|{
                        let ticket=ticket.clone();
                        let epoch=p.choice_epoch.clone();
                        Button::new(("external-desktop-version",i)).small().label(version_label(v)).selected(p.tiger_version==Some(v))
                            .on_click(cx.listener(move|this,_,w,cx|{
                                if this.external_setup_live(&ticket,w,cx) && let Some(p)=&mut this.external_desktop && p.review.is_none() && Rc::ptr_eq(&p.choice_epoch,&epoch)
                                    && p.selected.and_then(|i|p.probes.get(i)).is_some_and(|r|r.kind()==RunnerKind::TigerVnc&&p.accepts_saved_runner(r.kind())) {p.tiger_version=Some(v);p.notice=None;cx.notify();}
                            }))
                    })));
                }
                let confirm = ticket.clone();
                let epoch = p.choice_epoch.clone();
                let selected = p.selected.and_then(|i| p.probes.get(i));
                d = d.child(
                    Button::new("external-desktop-prepare")
                        .small()
                        .primary()
                        .label("审核目标与外部客户端")
                        .disabled(selected.is_none_or(|r| {
                            !reviewable_runner(r)
                                || Some(r.kind().protocol()) != p.protocol
                                || !p.accepts_saved_runner(r.kind())
                                || r.kind() == RunnerKind::TigerVnc && p.tiger_version.is_none()
                        }))
                        .on_click(cx.listener(move |this, _, w, cx| {
                            if this
                                .external_desktop
                                .as_ref()
                                .is_some_and(|p| Rc::ptr_eq(&p.choice_epoch, &epoch))
                            {
                                this.prepare_external_review(&confirm, w, cx)
                            }
                        })),
                );
            }
        }
        let close = ticket;
        Some(
            d.children(
                p.notice
                    .as_ref()
                    .map(|notice| div().text_xs().whitespace_normal().child(notice.clone())),
            )
            .child(
                Button::new("external-desktop-close-setup")
                    .small()
                    .label("取消，不启动")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.external_matches(&close) {
                            this.retire_external_setup(cx);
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
    use std::{
        process::{Child, Command, Stdio},
        time::Instant,
    };

    #[::core::prelude::v1::test]
    fn exact_review_rejects_changed_runner_protocol_port_version_or_composition() {
        let raw = Raw {
            protocol: Some(Protocol::Vnc),
            selected: Some(1),
            tiger_version: Some(TigerVncVersion::V1_15),
            host: "example.invalid".into(),
            port: "5900".into(),
        };
        let token = Rc::new(());
        assert!(!path_reviewable(std::path::Path::new("relative.exe")));
        assert!(!path_reviewable(std::path::Path::new("/foo\nbar")));
        assert_eq!(raw.port(), Some(5900));
        assert!(same_review(&token, &token, &raw, &raw, false));
        assert!(!same_review(&token, &Rc::new(()), &raw, &raw, false));
        assert!(!same_review(&token, &token, &raw, &raw, true));
        let mut changed = raw.clone();
        changed.selected = Some(2);
        assert!(!same_review(&token, &token, &raw, &changed, false));
        changed = raw.clone();
        changed.protocol = Some(Protocol::Rdp);
        assert!(!same_review(&token, &token, &raw, &changed, false));
        changed = raw.clone();
        changed.tiger_version = Some(TigerVncVersion::V1_16);
        assert!(!same_review(&token, &token, &raw, &changed, false));
        changed = raw.clone();
        changed.host = "other.invalid".into();
        assert!(!same_review(&token, &token, &raw, &changed, false));
        for invalid in ["0", "65536", "+23", " 23", "23 ", "123456", "", "\n23"] {
            changed.port = invalid.into();
            assert!(changed.port().is_none());
        }
        changed = raw.clone();
        changed.port = "05900".into();
        assert!(!same_review(&token, &token, &raw, &changed, false));
    }

    struct FakeChild {
        fail_first_cancel: bool,
    }
    impl ChildOwner for FakeChild {
        fn poll(&mut self) -> Result<RunnerState, LaunchError> {
            Ok(RunnerState::ProcessRunning)
        }
        fn cancel(&mut self) -> Result<RunnerState, LaunchError> {
            if std::mem::take(&mut self.fail_first_cancel) {
                Err(LaunchError::ProcessCloseFailed)
            } else {
                Ok(RunnerState::ProcessCancelled)
            }
        }
    }

    #[::core::prelude::v1::test]
    fn preadmission_cancel_never_calls_start() {
        let gate = Arc::new(Admission::default());
        gate.request_cancel();
        let (tx, rx) = mpsc::channel();
        drive_worker(gate, tx, || -> Result<FakeChild, LaunchError> {
            panic!("cancelled plan must not start")
        });
        assert_eq!(rx.recv().unwrap().receipt, Receipt::CancelledBeforeStart);
        assert!(rx.try_recv().is_err());
    }

    fn wait_for(worker: &mut Worker, want: Receipt) {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            worker.poll();
            if worker.receipt == want {
                return;
            }
            assert!(
                Instant::now() < end,
                "want {want:?}, got {:?}",
                worker.receipt
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[::core::prelude::v1::test]
    fn failed_stop_keeps_owner_error_until_explicit_retry() {
        let mut worker = Worker::spawn(|| {
            Ok(FakeChild {
                fail_first_cancel: true,
            })
        })
        .unwrap();
        wait_for(&mut worker, Receipt::Process(RunnerState::ProcessRunning));
        worker.request_cancel();
        wait_for(
            &mut worker,
            Receipt::ControlError(LaunchError::ProcessCloseFailed),
        );
        thread::sleep(Duration::from_millis(220));
        worker.poll();
        assert_eq!(
            worker.receipt,
            Receipt::ControlError(LaunchError::ProcessCloseFailed)
        );
        worker.request_cancel();
        wait_for(&mut worker, Receipt::Process(RunnerState::ProcessCancelled));
    }

    #[::core::prelude::v1::test]
    fn stale_cancel_error_does_not_answer_new_request_and_lost_is_explicit() {
        let (tx, rx) = mpsc::channel();
        let gate = Arc::new(Admission::default());
        let mut worker = Worker {
            gate,
            receipts: rx,
            receipt: Receipt::ControlError(LaunchError::ProcessCloseFailed),
            pending_cancel: None,
        };
        worker.gate.request_cancel(); // revision 1
        worker.request_cancel(); // revision 2
        tx.send(Event {
            receipt: Receipt::ControlError(LaunchError::ProcessCloseFailed),
            cancel_ack: 1,
        })
        .unwrap();
        tx.send(Event {
            receipt: Receipt::Process(RunnerState::ProcessRunning),
            cancel_ack: 1,
        })
        .unwrap();
        worker.poll();
        assert_eq!(worker.receipt, Receipt::CancelRequested);
        drop(tx);
        worker.poll();
        assert_eq!(worker.receipt, Receipt::WorkerLost);
    }

    // Real benign subprocess lifecycle only: no external runner executable,
    // network endpoint, shell, script interpreter, SSH or production data.
    #[::core::prelude::v1::test]
    fn benign_worker_child() {
        if std::env::var_os("NEXATERM_EXTERNAL_UI_FIXTURE").is_some() {
            thread::sleep(Duration::from_secs(15));
            std::process::exit(0);
        }
    }
    struct SyntheticChild(Child);
    impl ChildOwner for SyntheticChild {
        fn poll(&mut self) -> Result<RunnerState, LaunchError> {
            match self
                .0
                .try_wait()
                .map_err(|_| LaunchError::ProcessStatusFailed)?
            {
                Some(status) => Ok(RunnerState::ProcessExited {
                    code: status.code(),
                    success: status.success(),
                }),
                None => Ok(RunnerState::ProcessRunning),
            }
        }
        fn cancel(&mut self) -> Result<RunnerState, LaunchError> {
            if let RunnerState::ProcessRunning = self.poll()? {
                self.0.kill().map_err(|_| LaunchError::ProcessCloseFailed)?;
                self.0.wait().map_err(|_| LaunchError::ProcessCloseFailed)?;
                Ok(RunnerState::ProcessCancelled)
            } else {
                self.poll()
            }
        }
    }
    impl Drop for SyntheticChild {
        fn drop(&mut self) {
            let _ = self.cancel();
        }
    }
    fn benign_child() -> Result<SyntheticChild, LaunchError> {
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "workspace::external_desktop_ui::tests::benign_worker_child",
                "--nocapture",
            ])
            .env("NEXATERM_EXTERNAL_UI_FIXTURE", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(SyntheticChild)
            .map_err(|_| LaunchError::SpawnFailed)
    }
    #[::core::prelude::v1::test]
    fn actual_workers_cancel_only_own_benign_child() {
        let mut a = Worker::spawn(benign_child).unwrap();
        let mut b = Worker::spawn(benign_child).unwrap();
        let running = Receipt::Process(RunnerState::ProcessRunning);
        wait_for(&mut a, running);
        wait_for(&mut b, running);
        a.request_cancel();
        wait_for(&mut a, Receipt::Process(RunnerState::ProcessCancelled));
        b.poll();
        assert_eq!(b.receipt, running);
        b.request_cancel();
        wait_for(&mut b, Receipt::Process(RunnerState::ProcessCancelled));
    }
    #[::core::prelude::v1::test]
    fn handoff_receipts_never_claim_connected_and_unsupported_error_is_clear() {
        assert!(
            receipt_label(Receipt::Process(RunnerState::HandoffSubmitted))
                .contains("不代表 App 已连通或认证")
        );
        assert!(
            receipt_label(Receipt::Process(RunnerState::HandoffUnknown))
                .contains("不会终止整个 Mac App")
        );
        assert!(
            receipt_label(Receipt::StartFailed(
                LaunchError::CredentialPromptUnavailable
            ))
            .contains("未启动")
        );
        assert!(
            receipt_label(Receipt::Process(RunnerState::ProcessRunning))
                .contains("不代表远端已连接")
        );
    }
}
