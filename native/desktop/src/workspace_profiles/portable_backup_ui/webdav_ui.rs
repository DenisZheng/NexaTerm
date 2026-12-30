//! Explicit WebDAV encrypted backup UI. Local portable source/target review
//! stays shared with the file flow. No raw opaque payload, stored service
//! password, timer sync, automatic directory creation, or retry.
use super::*;
use session_core::{
    profiles::portable::encrypted::UntrustedPortableEnvelope,
    webdav::{BasicCredential, WebDavEndpoint},
    webdav_sync::{
        ManifestState, ObjectState, Problem, PublishOutcome, PublishStage,
        profile_backup::{
            BackupCredential, BackupObservation, BackupPublishCredentials, BackupPublishPlan,
            BackupScope,
            worker::{Kind, Operation, Outcome, TaskId, Worker},
        },
    },
};

#[derive(Clone, Copy, Eq, PartialEq)]
enum AuthChoice {
    Anonymous,
    Basic,
}
struct Target {
    scope: BackupScope,
    username: Option<String>,
}
impl Target {
    fn description(&self) -> String {
        format!(
            "{} · collection {} · {}",
            self.scope.endpoint(),
            self.scope.collection(),
            self.username
                .as_ref()
                .map_or_else(|| "明确匿名".into(), |user| format!("Basic 用户 {user}"))
        )
    }
    fn credentials(
        &self,
        prompts: &[&'static str],
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Vec<Entity<InputState>> {
        if self.username.is_none() {
            Vec::new()
        } else {
            prompts
                .iter()
                .map(|prompt| secret_field(prompt, window, cx))
                .collect()
        }
    }
    fn authorize(
        &self,
        fields: &[Entity<InputState>],
        index: usize,
        cx: &App,
    ) -> Result<BackupCredential, Problem> {
        match &self.username {
            Some(user) => {
                let field = fields.get(index).ok_or(Problem::CredentialOwner)?;
                if !password_valid(field, cx, 1) {
                    return Err(Problem::CredentialOwner);
                }
                let credential =
                    BasicCredential::new(user.clone(), field.read(cx).text().to_string())
                        .map_err(|_| Problem::CredentialOwner)?;
                self.scope.authorize(Some(credential))
            }
            None if fields.is_empty() => self.scope.authorize(None),
            None => Err(Problem::CredentialOwner),
        }
    }
}
struct Configure {
    export: Option<Box<ExportReview>>,
    endpoint: Entity<InputState>,
    collection: Entity<InputState>,
    username: Entity<InputState>,
    auth: Option<AuthChoice>,
}
struct SealDraft {
    target: Target,
    review: Box<ExportReview>,
    passwords: [Entity<InputState>; 2],
}
struct ObserveDraft {
    target: Target,
    sealed: Option<SealedPortableMetadata>,
    credentials: Vec<Entity<InputState>>,
}
struct DownloadDraft {
    target: Target,
    observation: BackupObservation,
    source: String,
    credentials: Vec<Entity<InputState>>,
}
struct PublishDraft {
    target: Target,
    plan: Box<BackupPublishPlan>,
    prior: String,
    credentials: Vec<Entity<InputState>>,
}
struct UnlockDraft {
    envelope: UntrustedPortableEnvelope,
    source: String,
    password: Entity<InputState>,
}
enum Pending {
    Observe {
        target: Target,
        sealed: Option<SealedPortableMetadata>,
    },
    Download {
        source: String,
    },
    Publish {
        summary: String,
    },
}
struct Running {
    id: TaskId,
    pending: Pending,
    cancelled: bool,
    revoked: bool,
}
enum Phase {
    Configure(Box<Configure>),
    Seal(Box<SealDraft>),
    Sealing,
    Observe(Box<ObserveDraft>),
    Download(Box<DownloadDraft>),
    Publish(Box<PublishDraft>),
    Running(Box<Running>),
    Unlock(Box<UnlockDraft>),
    Decrypting,
    Receipt(String),
}
pub(in crate::workspace_profiles) struct RemoteUi {
    pub(super) ticket: Ticket,
    phase: Phase,
    worker: Worker,
}
impl RemoteUi {
    fn new(
        ticket: Ticket,
        export: Option<Box<ExportReview>>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Self {
        Self {
            ticket,
            worker: Worker::default(),
            phase: Phase::Configure(Box::new(Configure {
                export,
                endpoint: field("", window, cx),
                collection: field("", window, cx),
                username: field("", window, cx),
                auth: None,
            })),
        }
    }
    fn set_phase(&mut self, phase: Phase) {
        self.phase = phase;
        self.ticket = Ticket::new(self.ticket.context);
    }
    fn secret_fields(&self) -> &[Entity<InputState>] {
        match &self.phase {
            Phase::Seal(d) => &d.passwords,
            Phase::Observe(d) => &d.credentials,
            Phase::Download(d) => &d.credentials,
            Phase::Publish(d) => &d.credentials,
            Phase::Unlock(d) => std::slice::from_ref(&d.password),
            _ => &[],
        }
    }
    pub(super) fn clear_passwords(&self, window: &mut Window, cx: &mut Context<Workspace>) {
        for field in self.secret_fields() {
            field.update(cx, |input, cx| input.set_value("", window, cx));
        }
    }
    pub(super) fn credentials_entered(&self, cx: &App) -> bool {
        self.secret_fields()
            .iter()
            .any(|f| f.read(cx).text().len() != 0)
    }
    pub(super) fn can_cancel(&self) -> bool {
        match &self.phase {
            Phase::Running(r) => !r.cancelled,
            Phase::Receipt(_) => false,
            _ => true,
        }
    }
    pub(super) fn cancel_label(&self) -> &'static str {
        if matches!(&self.phase, Phase::Running(_)) {
            "取消请求，等待收据"
        } else {
            "取消"
        }
    }
    fn cancel_running(&mut self) -> bool {
        if let Phase::Running(r) = &mut self.phase {
            r.revoked = true;
            if !r.cancelled {
                r.cancelled = true;
                let _ = self.worker.cancel(r.id);
            }
            true
        } else {
            false
        }
    }
    fn receipt(&mut self, message: String) {
        self.set_phase(Phase::Receipt(message));
    }
    fn observe_ready(
        &mut self,
        target: Target,
        sealed: Option<SealedPortableMetadata>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let credentials = target.credentials(&["本次 manifest GET 的独立服务密码"], window, cx);
        self.set_phase(Phase::Observe(Box::new(ObserveDraft {
            target,
            sealed,
            credentials,
        })));
    }
    fn start(&mut self, operation: Operation, pending: Pending) {
        match self.worker.start(operation) {
            Ok(id) => {
                self.set_phase(Phase::Running(Box::new(Running {
                    id,
                    pending,
                    cancelled: false,
                    revoked: false,
                })));
            }
            Err(_) => {
                self.receipt("网络任务未获准启动；没有自动重试。".into());
            }
        }
    }
}
fn problem_text(problem: Problem) -> String {
    match problem {
        Problem::Conflict => "远端条件冲突（412），请明确重新观察；不重试。".into(),
        Problem::CredentialOwner => "认证账号或本次审核范围错误；未通过请求准入。".into(),
        Problem::CancelledBeforeDispatch => "请求发送前取消。".into(),
        Problem::CancelledPotentiallySent => "已请求取消，网络动作可能已发出。".into(),
        Problem::TimedOutPotentiallySent => "请求超时，远端状态可能已改变。".into(),
        Problem::TransportFailurePotentiallySent => "连接/响应失败，远端状态可能已改变。".into(),
        Problem::HashMismatch | Problem::SizeMismatch => "密文哈希或长度不一致，停止。".into(),
        Problem::InvalidEncryptedEnvelope => "远端密文封装无效，停止。".into(),
        Problem::StrongEtagRequired => "远端 manifest 没有精确强 ETag，拒绝。".into(),
        Problem::UnsupportedManifest | Problem::InvalidManifest => {
            "远端 manifest 协议或格式不匹配，拒绝。".into()
        }
        Problem::HttpStatus(code)
        | Problem::UnexpectedReceipt(code)
        | Problem::ResponseTooLarge(code)
        | Problem::InvalidResponse(code) => format!("HTTP {code} 响应未满足本次严格协议；停止。"),
        _ => "远端目标或请求未通过严格校验；停止。".into(),
    }
}
fn observation_summary(obs: &BackupObservation) -> String {
    match obs.manifest() {
        Some(m) => format!(
            "已观察：snapshot {} · {} B · SHA256 {} · 强 ETag {}",
            m.snapshot_id().hex(),
            m.bytes(),
            m.sha256_hex(),
            obs.etag().map_or("缺失", |e| e.as_str())
        ),
        None => "已观察：manifest 404；首次发布仅允许 create-only。".into(),
    }
}
fn publish_receipt(outcome: PublishOutcome, summary: &str) -> String {
    match outcome {
        PublishOutcome::ServerAccepted(r) => format!(
            "{summary}\n服务器报告接受 HTTP {} · snapshot {} · {} B · SHA256 {}。不保证之后未被另一作者推进；不自动同步。",
            r.status,
            r.manifest.snapshot_id().hex(),
            r.manifest.bytes(),
            r.manifest.sha256_hex()
        ),
        PublishOutcome::Stopped(s) => {
            let stage = match s.stage {
                PublishStage::Admission => "准入",
                PublishStage::CreateObject => "创建对象",
                PublishStage::VerifyObject => "读回校验",
                PublishStage::CommitManifest => "提交 manifest",
            };
            let object = match s.object {
                ObjectState::NotAttempted => "未尝试",
                ObjectState::ConditionRejected => "条件拒绝",
                ObjectState::MayHaveChanged => "可能已改变",
                ObjectState::CreatedReported => "服务报告已创建",
                ObjectState::Verified => "完整读回已验证",
            };
            let manifest = match s.manifest {
                ManifestState::NotAttempted => "未尝试",
                ManifestState::ConditionRejected => "条件拒绝",
                ManifestState::MayHaveChanged => "可能已改变（明确重新观察）",
            };
            format!(
                "{summary}\n停止阶段：{stage}；对象 {}：{object}；manifest：{manifest}。{} 不自动重发或删除对象。",
                s.snapshot_id.hex(),
                problem_text(s.problem)
            )
        }
    }
}
fn worker_unexpected(kind: Kind) -> &'static str {
    match kind {
        Kind::Observe => "观察工作线程未给出完整收据；请求可能已发出。",
        Kind::Download => "下载工作线程未给出完整收据；不导入任何数据。",
        Kind::Publish => {
            "发布工作线程未给出完整收据；对象/manifest 状态未知，需明确重新观察，不重试。"
        }
    }
}
impl Workspace {
    pub(super) fn begin_remote_backup_export(
        &mut self,
        ticket: &Ticket,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.backup_current(ticket, window, true)
            || !matches!(&self.profiles.portable_backup,BackupUi::ExportReview(d) if !d.choosing&&d.destination.is_none())
        {
            return;
        }
        let BackupUi::ExportReview(d) = std::mem::take(&mut self.profiles.portable_backup) else {
            return;
        };
        self.profiles.portable_backup = BackupUi::Remote(Box::new(RemoteUi::new(
            Ticket::new(ticket.context),
            Some(Box::new(d.review)),
            window,
            cx,
        )));
        cx.notify();
    }
    pub(super) fn begin_remote_backup_import(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.profiles.selection_idle() || self.profiles.store.is_none() {
            return;
        }
        let Some(context) = self.profile_test_context(window) else {
            return;
        };
        self.profiles.pending_delete = None;
        self.profiles.invalidate_organizer_drag();
        self.invalidate_profile_test(window, cx);
        self.profiles.message = None;
        self.profiles.portable_backup = BackupUi::Remote(Box::new(RemoteUi::new(
            Ticket::new(context),
            None,
            window,
            cx,
        )));
        cx.notify();
    }
    pub(super) fn cancel_remote_backup(
        &mut self,
        ticket: &Ticket,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let BackupUi::Remote(d) = &mut self.profiles.portable_backup else {
            return;
        };
        if !d.ticket.same(ticket) || matches!(&d.phase, Phase::Receipt(_)) {
            return;
        }
        if d.cancel_running() {
            self.profiles.message = Some("已请求取消；等待准确网络收据，不能重试。".into());
            cx.notify();
            return;
        }
        self.backup_fail("已取消；未应用本地连接配置。", window, cx);
    }
    pub(super) fn guard_remote_backup_close(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let BackupUi::Remote(d) = &mut self.profiles.portable_backup else {
            return true;
        };
        if d.cancel_running() || matches!(&d.phase, Phase::Receipt(_)) {
            self.profiles.message = Some("请等待或明确确认 WebDAV 操作收据后关闭。".into());
            cx.notify();
            return false;
        }
        d.clear_passwords(window, cx);
        self.profiles.portable_backup = BackupUi::Idle;
        true
    }
    fn ack_remote_backup_receipt(&mut self, ticket: &Ticket, cx: &mut Context<Self>) {
        // Acknowledgement only, no network/apply; may acknowledge retained
        // receipt after original tab/lane changes, but only exact nonce.
        if matches!(&self.profiles.portable_backup,BackupUi::Remote(d) if d.ticket.same(ticket)&&matches!(&d.phase,Phase::Receipt(_)))
        {
            self.profiles.portable_backup = BackupUi::Idle;
            self.profiles.message = None;
            cx.notify();
        }
    }
    pub(super) fn poll_remote_backup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let context = self.profile_import_context(window);
        let BackupUi::Remote(d) = &mut self.profiles.portable_backup else {
            return;
        };
        let valid = context == Some(d.ticket.context);
        if matches!(&d.phase, Phase::Receipt(_)) {
            return;
        }
        if let Phase::Running(r) = &mut d.phase {
            if !valid {
                r.revoked = true;
                if !r.cancelled {
                    r.cancelled = true;
                    let _ = d.worker.cancel(r.id);
                }
            }
            let Some(result) = d.worker.take_finished(r.id) else {
                return;
            };
            let Phase::Running(r) = std::mem::replace(&mut d.phase, Phase::Decrypting) else {
                return;
            };
            let Running {
                pending, revoked, ..
            } = *r;
            match (pending, result) {
                (Pending::Observe { target, sealed }, Outcome::Observed(Ok(obs)))
                    if valid && !revoked =>
                {
                    let prior = observation_summary(&obs);
                    if let Some(sealed) = sealed {
                        match BackupPublishPlan::prepare(obs, sealed) {
                            Ok(plan) => {
                                let credentials = target.credentials(
                                    &[
                                        "独立输入：创建对象 PUT",
                                        "独立输入：读回对象 GET",
                                        "独立输入：条件 manifest PUT",
                                    ],
                                    window,
                                    cx,
                                );
                                d.set_phase(Phase::Publish(Box::new(PublishDraft {
                                    target,
                                    plan: Box::new(plan),
                                    prior,
                                    credentials,
                                })));
                            }
                            Err(p) => d.receipt(problem_text(p)),
                        }
                    } else if obs.is_missing() {
                        d.receipt("远端 manifest 缺失；没有可下载的加密备份。".into());
                    } else {
                        match obs.download_target() {
                            Ok(Some(path)) => {
                                let source = format!("{path}\n{prior}");
                                let credentials = target.credentials(
                                    &["本次 immutable object GET 的独立服务密码"],
                                    window,
                                    cx,
                                );
                                d.set_phase(Phase::Download(Box::new(DownloadDraft {
                                    target,
                                    observation: obs,
                                    source,
                                    credentials,
                                })));
                            }
                            _ => d.receipt("已观察 manifest 不能生成精确对象目标；未下载。".into()),
                        }
                    }
                }
                (Pending::Download { source }, Outcome::Downloaded(Ok(envelope)))
                    if valid && !revoked =>
                {
                    let password = secret_field("输入此备份的独立加密口令", window, cx);
                    d.set_phase(Phase::Unlock(Box::new(UnlockDraft {
                        envelope,
                        source,
                        password,
                    })));
                }
                (Pending::Publish { summary }, Outcome::Published(outcome)) => {
                    d.receipt(publish_receipt(outcome, &summary))
                }
                (Pending::Publish { summary }, Outcome::RuntimeUnavailableBeforeDispatch(_)) => {
                    d.receipt(format!("{summary}\n工作线程运行时未启动；未发出网络请求。"))
                }
                (Pending::Publish { summary }, Outcome::WorkerStoppedPotentiallySent(kind)) => {
                    d.receipt(format!("{summary}\n{}", worker_unexpected(kind)))
                }
                (Pending::Publish { summary }, _) => d.receipt(format!(
                    "{summary}\n发布收据类型不匹配；远端状态未知，请明确重新观察，不重试。"
                )),
                (_, Outcome::Observed(Err(p)) | Outcome::Downloaded(Err(p))) => {
                    d.receipt(problem_text(p))
                }
                (_, Outcome::RuntimeUnavailableBeforeDispatch(_)) => {
                    d.receipt("网络运行时未启动；未发出请求。".into())
                }
                (_, Outcome::WorkerStoppedPotentiallySent(kind)) => {
                    d.receipt(worker_unexpected(kind).into())
                }
                // A retired read result never transitions to decrypt/plan.
                (_, Outcome::Observed(Ok(_)) | Outcome::Downloaded(Ok(_))) => {
                    d.receipt("读取结果已撤销；不继续下载、发布或导入。".into())
                }
                (_, Outcome::Published(_)) => {
                    d.receipt("发布收据阶段不匹配；不重试，请明确观察远端状态。".into())
                }
            }
            self.profiles.message = None;
            cx.notify();
            return;
        }
        let invalid = !valid
            || ((d.credentials_entered(cx)
                || matches!(&d.phase, Phase::Sealing | Phase::Decrypting))
                && !window.is_window_active());
        if invalid {
            self.backup_fail("WebDAV 审阅已撤销；未应用本地连接配置。", window, cx);
        }
    }
    fn choose_remote_auth(
        &mut self,
        ticket: &Ticket,
        auth: AuthChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.backup_current(ticket, window, true) {
            return;
        }
        if let BackupUi::Remote(d) = &mut self.profiles.portable_backup
            && let Phase::Configure(config) = &mut d.phase
        {
            config.auth = Some(auth);
            d.ticket = Ticket::new(ticket.context);
            cx.notify();
        }
    }
    fn confirm_remote_target(
        &mut self,
        ticket: &Ticket,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.backup_current(ticket, window, true) {
            return;
        }
        let BackupUi::Remote(d) = &mut self.profiles.portable_backup else {
            return;
        };
        let Phase::Configure(config) = &d.phase else {
            return;
        };
        let endpoint = config.endpoint.read(cx).text().to_string();
        let collection = config.collection.read(cx).text().to_string();
        let valid = !config.endpoint.read(cx).is_composing()
            && !config.collection.read(cx).is_composing()
            && !config.username.read(cx).is_composing();
        let Some(auth) = config.auth.filter(|_| valid) else {
            return;
        };
        let Ok(endpoint) = WebDavEndpoint::new(&endpoint) else {
            self.profiles.message =
                Some("目标 URL 无效；仅 HTTPS 或明确数字回环 HTTP，不含凭据/查询/片段。".into());
            cx.notify();
            return;
        };
        let username =
            (auth == AuthChoice::Basic).then(|| config.username.read(cx).text().to_string());
        let scope = match &username {
            Some(user) => BackupScope::basic(endpoint, &collection, user.clone()),
            None => BackupScope::anonymous(endpoint, &collection),
        };
        let scope = match scope {
            Ok(scope) => scope,
            Err(p) => {
                self.profiles.message = Some(problem_text(p));
                cx.notify();
                return;
            }
        };
        let Phase::Configure(config) = std::mem::replace(&mut d.phase, Phase::Sealing) else {
            return;
        };
        let target = Target { scope, username };
        if let Some(review) = config.export {
            d.set_phase(Phase::Seal(Box::new(SealDraft {
                target,
                review,
                passwords: [
                    secret_field("独立备份口令（至少12字符）", window, cx),
                    secret_field("再次输入备份口令", window, cx),
                ],
            })));
        } else {
            d.observe_ready(target, None, window, cx);
        }
        self.profiles.message = None;
        cx.notify();
    }
    fn seal_remote_export(&mut self, ticket: &Ticket, window: &mut Window, cx: &mut Context<Self>) {
        if !self.backup_current(ticket, window, true) {
            return;
        }
        let BackupUi::Remote(d) = &mut self.profiles.portable_backup else {
            return;
        };
        let Phase::Seal(draft) = &d.phase else {
            return;
        };
        let fields = &draft.passwords;
        if !password_valid(&fields[0], cx, 12)
            || !password_valid(&fields[1], cx, 12)
            || !fields[0]
                .read(cx)
                .text()
                .chars()
                .eq(fields[1].read(cx).text().chars())
        {
            return;
        }
        let Ok(password) = BackupPassword::from_string(fields[0].read(cx).text().to_string())
        else {
            return;
        };
        d.clear_passwords(window, cx);
        let Phase::Seal(draft) = std::mem::replace(&mut d.phase, Phase::Sealing) else {
            return;
        };
        let SealDraft { target, review, .. } = *draft;
        let document = self
            .profiles
            .store
            .as_ref()
            .ok_or(PortableError::StaleCatalog)
            .and_then(|s| s.confirm_portable_export(*review));
        let document = match document {
            Ok(doc) => doc,
            Err(e) => {
                self.backup_fail(portable_error(e), window, cx);
                return;
            }
        };
        let BackupUi::Remote(d) = &mut self.profiles.portable_backup else {
            return;
        };
        d.set_phase(Phase::Sealing);
        let ticket = d.ticket.clone();
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = executor
                .spawn(async move { SealedPortableMetadata::seal(document, password) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if !this.backup_current(&ticket, window, true) {
                    return;
                }
                let BackupUi::Remote(d) = &mut this.profiles.portable_backup else {
                    return;
                };
                if !matches!(&d.phase, Phase::Sealing) {
                    return;
                }
                match result {
                    Ok(sealed) => d.observe_ready(target, Some(sealed), window, cx),
                    Err(_) => d.receipt("加密未完成；未发送任何 WebDAV 请求。".into()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
    fn start_remote_observe(
        &mut self,
        ticket: &Ticket,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.backup_current(ticket, window, true) {
            return;
        }
        let BackupUi::Remote(d) = &mut self.profiles.portable_backup else {
            return;
        };
        if d.worker.task().is_some() {
            return;
        }
        let Phase::Observe(draft) = &d.phase else {
            return;
        };
        let auth = draft.target.authorize(&draft.credentials, 0, cx);
        d.clear_passwords(window, cx);
        let auth = match auth {
            Ok(auth) => auth,
            Err(p) => {
                self.profiles.message = Some(problem_text(p));
                cx.notify();
                return;
            }
        };
        let Phase::Observe(draft) = std::mem::replace(&mut d.phase, Phase::Decrypting) else {
            return;
        };
        let ObserveDraft { target, sealed, .. } = *draft;
        let scope = target.scope.clone();
        d.start(
            Operation::Observe(scope, auth),
            Pending::Observe { target, sealed },
        );
        self.profiles.message = None;
        cx.notify();
    }
    fn start_remote_download(
        &mut self,
        ticket: &Ticket,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.backup_current(ticket, window, true) {
            return;
        }
        let BackupUi::Remote(d) = &mut self.profiles.portable_backup else {
            return;
        };
        if d.worker.task().is_some() {
            return;
        }
        let Phase::Download(draft) = &d.phase else {
            return;
        };
        let auth = draft.target.authorize(&draft.credentials, 0, cx);
        d.clear_passwords(window, cx);
        let auth = match auth {
            Ok(auth) => auth,
            Err(p) => {
                self.profiles.message = Some(problem_text(p));
                cx.notify();
                return;
            }
        };
        let Phase::Download(draft) = std::mem::replace(&mut d.phase, Phase::Decrypting) else {
            return;
        };
        let DownloadDraft {
            observation,
            source,
            ..
        } = *draft;
        d.start(
            Operation::Download(observation, auth),
            Pending::Download { source },
        );
        self.profiles.message = None;
        cx.notify();
    }
    fn start_remote_publish(
        &mut self,
        ticket: &Ticket,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.backup_current(ticket, window, true) {
            return;
        }
        let BackupUi::Remote(d) = &mut self.profiles.portable_backup else {
            return;
        };
        if d.worker.task().is_some() {
            return;
        }
        let Phase::Publish(draft) = &d.phase else {
            return;
        };
        let target = &draft.target;
        let fields = &draft.credentials;
        let auth: Result<BackupPublishCredentials, Problem> = (|| {
            Ok(BackupPublishCredentials {
                create_object: target.authorize(fields, 0, cx)?,
                read_object: target.authorize(fields, 1, cx)?,
                commit_manifest: target.authorize(fields, 2, cx)?,
            })
        })();
        d.clear_passwords(window, cx);
        let auth = match auth {
            Ok(auth) => auth,
            Err(p) => {
                self.profiles.message = Some(problem_text(p));
                cx.notify();
                return;
            }
        };
        let Phase::Publish(draft) = std::mem::replace(&mut d.phase, Phase::Decrypting) else {
            return;
        };
        let PublishDraft { target, plan, .. } = *draft;
        let summary = format!(
            "{}\n对象：{}\nmanifest：{}",
            target.description(),
            plan.object_target(),
            plan.manifest_target()
        );
        d.start(Operation::Publish(plan, auth), Pending::Publish { summary });
        self.profiles.message = None;
        cx.notify();
    }
    fn unlock_remote_import(
        &mut self,
        ticket: &Ticket,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.backup_current(ticket, window, true) {
            return;
        }
        let BackupUi::Remote(d) = &mut self.profiles.portable_backup else {
            return;
        };
        let Phase::Unlock(draft) = &d.phase else {
            return;
        };
        if !password_valid(&draft.password, cx, 1) {
            return;
        }
        let Ok(password) = BackupPassword::from_string(draft.password.read(cx).text().to_string())
        else {
            return;
        };
        d.clear_passwords(window, cx);
        let Phase::Unlock(draft) = std::mem::replace(&mut d.phase, Phase::Decrypting) else {
            return;
        };
        let UnlockDraft {
            envelope, source, ..
        } = *draft;
        d.set_phase(Phase::Decrypting);
        let ticket = d.ticket.clone();
        let executor = cx.background_executor().clone();
        cx.spawn_in(window,async move|this,cx|{
            let result=executor.spawn(async move{envelope.unlock(password)}).await;
            let _=this.update_in(cx,|this,window,cx|{
                if !this.backup_current(&ticket,window,true)||!matches!(&this.profiles.portable_backup,BackupUi::Remote(d) if matches!(&d.phase,Phase::Decrypting)){return;}
                match result{
                    Ok(document)=>this.review_decrypted_portable(document,source,&ticket,window,cx),
                    Err(_)=>this.backup_fail("密码错误、密文损坏或版本不支持；本地连接库未变，不自动重新下载。",window,cx),
                }
            });
        }).detach();
        cx.notify();
    }
    pub(super) fn render_remote_backup(&self, base: Div, d: &RemoteUi, cx: &Context<Self>) -> Div {
        let ticket = d.ticket.clone();
        let base=base.child(div().text_xs().child("WebDAV 独立加密命名空间。无自动同步、目录创建、重试或凭据保存；服务器目录须事先建立。服务密码与备份加密口令独立。"));
        match &d.phase {
            Phase::Configure(config) => {
                let anon = ticket.clone();
                let basic = ticket.clone();
                let confirm = ticket.clone();
                base.child(if config.export.is_some() {
                    "明确远端加密备份目标（未发送请求）"
                } else {
                    "明确远端恢复来源（未发送请求）"
                })
                .child(
                    div()
                        .text_xs()
                        .child("WebDAV 根 URL（仅 HTTPS；数字回环 HTTP 仅测试）"),
                )
                .child(Input::new(&config.endpoint).small())
                .child(
                    div()
                        .text_xs()
                        .child("collection 标识：1–64 字节，小写字母、数字、-、_；不是任意路径"),
                )
                .child(Input::new(&config.collection).small())
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .child(
                            Button::new("webdav-auth-anon")
                                .small()
                                .ghost()
                                .label(if config.auth == Some(AuthChoice::Anonymous) {
                                    "✓ 明确匿名"
                                } else {
                                    "□ 明确匿名"
                                })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.choose_remote_auth(
                                        &anon,
                                        AuthChoice::Anonymous,
                                        window,
                                        cx,
                                    )
                                })),
                        )
                        .child(
                            Button::new("webdav-auth-basic")
                                .small()
                                .ghost()
                                .label(if config.auth == Some(AuthChoice::Basic) {
                                    "✓ Basic"
                                } else {
                                    "□ Basic"
                                })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.choose_remote_auth(&basic, AuthChoice::Basic, window, cx)
                                })),
                        ),
                )
                .when(config.auth == Some(AuthChoice::Basic), |panel| {
                    panel
                        .child(
                            div()
                                .text_xs()
                                .child("明确服务用户名；密码将在各网络操作前分别输入，不保存。"),
                        )
                        .child(Input::new(&config.username).small())
                })
                .child(
                    Button::new("webdav-review-target")
                        .small()
                        .label("校验目标并审阅精确路径")
                        .disabled(config.auth.is_none())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.confirm_remote_target(&confirm, window, cx)
                        })),
                )
            }
            Phase::Seal(draft) => {
                let fields = &draft.passwords;
                let review = draft.review.document();
                target_panel(base, &draft.target)
                    .child(div().text_xs().child(format!(
                        "已审阅源 revision {}；{} 连接、{} 组。先加密，尚不发送网络请求。",
                        review.source_revision(),
                        review.rows().len(),
                        review.groups().len()
                    )))
                    .child(Input::new(&fields[0]).small())
                    .child(Input::new(&fields[1]).small())
                    .child(
                        Button::new("webdav-seal")
                            .small()
                            .label("确认独立备份口令并后台加密")
                            .disabled(
                                !password_valid(&fields[0], cx, 12)
                                    || !password_valid(&fields[1], cx, 12)
                                    || !fields[0]
                                        .read(cx)
                                        .text()
                                        .chars()
                                        .eq(fields[1].read(cx).text().chars()),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.seal_remote_export(&ticket, window, cx)
                            })),
                    )
            }
            Phase::Sealing => base.child("正在后台加密已审阅元数据；尚未发出请求。"),
            Phase::Observe(draft) => {
                let panel = target_panel(base, &draft.target);
                let panel = if let Some(sealed) = &draft.sealed {
                    panel.child(div().text_xs().child(format!(
                        "{} B 已完全加密；此步骤只读取远端 manifest，不写入。",
                        sealed.as_bytes().len()
                    )))
                } else {
                    panel.child("此步骤只读取远端 manifest，不下载或导入。")
                };
                service_fields(panel, &draft.credentials).child(
                    Button::new("webdav-observe")
                        .small()
                        .label("明确发送一次 manifest GET")
                        .disabled(!all_service_fields_ready(&draft.credentials, cx))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.start_remote_observe(&ticket, window, cx)
                        })),
                )
            }
            Phase::Download(draft) => target_panel(base, &draft.target)
                .child(div().text_xs().child(draft.source.clone()))
                .child(
                    "只下载这次精确观察的不可变密文对象；长度和SHA256必须完全匹配。不是自动导入。",
                )
                .children(
                    draft
                        .credentials
                        .iter()
                        .map(|field| Input::new(field).small()),
                )
                .when(draft.credentials.is_empty(), |panel| {
                    panel.child("本次请求为明确匿名。")
                })
                .child(
                    Button::new("webdav-download")
                        .small()
                        .label("明确下载此已观察密文")
                        .disabled(!all_service_fields_ready(&draft.credentials, cx))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.start_remote_download(&ticket, window, cx)
                        })),
                ),
            Phase::Publish(draft) => {
                let plan = &draft.plan;
                let m = plan.manifest();
                let panel=target_panel(base,&draft.target).child(div().text_xs().child(draft.prior.clone()))
                    .child(div().text_xs().child(format!("新不可变对象：{} · {} B · SHA256 {}",m.snapshot_id().hex(),m.bytes(),m.sha256_hex())))
                    .child(div().text_xs().child(format!("创建对象：{} · If-None-Match: *",plan.object_target())))
                    .child(div().text_xs().child(format!("最终 manifest：{} · {}",plan.manifest_target(),plan.prior_etag().map_or_else(||"If-None-Match: *".into(),|tag|format!("If-Match: {}",tag.as_str())))))
                    .child("顺序固定：独占创建对象、完整 GET 验证、最后条件提交 manifest。旧对象保留；冲突或结果未知不重发、不删除。");
                service_fields(panel, &draft.credentials).child(
                    Button::new("webdav-publish")
                        .small()
                        .label("明确发布该加密备份（一次条件事务）")
                        .disabled(!all_service_fields_ready(&draft.credentials, cx))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.start_remote_publish(&ticket, window, cx)
                        })),
                )
            }
            Phase::Running(r) => {
                let label = match &r.pending {
                    Pending::Observe { .. } => "manifest GET",
                    Pending::Download { .. } => "下载不可变密文 GET",
                    Pending::Publish { .. } => "条件发布事务",
                };
                let reviewed_target = match &r.pending {
                    Pending::Observe { target, .. } => format!(
                        "{} · {}",
                        target.description(),
                        target.scope.manifest_target().unwrap_or_default()
                    ),
                    Pending::Download { source } => source.clone(),
                    Pending::Publish { summary } => summary.clone(),
                };
                base.child(div().text_sm().child(format!("正在执行：{label}")))
                    .child(div().text_xs().child(reviewed_target))
                    .child(if r.cancelled {
                        "已取消；等待真实收据，不会重试。"
                    } else {
                        "独立网络工作线程正在执行已明确审阅操作；失败不会自动重试。"
                    })
                    .when(matches!(&r.pending, Pending::Publish { .. }), |panel| {
                        panel.child("发布可能已创建对象或更新指针；即使窗口/窗格变化也保留收据。")
                    })
            }
            Phase::Unlock(draft) => base
                .child(div().text_xs().child(draft.source.clone()))
                .child(
                    "远端密文传输哈希已验证，但内容仍未认证。请输入独立加密口令；不需要服务密码。",
                )
                .child(Input::new(&draft.password).small())
                .child(
                    Button::new("webdav-unlock")
                        .small()
                        .label("认证解密并进入本地差异审阅")
                        .disabled(!password_valid(&draft.password, cx, 1))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.unlock_remote_import(&ticket, window, cx)
                        })),
                ),
            Phase::Decrypting => base.child("正在认证解密；不会发出网络请求或应用连接配置。"),
            Phase::Receipt(text) => base
                .child(div().text_sm().child("WebDAV 操作收据"))
                .child(div().text_xs().child(text.clone()))
                .child(
                    Button::new("webdav-receipt-ack")
                        .small()
                        .label("明确确认已读收据")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.ack_remote_backup_receipt(&ticket, cx)
                        })),
                ),
        }
    }
}
fn target_panel(base: Div, target: &Target) -> Div {
    let manifest = target
        .scope
        .manifest_target()
        .unwrap_or_else(|_| "目标无效（不会发送）".into());
    base.child(
        div()
            .text_xs()
            .child(format!("已规范化目标：{}", target.description())),
    )
    .child(
        div()
            .text_xs()
            .child(format!("准确 manifest URL：{manifest}")),
    )
}
fn all_service_fields_ready(fields: &[Entity<InputState>], cx: &App) -> bool {
    fields.iter().all(|field| password_valid(field, cx, 1))
}
fn service_fields(base: Div, fields: &[Entity<InputState>]) -> Div {
    base.when(fields.is_empty(), |p| p.child("本次操作明确匿名。"))
        .when(!fields.is_empty(), |p| {
            p.child("分别输入本次一次性 Basic 服务密码；不会复制、复用、缓存或回退。")
        })
        .children(fields.iter().map(|field| Input::new(field).small()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::test_profile_import_context;
    #[::core::prelude::v1::test]
    fn webdav_backup_receipt_gate_and_scope_target_are_explicit() {
        let context = test_profile_import_context(5, 1);
        let ticket = Ticket::new(context);
        let mut remote = RemoteUi {
            ticket: ticket.clone(),
            phase: Phase::Receipt(problem_text(Problem::Conflict)),
            worker: Worker::default(),
        };
        assert!(!remote.can_cancel());
        assert!(!remote.cancel_running());
        assert!(remote.ticket.same(&ticket));
        remote.receipt(worker_unexpected(Kind::Publish).into());
        assert!(!remote.ticket.same(&ticket));
        assert!(!remote.can_cancel());
        assert!(
            matches!(&remote.phase,Phase::Receipt(message) if message.contains("未知")&&message.contains("重新观察"))
        );
        let scope = BackupScope::anonymous(
            WebDavEndpoint::new("https://example.test/dav/").unwrap(),
            "fixture",
        )
        .unwrap();
        assert_eq!(
            scope.manifest_target().unwrap(),
            "https://example.test/dav/nexaterm-native-profile-backup/v1/fixture/manifest.json"
        );
    }
}
