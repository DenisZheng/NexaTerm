//! Independent per-window local tunnel panel. Review exact saved SSH profile
//! and loopback/destination endpoints before each explicit one-shot attempt.
use super::*;
use crate::localization::{self as i18n, TunnelText, UiMessage as M, tr};
use gpui_kit::component::{
    WindowExt,
    input::{Input, InputEvent},
};
use session_core::profiles::ui_preferences::Locale;
use session_core::{
    AttemptInputs, KeyPassphrase, SshPassword,
    local_forward::{
        DynamicForwardSpec, LocalForward, LocalForwardSpec, LocalForwardState, RemoteForwardSpec,
    },
    profiles::{
        SavedProfile,
        forward_rules::{ForwardRuleDocument, ForwardRuleSpec, StoredRule},
    },
    proxy::{ProxyAuthMode, ProxyCredential},
};
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    rc::Rc,
};

const MAX_ACTIVE: usize = 8;
const MAX_RECEIPTS: usize = 32;
const MAX_PICK_ROWS: usize = 100;

#[derive(Clone, Eq, PartialEq)]
struct Reviewed {
    profile: SavedProfile,
    spec: ForwardRuleSpec,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Mode {
    Local,
    Dynamic,
    Remote,
}
impl Mode {
    fn label(self, locale: Locale) -> &'static str {
        match self {
            Self::Local => M::ForwardLocal.text(locale),
            Self::Dynamic => "SOCKS5",
            Self::Remote => M::ForwardRemote.text(locale),
        }
    }
}

struct Draft {
    ticket: Rc<()>,
    search: Entity<InputState>,
    label: Entity<InputState>,
    selected_rule: Option<String>,
    mode: Mode,
    listen_port: Entity<InputState>,
    ipv6: bool,
    remote_host: Entity<InputState>,
    remote_port: Entity<InputState>,
    selected: Option<SavedProfile>,
    review: Option<Reviewed>,
}

impl Draft {
    fn composing(&self, cx: &App) -> bool {
        [
            &self.search,
            &self.label,
            &self.listen_port,
            &self.remote_host,
            &self.remote_port,
        ]
        .iter()
        .any(|i| i.read(cx).is_composing())
    }
    fn current(&self, cx: &App) -> Option<Reviewed> {
        if self.composing(cx) {
            return None;
        }
        let listen_port = self
            .listen_port
            .read(cx)
            .value()
            .trim()
            .parse::<u16>()
            .ok()?;
        let ip = if self.ipv6 {
            IpAddr::V6(Ipv6Addr::LOCALHOST)
        } else {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        };
        let listen = SocketAddr::new(ip, listen_port);
        let spec = if self.mode == Mode::Dynamic {
            ForwardRuleSpec::Dynamic { listen }
        } else {
            let remote_port = self
                .remote_port
                .read(cx)
                .value()
                .trim()
                .parse::<u16>()
                .ok()?;
            let remote_host = self.remote_host.read(cx).value().trim().to_owned();
            if self.mode == Mode::Remote {
                let ip: IpAddr = remote_host.parse().ok()?;
                ForwardRuleSpec::Remote {
                    listen,
                    destination: SocketAddr::new(ip, remote_port),
                }
            } else {
                ForwardRuleSpec::Local {
                    listen,
                    remote_host,
                    remote_port,
                }
            }
        };
        spec.validate().ok()?;
        Some(Reviewed {
            profile: self.selected.clone()?,
            spec,
        })
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum PromptKind {
    Proxy,
    Password,
    Passphrase,
}
impl PromptKind {
    fn from_state(state: &LocalForwardState) -> Option<Self> {
        match state {
            LocalForwardState::ProxyCredentialRequired
            | LocalForwardState::ProxyCredentialRejected => Some(Self::Proxy),
            LocalForwardState::PasswordRequired | LocalForwardState::PasswordRejected => {
                Some(Self::Password)
            }
            LocalForwardState::PassphraseRequired | LocalForwardState::PassphraseRejected => {
                Some(Self::Passphrase)
            }
            _ => None,
        }
    }
}

#[derive(Clone, Eq, PartialEq)]
struct RuleSource {
    id: String,
    document: ForwardRuleDocument,
}

#[derive(Clone, Eq, PartialEq)]
struct PromptOrigin {
    draft: Rc<()>,
    tab: Option<TabId>,
    pane: Option<(EntityId, u64)>,
    files_context: u64,
    close_epoch: u64,
}
impl PromptOrigin {
    fn matches(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.draft, &other.draft) && self == other
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct InputPlan {
    proxy: bool,
    ssh: Option<PromptKind>,
}
impl InputPlan {
    fn for_state(kind: PromptKind, authenticated_proxy: bool) -> Option<Self> {
        match kind {
            PromptKind::Proxy if authenticated_proxy => Some(Self {
                proxy: true,
                ssh: None,
            }),
            PromptKind::Proxy => None,
            PromptKind::Password | PromptKind::Passphrase => Some(Self {
                proxy: authenticated_proxy,
                ssh: Some(kind),
            }),
        }
    }
}
fn needs_proxy(profile: &SavedProfile) -> bool {
    profile
        .profile
        .proxy
        .as_ref()
        .is_some_and(|r| r.auth_mode == ProxyAuthMode::UserPassword)
}
struct Prompt {
    token: Rc<()>,
    source: u64,
    kind: PromptKind,
    plan: InputPlan,
    reviewed: Reviewed,
    rule_source: Option<RuleSource>,
    origin: PromptOrigin,
    proxy_user: Option<Entity<InputState>>,
    proxy_password: Option<Entity<InputState>>,
    ssh: Option<Entity<InputState>>,
    scope: FocusHandle,
    _leave: Subscription,
}
impl Prompt {
    fn fields(&self) -> impl Iterator<Item = &Entity<InputState>> {
        self.proxy_user
            .iter()
            .chain(self.proxy_password.iter())
            .chain(self.ssh.iter())
    }
    fn composing(&self, cx: &App) -> bool {
        self.fields().any(|f| f.read(cx).is_composing())
    }
}

struct Run {
    id: u64,
    reviewed: Reviewed,
    rule_source: Option<RuleSource>,
    task: LocalForward,
    state: LocalForwardState,
    stopping: bool,
    retried: bool,
}

#[derive(Default)]
pub(super) struct ForwardUi {
    draft: Option<Draft>,
    prompt: Option<Prompt>,
    runs: Vec<Run>,
    next_id: u64,
    notice: Option<String>,
    rules: Option<ForwardRuleDocument>,
    rules_readable: bool,
    confirm_remove: Option<StoredRule>,
}
fn exact_unknown_ack(current: &[u64], expected: &[u64]) -> bool {
    !current.is_empty() && current == expected
}

impl ForwardUi {
    pub(super) fn panel_open(&self) -> bool {
        self.draft.is_some()
    }
    pub(super) fn has_active(&self) -> bool {
        self.runs.iter().any(|r| !r.task.snapshot().terminal())
    }
    pub(super) fn active_ids(&self) -> Vec<u64> {
        self.runs
            .iter()
            .filter(|r| !r.task.snapshot().terminal())
            .map(|r| r.id)
            .collect()
    }
    pub(super) fn remote_unknown_ids(&self) -> Vec<u64> {
        self.runs
            .iter()
            .filter(|r| {
                matches!(
                    r.task.snapshot(),
                    LocalForwardState::RemoteCancelUnconfirmed(_)
                )
            })
            .map(|r| r.id)
            .collect()
    }
    pub(super) fn remote_unknown_descriptions(&self) -> Vec<String> {
        self.runs
            .iter()
            .filter(|r| {
                matches!(
                    r.task.snapshot(),
                    LocalForwardState::RemoteCancelUnconfirmed(_)
                )
            })
            .map(|r| format!("#{} · {}", r.id, rule_description(&r.reviewed)))
            .collect()
    }
    pub(super) fn acknowledge_remote_unknown(&mut self, expected: &[u64]) -> bool {
        if !exact_unknown_ack(&self.remote_unknown_ids(), expected) {
            return false;
        }
        self.runs.retain(|r| {
            !expected.contains(&r.id)
                || !matches!(
                    r.task.snapshot(),
                    LocalForwardState::RemoteCancelUnconfirmed(_)
                )
        });
        true
    }
    pub(super) fn active_count(&self) -> usize {
        self.runs
            .iter()
            .filter(|r| !r.task.snapshot().terminal())
            .count()
    }
    fn room(&self) -> bool {
        self.runs.len() < MAX_RECEIPTS && self.active_count() < MAX_ACTIVE
    }
}

impl Workspace {
    fn forward_surface_clear(&self) -> bool {
        if self.macro_ui.panel_open() {
            return false;
        }
        !self.launcher_panel_open()
            && !self.ai_ui.panel_open()
            && !self.display_settings.panel_open()
            && !self.vault_ui.panel_open()
            && self.closing.is_none()
            && self.command_panel.is_none()
            && self.snapshot_panel.is_none()
            && self.monitor_panel.is_none()
            && self.quick_search.is_none()
            && self.multi_exec.is_none()
            && !self.group_connect.preview_open()
            && self.serial.is_none()
            && !self.wsl_selecting()
            && self.grow.is_none()
            && self.moving.is_none()
            && self.shown_editor.is_none()
            && self.pending_editor.is_none()
            && !self.choosing_transfer_path
            && self.profiles.selection_idle()
    }
    pub(super) fn can_open_forwarding(&self, window: &mut Window, cx: &mut App) -> bool {
        !self.forwarding.panel_open()
            && self.forward_surface_clear()
            && window.is_window_active()
            && !window.has_active_dialog(cx)
            && !cx.has_active_drag()
    }
    pub(super) fn open_forwarding(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_open_forwarding(window, cx) {
            return;
        }
        self.invalidate_owner_transition(window);
        self.advance_files_context();
        self.profiles.invalidate_organizer_drag();
        let ticket = Rc::new(());
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(tr(cx, M::ForwardSearch)));
        let label =
            cx.new(|cx| InputState::new(window, cx).placeholder(tr(cx, M::ForwardRuleName)));
        let listen_port = cx.new(|cx| InputState::new(window, cx).default_value("8080"));
        let remote_host = cx.new(|cx| InputState::new(window, cx).default_value("127.0.0.1"));
        let remote_port =
            cx.new(|cx| InputState::new(window, cx).placeholder(tr(cx, M::ForwardRemotePort)));
        for input in [&search, &label, &listen_port, &remote_host, &remote_port] {
            let ticket = ticket.clone();
            cx.subscribe_in(
                input,
                window,
                move |this, _, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::Change)
                        && let Some(d) = this
                            .forwarding
                            .draft
                            .as_mut()
                            .filter(|d| Rc::ptr_eq(&d.ticket, &ticket))
                    {
                        d.review = None;
                        this.forwarding.notice = None;
                        this.clear_forward_secret(window, cx);
                        cx.notify();
                    }
                },
            )
            .detach();
        }
        self.forwarding.draft = Some(Draft {
            ticket,
            search,
            label,
            selected_rule: None,
            mode: Mode::Local,
            listen_port,
            ipv6: false,
            remote_host,
            remote_port,
            selected: None,
            review: None,
        });
        self.forwarding.notice = None;
        self.reload_rules(window, cx);
        cx.notify();
    }

