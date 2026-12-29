//! Explicit fingerprint discovery, pin-only and login test for the current form.
use super::*;
use crate::workspace::ProfileTestContext;
use session_core::{
    Fingerprint, KeyPassphrase, SshPassword, TestOutcome, TestSecret, TestTask,
    discover_host_routed, test_login, verify_host_routed,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Discover,
    Verify,
    Login,
}
#[derive(Clone, Eq, PartialEq)]
enum Reviewed {
    Discover {
        address: String,
        pin: String,
        proxy: Option<ProxyRoute>,
    },
    Verify {
        address: String,
        pin: String,
        proxy: Option<ProxyRoute>,
    },
    Login(Profile),
}
impl Reviewed {
    fn from_form(mode: Mode, form: &Form, cx: &App) -> Self {
        let profile = form.profile(cx);
        match mode {
            Mode::Discover => Self::Discover {
                address: profile.address,
                pin: profile.host_key,
                proxy: profile.proxy.map(|p| *p),
            },
            Mode::Verify => Self::Verify {
                address: profile.address,
                pin: profile.host_key,
                proxy: profile.proxy.map(|p| *p),
            },
            Mode::Login => Self::Login(profile),
        }
    }
    fn mode(&self) -> Mode {
        match self {
            Self::Discover { .. } => Mode::Discover,
            Self::Verify { .. } => Mode::Verify,
            Self::Login(_) => Mode::Login,
        }
    }
    fn address(&self) -> &str {
        match self {
            Self::Discover { address, .. } | Self::Verify { address, .. } => address,
            Self::Login(p) => &p.address,
        }
    }
    fn proxy(&self) -> Option<&ProxyRoute> {
        match self {
            Self::Discover { proxy, .. } | Self::Verify { proxy, .. } => proxy.as_ref(),
            Self::Login(p) => p.proxy.as_deref(),
        }
    }
    fn start(&self, secret: Option<TestSecret>) -> io::Result<TestTask> {
        match self {
            Self::Discover { address, proxy, .. } if secret.is_none() => {
                discover_host_routed(address, proxy.as_ref())
            }
            Self::Verify {
                address,
                pin,
                proxy,
            } if secret.is_none() => {
                let pin = pin.parse::<Fingerprint>().map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "请填写从可信渠道核对的 SHA256 主机指纹。",
                    )
                })?;
                verify_host_routed(address, pin, proxy.as_ref())
            }
            Self::Login(p) => test_login(p, secret),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "连接测试方式已变化。",
            )),
        }
    }
}
#[derive(Clone, Copy)]
enum PromptKind {
    Password,
    Passphrase,
}
struct SecretPrompt {
    field: Entity<InputState>,
    scope: FocusHandle,
    kind: PromptKind,
    _focus: Subscription,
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
                prompt
                    .field
                    .update(cx, |input, cx| input.set_value("", window, cx));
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
            .filter(|f| Rc::ptr_eq(&f.ticket, form))
        else {
            return;
        };
        let reviewed = Reviewed::from_form(mode, current, cx);
        self.invalidate_profile_test(window, cx);
        match reviewed.start(None) {
            Ok(task) => {
                self.profiles.test = Some(TestDraft {
                    form: form.clone(),
                    run: Rc::new(()),
                    context,
                    reviewed,
                    task: Some(task),
                    outcome: None,
                    prompt: None,
                    notice: None,
                });
                self.profiles.message = None;
            }
            Err(error) => self.profiles.message = Some(error.to_string()),
        }
        cx.notify();
    }

    fn test_matches(&self, draft: &TestDraft, window: &Window, cx: &App) -> bool {
        self.profile_test_context(window) == Some(draft.context)
            && self.profiles.form.as_ref().is_some_and(|form| {
                Rc::ptr_eq(&form.ticket, &draft.form)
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
        let field = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .context_menu(false)
                .placeholder(match kind {
                    PromptKind::Password => "本次登录密码",
                    PromptKind::Passphrase => "本地私钥口令",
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
            field,
            scope,
            kind,
            _focus: leave,
        }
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
        let kind = match result {
            TestOutcome::PasswordRequired | TestOutcome::PasswordRejected => {
                Some(PromptKind::Password)
            }
            TestOutcome::PassphraseRequired | TestOutcome::PassphraseRejected => {
                Some(PromptKind::Passphrase)
            }
            _ => None,
        };
        let run = self
            .profiles
            .test
            .as_ref()
            .expect("current test")
            .run
            .clone();
        let prompt = kind.map(|kind| self.make_secret_prompt(kind, run, window, cx));
        if let Some(draft) = self.profiles.test.as_mut() {
            draft.task = None;
            draft.outcome = Some(result);
            draft.prompt = prompt;
        }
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
        if prompt.field.read(cx).is_composing() || !prompt.scope.contains_focused(window, cx) {
            return;
        }
        let value = prompt.field.read(cx).value().to_string();
        let secret = match prompt.kind {
            PromptKind::Password => SshPassword::new(value).map(TestSecret::Password),
            PromptKind::Passphrase => KeyPassphrase::new(value).map(TestSecret::Passphrase),
        };
        let Some(secret) = secret else {
            if let Some(draft) = self.profiles.test.as_mut() {
                draft.notice = Some("请输入有效的单次凭据（不超过 4096 字节）。".into());
            }
            cx.notify();
            return;
        };
        let draft = self.profiles.test.as_mut().expect("matching draft");
        // Retire old prompt before launching a new exact attempt. A focus-out
        // callback from the old scope must not cancel the new run.
        draft.run = Rc::new(());
        if let Some(prompt) = draft.prompt.take() {
            prompt
                .field
                .update(cx, |input, cx| input.set_value("", window, cx));
        }
        match draft.reviewed.start(Some(secret)) {
            Ok(task) => {
                draft.task = Some(task);
                draft.outcome = None;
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
                None => "测试未完成。".into(),
            }
        };
        panel = panel
            .child(div().text_xs().child(draft.reviewed.address().to_owned()))
            .children(draft.reviewed.proxy().map(|p| {
                div().text_xs().child(format!(
                    "代理 {:?} {}；无直连回退",
                    p.kind,
                    p.address.escape_debug()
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
                    .child(Input::new(&prompt.field).small())
                    .child(
                        Button::new("profile-test-submit")
                            .xsmall()
                            .primary()
                            .label("继续测试（单次）")
                            .disabled(prompt.field.read(cx).is_composing())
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
