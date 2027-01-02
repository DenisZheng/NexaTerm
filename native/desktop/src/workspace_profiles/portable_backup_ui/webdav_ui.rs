//! Explicit WebDAV encrypted backup UI. Local portable source/target review
//! stays shared with the file flow. No raw opaque payload, stored service
//! password, timer sync, automatic directory creation, or retry.
use super::*;
use crate::localization::{DavText, UiMessage, active};
use session_core::profiles::ui_preferences::Locale;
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

// Real WebDAV servers may accept overlapping conditional writes against the
// same old ETag or missing resource. The v1 mutable manifest is therefore
// deliberately read-only in the product, regardless of build features.
pub(super) fn native_remote_publish_dispatch_allowed() -> bool {
    false
}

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
    fn description(&self, locale: Locale) -> String {
        format!(
            "{} · collection {} · {}",
            self.scope.endpoint(),
            self.scope.collection(),
            self.username.as_ref().map_or_else(
                || UiMessage::DavAnonymous.text(locale).into(),
                |user| DavText::BasicUser([user.to_string()]).text(locale)
            )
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
    pub(super) fn cancel_label(&self, locale: Locale) -> &'static str {
        if matches!(&self.phase, Phase::Running(_)) {
            UiMessage::DavCancelWait.text(locale)
        } else {
            UiMessage::DavCancel.text(locale)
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
        let locale = active(cx).effective;
        if sealed.is_some() && !native_remote_publish_dispatch_allowed() {
            self.receipt(UiMessage::DavNativeWriteDisabled.text(locale).into());
            return;
        }
        let credentials =
            target.credentials(&[UiMessage::DavManifestPassword.text(locale)], window, cx);
        self.set_phase(Phase::Observe(Box::new(ObserveDraft {
            target,
            sealed,
            credentials,
        })));
    }
    fn start(&mut self, operation: Operation, pending: Pending, locale: Locale) {
        if matches!(&operation, Operation::Publish(..)) && !native_remote_publish_dispatch_allowed()
        {
            self.receipt(UiMessage::DavNativeWriteDisabled.text(locale).into());
            return;
        }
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
                self.receipt(UiMessage::DavNotAdmitted.text(locale).into());
            }
        }
    }
}
fn problem_text(problem: Problem, locale: Locale) -> String {
    match problem {
        Problem::Conflict => UiMessage::DavConflict.text(locale).into(),
        Problem::CredentialOwner => UiMessage::DavCredentialOwner.text(locale).into(),
        Problem::CancelledBeforeDispatch => {
            UiMessage::DavCancelledBeforeDispatch.text(locale).into()
        }
        Problem::CancelledPotentiallySent => {
            UiMessage::DavCancelledPotentiallySent.text(locale).into()
        }
        Problem::TimedOutPotentiallySent => UiMessage::DavTimedOut.text(locale).into(),
        Problem::TransportFailurePotentiallySent => {
            UiMessage::DavTransportFailure.text(locale).into()
        }
        Problem::HashMismatch | Problem::SizeMismatch => {
            UiMessage::DavHashMismatch.text(locale).into()
        }
        Problem::InvalidEncryptedEnvelope => UiMessage::DavInvalidEnvelope.text(locale).into(),
        Problem::StrongEtagRequired => UiMessage::DavStrongEtag.text(locale).into(),
        Problem::UnsupportedManifest | Problem::InvalidManifest => {
            UiMessage::DavInvalidManifest.text(locale).into()
        }
        Problem::HttpStatus(code)
        | Problem::UnexpectedReceipt(code)
        | Problem::ResponseTooLarge(code)
        | Problem::InvalidResponse(code) => DavText::HttpStatus([code.to_string()]).text(locale),
        _ => UiMessage::DavInvalidTargetRequest.text(locale).into(),
    }
}
fn observation_summary(obs: &BackupObservation, locale: Locale) -> String {
    match obs.manifest() {
        Some(m) => DavText::ObservedManifest([
            m.snapshot_id().hex(),
            m.bytes().to_string(),
            m.sha256_hex(),
            obs.etag()
                .map_or(UiMessage::DavMissing.text(locale), |e| e.as_str())
                .to_string(),
        ])
        .text(locale),
        None => UiMessage::DavObservedMissing.text(locale).into(),
    }
}
fn publish_receipt(outcome: PublishOutcome, summary: &str, locale: Locale) -> String {
    match outcome {
        PublishOutcome::ServerAccepted(r) => DavText::ServerAccepted([
            summary.to_string(),
            r.status.to_string(),
            r.manifest.snapshot_id().hex(),
            r.manifest.bytes().to_string(),
            r.manifest.sha256_hex(),
        ])
        .text(locale),
        PublishOutcome::Stopped(s) => {
            let stage = match s.stage {
                PublishStage::Admission => UiMessage::DavAdmission.text(locale),
                PublishStage::CreateObject => UiMessage::DavCreateObject.text(locale),
                PublishStage::VerifyObject => UiMessage::DavVerifyObject.text(locale),
                PublishStage::CommitManifest => UiMessage::DavCommitManifest.text(locale),
            };
            let object = match s.object {
                ObjectState::NotAttempted => UiMessage::DavNotAttempted.text(locale),
                ObjectState::ConditionRejected => UiMessage::DavConditionRejected.text(locale),
                ObjectState::MayHaveChanged => UiMessage::DavMayHaveChanged.text(locale),
                ObjectState::CreatedReported => UiMessage::DavCreatedReported.text(locale),
                ObjectState::Verified => UiMessage::DavVerified.text(locale),
            };
            let manifest = match s.manifest {
                ManifestState::NotAttempted => UiMessage::DavNotAttempted.text(locale),
                ManifestState::ConditionRejected => UiMessage::DavConditionRejected.text(locale),
                ManifestState::MayHaveChanged => UiMessage::DavManifestMayHaveChanged.text(locale),
            };
            DavText::PublishStopped([
                summary.to_string(),
                stage.to_string(),
                s.snapshot_id.hex(),
                object.to_string(),
                manifest.to_string(),
                problem_text(s.problem, locale),
            ])
            .text(locale)
        }
    }
}
fn worker_unexpected(kind: Kind, locale: Locale) -> &'static str {
    match kind {
        Kind::Observe => UiMessage::DavObserveNoReceipt.text(locale),
        Kind::Download => UiMessage::DavDownloadNoReceipt.text(locale),
        Kind::Publish => UiMessage::DavPublishNoReceipt.text(locale),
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
        if !native_remote_publish_dispatch_allowed() {
            self.profiles.message = Some(
                UiMessage::DavNativeWriteDisabled
                    .text(active(cx).effective)
                    .into(),
            );
            cx.notify();
            return;
        }
        self.invalidate_owner_transition(window);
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
        self.invalidate_owner_transition(window);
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
        let locale = active(cx).effective;
        let BackupUi::Remote(d) = &mut self.profiles.portable_backup else {
            return;
        };
        if !d.ticket.same(ticket) || matches!(&d.phase, Phase::Receipt(_)) {
            return;
        }
        if d.cancel_running() {
            self.profiles.message = Some(UiMessage::DavCancellationRequested.text(locale).into());
            cx.notify();
            return;
        }
        self.backup_fail(UiMessage::DavCancelled.text(locale), window, cx);
    }
    pub(super) fn guard_remote_backup_close(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let locale = active(cx).effective;
        let BackupUi::Remote(d) = &mut self.profiles.portable_backup else {
            return true;
        };
        if d.cancel_running() || matches!(&d.phase, Phase::Receipt(_)) {
            self.profiles.message = Some(UiMessage::DavCloseWait.text(locale).into());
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
        let locale = active(cx).effective;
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
                    let prior = observation_summary(&obs, locale);
                    if let Some(sealed) = sealed {
                        if !native_remote_publish_dispatch_allowed() {
                            d.receipt(UiMessage::DavNativeWriteDisabled.text(locale).into());
                            cx.notify();
                            return;
                        }
                        match BackupPublishPlan::prepare(obs, sealed) {
                            Ok(plan) => {
                                let credentials = target.credentials(
                                    &[
                                        UiMessage::DavObjectPutPassword.text(locale),
                                        UiMessage::DavVerifyGetPassword.text(locale),
                                        UiMessage::DavManifestPutPassword.text(locale),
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
                            Err(p) => d.receipt(problem_text(p, locale)),
                        }
                    } else if obs.is_missing() {
                        d.receipt(UiMessage::DavNoRemoteBackup.text(locale).into());
                    } else {
                        match obs.download_target() {
                            Ok(Some(path)) => {
                                let source = format!("{path}\n{prior}");
                                let credentials = target.credentials(
                                    &[UiMessage::DavObjectGetPassword.text(locale)],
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
                            _ => d.receipt(UiMessage::DavObjectTargetInvalid.text(locale).into()),
                        }
                    }
                }
                (Pending::Download { source }, Outcome::Downloaded(Ok(envelope)))
                    if valid && !revoked =>
                {
                    let password =
                        secret_field(UiMessage::DavBackupPassword.text(locale), window, cx);
                    d.set_phase(Phase::Unlock(Box::new(UnlockDraft {
                        envelope,
                        source,
                        password,
                    })));
                }
                (Pending::Publish { summary }, Outcome::Published(outcome)) => {
                    d.receipt(publish_receipt(outcome, &summary, locale))
                }
                (Pending::Publish { summary }, Outcome::RuntimeUnavailableBeforeDispatch(_)) => {
                    d.receipt(DavText::PublishRuntimeUnavailable([summary]).text(locale))
                }
                (Pending::Publish { summary }, Outcome::WorkerStoppedPotentiallySent(kind)) => {
                    d.receipt(format!("{summary}\n{}", worker_unexpected(kind, locale)))
                }
                (Pending::Publish { summary }, _) => {
                    d.receipt(DavText::PublishReceiptMismatch([summary]).text(locale))
                }
                (_, Outcome::Observed(Err(p)) | Outcome::Downloaded(Err(p))) => {
                    d.receipt(problem_text(p, locale))
                }
                (_, Outcome::RuntimeUnavailableBeforeDispatch(_)) => {
                    d.receipt(UiMessage::DavRuntimeUnavailable.text(locale).into())
                }
                (_, Outcome::WorkerStoppedPotentiallySent(kind)) => {
                    d.receipt(worker_unexpected(kind, locale).into())
                }
                // A retired read result never transitions to decrypt/plan.
                (_, Outcome::Observed(Ok(_)) | Outcome::Downloaded(Ok(_))) => {
                    d.receipt(UiMessage::DavReadRevoked.text(locale).into())
                }
                (_, Outcome::Published(_)) => {
                    d.receipt(UiMessage::DavPublishStageMismatch.text(locale).into())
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
            self.backup_fail(UiMessage::DavReviewRevoked.text(locale), window, cx);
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
        let locale = active(cx).effective;
        if !self.backup_current(ticket, window, true) {
            return;
        }
        let BackupUi::Remote(d) = &mut self.profiles.portable_backup else {
            return;
        };
        let Phase::Configure(config) = &d.phase else {
            return;
        };
        if config.export.is_some() && !native_remote_publish_dispatch_allowed() {
            d.receipt(UiMessage::DavNativeWriteDisabled.text(locale).into());
            cx.notify();
            return;
        }
        let endpoint = config.endpoint.read(cx).text().to_string();
        let collection = config.collection.read(cx).text().to_string();
        let valid = !config.endpoint.read(cx).is_composing()
            && !config.collection.read(cx).is_composing()
            && !config.username.read(cx).is_composing();
        let Some(auth) = config.auth.filter(|_| valid) else {
            return;
        };
        let Ok(endpoint) = WebDavEndpoint::new(&endpoint) else {
            self.profiles.message = Some(UiMessage::DavInvalidUrl.text(locale).into());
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
                self.profiles.message = Some(problem_text(p, locale));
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
                    secret_field(UiMessage::DavEncryptPassword.text(locale), window, cx),
                    secret_field(UiMessage::DavEncryptPasswordRepeat.text(locale), window, cx),
                ],
            })));
        } else {
            d.observe_ready(target, None, window, cx);
        }
        self.profiles.message = None;
        cx.notify();
    }
    fn seal_remote_export(&mut self, ticket: &Ticket, window: &mut Window, cx: &mut Context<Self>) {
        let locale = active(cx).effective;
        if !self.backup_current(ticket, window, true) {
            return;
        }
        let BackupUi::Remote(d) = &mut self.profiles.portable_backup else {
            return;
        };
        if !native_remote_publish_dispatch_allowed() {
            d.clear_passwords(window, cx);
            d.receipt(UiMessage::DavNativeWriteDisabled.text(locale).into());
            cx.notify();
            return;
        }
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
                self.backup_fail(portable_error(e, locale), window, cx);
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
                    Err(_) => d.receipt(UiMessage::DavEncryptionFailed.text(locale).into()),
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
        let locale = active(cx).effective;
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
        if draft.sealed.is_some() && !native_remote_publish_dispatch_allowed() {
            d.clear_passwords(window, cx);
            d.receipt(UiMessage::DavNativeWriteDisabled.text(locale).into());
            cx.notify();
            return;
        }
        let auth = draft.target.authorize(&draft.credentials, 0, cx);
        d.clear_passwords(window, cx);
        let auth = match auth {
            Ok(auth) => auth,
            Err(p) => {
                self.profiles.message = Some(problem_text(p, locale));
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
            locale,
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
        let locale = active(cx).effective;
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
                self.profiles.message = Some(problem_text(p, locale));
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
            locale,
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
        let locale = active(cx).effective;
        if !self.backup_current(ticket, window, true) {
            return;
        }
        let BackupUi::Remote(d) = &mut self.profiles.portable_backup else {
            return;
        };
        if d.worker.task().is_some() {
            return;
        }
        if !native_remote_publish_dispatch_allowed() {
            d.clear_passwords(window, cx);
            d.receipt(UiMessage::DavNativeWriteDisabled.text(locale).into());
            cx.notify();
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
                self.profiles.message = Some(problem_text(p, locale));
                cx.notify();
                return;
            }
        };
        let Phase::Publish(draft) = std::mem::replace(&mut d.phase, Phase::Decrypting) else {
            return;
        };
        let PublishDraft { target, plan, .. } = *draft;
        let summary = DavText::PublishSummary([
            target.description(locale),
            plan.object_target().to_string(),
            plan.manifest_target().to_string(),
        ])
        .text(locale);
        d.start(
            Operation::Publish(plan, auth),
            Pending::Publish { summary },
            locale,
        );
        self.profiles.message = None;
        cx.notify();
    }
    fn unlock_remote_import(
        &mut self,
        ticket: &Ticket,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = active(cx).effective;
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
                    Err(_)=>this.backup_fail(UiMessage::DavDecryptFailed.text(locale),window,cx),
                }
            });
        }).detach();
        cx.notify();
    }
    pub(super) fn render_remote_backup(&self, base: Div, d: &RemoteUi, cx: &Context<Self>) -> Div {
        let locale = active(cx).effective;
        let ticket = d.ticket.clone();
        let base = base.child(div().text_xs().child(UiMessage::DavIntro.text(locale)));
        match &d.phase {
            Phase::Configure(config) => {
                let anon = ticket.clone();
                let basic = ticket.clone();
                let confirm = ticket.clone();
                base.child(if config.export.is_some() {
                    UiMessage::DavReviewDestination.text(locale)
                } else {
                    UiMessage::DavReviewSource.text(locale)
                })
                .child(div().text_xs().child(UiMessage::DavRootUrl.text(locale)))
                .child(Input::new(&config.endpoint).small())
                .child(div().text_xs().child(UiMessage::DavCollection.text(locale)))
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
                                    UiMessage::DavAnonymousOn.text(locale)
                                } else {
                                    UiMessage::DavAnonymousOff.text(locale)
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
                                .child(UiMessage::DavBasicUserPrompt.text(locale)),
                        )
                        .child(Input::new(&config.username).small())
                })
                .child(
                    Button::new("webdav-review-target")
                        .small()
                        .label(UiMessage::DavValidateReview.text(locale))
                        .disabled(config.auth.is_none())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.confirm_remote_target(&confirm, window, cx)
                        })),
                )
            }
            Phase::Seal(draft) => {
                let fields = &draft.passwords;
                let review = draft.review.document();
                target_panel(base, &draft.target, locale)
                    .child(
                        div()
                            .text_xs()
                            .child(super::metadata_version(review, locale)),
                    )
                    .child(
                        div().text_xs().child(
                            DavText::SourceReview([
                                review.source_revision().to_string(),
                                review.rows().len().to_string(),
                                review.groups().len().to_string(),
                            ])
                            .text(locale),
                        ),
                    )
                    .child(Input::new(&fields[0]).small())
                    .child(Input::new(&fields[1]).small())
                    .child(
                        Button::new("webdav-seal")
                            .small()
                            .label(UiMessage::DavConfirmEncrypt.text(locale))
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
            Phase::Sealing => base.child(UiMessage::DavEncrypting.text(locale)),
            Phase::Observe(draft) => {
                let panel = target_panel(base, &draft.target, locale);
                let panel = if let Some(sealed) = &draft.sealed {
                    panel.child(div().text_xs().child(
                        DavText::ObserveExport([sealed.as_bytes().len().to_string()]).text(locale),
                    ))
                } else {
                    panel.child(UiMessage::DavObserveImport.text(locale))
                };
                service_fields(panel, &draft.credentials, locale).child(
                    Button::new("webdav-observe")
                        .small()
                        .label(UiMessage::DavConfirmManifestGet.text(locale))
                        .disabled(!all_service_fields_ready(&draft.credentials, cx))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.start_remote_observe(&ticket, window, cx)
                        })),
                )
            }
            Phase::Download(draft) => target_panel(base, &draft.target, locale)
                .child(div().text_xs().child(draft.source.clone()))
                .child(UiMessage::DavDownloadReview.text(locale))
                .children(
                    draft
                        .credentials
                        .iter()
                        .map(|field| Input::new(field).small()),
                )
                .when(draft.credentials.is_empty(), |panel| {
                    panel.child(UiMessage::DavAnonymousRequest.text(locale))
                })
                .child(
                    Button::new("webdav-download")
                        .small()
                        .label(UiMessage::DavConfirmDownload.text(locale))
                        .disabled(!all_service_fields_ready(&draft.credentials, cx))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.start_remote_download(&ticket, window, cx)
                        })),
                ),
            Phase::Publish(draft) => {
                if !native_remote_publish_dispatch_allowed() {
                    return base.child(UiMessage::DavNativeWriteDisabled.text(locale));
                }
                let plan = &draft.plan;
                let m = plan.manifest();
                let panel = target_panel(base, &draft.target, locale)
                    .child(div().text_xs().child(draft.prior.clone()))
                    .child(
                        div().text_xs().child(
                            DavText::NewObject([
                                m.snapshot_id().hex(),
                                m.bytes().to_string(),
                                m.sha256_hex(),
                            ])
                            .text(locale),
                        ),
                    )
                    .child(
                        div().text_xs().child(
                            DavText::CreateObjectReview([plan.object_target().to_string()])
                                .text(locale),
                        ),
                    )
                    .child(
                        div().text_xs().child(
                            DavText::ManifestReview([
                                plan.manifest_target().to_string(),
                                plan.prior_etag()
                                    .map_or_else(
                                        || "If-None-Match: *".into(),
                                        |tag| format!("If-Match: {}", tag.as_str()),
                                    )
                                    .to_string(),
                            ])
                            .text(locale),
                        ),
                    )
                    .child(UiMessage::DavPublishReview.text(locale));
                service_fields(panel, &draft.credentials, locale).child(
                    Button::new("webdav-publish")
                        .small()
                        .label(UiMessage::DavConfirmPublish.text(locale))
                        .disabled(!all_service_fields_ready(&draft.credentials, cx))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.start_remote_publish(&ticket, window, cx)
                        })),
                )
            }
            Phase::Running(r) => {
                let label = match &r.pending {
                    Pending::Observe { .. } => "manifest GET",
                    Pending::Download { .. } => UiMessage::DavDownloading.text(locale),
                    Pending::Publish { .. } => UiMessage::DavPublishing.text(locale),
                };
                let reviewed_target = match &r.pending {
                    Pending::Observe { target, .. } => format!(
                        "{} · {}",
                        target.description(locale),
                        target.scope.manifest_target().unwrap_or_default()
                    ),
                    Pending::Download { source } => source.clone(),
                    Pending::Publish { summary } => summary.clone(),
                };
                base.child(
                    div()
                        .text_sm()
                        .child(DavText::Running([label.to_string()]).text(locale)),
                )
                .child(div().text_xs().child(reviewed_target))
                .child(if r.cancelled {
                    UiMessage::DavCancelledWait.text(locale)
                } else {
                    UiMessage::DavRunningReviewed.text(locale)
                })
                .when(matches!(&r.pending, Pending::Publish { .. }), |panel| {
                    panel.child(UiMessage::DavPublishRetention.text(locale))
                })
            }
            Phase::Unlock(draft) => base
                .child(div().text_xs().child(draft.source.clone()))
                .child(UiMessage::DavDecryptReview.text(locale))
                .child(Input::new(&draft.password).small())
                .child(
                    Button::new("webdav-unlock")
                        .small()
                        .label(UiMessage::DavConfirmDecrypt.text(locale))
                        .disabled(!password_valid(&draft.password, cx, 1))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.unlock_remote_import(&ticket, window, cx)
                        })),
                ),
            Phase::Decrypting => base.child(UiMessage::DavDecrypting.text(locale)),
            Phase::Receipt(text) => base
                .child(div().text_sm().child(UiMessage::DavReceipt.text(locale)))
                .child(div().text_xs().child(text.clone()))
                .child(
                    Button::new("webdav-receipt-ack")
                        .small()
                        .label(UiMessage::DavAcknowledge.text(locale))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.ack_remote_backup_receipt(&ticket, cx)
                        })),
                ),
        }
    }
}
fn target_panel(base: Div, target: &Target, locale: Locale) -> Div {
    let manifest = target
        .scope
        .manifest_target()
        .unwrap_or_else(|_| UiMessage::DavInvalidTarget.text(locale).into());
    base.child(
        div()
            .text_xs()
            .child(DavText::NormalizedTarget([target.description(locale)]).text(locale)),
    )
    .child(
        div()
            .text_xs()
            .child(DavText::ManifestUrl([manifest]).text(locale)),
    )
}
fn all_service_fields_ready(fields: &[Entity<InputState>], cx: &App) -> bool {
    fields.iter().all(|field| password_valid(field, cx, 1))
}
fn service_fields(base: Div, fields: &[Entity<InputState>], locale: Locale) -> Div {
    base.when(fields.is_empty(), |p| {
        p.child(UiMessage::DavAnonymousOperation.text(locale))
    })
    .when(!fields.is_empty(), |p| {
        p.child(UiMessage::DavServicePasswords.text(locale))
    })
    .children(fields.iter().map(|field| Input::new(field).small()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::test_profile_import_context;
    #[::core::prelude::v1::test]
    fn native_v1_mutable_manifest_is_hard_disabled_for_all_builds() {
        assert!(!native_remote_publish_dispatch_allowed());
        for locale in [Locale::English, Locale::SimplifiedChinese] {
            let reason = UiMessage::DavNativeWriteDisabled.text(locale);
            assert_ne!(reason, UiMessage::DavConfirmPublish.text(locale));
            assert_ne!(reason, UiMessage::DavObserveImport.text(locale));
        }
    }
    #[::core::prelude::v1::test]
    fn localized_webdav_receipts_distinguish_no_dispatch_conflict_and_unknown() {
        for locale in [Locale::English, Locale::SimplifiedChinese] {
            let no_dispatch = problem_text(Problem::CancelledBeforeDispatch, locale);
            let possibly_sent = problem_text(Problem::CancelledPotentiallySent, locale);
            let conflict = problem_text(Problem::Conflict, locale);
            assert_ne!(no_dispatch, possibly_sent);
            assert_ne!(conflict, possibly_sent);
            assert!(conflict.contains("412"));
            let marker = "https://fixture.test/dav/雪";
            let unknown = DavText::PublishReceiptMismatch([marker.into()]).text(locale);
            assert!(unknown.contains(marker));
            assert_ne!(unknown, conflict);
            assert_ne!(
                worker_unexpected(Kind::Publish, locale),
                worker_unexpected(Kind::Observe, locale)
            );
        }
        assert!(worker_unexpected(Kind::Publish, Locale::English).contains("unknown"));
        assert!(
            problem_text(Problem::CancelledPotentiallySent, Locale::English)
                .contains("may have been sent")
        );
    }
    #[::core::prelude::v1::test]
    fn webdav_backup_receipt_gate_and_scope_target_are_explicit() {
        let context = test_profile_import_context(5, 1);
        let ticket = Ticket::new(context);
        let mut remote = RemoteUi {
            ticket: ticket.clone(),
            phase: Phase::Receipt(problem_text(Problem::Conflict, Locale::SimplifiedChinese)),
            worker: Worker::default(),
        };
        assert!(!remote.can_cancel());
        assert!(!remote.cancel_running());
        assert!(remote.ticket.same(&ticket));
        remote.receipt(worker_unexpected(Kind::Publish, Locale::SimplifiedChinese).into());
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
