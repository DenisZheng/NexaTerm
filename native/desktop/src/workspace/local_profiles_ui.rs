//! Explicit local profile discovery and review, plus separate device-local
//! saved template management. No implicit persistence or launch.
use super::*;
use crate::localization::{ShellSetupText, UiMessage, active};
use crate::ssh_view::{LocalReviewPlan, local_review_preview};
use gpui_kit::component::input::{Input, InputEvent};
use session_core::{
    local_profiles::{DetectedShell, EnvironmentOverrides, ShellReview, discover},
    profiles::local_shell_templates::{Template, TemplateStore},
};
use std::{
    path::Path,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, TryRecvError},
    },
    thread,
};

mod path_picker;
use path_picker::{Picker, Target as PickerTarget};
mod environment_ui;
use environment_ui::{EnvironmentDraft, environment_review_ready};
mod template_editor;
pub(super) use template_editor::TemplateCommit;
use template_editor::TemplateEditor;

const MAX_ARGS: usize = 32;
const MAX_ARG_BYTES: usize = 4096;
const MAX_ARG_TOTAL: usize = 16 * 1024;
// Metadata access can block on a mount. Even retired windows/panels cannot
// pile up new background discovery or preparation jobs while one is live.
static PROFILE_JOB_BUSY: AtomicBool = AtomicBool::new(false);
struct JobGuard;
impl Drop for JobGuard {
    fn drop(&mut self) {
        PROFILE_JOB_BUSY.store(false, Ordering::Release);
    }
}
fn background_job<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<Receiver<T>> {
    PROFILE_JOB_BUSY
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .ok()?;
    let guard = JobGuard;
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("nexaterm-local-profile-review".into())
        .spawn(move || {
            let _guard = guard;
            let _ = tx.send(work());
        })
        .ok()?;
    Some(rx)
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct Owner {
    tab: Option<TabId>,
    pane: Option<(EntityId, u64)>,
    context: u64,
    close_epoch: u64,
    window: WindowId,
}
#[derive(Clone, Copy, Eq, PartialEq)]
enum Choice {
    Detected(usize),
    Saved(usize),
    Custom,
}
#[derive(Clone, Eq, PartialEq)]
struct Raw {
    choice: Option<Choice>,
    executable: String,
    cwd: String,
    saved_cwd_override: bool,
    argv: Vec<String>,
}
impl Raw {
    fn bounded(&self) -> bool {
        self.executable.len() <= MAX_ARG_BYTES
            && self.cwd.len() <= MAX_ARG_BYTES
            && self.argv.len() <= MAX_ARGS
            && self
                .argv
                .iter()
                .all(|arg| arg.len() <= MAX_ARG_BYTES && !arg.chars().any(char::is_control))
            && self.argv.iter().map(String::len).sum::<usize>() <= MAX_ARG_TOTAL
    }
}
struct ArgField {
    id: u64,
    input: Entity<InputState>,
    _subscription: Subscription,
}
type Discovery = (Vec<DetectedShell>, Result<TemplateStore, String>);
struct Preparing {
    raw: Raw,
    environment_revision: Rc<()>,
    environment: EnvironmentOverrides,
    result: Receiver<Result<LocalReviewPlan, String>>,
}
struct Review {
    ticket: Rc<()>,
    raw: Raw,
    environment_revision: Rc<()>,
    environment_revealed: bool,
    plan: LocalReviewPlan,
}
fn review_matches(
    expected: &Rc<()>,
    actual: &Rc<()>,
    raw: &Raw,
    current: &Raw,
    composing: bool,
) -> bool {
    !composing && Rc::ptr_eq(expected, actual) && raw == current
}
enum Work {
    Detected(DetectedShell),
    Saved(Template),
    Custom,
}
impl Work {
    fn prepare(self, raw: Raw) -> Result<LocalReviewPlan, String> {
        match self {
            Self::Detected(profile) => profile
                .prepare(Path::new(&raw.cwd))
                .map(LocalReviewPlan::Selected)
                .map_err(|error| error.to_string()),
            Self::Saved(row) => TemplateStore::open()
                .and_then(|store| {
                    let args = row.requires_one_time_args().then_some(raw.argv);
                    store.prepare_with_cwd(
                        &row,
                        args,
                        raw.saved_cwd_override.then_some(Path::new(&raw.cwd)),
                    )
                })
                .map(LocalReviewPlan::Saved)
                .map_err(|error| error.to_string()),
            Self::Custom => {
                ShellReview::custom(Path::new(&raw.executable), raw.argv, Path::new(&raw.cwd))
                    .map(LocalReviewPlan::Selected)
                    .map_err(|error| error.to_string())
            }
        }
    }
}

pub(super) struct LocalProfilesSetup {
    owner: Owner,
    ticket: Rc<()>,
    scope: FocusHandle,
    executable: Entity<InputState>,
    cwd: Entity<InputState>,
    arguments: Vec<ArgField>,
    environment: EnvironmentDraft,
    picker: Option<Picker>,
    saved_cwd_override: bool,
    next_arg: u64,
    selected: Option<Choice>,
    detected: Vec<DetectedShell>,
    templates: Vec<Template>,
    template_store: Option<TemplateStore>,
    editor: Option<TemplateEditor>,
    scan: Option<Receiver<Discovery>>,
    preparing: Option<Preparing>,
    review: Option<Review>,
    notice: Option<String>,
    template_notice: Option<String>,
    _subscriptions: Vec<Subscription>,
}
impl LocalProfilesSetup {
    fn accepts_args(&self) -> bool {
        match self.selected {
            Some(Choice::Custom) => true,
            Some(Choice::Saved(i)) => self
                .templates
                .get(i)
                .is_some_and(Template::requires_one_time_args),
            _ => false,
        }
    }
    fn raw(&self, cx: &App) -> Raw {
        Raw {
            choice: self.selected,
            executable: if self.selected == Some(Choice::Custom) {
                self.executable.read(cx).value().to_string()
            } else {
                String::new()
            },
            cwd: if matches!(self.selected, Some(Choice::Custom | Choice::Detected(_)))
                || matches!(self.selected, Some(Choice::Saved(_))) && self.saved_cwd_override
            {
                self.cwd.read(cx).value().to_string()
            } else {
                String::new()
            },
            saved_cwd_override: self.saved_cwd_override,
            argv: self
                .arguments
                .iter()
                .map(|arg| arg.input.read(cx).value().to_string())
                .collect(),
        }
    }
    fn composing(&self, cx: &App) -> bool {
        self.environment.composing(cx)
            || self
                .editor
                .as_ref()
                .is_some_and(|editor| editor.composing(cx))
            || self.executable.read(cx).is_composing()
            || self.cwd.read(cx).is_composing()
            || self
                .arguments
                .iter()
                .any(|arg| arg.input.read(cx).is_composing())
    }
    fn chosen(&self) -> Option<Work> {
        match self.selected? {
            Choice::Detected(i) => self.detected.get(i).cloned().map(Work::Detected),
            Choice::Saved(i) => self.templates.get(i).cloned().map(Work::Saved),
            Choice::Custom => Some(Work::Custom),
        }
    }
}

impl Workspace {
    fn local_profiles_owner(&self, window: &Window, cx: &App) -> Owner {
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
    fn local_profiles_surface_clear(&self, cx: &App) -> bool {
        self.launcher_surface_clear(cx)
            && self.telnet_setup.is_none()
            && self.external_desktop.is_none()
            && !self.x11_setup_open()
            && !self.pane_modal.active()
            && self
                .active_pane()
                .is_none_or(|p| p.read(cx).local_profile_launch_clear())
    }
    pub(super) fn can_open_local_profiles(&self, w: &mut Window, cx: &mut App) -> bool {
        !self.launcher_panel_open()
            && self.local_template_commit.is_none()
            && self.local_profiles_surface_clear(cx)
            && w.is_window_active()
            && !w.has_active_dialog(cx)
            && !cx.has_active_drag()
    }
    pub(super) fn open_local_profiles_setup(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let locale = active(cx).effective;
        if !self.can_open_local_profiles(w, cx) {
            return;
        }
        self.invalidate_owner_transition(w);
        self.cancel_pending_jump_reviews(cx);
        self.cancel_pending_telnet_reviews(cx);
        self.profiles.invalidate_organizer_drag();
        // Explicitly opening the selector never creates a process or pane.
        let owner = self.local_profiles_owner(w, cx);
        let ticket = Rc::new(());
        let scope = cx.focus_handle();
        let executable = cx.new(|cx| {
            InputState::new(w, cx).placeholder(UiMessage::ShellSetupCustomExecutable.text(locale))
        });
        let home = std::env::home_dir()
            .and_then(|p| p.into_os_string().into_string().ok())
            .unwrap_or_default();
        let cwd = cx.new(|cx| {
            InputState::new(w, cx)
                .placeholder(UiMessage::ShellSetupWorkingDirectory.text(locale))
                .default_value(home)
        });
        let mut subscriptions = Vec::new();
        for field in [&executable, &cwd] {
            let token = ticket.clone();
            subscriptions.push(cx.subscribe(field, move |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) && this.local_profiles_matches(&token) {
                    this.invalidate_local_profiles_review(cx);
                }
            }));
        }
        let token = ticket.clone();
        subscriptions.push(cx.on_focus_out(&scope, w, move |this, _, window, cx| {
            if this.local_profiles_matches(&token) {
                this.clear_local_environment_draft(window, cx);
                this.invalidate_local_profiles_review(cx);
            }
        }));
        let scan = background_job(move || {
            let detected = discover();
            let templates = TemplateStore::open().map_err(|_| {
                UiMessage::ShellSetupTemplateUnavailable
                    .text(locale)
                    .to_owned()
            });
            (detected, templates)
        });
        let notice = scan
            .is_none()
            .then(|| UiMessage::ShellSetupPriorProbeBusy.text(locale).to_owned());
        self.local_profiles_setup = Some(LocalProfilesSetup {
            owner,
            ticket: ticket.clone(),
            scope: scope.clone(),
            executable,
            cwd,
            arguments: Vec::new(),
            environment: EnvironmentDraft::default(),
            picker: None,
            saved_cwd_override: false,
            next_arg: 0,
            selected: None,
            detected: Vec::new(),
            templates: Vec::new(),
            template_store: None,
            editor: None,
            scan,
            preparing: None,
            review: None,
            notice,
            template_notice: None,
            _subscriptions: subscriptions,
        });
        let weak = cx.weak_entity();
        w.defer(cx, move |w, cx| {
            if w.is_window_active()
                && weak
                    .upgrade()
                    .is_some_and(|v| v.read(cx).local_profiles_matches(&ticket))
            {
                scope.focus(w, cx);
            }
        });
        cx.notify();
    }
    fn local_profiles_matches(&self, ticket: &Rc<()>) -> bool {
        self.local_profiles_setup
            .as_ref()
            .is_some_and(|panel| Rc::ptr_eq(&panel.ticket, ticket))
    }
    fn local_profiles_live(&self, ticket: &Rc<()>, w: &mut Window, cx: &mut App) -> bool {
        self.local_profiles_setup.as_ref().is_some_and(|p| {
            Rc::ptr_eq(&p.ticket, ticket)
                && self.local_template_commit.is_none()
                && p.picker.is_none()
                && p.owner == self.local_profiles_owner(w, cx)
                && p.scope.contains_focused(w, cx)
                && !p.composing(cx)
                && self.local_profiles_surface_clear(cx)
                && w.is_window_active()
                && !w.has_active_dialog(cx)
                && !cx.has_active_drag()
        })
    }
    fn invalidate_local_profiles_review(&mut self, cx: &mut Context<Self>) {
        let locale = active(cx).effective;
        self.invalidate_template_editor_review(cx);
        if let Some(p) = self.local_profiles_setup.as_mut() {
            let prepared = p.review.take().is_some();
            let preparing = p.preparing.take().is_some();
            if prepared || preparing {
                p.notice = Some(UiMessage::ShellSetupReviewRevoked.text(locale).into());
                cx.notify();
            }
        }
    }
    pub(super) fn poll_local_profiles_setup(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let locale = active(cx).effective;
        let Some(p) = self.local_profiles_setup.as_ref() else {
            return;
        };
        if p.picker.is_some() {
            self.poll_local_path_picker(w, cx);
            return;
        }
        if p.owner != self.local_profiles_owner(w, cx)
            || !self.local_profiles_surface_clear(cx)
            || !w.is_window_active()
            || w.has_active_dialog(cx)
            || cx.has_active_drag()
        {
            self.retire_local_profiles_setup(w, cx);
            return;
        }
        if !p.scope.contains_focused(w, cx) {
            self.clear_local_environment_draft(w, cx);
            self.invalidate_local_profiles_review(cx);
        } else if p.composing(cx) {
            self.invalidate_local_profiles_review(cx);
        }
        let Some(p) = self.local_profiles_setup.as_mut() else {
            return;
        };
        if let Some(scan) = &p.scan {
            match scan.try_recv() {
                Ok((detected, templates)) => {
                    p.scan = None;
                    p.detected = detected;
                    match templates {
                        Ok(store) => {
                            p.templates = store.templates().to_vec();
                            p.template_store = Some(store);
                        }
                        Err(error) => p.template_notice = Some(error),
                    }
                    cx.notify();
                }
                Err(TryRecvError::Disconnected) => {
                    p.scan = None;
                    p.notice = Some(UiMessage::ShellSetupProbeIncomplete.text(locale).into());
                    cx.notify();
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        if p.editor.is_some() {
            self.poll_template_editor(w, cx);
            return;
        }
        let Some(preparing) = p.preparing.as_ref() else {
            return;
        };
        let result = match preparing.result.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Disconnected) => {
                Err(UiMessage::ShellSetupProbeFailed.text(locale).into())
            }
            Err(TryRecvError::Empty) => return,
        };
        let prepared = p.preparing.take().expect("active preparation");
        let raw = prepared.raw;
        if raw != p.raw(cx)
            || !p.environment.matches(&prepared.environment_revision)
            || p.composing(cx)
            || !p.scope.contains_focused(w, cx)
        {
            p.notice = Some(UiMessage::ShellSetupReviewStale.text(locale).into());
        } else {
            match result {
                Ok(plan) => {
                    // Consume draft values into the immutable typed review;
                    // blank and drop the masked fields before showing values.
                    p.scope.focus(w, cx);
                    p.environment.clear(w, cx);
                    p.review = Some(Review {
                        ticket: Rc::new(()),
                        raw,
                        environment_revision: p.environment.revision(),
                        environment_revealed: false,
                        plan: plan.with_environment(prepared.environment),
                    });
                    p.notice = None;
                }
                Err(error) => p.notice = Some(error),
            }
        }
        cx.notify();
    }

    fn choose_local_profile(
        &mut self,
        panel: &Rc<()>,
        choice: Choice,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .local_profiles_setup
            .as_ref()
            .is_some_and(|p| p.editor.is_some())
        {
            return;
        }
        if !self.local_profiles_live(panel, w, cx) {
            return;
        }
        let p = self.local_profiles_setup.as_mut().unwrap();
        let valid = match choice {
            Choice::Detected(i) => i < p.detected.len(),
            Choice::Saved(i) => i < p.templates.len(),
            Choice::Custom => true,
        };
        if !valid || p.selected == Some(choice) {
            return;
        }
        p.selected = Some(choice);
        p.saved_cwd_override = false;
        p.arguments.clear(); // no arguments silently carried between programs/templates
        p.scope.focus(w, cx);
        p.environment.clear(w, cx);
        self.invalidate_local_profiles_review(cx);
        cx.notify();
    }
    fn toggle_saved_cwd_override(
        &mut self,
        panel: &Rc<()>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.local_profiles_live(panel, w, cx) {
            return;
        }
        let Some(p) = self.local_profiles_setup.as_mut() else {
            return;
        };
        if p.editor.is_some() || p.review.is_some() {
            return;
        }
        let Some(Choice::Saved(i)) = p.selected else {
            return;
        };
        let Some(row) = p.templates.get(i) else {
            return;
        };
        p.saved_cwd_override = !p.saved_cwd_override;
        if p.saved_cwd_override {
            let cwd = row.cwd_source().to_string_lossy().into_owned();
            p.cwd.update(cx, |input, cx| input.set_value(cwd, w, cx));
        }
        self.invalidate_local_profiles_review(cx);
        cx.notify();
    }
    fn add_local_arg(&mut self, ticket: &Rc<()>, w: &mut Window, cx: &mut Context<Self>) {
        let locale = active(cx).effective;
        if self
            .local_profiles_setup
            .as_ref()
            .is_some_and(|p| p.editor.is_some())
        {
            return;
        }
        if !self.local_profiles_live(ticket, w, cx) {
            return;
        }
        let p = self.local_profiles_setup.as_mut().unwrap();
        if !p.accepts_args() || p.arguments.len() >= MAX_ARGS {
            return;
        }
        let Some(next) = p.next_arg.checked_add(1) else {
            return;
        };
        let id = p.next_arg;
        let input = cx.new(|cx| {
            InputState::new(w, cx).placeholder(UiMessage::ShellSetupArgPlaceholder.text(locale))
        });
        let token = ticket.clone();
        let sub = cx.subscribe(&input, move |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change)
                && this.local_profiles_setup.as_ref().is_some_and(|p| {
                    Rc::ptr_eq(&p.ticket, &token) && p.arguments.iter().any(|arg| arg.id == id)
                })
            {
                this.invalidate_local_profiles_review(cx);
            }
        });
        let p = self.local_profiles_setup.as_mut().unwrap();
        p.next_arg = next;
        p.arguments.push(ArgField {
            id,
            input,
            _subscription: sub,
        });
        self.invalidate_local_profiles_review(cx);
        cx.notify();
    }
    fn remove_local_arg(
        &mut self,
        panel: &Rc<()>,
        id: u64,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .local_profiles_setup
            .as_ref()
            .is_some_and(|p| p.editor.is_some())
        {
            return;
        }
        if !self.local_profiles_live(panel, w, cx) {
            return;
        }
        let p = self.local_profiles_setup.as_mut().unwrap();
        if let Some(index) = p.arguments.iter().position(|arg| arg.id == id) {
            p.arguments.remove(index);
            self.invalidate_local_profiles_review(cx);
            cx.notify();
        }
    }
    fn prepare_local_profile(&mut self, panel: &Rc<()>, w: &mut Window, cx: &mut Context<Self>) {
        let locale = active(cx).effective;
        if self
            .local_profiles_setup
            .as_ref()
            .is_some_and(|p| p.editor.is_some())
        {
            return;
        }
        if !self.local_profiles_live(panel, w, cx) {
            return;
        }
        let p = self.local_profiles_setup.as_mut().unwrap();
        if p.review.is_some() || p.preparing.is_some() {
            return;
        }
        let Some(work) = p.chosen() else { return };
        let raw = p.raw(cx);
        if !raw.bounded() || (!p.accepts_args() && !raw.argv.is_empty()) {
            p.notice = Some(UiMessage::ShellSetupInvalidPathArgs.text(locale).into());
            cx.notify();
            return;
        }
        let environment = match p.environment.review(cx) {
            Ok(overrides) => overrides,
            Err(error) => {
                p.notice = Some(error.to_string());
                cx.notify();
                return;
            }
        };
        let environment_revision = p.environment.revision();
        let snapshot = raw.clone();
        match background_job(move || work.prepare(snapshot)) {
            Some(result) => {
                p.preparing = Some(Preparing {
                    raw,
                    result,
                    environment,
                    environment_revision,
                });
                p.notice = None;
            }
            None => p.notice = Some(UiMessage::ShellSetupProbeStillRunning.text(locale).into()),
        }
        cx.notify();
    }
    fn park_local_profile(
        &mut self,
        panel: &Rc<()>,
        review: &Rc<()>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .local_profiles_setup
            .as_ref()
            .is_some_and(|p| p.editor.is_some())
        {
            return;
        }
        if !self.local_profiles_matches(panel) {
            return;
        }
        if !self
            .local_profiles_setup
            .as_ref()
            .and_then(|p| p.review.as_ref())
            .is_some_and(|r| Rc::ptr_eq(&r.ticket, review))
        {
            return;
        }
        if !self.local_profiles_live(panel, w, cx)
            || self.local_profiles_setup.as_ref().is_none_or(|p| {
                p.review.as_ref().is_none_or(|r| {
                    !review_matches(review, &r.ticket, &r.raw, &p.raw(cx), p.composing(cx))
                        || !environment_review_ready(
                            r.plan.review().environment().is_empty(),
                            r.environment_revealed,
                            p.environment.matches(&r.environment_revision),
                        )
                })
            })
        {
            self.invalidate_local_profiles_review(cx);
            return;
        }
        let Some(mut panel) = self.local_profiles_setup.take() else {
            return;
        };
        let Some(review) = panel.review.take() else {
            return;
        };
        panel.environment.clear(w, cx);
        let base = format!("本地 · {}", review.plan.review().kind().label());
        let ordinal = self.ordinals.entry(base.clone()).or_default();
        *ordinal += 1;
        let title = format!("{base} {ordinal}");
        // Panel/draft fields and unselected results drop here; no argv saved.
        let workspace = cx.weak_entity();
        let pane = cx.new(|cx| SshView::new_parked_reviewed_local(review.plan, workspace, w, cx));
        self.add(title, TerminalTab::One(pane.clone()), None, w, cx);
        let scope = self.jump_scope(pane.entity_id());
        pane.update(cx, |pane, cx| pane.bind_reviewed_local_scope(scope, cx));
    }

    pub(super) fn render_local_profiles_setup(
        &self,
        w: &Window,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let locale = active(cx).effective;
        let p = self.local_profiles_setup.as_ref()?;
        if p.picker.is_some() {
            let ticket = p.ticket.clone();
            return Some(
                div()
                    .id("local-path-picker-wait")
                    .track_focus(&p.scope)
                    .p_2()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(UiMessage::ShellSetupWaitingPicker.text(locale))
                    .child(
                        Button::new("local-picker-retire")
                            .small()
                            .label(UiMessage::ShellSetupClosePicker.text(locale))
                            .on_click(cx.listener(move |this, _, w, cx| {
                                if this.local_profiles_matches(&ticket) {
                                    this.retire_local_profiles_setup(w, cx);
                                }
                            })),
                    )
                    .into_any_element(),
            );
        }

        if p.editor.is_some() {
            return self.render_template_editor(p, cx);
        }
        let ticket = p.ticket.clone();
        let close = ticket.clone();
        let mut body = div()
            .id("local-profile-selector")
            .min_h(px(0.))
            .flex_1()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .track_focus(&p.scope)
            .child(
                div()
                    .text_sm()
                    .child(UiMessage::ShellSetupTitle.text(locale)),
            )
            .child(
                div()
                    .text_xs()
                    .child(UiMessage::ShellSetupIntro.text(locale)),
            )
            .children(p.scan.as_ref().map(|_| {
                div()
                    .text_xs()
                    .child(UiMessage::ShellSetupDetecting.text(locale))
            }))
            .children(
                p.template_notice
                    .as_ref()
                    .map(|n| div().text_xs().child(n.clone())),
            )
            .children(p.notice.as_ref().map(|n| div().text_xs().child(n.clone())));
        if let Some(review) = &p.review {
            let exact = review.ticket.clone();
            let panel = ticket.clone();
            let cancel_review = exact.clone();
            let cancel_panel = ticket.clone();
            let environment_nonempty = !review.plan.review().environment().is_empty();
            let focused_review = w.is_window_active()
                && p.scope.contains_focused(w, cx)
                && p.owner == self.local_profiles_owner(w, cx)
                && !p.composing(cx)
                && p.environment.matches(&review.environment_revision);
            let env_visible = environment_nonempty && review.environment_revealed && focused_review;
            if environment_nonempty && !review.environment_revealed {
                let reveal_panel = ticket.clone();
                let reveal_review = review.ticket.clone();
                body = body.child(
                    Button::new("local-env-setup-reveal")
                        .small()
                        .label(UiMessage::ShellSetupReviewEnvironment.text(locale))
                        .disabled(!focused_review)
                        .on_click(cx.listener(move |this, _, w, cx| {
                            this.reveal_setup_environment(&reveal_panel, &reveal_review, w, cx)
                        })),
                );
            }
            body = body
                .child(local_review_preview(&review.plan, env_visible, locale))
                .child(
                    Button::new("park-local-reviewed")
                        .primary()
                        .small()
                        .label(UiMessage::ShellSetupParkPane.text(locale))
                        .disabled(!environment_review_ready(
                            !environment_nonempty,
                            review.environment_revealed,
                            focused_review,
                        ))
                        .on_click(cx.listener(move |this, _, w, cx| {
                            this.park_local_profile(&panel, &exact, w, cx)
                        })),
                )
                .child(
                    Button::new("cancel-local-review")
                        .small()
                        .label(UiMessage::ShellSetupBackEdit.text(locale))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.local_profiles_matches(&cancel_panel)
                                && this
                                    .local_profiles_setup
                                    .as_ref()
                                    .and_then(|p| p.review.as_ref())
                                    .is_some_and(|r| Rc::ptr_eq(&r.ticket, &cancel_review))
                            {
                                this.invalidate_local_profiles_review(cx);
                            }
                        })),
                );
        } else {
            body = body
                .child(
                    div()
                        .text_xs()
                        .child(UiMessage::ShellSetupDetectedPrograms.text(locale)),
                )
                .children(p.detected.iter().enumerate().map(|(i, row)| {
                    let token = ticket.clone();
                    Button::new(("local-detected", i))
                        .small()
                        .selected(p.selected == Some(Choice::Detected(i)))
                        .label(format!(
                            "{} · {}",
                            row.kind().label(),
                            row.source().display()
                        ))
                        .on_click(cx.listener(move |this, _, w, cx| {
                            this.choose_local_profile(&token, Choice::Detected(i), w, cx)
                        }))
                }))
                .child(
                    div()
                        .text_xs()
                        .child(UiMessage::ShellSetupSavedTemplates.text(locale)),
                )
                .children(p.templates.iter().enumerate().map(|(i, row)| {
                    let token = ticket.clone();
                    Button::new(("local-template", i))
                        .small()
                        .selected(p.selected == Some(Choice::Saved(i)))
                        .label(format!("{} · {}", row.label(), row.kind().label()))
                        .on_click(cx.listener(move |this, _, w, cx| {
                            this.choose_local_profile(&token, Choice::Saved(i), w, cx)
                        }))
                }))
                .child(
                    Button::new("local-custom")
                        .small()
                        .selected(p.selected == Some(Choice::Custom))
                        .label(UiMessage::ShellSetupCustomProgram.text(locale))
                        .on_click({
                            let token = ticket.clone();
                            cx.listener(move |this, _, w, cx| {
                                this.choose_local_profile(&token, Choice::Custom, w, cx)
                            })
                        }),
                );
            match p.selected {
                Some(Choice::Custom) => {
                    body = body
                        .child(Input::new(&p.executable))
                        .child(self.path_picker_button(
                            &ticket,
                            PickerTarget::SelectorExecutable,
                            UiMessage::ShellSetupChooseExecutable.text(locale),
                            cx,
                        ))
                        .child(Input::new(&p.cwd))
                        .child(self.path_picker_button(
                            &ticket,
                            PickerTarget::SelectorCwd,
                            UiMessage::ShellSetupChooseCwd.text(locale),
                            cx,
                        ));
                }
                Some(Choice::Detected(i)) => {
                    if let Some(row) = p.detected.get(i) {
                        body = body
                            .child(
                                div().text_xs().child(
                                    ShellSetupText::ShellSetupExecutable([row
                                        .executable()
                                        .display()
                                        .to_string()])
                                    .text(locale),
                                ),
                            )
                            .child(Input::new(&p.cwd))
                            .child(self.path_picker_button(
                                &ticket,
                                PickerTarget::SelectorCwd,
                                UiMessage::ShellSetupChooseCwd.text(locale),
                                cx,
                            ));
                    }
                }
                Some(Choice::Saved(i)) => {
                    if let Some(row) = p.templates.get(i) {
                        body = body.child(
                            div().text_xs().child(
                                ShellSetupText::ShellSetupSavedExecutableCwd([
                                    row.executable_expected().display().to_string(),
                                    row.cwd_expected().display().to_string(),
                                ])
                                .text(locale),
                            ),
                        );
                        let panel = ticket.clone();
                        body = body.child(
                            Button::new("local-saved-cwd-override")
                                .small()
                                .selected(p.saved_cwd_override)
                                .label(if p.saved_cwd_override {
                                    UiMessage::ShellSetupResetCwd.text(locale)
                                } else {
                                    UiMessage::ShellSetupOverrideCwd.text(locale)
                                })
                                .on_click(cx.listener(move |this, _, w, cx| {
                                    this.toggle_saved_cwd_override(&panel, w, cx)
                                })),
                        );
                        if p.saved_cwd_override {
                            body = body
                                .child(
                                    div()
                                        .text_xs()
                                        .child(UiMessage::ShellSetupOneShotCwd.text(locale)),
                                )
                                .child(Input::new(&p.cwd))
                                .child(self.path_picker_button(
                                    &ticket,
                                    PickerTarget::SelectorCwd,
                                    UiMessage::ShellSetupPickOneShotCwd.text(locale),
                                    cx,
                                ));
                        }
                    }
                }
                None => {}
            }
            if p.accepts_args() {
                body = body
                    .child(
                        div()
                            .text_xs()
                            .child(UiMessage::ShellSetupArgWarning.text(locale)),
                    )
                    .children(p.arguments.iter().map(|arg| {
                        let token = ticket.clone();
                        let id = arg.id;
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(div().min_w(px(0.)).flex_1().child(Input::new(&arg.input)))
                            .child(
                                Button::new(("local-arg-remove", id))
                                    .small()
                                    .label(UiMessage::ShellSetupRemove.text(locale))
                                    .on_click(cx.listener(move |this, _, w, cx| {
                                        this.remove_local_arg(&token, id, w, cx)
                                    })),
                            )
                    }))
                    .child(
                        Button::new("local-arg-add")
                            .small()
                            .label(UiMessage::ShellSetupAddArg.text(locale))
                            .disabled(p.arguments.len() >= MAX_ARGS)
                            .on_click({
                                let token = ticket.clone();
                                cx.listener(move |this, _, w, cx| this.add_local_arg(&token, w, cx))
                            }),
                    );
            }
            if p.selected.is_some() {
                body = body.child(self.render_environment_draft(p, cx));
            }
            body = body.child(self.template_management_controls(p, cx));
            if p.selected.is_some() {
                let token = ticket.clone();
                body = body.child(
                    Button::new("local-profile-prepare")
                        .primary()
                        .small()
                        .label(if p.preparing.is_some() {
                            UiMessage::ShellSetupCheckingPath.text(locale)
                        } else {
                            UiMessage::ShellSetupReviewExecutable.text(locale)
                        })
                        .disabled(p.preparing.is_some())
                        .on_click(cx.listener(move |this, _, w, cx| {
                            this.prepare_local_profile(&token, w, cx)
                        })),
                );
            }
        }
        Some(
            body.child(
                Button::new("local-profiles-close")
                    .small()
                    .label(UiMessage::ShellSetupClose.text(locale))
                    .on_click(cx.listener(move |this, _, w, cx| {
                        if this.local_profiles_matches(&close) {
                            this.retire_local_profiles_setup(w, cx);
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
    fn raw() -> Raw {
        Raw {
            choice: Some(Choice::Custom),
            executable: "synthetic".into(),
            cwd: "cwd".into(),
            saved_cwd_override: false,
            argv: vec!["one word".into(), "".into()],
        }
    }
    #[::core::prelude::v1::test]
    fn review_rejects_changed_argv_program_directory_selection_and_stale_nonce() {
        let ticket = Rc::new(());
        let original = raw();
        assert!(review_matches(
            &ticket, &ticket, &original, &original, false
        ));
        assert!(!review_matches(
            &ticket,
            &Rc::new(()),
            &original,
            &original,
            false
        ));
        assert!(!review_matches(
            &ticket, &ticket, &original, &original, true
        ));
        let mut changed = original.clone();
        changed.argv.pop();
        assert!(!review_matches(
            &ticket, &ticket, &original, &changed, false
        ));
        let mut changed = original.clone();
        changed.executable.push('x');
        assert!(!review_matches(
            &ticket, &ticket, &original, &changed, false
        ));
        let mut changed = original.clone();
        changed.cwd.push('x');
        assert!(!review_matches(
            &ticket, &ticket, &original, &changed, false
        ));
        let mut changed = original.clone();
        changed.choice = Some(Choice::Detected(0));
        assert!(!review_matches(
            &ticket, &ticket, &original, &changed, false
        ));
        let mut changed = original.clone();
        changed.saved_cwd_override = true;
        assert!(!review_matches(
            &ticket, &ticket, &original, &changed, false
        ));
    }
    #[::core::prelude::v1::test]
    fn argv_bound_refuses_controls_and_oversize_preserving_empty_items() {
        let mut value = raw();
        assert!(value.bounded());
        value.argv.push("no\n".into());
        assert!(!value.bounded());
        value.argv = vec![String::new(); MAX_ARGS + 1];
        assert!(!value.bounded());
        value.argv = vec!["x".repeat(MAX_ARG_BYTES + 1)];
        assert!(!value.bounded());
        value.argv = vec!["x".repeat(MAX_ARG_BYTES); 5];
        assert!(!value.bounded());
    }
}
