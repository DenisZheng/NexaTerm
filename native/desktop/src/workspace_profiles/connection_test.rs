//! Explicit fingerprint discovery, pin-only and login test for the current form.
use super::*;
use crate::workspace::ProfileTestContext;
use session_core::{
    AttemptInputs, Fingerprint, KeyPassphrase, SshPassword, TestOutcome, TestSecret, TestTask,
    discover_host_routed_with_credential,
    proxy::{ProxyCredential, ProxyEndpoint, ProxyError},
    test_login_with_inputs, verify_host_routed_with_credential,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Discover,
    Verify,
    Login,
}
#[derive(Clone, Eq, PartialEq)]
struct Reviewed {
    mode: Mode,
    profile: Profile,
}
impl Reviewed {
    fn from_form(mode: Mode, form: &Form, cx: &App) -> Self {
        Self {
            mode,
            profile: form.profile(cx),
        }
    }
    fn mode(&self) -> Mode {
        self.mode
    }
    fn address(&self) -> &str {
        &self.profile.address
    }
    fn proxy(&self) -> Option<&ProxyRoute> {
        self.profile.proxy.as_deref()
    }
    fn requires_proxy_secret(&self) -> bool {
        self.proxy()
            .is_some_and(|p| p.auth_mode == ProxyAuthMode::UserPassword)
    }
    fn preflight(&self) -> io::Result<()> {
        // Discovery/verify otherwise bypass Profile::target(): refuse
        // persisted jump routes before creating a direct worker.
        self.profile.require_no_jump()?;
        self.profile.require_no_vault_password()?;
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "请输入有效主机地址、代理地址及可信 SHA256 指纹。",
            )
        };
        if let Some(proxy) = self.proxy() {
            proxy.validate().map_err(|_| invalid())?;
            // Public endpoint constructor checks routed destination syntax;
            // the core performs its authoritative full validation before a worker.
            let (host, port) = self.address().rsplit_once(':').ok_or_else(invalid)?;
            if !port.bytes().all(|b| b.is_ascii_digit())
                || (host.contains(':') && !(host.starts_with('[') && host.ends_with(']')))
            {
                return Err(invalid());
            }
            ProxyEndpoint::new(host, port.parse().map_err(|_| invalid())?)
                .map_err(|_| invalid())?;
        }
        match self.mode {
            Mode::Discover => Ok(()),
            Mode::Verify => {
                if self
                    .profile
                    .host_key
                    .parse::<Fingerprint>()
                    .is_ok_and(|pin| pin.is_sha256())
                {
                    Ok(())
                } else {
                    Err(invalid())
                }
            }
            Mode::Login => self.profile.target().map(|_| ()),
        }
    }
    fn start(
        &self,
        proxy_secret: Option<ProxyCredential>,
        ssh_secret: Option<TestSecret>,
    ) -> io::Result<TestTask> {
        self.preflight()?;
        // Reject missing or surplus credentials even before creating a worker.
        if proxy_secret.is_some() != self.requires_proxy_secret() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "代理认证方式或凭据已变化。",
            ));
        }
        match self.mode {
            Mode::Discover if ssh_secret.is_none() => {
                discover_host_routed_with_credential(self.address(), self.proxy(), proxy_secret)
            }
            Mode::Verify if ssh_secret.is_none() => {
                let pin = self.profile.host_key.parse::<Fingerprint>().map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "请填写从可信渠道核对的 SHA256 主机指纹。",
                    )
                })?;
                verify_host_routed_with_credential(self.address(), pin, self.proxy(), proxy_secret)
            }
            Mode::Login => {
                let mut inputs = AttemptInputs::new();
                if let Some(proxy) = proxy_secret {
                    inputs = inputs.with_proxy(proxy);
                }
                inputs = match ssh_secret {
                    Some(TestSecret::Password(secret)) => inputs.with_password(secret),
                    Some(TestSecret::Passphrase(secret)) => inputs.with_passphrase(secret),
                    None => inputs,
                };
                test_login_with_inputs(&self.profile, inputs)
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "连接测试方式已变化。",
            )),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SshPromptKind {
    Password,
    Passphrase,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PromptKind {
    proxy: bool,
    ssh: Option<SshPromptKind>,
}
impl PromptKind {
    fn initial(reviewed: &Reviewed) -> Option<Self> {
        reviewed.requires_proxy_secret().then_some(Self {
            proxy: true,
            ssh: None,
        })
    }
    fn after(reviewed: &Reviewed, outcome: &TestOutcome) -> Option<Self> {
        match outcome {
            // A failed proxy attempt invalidates all SSH input. A fresh pin
            // must be verified on a fresh attempt before offering SSH input.
            TestOutcome::ProxyFailed(
                ProxyError::CredentialRequired
                | ProxyError::AuthenticationRejected
                | ProxyError::MethodRejected
                | ProxyError::HttpRejected(407),
            ) => Self::initial(reviewed),
            TestOutcome::PasswordRequired | TestOutcome::PasswordRejected
                if reviewed.mode() == Mode::Login
                    && reviewed.profile.auth == ProfileAuth::Password =>
            {
                Some(Self {
                    proxy: reviewed.requires_proxy_secret(),
                    ssh: Some(SshPromptKind::Password),
                })
            }
            TestOutcome::PassphraseRequired | TestOutcome::PassphraseRejected
                if reviewed.mode() == Mode::Login
                    && reviewed.profile.auth == ProfileAuth::PrivateKey =>
            {
                Some(Self {
                    proxy: reviewed.requires_proxy_secret(),
                    ssh: Some(SshPromptKind::Passphrase),
                })
            }
            _ => None,
        }
    }
}
fn proxy_text_valid(len: usize, mut chars: impl Iterator<Item = char>, reject_colon: bool) -> bool {
    (1..=255).contains(&len) && !chars.any(|c| c.is_control() || (reject_colon && c == ':'))
}
struct SecretPrompt {
    proxy: Option<[Entity<InputState>; 2]>,
    ssh: Option<Entity<InputState>>,
    scope: FocusHandle,
    kind: PromptKind,
    _focus: Subscription,
}
impl SecretPrompt {
    fn fields(&self) -> impl Iterator<Item = &Entity<InputState>> {
        self.proxy.iter().flatten().chain(self.ssh.iter())
    }
    fn is_composing(&self, cx: &App) -> bool {
        self.fields().any(|p| p.read(cx).is_composing())
    }
    fn clear(&self, window: &mut Window, cx: &mut Context<Workspace>) {
        for field in self.fields() {
            field.update(cx, |input, cx| input.set_value("", window, cx));
        }
    }
}

pub(super) struct TestDraft {
    form: Rc<()>,
    run: Rc<()>,
    context: ProfileTestContext,
    reviewed: Reviewed,
    task: Option<TestTask>,
    outcome: Option<TestOutcome>,
    prompt: Option<SecretPrompt>,
    notice: Option<String>,
}

impl Workspace {
    pub(crate) fn invalidate_profile_test(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(mut draft) = self.profiles.test.take() {
            if let Some(task) = draft.task.take() {
                task.cancel();
            }
            if let Some(prompt) = draft.prompt.take() {
                prompt.clear(window, cx);
            }
            cx.notify();
        }
    }

    fn begin_profile_test(
        &mut self,
        form: &Rc<()>,
        mode: Mode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(context) = self.profile_test_context(window) else {
            return;
        };
        let Some(current) = self
            .profiles
            .form
            .as_ref()
            .filter(|f| Rc::ptr_eq(&f.ticket, form) && f.mobaxterm.is_none())
        else {
            return;
        };
        let reviewed = Reviewed::from_form(mode, current, cx);
        self.invalidate_profile_test(window, cx);
        if let Err(error) = reviewed.preflight() {
            self.profiles.message = Some(error.to_string());
            cx.notify();
            return;
        }
        let run = Rc::new(());
        let prompt = PromptKind::initial(&reviewed)
            .map(|kind| self.make_secret_prompt(kind, run.clone(), window, cx));
        let task = if prompt.is_some() {
            None
        } else {
            match reviewed.start(None, None) {
                Ok(task) => Some(task),
                Err(error) => {
                    self.profiles.message = Some(error.to_string());
                    cx.notify();
                    return;
                }
            }
        };
        self.profiles.test = Some(TestDraft {
            form: form.clone(),
            run: run.clone(),
            context,
            reviewed,
            task,
            outcome: None,
            prompt,
            notice: None,
        });
        self.profiles.message = None;
        self.focus_test_prompt(&run, window, cx);
        cx.notify();
    }

    fn test_matches(&self, draft: &TestDraft, window: &Window, cx: &App) -> bool {
        self.profile_test_context(window) == Some(draft.context)
            && self.profiles.form.as_ref().is_some_and(|form| {
                Rc::ptr_eq(&form.ticket, &draft.form)
                    && form.mobaxterm.is_none()
                    && Reviewed::from_form(draft.reviewed.mode(), form, cx) == draft.reviewed
            })
    }

    fn make_secret_prompt(
        &mut self,
        kind: PromptKind,
        run: Rc<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> SecretPrompt {
        let proxy = kind.proxy.then(|| {
            [
                cx.new(|cx| {
                    InputState::new(window, cx)
                        .masked(true)
                        .context_menu(false)
                        .placeholder("本次代理用户名")
                }),
                cx.new(|cx| {
                    InputState::new(window, cx)
                        .masked(true)
                        .context_menu(false)
                        .placeholder("本次代理密码")
                }),
            ]
        });
        let ssh = kind.ssh.map(|kind| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .masked(true)
                    .context_menu(false)
                    .placeholder(match kind {
                        SshPromptKind::Password => "本次 SSH 登录密码",
                        SshPromptKind::Passphrase => "本次本地私钥口令",
                    })
            })
        });
        let scope = cx.focus_handle();
        let leave = cx.on_focus_out(&scope, window, move |this, _, window, cx| {
            if this
                .profiles
                .test
                .as_ref()
                .is_some_and(|d| Rc::ptr_eq(&d.run, &run) && d.prompt.is_some())
            {
                this.invalidate_profile_test(window, cx);
            }
        });
        SecretPrompt {
            proxy,
            ssh,
            scope,
            kind,
            _focus: leave,
        }
    }

    fn focus_test_prompt(&self, run: &Rc<()>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(prompt) = self
            .profiles
            .test
            .as_ref()
            .filter(|d| Rc::ptr_eq(&d.run, run))
            .and_then(|d| d.prompt.as_ref())
        else {
            return;
        };
        let Some(field) = prompt.fields().next().cloned() else {
            return;
        };
        let workspace = cx.weak_entity();
        let token = run.clone();
        window.defer(cx, move |window, cx| {
            if window.is_window_active()
                && workspace.upgrade().is_some_and(|workspace| {
                    let this = workspace.read(cx);
                    this.profiles.test.as_ref().is_some_and(|d| {
                        Rc::ptr_eq(&d.run, &token)
                            && d.prompt.is_some()
                            && this.test_matches(d, window, cx)
                    })
                })
            {
                field.read(cx).focus_handle(cx).focus(window, cx);
            }
        });
    }

    pub(crate) fn poll_profile_test(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(current) = self.profiles.test.as_ref() else {
            return;
        };
        if !self.test_matches(current, window, cx) {
            self.invalidate_profile_test(window, cx);
            return;
        }
        let Some(result) = self
            .profiles
            .test
            .as_mut()
            .and_then(|d| d.task.as_mut())
            .and_then(TestTask::poll)
        else {
            return;
        };
        let current = self.profiles.test.as_ref().expect("current test");
        let kind = PromptKind::after(&current.reviewed, &result);
        // A new UI ticket for each completed worker/prompt. All old button
        // callbacks and focus-out events are rejected after this transition.
        let run = Rc::new(());
        let prompt = kind.map(|kind| self.make_secret_prompt(kind, run.clone(), window, cx));
        if let Some(draft) = self.profiles.test.as_mut() {
            draft.run = run.clone();
            draft.task = None;
            draft.outcome = Some(result);
            draft.prompt = prompt;
        }
        self.focus_test_prompt(&run, window, cx);
        cx.notify();
    }

    fn submit_profile_test_secret(
        &mut self,
        run: &Rc<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(current) = self
            .profiles
            .test
            .as_ref()
            .filter(|d| Rc::ptr_eq(&d.run, run) && d.task.is_none())
        else {
            return;
        };
        if !self.test_matches(current, window, cx) {
            self.invalidate_profile_test(window, cx);
            return;
        }
        let Some(prompt) = &current.prompt else {
            return;
        };
        if !prompt.scope.contains_focused(window, cx) {
            self.invalidate_profile_test(window, cx);
            return;
        }
        // Do not turn IME commits into a connection attempt.
        if prompt.is_composing(cx) {
            return;
        }
        // Validate lengths/characters without first copying sensitive strings.
        let proxy_valid = match (&prompt.proxy, current.reviewed.proxy()) {
            (Some(fields), Some(route))
                if prompt.kind.proxy && current.reviewed.requires_proxy_secret() =>
            {
                let user = fields[0].read(cx).text();
                let password = fields[1].read(cx).text();
                proxy_text_valid(
                    user.len(),
                    user.chars(),
                    route.kind == ProxyKind::HttpConnect,
                ) && proxy_text_valid(password.len(), password.chars(), false)
            }
            (None, _) => !prompt.kind.proxy && !current.reviewed.requires_proxy_secret(),
            _ => false,
        };
        let ssh_valid = match (&prompt.ssh, prompt.kind.ssh) {
            (Some(field), Some(_)) => {
                current.reviewed.mode() == Mode::Login
                    && (1..=4096).contains(&field.read(cx).text().len())
            }
            (None, None) => true,
            _ => false,
        };
        if !proxy_valid || !ssh_valid {
            let kind = prompt.kind;
            let run = Rc::new(());
            let replacement = self.make_secret_prompt(kind, run.clone(), window, cx);
            if let Some(draft) = self.profiles.test.as_mut() {
                draft.run = run.clone();
                if let Some(old) = draft.prompt.replace(replacement) {
                    old.clear(window, cx);
                }
                draft.notice = Some("单次凭据无效，已清空。代理用户名和密码各 1–255 字节、无控制字符；HTTP 用户名不可含冒号；SSH 凭据 1–4096 字节。".into());
            }
            self.focus_test_prompt(&run, window, cx);
            cx.notify();
            return;
        }
        let proxy_secret = match &prompt.proxy {
            Some(fields) => match ProxyCredential::new(
                fields[0].read(cx).text().to_string(),
                fields[1].read(cx).text().to_string(),
            ) {
                Ok(credential) => Some(credential),
                Err(_) => {
                    self.invalidate_profile_test(window, cx);
                    return;
                }
            },
            None => None,
        };
        let ssh_secret = match (&prompt.ssh, prompt.kind.ssh) {
            (Some(field), Some(SshPromptKind::Password)) => {
                SshPassword::new(field.read(cx).text().to_string()).map(TestSecret::Password)
            }
            (Some(field), Some(SshPromptKind::Passphrase)) => {
                KeyPassphrase::new(field.read(cx).text().to_string()).map(TestSecret::Passphrase)
            }
            _ => None,
        };
        if prompt.kind.ssh.is_some() && ssh_secret.is_none() {
            self.invalidate_profile_test(window, cx);
            return;
        }
        let draft = self.profiles.test.as_mut().expect("matching draft");
        draft.run = Rc::new(());
        if let Some(prompt) = draft.prompt.take() {
            prompt.clear(window, cx);
        }
        // A new attempt re-verifies the pin before consuming SSH credentials.
        // No old proxy credential is retained, reused or retried automatically.
        draft.outcome = None;
        match draft.reviewed.start(proxy_secret, ssh_secret) {
            Ok(task) => {
                draft.task = Some(task);
                draft.notice = None;
            }
            Err(error) => {
                draft.notice = Some(error.to_string());
            }
        }
        cx.notify();
    }

    fn cancel_profile_test(&mut self, run: &Rc<()>, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .profiles
            .test
            .as_ref()
            .is_some_and(|d| Rc::ptr_eq(&d.run, run))
        {
            self.invalidate_profile_test(window, cx);
            self.profiles.message = Some("连接测试已取消；若认证请求已发送，无法撤回。".into());
            cx.notify();
        }
    }

    pub(super) fn render_profile_test(&self, form: &Form, cx: &Context<Self>) -> Div {
        let discover = form.ticket.clone();
        let verify = discover.clone();
        let login = discover.clone();
        let mut panel = div()
            .flex()
            .flex_col()
            .gap_1()
            .p_1()
            .child(div().text_sm().child("SSH 连接测试（不打开终端）"))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .child(
                        Button::new("profile-test-discover")
                            .xsmall()
                            .ghost()
                            .label("获取未验证指纹")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.begin_profile_test(&discover, Mode::Discover, window, cx)
                            })),
                    )
                    .child(
                        Button::new("profile-test-verify")
                            .xsmall()
                            .ghost()
                            .label("核对已填指纹")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.begin_profile_test(&verify, Mode::Verify, window, cx)
                            })),
                    )
                    .child(
                        Button::new("profile-test-login")
                            .xsmall()
                            .label("测试登录")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.begin_profile_test(&login, Mode::Login, window, cx)
                            })),
                    ),
            );
        let Some(draft) = self
            .profiles
            .test
            .as_ref()
            .filter(|d| Rc::ptr_eq(&d.form, &form.ticket))
        else {
            return panel;
        };
        let run = draft.run.clone();
        let status = if draft.task.is_some() {
            "正在测试…".to_owned()
        } else {
            match &draft.outcome {
                Some(TestOutcome::ObservedUnverified(pin)) => format!(
                    "未验证：{pin}。此值来自当前网络，不代表可信主机。请通过可信渠道核对后手工填写。"
                ),
                Some(TestOutcome::PinMismatch(pin)) => {
                    format!("主机指纹不匹配，已拒绝认证。未验证的服务器指纹：{pin}")
                }
                Some(TestOutcome::PinVerified) => "指纹匹配（未登录）。".into(),
                Some(TestOutcome::Authenticated) => {
                    "SSH 认证通过（未测试远程 shell/SFTP）。".into()
                }
                Some(TestOutcome::PasswordRequired) => "请输入一次性登录密码后明确继续。".into(),
                Some(TestOutcome::PasswordRejected) => "密码被拒绝，可重新输入一次性密码。".into(),
                Some(TestOutcome::PassphraseRequired) => "加密私钥需要本次口令。".into(),
                Some(TestOutcome::PassphraseRejected) => "私钥口令错误，可重新输入。".into(),
                Some(TestOutcome::TcpFailed) => "TCP 连接失败。".into(),
                Some(TestOutcome::ProxyFailed(e)) => e.to_string(),
                Some(TestOutcome::HandshakeFailed) => "SSH 握手失败。".into(),
                Some(TestOutcome::AuthFailed(reason)) => reason.clone(),
                Some(TestOutcome::TimedOut) => "测试超时；若请求已发送，无法撤回。".into(),
                Some(TestOutcome::Cancelled) => "测试取消。".into(),
                Some(TestOutcome::WorkerUnavailable) => "连接测试后台不可用。".into(),
                None if draft.prompt.as_ref().is_some_and(|p| p.kind.proxy) => {
                    "尚未开始网络测试，请输入本次代理用户名及密码。".into()
                }
                None => "测试未完成。".into(),
            }
        };
        panel = panel
            .child(div().text_xs().child(draft.reviewed.address().to_owned()))
            .children(draft.reviewed.proxy().map(|p| {
                div().text_xs().child(format!(
                    "代理 {:?} {}；认证 {:?}；无直连回退",
                    p.kind,
                    p.address.escape_debug(),
                    p.auth_mode
                ))
            }))
            .child(div().text_xs().child(status))
            .children(
                draft
                    .notice
                    .iter()
                    .cloned()
                    .map(|notice| div().text_xs().child(notice)),
            );
        if let Some(prompt) = &draft.prompt {
            let submit = run.clone();
            panel = panel.child(
                div()
                    .track_focus(&prompt.scope)
                    .flex()
                    .flex_col()
                    .gap_1()
                    .when(prompt.kind.proxy, |panel| panel.child(
                        div().text_xs().child("代理用户名/密码将通过 HTTP Basic 或 SOCKS5 明文认证链路发送给选定代理；SSH 指纹不能验证代理身份。仅在信任该代理及网络时继续。")
                    ))
                    .when(prompt.kind.proxy && prompt.kind.ssh.is_some(), |panel| panel.child(
                        div().text_xs().child("上次连接已结束；本次须重新输入代理及 SSH 两组凭据，并重新核对 SSH 指纹。")
                    ))
                    .children(prompt.proxy.as_ref().map(|fields| {
                        div().flex().flex_col().gap_1()
                            .child(div().text_xs().child("代理用户名"))
                            .child(Input::new(&fields[0]).small())
                            .child(div().text_xs().child("代理密码"))
                            .child(Input::new(&fields[1]).small())
                    }))
                    .children(prompt.ssh.as_ref().map(|field| {
                        div().flex().flex_col().gap_1()
                            .child(div().text_xs().child(match prompt.kind.ssh {
                                Some(SshPromptKind::Password) => "SSH 登录密码",
                                Some(SshPromptKind::Passphrase) => "本地私钥口令",
                                None => "SSH 凭据",
                            }))
                            .child(Input::new(field).small())
                    }))
                    .child(
                        Button::new("profile-test-submit")
                            .xsmall()
                            .primary()
                            .label("继续测试（单次）")
                            .disabled(prompt.is_composing(cx))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.submit_profile_test_secret(&submit, window, cx)
                            })),
                    ),
            );
        }
        panel.child(
            Button::new("profile-test-cancel")
                .xsmall()
                .ghost()
                .label(if draft.task.is_some() || draft.prompt.is_some() {
                    "取消测试"
                } else {
                    "清除结果"
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.cancel_profile_test(&run, window, cx)
                })),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(auth: ProfileAuth, proxy: Option<ProxyAuthMode>) -> Profile {
        Profile {
            label: "fixture".into(),
            address: "127.0.0.1:22".into(),
            user: "fixture".into(),
            auth,
            identity: None,
            host_key: "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into(),
            proxy: proxy.map(|auth_mode| {
                Box::new(ProxyRoute {
                    kind: ProxyKind::HttpConnect,
                    address: "127.0.0.1:1080".into(),
                    auth_mode,
                })
            }),
            jump_profile_id: None,
            vault_password_ref: None,
            initial_dir: None,
        }
    }
    fn reviewed(mode: Mode, auth: ProfileAuth, proxy: Option<ProxyAuthMode>) -> Reviewed {
        Reviewed {
            mode,
            profile: profile(auth, proxy),
        }
    }

    #[::core::prelude::v1::test]
    fn auth_proxy_always_requires_proxy_only_first_without_worker() {
        for mode in [Mode::Discover, Mode::Verify, Mode::Login] {
            let route = reviewed(
                mode,
                ProfileAuth::Password,
                Some(ProxyAuthMode::UserPassword),
            );
            assert_eq!(
                PromptKind::initial(&route),
                Some(PromptKind {
                    proxy: true,
                    ssh: None
                })
            );
            // A valid fixture reaches the credential gate rather than failing profile validation.
            assert!(route.preflight().is_ok());
            // Missing credentials rejected before spawning a task or socket.
            assert!(route.start(None, None).is_err());
            for noauth in [None, Some(ProxyAuthMode::NoAuth)] {
                let route = reviewed(mode, ProfileAuth::Password, noauth);
                assert_eq!(PromptKind::initial(&route), None);
                assert!(route.preflight().is_ok());
                let extra = ProxyCredential::new("fixture".into(), "fixture".into()).unwrap();
                assert!(route.start(Some(extra), None).is_err());
            }
        }
    }

    #[::core::prelude::v1::test]
    fn login_after_pin_requires_fresh_compound_inputs_but_discovery_never_ssh() {
        for (auth, expected, result) in [
            (
                ProfileAuth::Password,
                SshPromptKind::Password,
                TestOutcome::PasswordRequired,
            ),
            (
                ProfileAuth::Password,
                SshPromptKind::Password,
                TestOutcome::PasswordRejected,
            ),
            (
                ProfileAuth::PrivateKey,
                SshPromptKind::Passphrase,
                TestOutcome::PassphraseRequired,
            ),
            (
                ProfileAuth::PrivateKey,
                SshPromptKind::Passphrase,
                TestOutcome::PassphraseRejected,
            ),
        ] {
            for proxy in [
                None,
                Some(ProxyAuthMode::NoAuth),
                Some(ProxyAuthMode::UserPassword),
            ] {
                let route = reviewed(Mode::Login, auth, proxy);
                assert_eq!(
                    PromptKind::after(&route, &result),
                    Some(PromptKind {
                        proxy: proxy == Some(ProxyAuthMode::UserPassword),
                        ssh: Some(expected),
                    })
                );
                for mode in [Mode::Discover, Mode::Verify] {
                    let route = reviewed(mode, auth, proxy);
                    assert_eq!(PromptKind::after(&route, &result), None);
                }
            }
        }
        let route = reviewed(
            Mode::Login,
            ProfileAuth::Password,
            Some(ProxyAuthMode::UserPassword),
        );
        assert_eq!(
            PromptKind::after(&route, &TestOutcome::PassphraseRequired),
            None
        );
    }

    #[::core::prelude::v1::test]
    fn proxy_failure_resets_to_proxy_only_no_downgrade_or_retry_on_network_failure() {
        for mode in [Mode::Discover, Mode::Verify, Mode::Login] {
            for error in [
                ProxyError::CredentialRequired,
                ProxyError::AuthenticationRejected,
                ProxyError::MethodRejected,
                ProxyError::HttpRejected(407),
            ] {
                let route = reviewed(
                    mode,
                    ProfileAuth::Password,
                    Some(ProxyAuthMode::UserPassword),
                );
                assert_eq!(
                    PromptKind::after(&route, &TestOutcome::ProxyFailed(error)),
                    Some(PromptKind {
                        proxy: true,
                        ssh: None
                    })
                );
                let noauth = reviewed(mode, ProfileAuth::Password, Some(ProxyAuthMode::NoAuth));
                assert_eq!(
                    PromptKind::after(&noauth, &TestOutcome::ProxyFailed(error)),
                    None
                );
            }
            let route = reviewed(
                mode,
                ProfileAuth::Password,
                Some(ProxyAuthMode::UserPassword),
            );
            for result in [
                TestOutcome::ProxyFailed(ProxyError::Timeout),
                TestOutcome::ProxyFailed(ProxyError::HttpRejected(403)),
                TestOutcome::TcpFailed,
                TestOutcome::HandshakeFailed,
                TestOutcome::TimedOut,
                TestOutcome::Cancelled,
                TestOutcome::WorkerUnavailable,
                TestOutcome::PinVerified,
                TestOutcome::Authenticated,
                TestOutcome::PinMismatch(
                    "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
                        .parse()
                        .unwrap(),
                ),
                TestOutcome::ObservedUnverified(
                    "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
                        .parse()
                        .unwrap(),
                ),
            ] {
                assert_eq!(PromptKind::after(&route, &result), None);
            }
        }
    }

    #[::core::prelude::v1::test]
    fn validate_bytes_controls_and_http_user_colon_without_reading_credentials() {
        let proxy_fields_valid = |kind, user: &str, password: &str| {
            proxy_text_valid(user.len(), user.chars(), kind == ProxyKind::HttpConnect)
                && proxy_text_valid(password.len(), password.chars(), false)
        };
        for kind in [ProxyKind::HttpConnect, ProxyKind::Socks5] {
            assert!(proxy_fields_valid(kind, "user", "pass:word"));
            for (u, p) in [
                ("", "x"),
                ("x", ""),
                ("x\n", "y"),
                ("x", "y\r"),
                ("x\0", "y"),
                ("x", "y\u{85}"),
            ] {
                assert!(!proxy_fields_valid(kind, u, p));
            }
            assert!(proxy_fields_valid(kind, &"a".repeat(255), "x"));
            assert!(!proxy_fields_valid(kind, &"a".repeat(256), "x"));
            assert!(proxy_fields_valid(kind, "x", &"ä".repeat(127)));
            assert!(!proxy_fields_valid(kind, "x", &"ä".repeat(128)));
        }
        assert!(!proxy_fields_valid(
            ProxyKind::HttpConnect,
            "user:name",
            "pass"
        ));
        assert!(proxy_fields_valid(ProxyKind::Socks5, "user:name", "pass"));
    }

    #[::core::prelude::v1::test]
    fn reviewed_identity_includes_full_form_even_for_discovery_and_verify() {
        for mode in [Mode::Discover, Mode::Verify, Mode::Login] {
            let a = reviewed(
                mode,
                ProfileAuth::Password,
                Some(ProxyAuthMode::UserPassword),
            );
            let b = reviewed(mode, ProfileAuth::Password, Some(ProxyAuthMode::NoAuth));
            assert!(a != b);
            let mut changed = a.clone();
            changed.profile.user.push('x');
            assert!(a != changed);
        }
    }

    #[::core::prelude::v1::test]
    fn discover_and_verify_reject_ssh_credentials_before_worker() {
        for mode in [Mode::Discover, Mode::Verify] {
            let route = reviewed(
                mode,
                ProfileAuth::Password,
                Some(ProxyAuthMode::UserPassword),
            );
            assert!(route.preflight().is_ok());
            let proxy = ProxyCredential::new("fixture".into(), "fixture".into()).unwrap();
            let ssh = SshPassword::new("fixture".into()).unwrap();
            assert!(
                route
                    .start(Some(proxy), Some(TestSecret::Password(ssh)))
                    .is_err()
            );
        }
    }
    #[::core::prelude::v1::test]
    fn configured_jump_rejects_discover_verify_and_login_before_worker() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = ProfileStore::at(temp.path().join("profiles.json")).unwrap();
        let id = store
            .insert_with_id(profile(ProfileAuth::Password, None))
            .unwrap();
        for mode in [Mode::Discover, Mode::Verify, Mode::Login] {
            let mut route = reviewed(mode, ProfileAuth::Password, None);
            route.profile.jump_profile_id = Some(Box::new(id.clone()));
            assert!(route.preflight().is_err());
            assert!(route.start(None, None).is_err());
        }
    }
}