    fn set_forward_profile(
        &mut self,
        ticket: &Rc<()>,
        profile: &SavedProfile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_forward_secret(window, cx);
        if let Some(d) = self
            .forwarding
            .draft
            .as_mut()
            .filter(|d| Rc::ptr_eq(&d.ticket, ticket))
        {
            d.selected = Some(profile.clone());
            d.review = None;
            self.forwarding.notice = None;
            cx.notify();
        }
    }

    fn forward_action_allowed(&self, window: &mut Window, cx: &mut App) -> bool {
        self.forwarding
            .draft
            .as_ref()
            .is_some_and(|d| !d.composing(cx))
            && self.forward_surface_clear()
            && self.close_notice.is_none()
            && window.is_window_active()
            && !window.has_active_dialog(cx)
            && !cx.has_active_drag()
    }

    fn review_forward(&mut self, ticket: &Rc<()>, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_forward_secret(window, cx);
        if !self.forward_action_allowed(window, cx) {
            return;
        }
        let Some(d) = self
            .forwarding
            .draft
            .as_ref()
            .filter(|d| Rc::ptr_eq(&d.ticket, ticket))
        else {
            return;
        };
        if !self.verify_rule_source() {
            self.forwarding.notice = Some(tr(cx, M::ForwardRuleChanged).into());
            cx.notify();
            return;
        }
        let Some(reviewed) = d.current(cx) else {
            self.forwarding.notice = Some(tr(cx, M::ForwardChooseValid).into());
            cx.notify();
            return;
        };
        if let Err(e) = self
            .profiles
            .verify_profile_selection(std::slice::from_ref(&reviewed.profile))
        {
            self.forwarding.notice =
                Some(format!("{}: {e}", tr(cx, M::ForwardConfigurationChanged)));
            cx.notify();
            return;
        }
        self.forwarding.draft.as_mut().unwrap().review = Some(reviewed);
        self.forwarding.notice = None;
        cx.notify();
    }

    fn start_reviewed_forward(
        &mut self,
        ticket: &Rc<()>,
        reviewed: &Reviewed,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.forward_action_allowed(window, cx) {
            return;
        }
        let Some(d) = self
            .forwarding
            .draft
            .as_ref()
            .filter(|d| Rc::ptr_eq(&d.ticket, ticket))
        else {
            return;
        };
        if d.review.as_ref() != Some(reviewed) || d.current(cx).as_ref() != Some(reviewed) {
            return;
        }
        if !self.verify_rule_source() {
            self.forwarding.notice = Some(tr(cx, M::ForwardOriginalRuleChanged).into());
            cx.notify();
            return;
        }
        let source = d.selected_rule.as_ref().and_then(|id| {
            self.forwarding.rules.as_ref().map(|doc| RuleSource {
                id: id.clone(),
                document: doc.clone(),
            })
        });
        if d.selected_rule.is_some() && source.is_none() {
            return;
        }
        self.clear_forward_secret(window, cx);
        if self.launch_forward(reviewed.clone(), source, AttemptInputs::new(), cx) {
            self.forwarding.draft.as_mut().unwrap().review = None;
        }
        cx.notify();
    }

