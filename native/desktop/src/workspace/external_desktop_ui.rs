//! Experimental, explicit external RDP/VNC launcher. This surface never
//! creates a terminal pane, an SSH connection or credential. Saved templates
//! remain inert metadata until a fresh explicit runner review.
use super::*;
use crate::localization::{ExternalText, UiMessage as M, active, tr};
use session_core::profiles::ui_preferences::Locale;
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
    notice: Option<M>,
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

fn runner_label(kind: RunnerKind, locale: Locale) -> &'static str {
    match kind {
        RunnerKind::WindowsMstsc => M::ExternalRunnerMstsc.text(locale),
        RunnerKind::MacWindowsApp => M::ExternalRunnerWindowsApp.text(locale),
        RunnerKind::MacMicrosoftRemoteDesktop => M::ExternalRunnerMicrosoft.text(locale),
        RunnerKind::LinuxFreeRdpX11 => M::ExternalRunnerFreeRdpX11.text(locale),
        RunnerKind::LinuxFreeRdpWayland => M::ExternalRunnerFreeRdpWayland.text(locale),
        RunnerKind::TigerVnc => M::ExternalRunnerTiger.text(locale),
    }
}
fn security_label(kind: RunnerKind, locale: Locale) -> &'static str {
    match kind {
        RunnerKind::WindowsMstsc => M::ExternalSecurityMstsc.text(locale),
        RunnerKind::MacWindowsApp | RunnerKind::MacMicrosoftRemoteDesktop => {
            M::ExternalSecurityMac.text(locale)
        }
        RunnerKind::LinuxFreeRdpX11 | RunnerKind::LinuxFreeRdpWayland => {
            M::ExternalSecurityFreeRdp.text(locale)
        }
        RunnerKind::TigerVnc => M::ExternalSecurityTiger.text(locale),
    }
}

fn version_label(version: TigerVncVersion, locale: Locale) -> &'static str {
    match version {
        TigerVncVersion::V1_15 => M::ExternalVersion115.text(locale),
        TigerVncVersion::V1_16 => M::ExternalVersion116.text(locale),
    }
}