    fn launch_forward(
        &mut self,
        reviewed: Reviewed,
        rule_source: Option<RuleSource>,
        credentials: AttemptInputs,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.verify_forward_source(&reviewed, rule_source.as_ref()) {
            self.forwarding.notice = Some(tr(cx, M::ForwardReviewChanged).into());
            cx.notify();
            return false;
        }
        if !self.forwarding.room() {
            self.forwarding.notice = Some(tr(cx, M::ForwardLimits).into());
            cx.notify();
            return false;
        }
        let Some(id) = self.forwarding.next_id.checked_add(1) else {
            return false;
        };
        let result =
            self.profiles
                .snapshot_profile_store()
                .and_then(|store| match &reviewed.spec {
                    ForwardRuleSpec::Local {
                        listen,
                        remote_host,
                        remote_port,
                    } => LocalForward::start_with_inputs(
                        store,
                        &reviewed.profile,
                        LocalForwardSpec {
                            listen: *listen,
                            remote_host: remote_host.clone(),
                            remote_port: *remote_port,
                        },
                        credentials,
                    ),
                    ForwardRuleSpec::Dynamic { listen } => LocalForward::start_dynamic_with_inputs(
                        store,
                        &reviewed.profile,
                        DynamicForwardSpec { listen: *listen },
                        credentials,
                    ),
                    ForwardRuleSpec::Remote {
                        listen,
                        destination,
                    } => LocalForward::start_remote_with_inputs(
                        store,
                        &reviewed.profile,
                        RemoteForwardSpec {
                            listen: *listen,
                            destination: *destination,
                        },
                        credentials,
                    ),
                });
        match result {
            Ok(task) => {
                self.forwarding.next_id = id;
                let state = task.snapshot();
                self.forwarding.runs.push(Run {
                    id,
                    reviewed,
                    rule_source,
                    task,
                    state,
                    stopping: false,
                    retried: false,
                });
                self.forwarding.notice =
                    Some(TunnelText::Started { id }.text(i18n::active(cx).effective));
                cx.notify();
                true
            }
            Err(e) => {
                self.forwarding.notice = Some(format!("{}: {e}", tr(cx, M::ForwardStartFailed)));
                cx.notify();
                false
            }
        }
    }

    fn forward_prompt_origin(&self, cx: &App) -> Option<PromptOrigin> {
        Some(PromptOrigin {
            draft: self.forwarding.draft.as_ref()?.ticket.clone(),
            tab: self.active_tab,
            pane: self
                .active_pane()
                .map(|p| (p.entity_id(), p.read(cx).quick_search_generation())),
            files_context: self.files_context,
            close_epoch: self.close_epoch,
        })
    }
    fn verify_forward_source(&self, reviewed: &Reviewed, source: Option<&RuleSource>) -> bool {
        self.profiles
            .verify_profile_selection(std::slice::from_ref(&reviewed.profile))
            .is_ok()
            && source.is_none_or(|r| {
                r.document.rules().iter().any(|row| row.id() == r.id)
                    && self
                        .profiles
                        .snapshot_profile_store()
                        .and_then(|p| p.forward_rule_store())
                        .and_then(|store| store.verify_loaded(Some(&r.document)))
                        .is_ok()
            })
    }
    fn begin_forward_secret(
        &mut self,
        id: u64,
        reviewed: &Reviewed,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.forward_action_allowed(window, cx) {
            return;
        }
        self.clear_forward_secret(window, cx);
        let Some(run) = self
            .forwarding
            .runs
            .iter()
            .find(|r| r.id == id && !r.retried && r.reviewed == *reviewed)
        else {
            return;
        };
        let Some(kind) = PromptKind::from_state(&run.task.snapshot()) else {
            return;
        };
        let Some(plan) = InputPlan::for_state(kind, needs_proxy(&reviewed.profile)) else {
            return;
        };
        let rule_source = run.rule_source.clone();
        if !self.verify_forward_source(reviewed, rule_source.as_ref()) {
            self.forwarding.notice = Some(tr(cx, M::ForwardReviewChanged).into());
            cx.notify();
            return;
        }
        let Some(origin) = self.forward_prompt_origin(cx) else {
            return;
        };
        let token = Rc::new(());
        let proxy_user = plan.proxy.then(|| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .masked(true)
                    .context_menu(false)
                    .placeholder(tr(cx, M::AttemptProxyUsername))
            })
        });
        let proxy_password = plan.proxy.then(|| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .masked(true)
                    .context_menu(false)
                    .placeholder(tr(cx, M::AttemptProxyPassword))
            })
        });
        let ssh = plan.ssh.map(|kind| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .masked(true)
                    .context_menu(false)
                    .placeholder(if kind == PromptKind::Password {
                        tr(cx, M::ForwardAttemptSshPassword)
                    } else {
                        tr(cx, M::ForwardAttemptKeyPassphrase)
                    })
            })
        });
        let Some(field) = proxy_user.as_ref().or(ssh.as_ref()).cloned() else {
            return;
        };
        let scope = cx.focus_handle();
        let leave = token.clone();
        let subscription = cx.on_focus_out(&scope, window, move |this, _, window, cx| {
            if this
                .forwarding
                .prompt
                .as_ref()
                .is_some_and(|p| Rc::ptr_eq(&p.token, &leave))
            {
                this.clear_forward_secret(window, cx);
            }
        });
        let focus_token = token.clone();
        let poll_token = token.clone();
        let workspace = cx.weak_entity();
        self.forwarding.prompt = Some(Prompt {
            token,
            source: id,
            kind,
            plan,
            reviewed: reviewed.clone(),
            rule_source,
            origin,
            proxy_user,
            proxy_password,
            ssh,
            scope,
            _leave: subscription,
        });
        window.defer(cx, move |window, cx| {
            if window.is_window_active()
                && workspace.upgrade().is_some_and(|w| {
                    w.read(cx)
                        .forwarding
                        .prompt
                        .as_ref()
                        .is_some_and(|p| Rc::ptr_eq(&p.token, &focus_token))
                })
            {
                field.read(cx).focus_handle(cx).focus(window, cx);
            }
        });
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |this, cx| {
            loop {
                executor.timer(Duration::from_millis(100)).await;
                if !this
                    .update_in(cx, |this, window, cx| {
                        let Some(prompt) = this
                            .forwarding
                            .prompt
                            .as_ref()
                            .filter(|p| Rc::ptr_eq(&p.token, &poll_token))
                        else {
                            return false;
                        };
                        let current = this.forward_prompt_origin(cx);
                        if !window.is_window_active()
                            || !current.as_ref().is_some_and(|o| prompt.origin.matches(o))
                            || !this.forward_surface_clear()
                            || this.close_notice.is_some()
                            || window.has_active_dialog(cx)
                        {
                            this.clear_forward_secret(window, cx);
                            return false;
                        }
                        true
                    })
                    .unwrap_or(false)
                {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }
    pub(super) fn clear_forward_secret(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(prompt) = self.forwarding.prompt.take() {
            for field in prompt.fields() {
                field.update(cx, |i, cx| i.set_value("", window, cx));
            }
            cx.notify();
        }
    }

    // Remove only the presentation and its one-shot credential field. Accepted
    // forwarding runs and their receipts belong to the workspace and keep running.
    pub(super) fn retire_forwarding_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_forward_secret(window, cx);
        self.forwarding.draft = None;
        cx.notify();
    }

    fn submit_forward_secret(
        &mut self,
        token: &Rc<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.forward_action_allowed(window, cx) {
            self.clear_forward_secret(window, cx);
            return;
        }
        let Some(prompt) = self
            .forwarding
            .prompt
            .as_ref()
            .filter(|p| Rc::ptr_eq(&p.token, token))
        else {
            return;
        };
        if !prompt.scope.contains_focused(window, cx) || prompt.composing(cx) {
            return;
        }
        let valid_origin = self
            .forward_prompt_origin(cx)
            .is_some_and(|o| prompt.origin.matches(&o));
        let source = prompt.source;
        let reviewed = prompt.reviewed.clone();
        let rule_source = prompt.rule_source.clone();
        let kind = prompt.kind;
        let plan = prompt.plan;
        if !valid_origin
            || !self.verify_forward_source(&reviewed, rule_source.as_ref())
            || InputPlan::for_state(kind, needs_proxy(&reviewed.profile)) != Some(plan)
            || !self.forwarding.runs.iter().any(|r| {
                r.id == source
                    && !r.retried
                    && r.reviewed == reviewed
                    && r.rule_source == rule_source
                    && PromptKind::from_state(&r.task.snapshot()) == Some(kind)
            })
        {
            self.clear_forward_secret(window, cx);
            self.forwarding.notice = Some(tr(cx, M::ForwardCredentialExpired).into());
            cx.notify();
            return;
        }
        // Construct one move-only bundle. Never fetch an SSH field until the
        // source task actually returned its pin-verified SSH prompt.
        let inputs = (|| {
            let mut inputs = AttemptInputs::new();
            if plan.proxy {
                let user_field = prompt.proxy_user.as_ref()?;
                let password_field = prompt.proxy_password.as_ref()?;
                let user = user_field.read(cx).text().to_string();
                let password = password_field.read(cx).text().to_string();
                inputs = inputs.with_proxy(ProxyCredential::new(user, password).ok()?);
            }
            if let Some(kind) = plan.ssh {
                let value = prompt.ssh.as_ref()?.read(cx).text().to_string();
                inputs = match kind {
                    PromptKind::Password => inputs.with_password(SshPassword::new(value)?),
                    PromptKind::Passphrase => inputs.with_passphrase(KeyPassphrase::new(value)?),
                    PromptKind::Proxy => return None,
                };
            }
            Some(inputs)
        })();
        self.clear_forward_secret(window, cx);
        let Some(inputs) = inputs else {
            self.forwarding.notice = Some(tr(cx, M::ForwardCredentialInvalid).into());
            cx.notify();
            return;
        };
        // Retire prior exact source before starting even if startup fails.
        // Another explicit reviewed start is needed; never cache/reuse input.
        let Some(run) = self.forwarding.runs.iter_mut().find(|r| r.id == source) else {
            return;
        };
        run.retried = true;
        self.launch_forward(reviewed, rule_source, inputs, cx);
        cx.notify();
    }

    pub(super) fn stop_all_forwarding(&mut self, expected: &[u64], cx: &mut Context<Self>) {
        if self.forwarding.active_ids() != expected {
            self.forwarding.notice = Some(tr(cx, M::ForwardStopChanged).into());
            cx.notify();
            return;
        }
        for run in &mut self.forwarding.runs {
            if !run.task.snapshot().terminal() {
                run.task.stop();
                run.stopping = true;
            }
        }
        cx.notify();
    }

    pub(super) fn poll_forwarding(&mut self, cx: &mut Context<Self>) {
        let mut changed = false;
        for run in &mut self.forwarding.runs {
            let current = run.task.snapshot();
            if current != run.state {
                run.state = current;
                changed = true;
            }
        }
        if changed {
            if self.close_notice == Some(Close::Window)
                && self.close_state(Close::Window, cx).0.is_none()
            {
                self.close_notice = None;
            }
            cx.notify();
        }
    }

    pub(super) fn render_forwarding(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let draft = self.forwarding.draft.as_ref()?;
        let ticket = draft.ticket.clone();
        let select_ticket = ticket.clone();
        let profile_rows = self
            .profiles
            .snapshot_profile_store()
            .ok()
            .map(|s| s.search_records(&draft.search.read(cx).value()))
            .unwrap_or_default();
        let selection = draft.selected.as_ref().map(|p| {
            format!(
                "{} · {}@{}",
                p.profile.label.escape_debug(),
                p.profile.user.escape_debug(),
                p.profile.address.escape_debug()
            )
        });
        let current = draft.current(cx);
        let ipv4 = ticket.clone();
        let ipv6 = ticket.clone();
        let review = ticket.clone();
        let close = ticket.clone();
        Some(
            div()
                .id("forwarding-panel")
                .flex_1()
                .min_h(px(0.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap_2()
                .p_2()
                .child(div().text_sm().child(tr(cx, M::ForwardTitle)))
                .child(div().text_xs().child(tr(cx, M::ForwardScopePolicy)))
                .child(self.render_saved_rules(draft, cx))
                .child(Input::new(&draft.search).small())
                .child(
                    div().text_xs().child(
                        TunnelText::Matches {
                            count: profile_rows.len(),
                            limit: MAX_PICK_ROWS,
                        }
                        .text(i18n::active(cx).effective),
                    ),
                )
                .children(
                    profile_rows
                        .into_iter()
                        .take(MAX_PICK_ROWS)
                        .enumerate()
                        .map(|(i, p)| {
                            let profile = p.clone();
                            let token = select_ticket.clone();
                            let selected = draft.selected.as_ref().is_some_and(|r| r.id == p.id);
                            Button::new(("forward-profile", i))
                                .small()
                                .label(format!(
                                    "{}{} · {}",
                                    if selected { "✓ " } else { "" },
                                    p.profile.label.escape_debug(),
                                    p.profile.address.escape_debug()
                                ))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.set_forward_profile(&token, &profile, window, cx)
                                }))
                        }),
                )
                .children(selection.map(|s| div().text_xs().child(s)))
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .child(
                            Button::new("forward-ipv4")
                                .small()
                                .label(if draft.ipv6 {
                                    "127.0.0.1"
                                } else {
                                    "✓ 127.0.0.1"
                                })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.clear_forward_secret(window, cx);
                                    if let Some(d) = this
                                        .forwarding
                                        .draft
                                        .as_mut()
                                        .filter(|d| Rc::ptr_eq(&d.ticket, &ipv4))
                                    {
                                        d.ipv6 = false;
                                        d.review = None;
                                        cx.notify();
                                    }
                                })),
                        )
                        .child(
                            Button::new("forward-ipv6")
                                .small()
                                .label(if draft.ipv6 { "✓ ::1" } else { "::1" })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.clear_forward_secret(window, cx);
                                    if let Some(d) = this
                                        .forwarding
                                        .draft
                                        .as_mut()
                                        .filter(|d| Rc::ptr_eq(&d.ticket, &ipv6))
                                    {
                                        d.ipv6 = true;
                                        d.review = None;
                                        cx.notify();
                                    }
                                })),
                        ),
                )
                .child(
                    div().flex().gap_1().children(
                        [Mode::Local, Mode::Dynamic, Mode::Remote]
                            .into_iter()
                            .enumerate()
                            .map(|(i, mode)| {
                                let token = ticket.clone();
                                Button::new(("forward-mode", i))
                                    .small()
                                    .label(format!(
                                        "{}{}",
                                        if draft.mode == mode { "✓ " } else { "" },
                                        mode.label(i18n::active(cx).effective)
                                    ))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.clear_forward_secret(window, cx);
                                        if let Some(d) = this
                                            .forwarding
                                            .draft
                                            .as_mut()
                                            .filter(|d| Rc::ptr_eq(&d.ticket, &token))
                                        {
                                            d.mode = mode;
                                            d.review = None;
                                            cx.notify();
                                        }
                                    }))
                            }),
                    ),
                )
                .children(
                    (draft.mode == Mode::Dynamic)
                        .then(|| div().text_xs().child(tr(cx, M::ForwardSocksPolicy))),
                )
                .children(
                    (draft.mode == Mode::Remote)
                        .then(|| div().text_xs().child(tr(cx, M::ForwardReversePolicy))),
                )
                .child(div().text_xs().child(if draft.mode == Mode::Remote {
                    tr(cx, M::ForwardRequestedPort)
                } else {
                    tr(cx, M::ForwardLocalPort)
                }))
                .child(Input::new(&draft.listen_port).small())
                .children((draft.mode != Mode::Dynamic).then(|| {
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(div().text_xs().child(if draft.mode == Mode::Remote {
                            tr(cx, M::ForwardLocalTargetIp)
                        } else {
                            tr(cx, M::ForwardRemoteHost)
                        }))
                        .child(Input::new(&draft.remote_host).small())
                        .child(div().text_xs().child(if draft.mode == Mode::Remote {
                            tr(cx, M::ForwardLocalTargetPort)
                        } else {
                            tr(cx, M::ForwardRemoteTargetPort)
                        }))
                        .child(Input::new(&draft.remote_port).small())
                }))
                .child(
                    Button::new("forward-review")
                        .small()
                        .label(tr(cx, M::ForwardReview))
                        .disabled(current.is_none() || self.close_notice.is_some())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.review_forward(&review, window, cx)
                        })),
                )
                .children(draft.review.as_ref().map(|r| {
                    let reviewed = r.clone();
                    let token = ticket.clone();
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .border_1()
                        .border_color(cx.theme().border)
                        .p_1()
                        .child(
                            div()
                                .text_xs()
                                .child(rule_description_for(r, i18n::active(cx).effective)),
                        )
                        .child(
                            Button::new("forward-start")
                                .small()
                                .primary()
                                .label(tr(cx, M::ForwardConfirmStart))
                                .disabled(
                                    current.as_ref() != Some(r)
                                        || !self.forwarding.room()
                                        || self.close_notice.is_some(),
                                )
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.start_reviewed_forward(&token, &reviewed, window, cx)
                                })),
                        )
                }))
                .children(
                    self.forwarding
                        .notice
                        .as_ref()
                        .map(|s| div().text_xs().child(s.clone())),
                )
                .child(div().text_sm().child(format!(
                    "{} · {} {}",
                    tr(cx, M::ForwardTasksReceipts),
                    self.forwarding.active_count(),
                    tr(cx, M::ForwardActive)
                )))
                .children(self.forwarding.runs.iter().map(|r| {
                    let id = r.id;
                    let reviewed = r.reviewed.clone();
                    let terminal = r.state.terminal();
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .border_1()
                        .border_color(cx.theme().border)
                        .p_1()
                        .child(div().text_xs().child(format!(
                            "#{id} · {}",
                            rule_description_for(&r.reviewed, i18n::active(cx).effective)
                        )))
                        .child(div().text_xs().child(state_description_for(
                            &r.state,
                            r.stopping,
                            matches!(r.reviewed.spec, ForwardRuleSpec::Remote { .. }),
                            i18n::active(cx).effective,
                        )))
                        .children((!terminal).then(|| {
                            Button::new(("forward-stop", id))
                                .small()
                                .label(if r.stopping {
                                    tr(cx, M::ForwardStopping)
                                } else {
                                    tr(cx, M::ForwardStop)
                                })
                                .disabled(r.stopping)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.clear_forward_secret(window, cx);
                                    if let Some(run) =
                                        this.forwarding.runs.iter_mut().find(|run| {
                                            run.id == id && !run.task.snapshot().terminal()
                                        })
                                    {
                                        run.task.stop();
                                        run.stopping = true;
                                        cx.notify();
                                    }
                                }))
                        }))
                        .children(
                            (terminal && PromptKind::from_state(&r.state).is_some() && !r.retried)
                                .then(|| {
                                    Button::new(("forward-auth", id))
                                        .small()
                                        .label(
                                            if PromptKind::from_state(&r.state)
                                                == Some(PromptKind::Proxy)
                                            {
                                                tr(cx, M::ForwardEnterProxy)
                                            } else if needs_proxy(&r.reviewed.profile) {
                                                tr(cx, M::ForwardReenterBoth)
                                            } else {
                                                tr(cx, M::ForwardEnterSsh)
                                            },
                                        )
                                        .disabled(self.close_notice.is_some())
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.begin_forward_secret(id, &reviewed, window, cx)
                                        }))
                                }),
                        )
                        .children(terminal.then(|| {
                            Button::new(("forward-dismiss", id))
                                .small()
                                .ghost()
                                .label(
                                    if matches!(
                                        r.state,
                                        LocalForwardState::RemoteCancelUnconfirmed(_)
                                    ) {
                                        tr(cx, M::ForwardAcknowledgeUnknown)
                                    } else {
                                        tr(cx, M::ForwardClearReceipt)
                                    },
                                )
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.clear_forward_secret(window, cx);
                                    this.forwarding.runs.retain(|run| {
                                        run.id != id || !run.task.snapshot().terminal()
                                    });
                                    if this.close_notice == Some(Close::Window)
                                        && this.close_state(Close::Window, cx).0.is_none()
                                    {
                                        this.close_notice = None;
                                    }
                                    cx.notify();
                                }))
                        }))
                }))
                .children(self.forwarding.prompt.as_ref().map(|p| {
                    let submit = p.token.clone();
                    let cancel = p.token.clone();
                    div()
                        .track_focus(&p.scope)
                        .flex()
                        .flex_col()
                        .gap_1()
                        .p_1()
                        .border_1()
                        .border_color(cx.theme().border)
                        .child(div().text_xs().child(format!(
                            "{} #{}\n{}",
                            tr(cx, M::ForwardNewAttemptFrom),
                            p.source,
                            rule_description_for(&p.reviewed, i18n::active(cx).effective)
                        )))
                        .children(
                            p.plan
                                .proxy
                                .then(|| div().text_xs().child(tr(cx, M::ForwardProxyPlaintext))),
                        )
                        .children(
                            p.plan
                                .ssh
                                .is_some()
                                .then(|| div().text_xs().child(tr(cx, M::ForwardRecheckPin))),
                        )
                        .children(p.fields().map(|f| Input::new(f).small()))
                        .child(
                            Button::new("forward-secret-submit")
                                .small()
                                .primary()
                                .label(tr(cx, M::ForwardConfirmSecret))
                                .disabled(p.composing(cx))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.submit_forward_secret(&submit, window, cx)
                                })),
                        )
                        .child(
                            Button::new("forward-secret-cancel")
                                .small()
                                .ghost()
                                .label(tr(cx, M::ForwardCancelInput))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if this
                                        .forwarding
                                        .prompt
                                        .as_ref()
                                        .is_some_and(|p| Rc::ptr_eq(&p.token, &cancel))
                                    {
                                        this.clear_forward_secret(window, cx);
                                    }
                                })),
                        )
                }))
                .children(self.forwarding.has_active().then(|| {
                    let expected = self.forwarding.active_ids();
                    Button::new("forward-stop-all")
                        .small()
                        .label(tr(cx, M::ForwardStopAll))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.clear_forward_secret(window, cx);
                            this.stop_all_forwarding(&expected, cx)
                        }))
                }))
                .child(
                    Button::new("forward-close-panel")
                        .small()
                        .ghost()
                        .label(tr(cx, M::ForwardClose))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if this
                                .forwarding
                                .draft
                                .as_ref()
                                .is_some_and(|d| Rc::ptr_eq(&d.ticket, &close))
                            {
                                this.retire_forwarding_panel(window, cx);
                            }
                        })),
                )
                .into_any_element(),
        )
    }
}