fn error_message(error: LaunchError) -> M {
    match error {
        LaunchError::InvalidHost => M::ExternalErrorHost,
        LaunchError::InvalidPort => M::ExternalErrorPort,
        LaunchError::UnsupportedPlatform => M::ExternalErrorPlatform,
        LaunchError::UnsupportedTigerVncVersion => M::ExternalErrorTigerVersion,
        LaunchError::RunnerUnavailable => M::ExternalErrorUnavailable,
        LaunchError::RunnerChanged => M::ExternalErrorChanged,
        LaunchError::LocalDisplayUnavailable => M::ExternalErrorDisplay,
        LaunchError::CredentialPromptUnavailable => M::ExternalErrorCredentialPrompt,
        LaunchError::ConfigCreationFailed => M::ExternalErrorConfig,
        LaunchError::SpawnFailed => M::ExternalErrorSpawn,
        LaunchError::ProcessStatusFailed => M::ExternalErrorStatus,
        LaunchError::ProcessCloseFailed => M::ExternalErrorClose,
    }
}
fn receipt_label(receipt: Receipt, locale: Locale) -> String {
    match receipt {
        Receipt::Admitting => M::ExternalReceiptAdmitting.text(locale).into(),
        Receipt::CancelRequested => M::ExternalReceiptCancelRequested.text(locale).into(),
        Receipt::CancelledBeforeStart => M::ExternalReceiptCancelledBefore.text(locale).into(),
        Receipt::StartFailed(e) | Receipt::ControlError(e) => error_message(e).text(locale).into(),
        Receipt::WorkerLost => M::ExternalReceiptWorkerLost.text(locale).into(),
        Receipt::Process(RunnerState::ProcessRunning) => {
            M::ExternalReceiptProcessRunning.text(locale).into()
        }
        Receipt::Process(RunnerState::ProcessExited { code, success }) => {
            ExternalText::Exited { code, success }.text(locale)
        }
        Receipt::Process(RunnerState::ProcessCancelled) => {
            M::ExternalReceiptProcessCancelled.text(locale).into()
        }
        Receipt::Process(RunnerState::HandoffPending) => {
            M::ExternalReceiptHandoffPending.text(locale).into()
        }
        Receipt::Process(RunnerState::HandoffSubmitted) => {
            M::ExternalReceiptHandoffSubmitted.text(locale).into()
        }
        Receipt::Process(RunnerState::HandoffFailed { code }) => {
            ExternalText::HandoffFailed { code }.text(locale)
        }
        Receipt::Process(RunnerState::HandoffUnknown) => {
            M::ExternalReceiptHandoffUnknown.text(locale).into()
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
        self.invalidate_owner_transition(w);
        self.cancel_pending_jump_reviews(cx);
        self.cancel_pending_telnet_reviews(cx);
        self.profiles.invalidate_organizer_drag();
        let owner = self.external_owner(w, cx);
        let ticket = Rc::new(());
        let scope = cx.focus_handle();
        let host =
            cx.new(|cx| InputState::new(w, cx).placeholder(tr(cx, M::ExternalHostPlaceholder)));
        let port =
            cx.new(|cx| InputState::new(w, cx).placeholder(tr(cx, M::ExternalPortPlaceholder)));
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
            notice: (!probe_started).then_some(M::ExternalProbeWorkerFailed),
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
            panel.notice = Some(M::ExternalReviewRetired);
            cx.notify();
        }
    }
    pub(super) fn retire_external_setup(&mut self, w: &Window, cx: &mut Context<Self>) {
        // Focus/tab changes before admission retire the plan; once the user
        // explicitly consumed it, external client focus is expected and the
        // exact process/receipt must remain available independently.
        if self
            .external_desktop
            .as_ref()
            .is_some_and(|p| p.run.is_none())
        {
            self.invalidate_owner_transition(w);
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
                    panel.notice = Some(M::ExternalProbeLost);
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
            self.retire_external_setup(w, cx);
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
                panel.notice = Some(M::ExternalUnreviewablePath);
            }
            Err(e) => {
                panel.notice = Some(error_message(e));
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
                panel.notice = Some(M::ExternalTemplateStale);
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
        let locale = active(cx).effective;
        let ticket = p.ticket.clone();
        let mut d = div()
            .id("experimental-external-desktop")
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .track_focus(&p.scope)
            .child(div().text_sm().child(tr(cx, M::ExternalTitle)))
            .child(
                div()
                    .text_xs()
                    .whitespace_normal()
                    .child(tr(cx, M::ExternalScope)),
            );
        if let Some(run) = &p.run {
            let cancel_panel = ticket.clone();
            let cancel_run = run.ticket.clone();
            let close_panel = ticket.clone();
            let close_run = run.ticket.clone();
            d = d
                .child(div().text_xs().whitespace_normal().child(format!(
                    "{}: {}",
                    tr(cx, M::ExternalReviewedTarget),
                    run.endpoint
                )))
                .child(
                    div()
                        .text_xs()
                        .whitespace_normal()
                        .child(runner_label(run.runner, locale)),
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
                            tr(cx, M::ExternalWorkerFailed).into()
                        } else {
                            receipt_label(run.receipt(), locale)
                        }),
                );
            if run.can_dismiss() {
                d = d.child(
                    Button::new("external-desktop-dismiss")
                        .small()
                        .label(
                            if !run.local_error && run.receipt() == Receipt::WorkerLost {
                                tr(cx, M::ExternalDismissUnknown)
                            } else {
                                tr(cx, M::ExternalDismissReceipt)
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
                        .label(tr(cx, M::ExternalCancelOwned))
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
                        .child(ExternalText::TemplateReview { label }.text(locale)),
                );
            }
            let confirm_panel = ticket.clone();
            let confirm = r.ticket.clone();
            let edit_panel = ticket.clone();
            let edit = r.ticket.clone();
            d = d
                .child(div().text_xs().whitespace_normal().child(format!(
                    "{}: {}",
                    tr(cx, M::ExternalReviewTarget),
                    r.plan.endpoint()
                )))
                .child(
                    div()
                        .text_xs()
                        .whitespace_normal()
                        .child(runner_label(r.plan.kind(), locale)),
                )
                .child(div().text_xs().whitespace_normal().child(format!(
                    "{}: {}",
                    tr(cx, M::ExternalProgramPath),
                    r.plan.executable().display()
                )))
                .children(r.plan.application().map(|app| {
                    div().text_xs().whitespace_normal().child(format!(
                        "{}: {}",
                        tr(cx, M::ExternalAppPath),
                        app.display()
                    ))
                }))
                .children(r.plan.tiger_version().map(|version| {
                    div()
                        .text_xs()
                        .whitespace_normal()
                        .child(version_label(version, locale))
                }))
                .child(
                    div()
                        .text_xs()
                        .whitespace_normal()
                        .child(security_label(r.plan.kind(), locale)),
                )
                .child(
                    div()
                        .text_xs()
                        .whitespace_normal()
                        .child(tr(cx, M::ExternalReviewWarning)),
                )
                .child(
                    Button::new("external-desktop-confirm")
                        .small()
                        .primary()
                        .label(tr(cx, M::ExternalConfirmStart))
                        .on_click(cx.listener(move |this, _, w, cx| {
                            this.start_reviewed_external(&confirm_panel, &confirm, w, cx)
                        })),
                )
                .child(
                    Button::new("external-desktop-edit")
                        .small()
                        .label(tr(cx, M::ExternalEditReview))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.external_matches(&edit_panel)
                                && this
                                    .external_desktop
                                    .as_ref()
                                    .and_then(|p| p.review.as_ref())
                                    .is_some_and(|r| Rc::ptr_eq(&r.ticket, &edit))
                            {
                                this.invalidate_external_review(cx);
                            }
                        })),
                );
        } else {
            d = d.child(self.render_saved_external(p, cx));
            if p.saved.is_none() {
                d = d
                    .child(
                        div()
                            .text_xs()
                            .whitespace_normal()
                            .child(tr(cx, M::ExternalChooseProtocol)),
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
                    .child(
                        div()
                            .text_xs()
                            .whitespace_normal()
                            .child(tr(cx, M::ExternalHostPort)),
                    )
                    .child(Input::new(&p.host))
                    .child(Input::new(&p.port));
            }
            if p.saved_ready() {
                if p.probing.is_some() {
                    d = d.child(
                        div()
                            .text_xs()
                            .whitespace_normal()
                            .child(tr(cx, M::ExternalProbing)),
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
                                "{}: {}",
                                runner_label(runner.kind(), locale),
                                if reviewable_runner(runner) {
                                    tr(cx, M::ExternalPathPresent)
                                } else {
                                    tr(cx, M::ExternalPathAbsent)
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
                                    .label(tr(cx, M::ExternalChooseRunner))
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
                    d = d.child(tr(cx, M::ExternalSavedRunnerUnavailable));
                }
                if !listed && p.probing.is_none() && p.protocol.is_some() {
                    d = d.child(
                        div()
                            .text_xs()
                            .whitespace_normal()
                            .child(tr(cx, M::ExternalNoRunner)),
                    );
                }
                if p.selected
                    .and_then(|i| p.probes.get(i))
                    .is_some_and(|r| r.kind() == RunnerKind::TigerVnc)
                {
                    d = d
                        .child(
                            div()
                                .text_xs()
                                .whitespace_normal()
                                .child(tr(cx, M::ExternalTigerVerify)),
                        )
                        .child(
                            div().flex().flex_wrap().gap_1().children(
                                [TigerVncVersion::V1_15, TigerVncVersion::V1_16]
                                    .into_iter()
                                    .enumerate()
                                    .map(|(i, v)| {
                                        let ticket = ticket.clone();
                                        let epoch = p.choice_epoch.clone();
                                        Button::new(("external-desktop-version", i))
                                            .small()
                                            .label(version_label(v, locale))
                                            .selected(p.tiger_version == Some(v))
                                            .on_click(cx.listener(move |this, _, w, cx| {
                                                if this.external_setup_live(&ticket, w, cx)
                                                    && let Some(p) = &mut this.external_desktop
                                                    && p.review.is_none()
                                                    && Rc::ptr_eq(&p.choice_epoch, &epoch)
                                                    && p.selected
                                                        .and_then(|i| p.probes.get(i))
                                                        .is_some_and(|r| {
                                                            r.kind() == RunnerKind::TigerVnc
                                                                && p.accepts_saved_runner(r.kind())
                                                        })
                                                {
                                                    p.tiger_version = Some(v);
                                                    p.notice = None;
                                                    cx.notify();
                                                }
                                            }))
                                    }),
                            ),
                        );
                }
                let confirm = ticket.clone();
                let epoch = p.choice_epoch.clone();
                let selected = p.selected.and_then(|i| p.probes.get(i));
                d = d.child(
                    Button::new("external-desktop-prepare")
                        .small()
                        .primary()
                        .label(tr(cx, M::ExternalPrepare))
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
                    .map(|notice| div().text_xs().whitespace_normal().child(tr(cx, *notice))),
            )
            .child(
                Button::new("external-desktop-close-setup")
                    .small()
                    .label(tr(cx, M::ExternalCancelSetup))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if this.external_matches(&close) {
                            this.retire_external_setup(window, cx);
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
        for (locale, handoff, no_kill, no_start, no_connection) in [
            (
                Locale::SimplifiedChinese,
                "不代表 App 已连通或认证",
                "不会终止整个 Mac App",
                "未启动",
                "不代表远端已连接",
            ),
            (
                Locale::English,
                "does not establish app connection or authentication",
                "entire Mac app is not terminated",
                "not started",
                "does not establish remote connection",
            ),
        ] {
            assert!(
                receipt_label(Receipt::Process(RunnerState::HandoffSubmitted), locale)
                    .contains(handoff)
            );
            assert!(
                receipt_label(Receipt::Process(RunnerState::HandoffUnknown), locale)
                    .contains(no_kill)
            );
            assert!(
                receipt_label(
                    Receipt::StartFailed(LaunchError::CredentialPromptUnavailable),
                    locale
                )
                .contains(no_start)
            );
            assert!(
                receipt_label(Receipt::Process(RunnerState::ProcessRunning), locale)
                    .contains(no_connection)
            );
            let raw_label = "用户模板 / host.invalid:5900";
            assert!(
                ExternalText::TemplateReview { label: raw_label }
                    .text(locale)
                    .contains(raw_label)
            );
            let exited = receipt_label(
                Receipt::Process(RunnerState::ProcessExited {
                    code: Some(-7),
                    success: false,
                }),
                locale,
            );
            assert!(exited.contains("-7"));
            let failed = receipt_label(
                Receipt::Process(RunnerState::HandoffFailed { code: None }),
                locale,
            );
            assert!(failed.contains(if locale == Locale::English {
                "unknown"
            } else {
                "未知"
            }));
        }
    }
}