fn rule_description(r: &Reviewed) -> String {
    rule_description_for(r, Locale::SimplifiedChinese)
}
fn rule_description_for(r: &Reviewed, locale: Locale) -> String {
    let endpoint = format!(
        "{} · {}@{}{}",
        r.profile.profile.label.escape_debug(),
        r.profile.profile.user.escape_debug(),
        r.profile.profile.address.escape_debug(),
        crate::workspace_profiles::profile_route_suffix(&r.profile.profile)
    );
    match (&r.spec, locale) {
        (
            ForwardRuleSpec::Local {
                listen,
                remote_host,
                remote_port,
            },
            Locale::English,
        ) => format!(
            "{endpoint} · {listen} → remote {}:{remote_port}",
            remote_host.escape_debug()
        ),
        (
            ForwardRuleSpec::Local {
                listen,
                remote_host,
                remote_port,
            },
            Locale::SimplifiedChinese,
        ) => format!(
            "{endpoint} · {listen} → 远端 {}:{remote_port}",
            remote_host.escape_debug()
        ),
        (ForwardRuleSpec::Dynamic { listen }, Locale::English) => format!(
            "{endpoint} · {listen} SOCKS5, no local authentication; local processes can access destinations allowed by this SSH server"
        ),
        (ForwardRuleSpec::Dynamic { listen }, Locale::SimplifiedChinese) => format!(
            "{endpoint} · {listen} SOCKS5，无本地认证；本机进程可访问该 SSH 服务器允许的目标"
        ),
        (
            ForwardRuleSpec::Remote {
                listen,
                destination,
            },
            Locale::English,
        ) => format!(
            "{endpoint} · requested remote {listen} → local {destination}; independently verify actual server binding scope"
        ),
        (
            ForwardRuleSpec::Remote {
                listen,
                destination,
            },
            Locale::SimplifiedChinese,
        ) => format!(
            "{endpoint} · 请求远端 {listen} → 本机 {destination}；服务器实际监听范围须另行核对"
        ),
    }
}
#[cfg(test)]
fn state_description(state: &LocalForwardState, stopping: bool, remote: bool) -> String {
    state_description_for(state, stopping, remote, Locale::SimplifiedChinese)
}
fn state_description_for(
    state: &LocalForwardState,
    stopping: bool,
    remote: bool,
    locale: Locale,
) -> String {
    if stopping && !state.terminal() {
        return if remote {
            M::ForwardStopWaitingRemote.text(locale)
        } else {
            M::ForwardStopWaitingLocal.text(locale)
        }
        .into();
    }
    match state {
        LocalForwardState::Starting => M::ForwardStarting.text(locale).into(),
        LocalForwardState::Running {
            bound,
            active_relays,
            completed_relays,
            failed_relays,
        } => format!(
            "{} {bound} · {} {active_relays} · {} {completed_relays} · {} {failed_relays}",
            if remote {
                M::ForwardServerAck.text(locale)
            } else {
                M::ForwardListening.text(locale)
            },
            M::ForwardActive.text(locale),
            M::ForwardCompleted.text(locale),
            M::Failure.text(locale)
        ),
        LocalForwardState::PassphraseRequired => M::ForwardPassphraseRequired.text(locale).into(),
        LocalForwardState::PassphraseRejected => M::ForwardPassphraseRejected.text(locale).into(),
        LocalForwardState::PasswordRequired => M::ForwardPasswordRequired.text(locale).into(),
        LocalForwardState::PasswordRejected => M::ForwardPasswordRejected.text(locale).into(),
        LocalForwardState::ProxyCredentialRequired => M::ForwardProxyRequired.text(locale).into(),
        LocalForwardState::ProxyCredentialRejected => M::ForwardProxyRejected.text(locale).into(),
        LocalForwardState::Stopped => if remote {
            M::ForwardRemoteStopped.text(locale)
        } else {
            M::ForwardLocalStopped.text(locale)
        }
        .into(),
        LocalForwardState::Failed(e) => {
            format!("{}: {}", M::Failure.text(locale), e.escape_debug())
        }
        LocalForwardState::RemoteCancelUnconfirmed(e) => TunnelText::CancelUnknown {
            detail: &e.escape_debug().to_string(),
        }
        .text(locale),
    }
}

impl Workspace {
    fn reload_rules(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_forward_secret(window, cx);
        self.forwarding.confirm_remove = None;
        match self
            .profiles
            .snapshot_profile_store()
            .and_then(|p| p.forward_rule_store())
            .and_then(|s| s.load())
        {
            Ok(doc) => {
                self.forwarding.rules = doc;
                self.forwarding.rules_readable = true;
                self.forwarding.notice = Some(tr(cx, M::ForwardRulesReloaded).into());
            }
            Err(e) => {
                self.forwarding.rules = None;
                self.forwarding.rules_readable = false;
                self.forwarding.notice =
                    Some(format!("{}: {e}", tr(cx, M::ForwardRulesReadFailed)));
            }
        }
        if let Some(d) = self.forwarding.draft.as_mut() {
            d.selected_rule = None;
            d.review = None;
        }
        cx.notify();
    }
    fn verify_rule_source(&self) -> bool {
        if self
            .forwarding
            .draft
            .as_ref()
            .is_none_or(|d| d.selected_rule.is_none())
        {
            return true;
        }
        self.forwarding.rules_readable
            && self
                .profiles
                .snapshot_profile_store()
                .and_then(|p| p.forward_rule_store())
                .and_then(|s| s.verify_loaded(self.forwarding.rules.as_ref()))
                .is_ok()
    }
    fn load_rule(
        &mut self,
        ticket: &Rc<()>,
        expected: &StoredRule,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_forward_secret(window, cx);
        if !self.forward_action_allowed(window, cx)
            || !self
                .forwarding
                .draft
                .as_ref()
                .is_some_and(|d| Rc::ptr_eq(&d.ticket, ticket))
        {
            return;
        }
        let result = (|| {
            let doc = self
                .forwarding
                .rules
                .as_ref()
                .filter(|d| d.rules().contains(expected))
                .ok_or_else(|| std::io::Error::other("规则已变化。"))?;
            let store = self.profiles.snapshot_profile_store()?;
            store.forward_rule_store()?.verify_loaded(Some(doc))?;
            Ok::<_, std::io::Error>((store.resolve_forward_rule(expected)?, expected.spec()?))
        })();
        match result {
            Ok((row, spec)) => {
                self.clear_forward_secret(window, cx);
                if ![
                    IpAddr::V4(Ipv4Addr::LOCALHOST),
                    IpAddr::V6(Ipv6Addr::LOCALHOST),
                ]
                .contains(&spec.listen().ip())
                {
                    self.forwarding.notice = Some(tr(cx, M::ForwardLoopbackUnsupported).into());
                    cx.notify();
                    return;
                }
                let d = self.forwarding.draft.as_mut().unwrap();
                d.label.update(cx, |input, cx| {
                    input.set_value(expected.label(), window, cx)
                });
                d.listen_port.update(cx, |input, cx| {
                    input.set_value(spec.listen().port().to_string(), window, cx)
                });
                d.ipv6 = spec.listen().ip().is_ipv6();
                match spec {
                    ForwardRuleSpec::Local {
                        remote_host,
                        remote_port,
                        ..
                    } => {
                        d.mode = Mode::Local;
                        d.remote_host
                            .update(cx, |input, cx| input.set_value(remote_host, window, cx));
                        d.remote_port.update(cx, |input, cx| {
                            input.set_value(remote_port.to_string(), window, cx)
                        });
                    }
                    ForwardRuleSpec::Dynamic { .. } => d.mode = Mode::Dynamic,
                    ForwardRuleSpec::Remote { destination, .. } => {
                        d.mode = Mode::Remote;
                        d.remote_host.update(cx, |input, cx| {
                            input.set_value(destination.ip().to_string(), window, cx)
                        });
                        d.remote_port.update(cx, |input, cx| {
                            input.set_value(destination.port().to_string(), window, cx)
                        });
                    }
                }
                d.selected = Some(row);
                d.selected_rule = Some(expected.id().into());
                d.review = None;
                self.forwarding.confirm_remove = None;
                self.forwarding.notice = Some(tr(cx, M::ForwardSavedRuleSelected).into());
            }
            Err(e) => {
                self.forwarding.notice = Some(format!("{}: {e}", tr(cx, M::ForwardRuleUnavailable)))
            }
        }
        cx.notify();
    }
    fn save_rule(
        &mut self,
        ticket: &Rc<()>,
        replace: bool,
        expected: &Reviewed,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_forward_secret(window, cx);
        if !self.forward_action_allowed(window, cx) || !self.forwarding.rules_readable {
            return;
        }
        let Some(d) = self
            .forwarding
            .draft
            .as_ref()
            .filter(|d| Rc::ptr_eq(&d.ticket, ticket))
        else {
            return;
        };
        if d.review.as_ref() != Some(expected) || d.current(cx).as_ref() != Some(expected) {
            return;
        }
        let id = if replace {
            let Some(id) = d.selected_rule.as_deref() else {
                return;
            };
            Some(id)
        } else {
            None
        };
        let label = d.label.read(cx).value().trim().to_owned();
        let result = self.profiles.snapshot_profile_store().and_then(|p| {
            p.save_forward_rule(
                self.forwarding.rules.as_ref(),
                id,
                &label,
                &expected.profile,
                &expected.spec,
            )
        });
        match result {
            Ok((doc, id)) => {
                self.forwarding.rules = Some(doc);
                self.forwarding.draft.as_mut().unwrap().selected_rule = Some(id);
                self.forwarding.confirm_remove = None;
                self.forwarding.notice = Some(tr(cx, M::ForwardRuleSaved).into());
            }
            Err(e) => {
                self.forwarding.notice =
                    Some(format!("{}: {e}", tr(cx, M::ForwardRuleSaveUnconfirmed)))
            }
        }
        cx.notify();
    }
    fn delete_rule(
        &mut self,
        ticket: &Rc<()>,
        expected: &StoredRule,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_forward_secret(window, cx);
        if !self.forward_action_allowed(window, cx)
            || !self
                .forwarding
                .draft
                .as_ref()
                .is_some_and(|d| Rc::ptr_eq(&d.ticket, ticket))
            || self.forwarding.confirm_remove.as_ref() != Some(expected)
        {
            return;
        }
        let result = (|| {
            let doc = self
                .forwarding
                .rules
                .as_ref()
                .filter(|d| d.rules().contains(expected))
                .ok_or_else(|| std::io::Error::other("规则已变化。"))?;
            self.profiles
                .snapshot_profile_store()?
                .forward_rule_store()?
                .remove(doc, expected.id())
        })();
        self.forwarding.confirm_remove = None;
        match result {
            Ok(doc) => {
                self.forwarding.rules = Some(doc);
                if let Some(d) = self
                    .forwarding
                    .draft
                    .as_mut()
                    .filter(|d| d.selected_rule.as_deref() == Some(expected.id()))
                {
                    d.selected_rule = None;
                    d.review = None;
                }
                self.forwarding.notice = Some(tr(cx, M::ForwardRuleDeleted).into());
            }
            Err(e) => {
                self.forwarding.notice =
                    Some(format!("{}: {e}", tr(cx, M::ForwardRuleDeleteUnconfirmed)))
            }
        }
        cx.notify();
    }
    fn render_saved_rules(&self, draft: &Draft, cx: &Context<Self>) -> AnyElement {
        let ticket = draft.ticket.clone();
        let reload = ticket.clone();
        div()
            .flex()
            .flex_col()
            .gap_1()
            .border_1()
            .border_color(cx.theme().border)
            .p_1()
            .child(div().text_sm().child(tr(cx, M::ForwardLocalRules)))
            .child(
                Button::new("forward-rules-reload")
                    .small()
                    .ghost()
                    .label(tr(cx, M::CommandReload))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if this
                            .forwarding
                            .draft
                            .as_ref()
                            .is_some_and(|d| Rc::ptr_eq(&d.ticket, &reload))
                        {
                            this.reload_rules(window, cx);
                        }
                    })),
            )
            .children(self.forwarding.rules.as_ref().map(|doc| {
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(doc.rules().iter().enumerate().map(|(i, r)| {
                        let load = r.clone();
                        let remove = r.clone();
                        let a = ticket.clone();
                        let b = ticket.clone();
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                Button::new(("forward-rule-select", i))
                                    .small()
                                    .label(format!(
                                        "{}{}",
                                        if draft.selected_rule.as_deref() == Some(r.id()) {
                                            "✓ "
                                        } else {
                                            ""
                                        },
                                        r.label().escape_debug()
                                    ))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.load_rule(&a, &load, window, cx)
                                    })),
                            )
                            .child(
                                Button::new(("forward-rule-remove", i))
                                    .xsmall()
                                    .ghost()
                                    .label(tr(cx, M::ForwardDeleteRule))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if this
                                            .forwarding
                                            .draft
                                            .as_ref()
                                            .is_some_and(|d| Rc::ptr_eq(&d.ticket, &b))
                                            && this
                                                .forwarding
                                                .rules
                                                .as_ref()
                                                .is_some_and(|d| d.rules().contains(&remove))
                                        {
                                            this.forwarding.confirm_remove = Some(remove.clone());
                                            cx.notify();
                                        }
                                    })),
                            )
                    }))
            }))
            .children(self.forwarding.confirm_remove.as_ref().map(|r| {
                let expected = r.clone();
                let a = ticket.clone();
                let b = ticket.clone();
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div().text_xs().child(
                            TunnelText::DeleteRule {
                                label: &r.label().escape_debug().to_string(),
                            }
                            .text(i18n::active(cx).effective),
                        ),
                    )
                    .child(
                        Button::new("forward-rule-delete-confirm")
                            .small()
                            .label(tr(cx, M::ConfirmDelete))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.delete_rule(&a, &expected, window, cx)
                            })),
                    )
                    .child(
                        Button::new("forward-rule-delete-cancel")
                            .small()
                            .ghost()
                            .label(tr(cx, M::Cancel))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if this
                                    .forwarding
                                    .draft
                                    .as_ref()
                                    .is_some_and(|d| Rc::ptr_eq(&d.ticket, &b))
                                {
                                    this.forwarding.confirm_remove = None;
                                    cx.notify();
                                }
                            })),
                    )
            }))
            .children(draft.selected_rule.as_ref().map(|_| {
                let a = ticket.clone();
                Button::new("forward-rule-detach")
                    .small()
                    .ghost()
                    .label(tr(cx, M::ForwardDetachRule))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.clear_forward_secret(window, cx);
                        if let Some(d) = this
                            .forwarding
                            .draft
                            .as_mut()
                            .filter(|d| Rc::ptr_eq(&d.ticket, &a))
                        {
                            d.selected_rule = None;
                            d.review = None;
                            cx.notify();
                        }
                    }))
            }))
            .child(Input::new(&draft.label).small())
            .children(draft.review.as_ref().map(|reviewed| {
                let expected = reviewed.clone();
                let updated = reviewed.clone();
                let a = ticket.clone();
                let b = ticket.clone();
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        Button::new("forward-rule-save-new")
                            .small()
                            .label(tr(cx, M::ForwardSaveReviewed))
                            .disabled(
                                !self.forwarding.rules_readable
                                    || draft.current(cx).as_ref() != Some(reviewed)
                                    || draft.label.read(cx).value().trim().is_empty(),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.save_rule(&a, false, &expected, window, cx)
                            })),
                    )
                    .children(draft.selected_rule.as_ref().map(|_| {
                        Button::new("forward-rule-update")
                            .small()
                            .label(tr(cx, M::ForwardUpdateSelected))
                            .disabled(
                                !self.forwarding.rules_readable
                                    || draft.current(cx).as_ref() != Some(reviewed)
                                    || draft.label.read(cx).value().trim().is_empty(),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.save_rule(&b, true, &updated, window, cx)
                            }))
                    }))
            }))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // Verify the actual presentation retirement helper and the explicit close
    // action use exactly the same non-stopping path. This is a source guard,
    // not a substitute for the worker/receipt tests.
    #[::core::prelude::v1::test]
    fn retiring_forwarding_overlay_does_not_stop_or_acknowledge_runs() {
        let source = include_str!("local_forward_ui.rs")
            .split_once("#[cfg(test)]")
            .unwrap()
            .0;
        let body = source
            .split_once("pub(super) fn retire_forwarding_panel(")
            .unwrap()
            .1
            .split_once("    fn submit_forward_secret(")
            .unwrap()
            .0;
        assert!(body.contains("self.clear_forward_secret(window, cx);"));
        assert!(body.contains("self.forwarding.draft = None;"));
        assert!(!body.contains(".runs"));
        assert!(!body.contains(".notice"));
        assert!(!body.contains(".stop"));
        assert!(!body.contains("acknowledge"));
        assert!(source.contains("this.retire_forwarding_panel(window, cx);"));
        let workspace = include_str!("../workspace.rs");
        let receipt = workspace
            .split_once("Button::new(\"close-view-transfer-receipts\")")
            .unwrap()
            .1;
        let close = receipt
            .find("this.retire_forwarding_panel(window, cx);")
            .unwrap();
        assert!(receipt.find("close_receipt_view(").unwrap() < close);
    }

    #[::core::prelude::v1::test]
    fn only_explicit_auth_terminal_states_enable_new_secret() {
        assert!(PromptKind::from_state(&LocalForwardState::Starting).is_none());
        assert!(PromptKind::from_state(&LocalForwardState::Stopped).is_none());
        assert!(PromptKind::from_state(&LocalForwardState::Failed("fixture".into())).is_none());
        assert!(
            PromptKind::from_state(&LocalForwardState::PasswordRequired)
                == Some(PromptKind::Password)
        );
        assert!(
            PromptKind::from_state(&LocalForwardState::PassphraseRejected)
                == Some(PromptKind::Passphrase)
        );
        let f = ForwardUi::default();
        assert!(f.room() && !f.has_active() && f.active_ids().is_empty() && !f.panel_open());
    }
    #[::core::prelude::v1::test]
    fn proxy_prompt_plan_never_collects_ssh_before_pin_verified_state() {
        for state in [
            LocalForwardState::ProxyCredentialRequired,
            LocalForwardState::ProxyCredentialRejected,
        ] {
            let kind = PromptKind::from_state(&state).unwrap();
            assert!(kind == PromptKind::Proxy);
            assert!(
                InputPlan::for_state(kind, true)
                    == Some(InputPlan {
                        proxy: true,
                        ssh: None
                    })
            );
            assert!(InputPlan::for_state(kind, false).is_none());
            assert!(state_description(&state, false, false).contains("代理"));
            assert!(!state_description(&state, false, false).contains("尚未接入"));
        }
        for (state, kind) in [
            (LocalForwardState::PasswordRequired, PromptKind::Password),
            (LocalForwardState::PasswordRejected, PromptKind::Password),
            (
                LocalForwardState::PassphraseRequired,
                PromptKind::Passphrase,
            ),
            (
                LocalForwardState::PassphraseRejected,
                PromptKind::Passphrase,
            ),
        ] {
            assert!(PromptKind::from_state(&state) == Some(kind));
            assert!(
                InputPlan::for_state(kind, true)
                    == Some(InputPlan {
                        proxy: true,
                        ssh: Some(kind)
                    })
            );
            assert!(
                InputPlan::for_state(kind, false)
                    == Some(InputPlan {
                        proxy: false,
                        ssh: Some(kind)
                    })
            );
        }
    }

    #[::core::prelude::v1::test]
    fn credential_prompt_does_not_retarget_reopened_or_reconnected_surface() {
        let initial = PromptOrigin {
            draft: Rc::new(()),
            tab: Some(TabId(1)),
            pane: Some((EntityId::from(1), 5)),
            files_context: 3,
            close_epoch: 4,
        };
        assert!(initial.matches(&initial.clone()));
        let mut changed = initial.clone();
        changed.draft = Rc::new(());
        assert!(!initial.matches(&changed));
        let mut changed = initial.clone();
        changed.pane = Some((EntityId::from(1), 6));
        assert!(!initial.matches(&changed));
        let mut changed = initial.clone();
        changed.pane = Some((EntityId::from(2), 5));
        assert!(!initial.matches(&changed));
        let mut changed = initial.clone();
        changed.close_epoch += 1;
        assert!(!initial.matches(&changed));
        let mut changed = initial.clone();
        changed.files_context += 1;
        assert!(!initial.matches(&changed));
    }
    #[::core::prelude::v1::test]
    fn unknown_forward_ack_requires_the_exact_displayed_nonempty_set() {
        assert!(!super::exact_unknown_ack(&[], &[]));
        assert!(super::exact_unknown_ack(&[1, 9], &[1, 9]));
        assert!(!super::exact_unknown_ack(&[1, 9, 10], &[1, 9]));
        assert!(!super::exact_unknown_ack(&[9], &[1, 9]));
        assert!(!super::exact_unknown_ack(&[1, 9], &[9, 1]));
        let state = LocalForwardState::RemoteCancelUnconfirmed("fixture".into());
        assert!(state.terminal());
        assert!(PromptKind::from_state(&state).is_none());
        assert!(super::state_description(&state, false, true).contains("撤销未确认"));
        let english = super::state_description_for(&state, false, true, Locale::English);
        assert!(english.contains("Remote cancellation unconfirmed"));
        assert!(english.contains("fixture") && english.contains("verify server listener state"));
        assert!(!english.contains("stopped"));
    }
}
