//! Explicit local encrypted metadata export/import UI. All file/KDF work
//! is isolated from the Workspace. Only one reviewed catalog CAS writes profiles.
use super::*;
use crate::localization::{PortableText, UiMessage, active};
use crate::workspace::ProfileTestContext;
use session_core::profiles::ui_preferences::Locale;
use session_core::profiles::{
    GroupId, ReviewedPortableUpgrade,
    portable::{
        AuthHint, Conflict, ExportReview, ExportSelection, GroupPlacement, ImportPlan,
        ImportReview, ImportSelection, PortableDocument, PortableError, RouteHint, RowDecision,
        encrypted::{BackupPassword, SealedPortableMetadata},
        local_file::{BackupFileError, NewBackupDestination, SelectedEncryptedFile},
    },
};
use std::collections::{BTreeMap, BTreeSet};

mod mcp_live_ui;
mod mcp_snapshot_ui;
mod webdav_ui;
const PAGE: usize = 20;
#[derive(Clone)]
pub(super) struct Ticket {
    nonce: Rc<()>,
    context: ProfileTestContext,
}
impl Ticket {
    fn new(context: ProfileTestContext) -> Self {
        Self {
            nonce: Rc::new(()),
            context,
        }
    }
    fn same(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.nonce, &other.nonce) && self.context == other.context
    }
}
pub(super) struct ExportChoices {
    ticket: Ticket,
    profiles: Vec<(ProfileId, String)>,
    groups: Vec<(GroupId, String)>,
    selected_profiles: BTreeSet<ProfileId>,
    selected_groups: BTreeSet<GroupId>,
    dirs: bool,
    theme: bool,
    limit: bool,
    page: usize,
}
pub(super) struct ExportDetails {
    ticket: Ticket,
    review: ExportReview,
    page: usize,
    destination: Option<NewBackupDestination>,
    choosing: bool,
    passwords: Option<[Entity<InputState>; 2]>,
}
pub(super) struct ImportPassword {
    ticket: Ticket,
    source: SelectedEncryptedFile,
    password: Entity<InputState>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Placement {
    Ungrouped,
    NewRoot,
    EmptyTree,
}
struct RowEditor {
    ticket: Rc<()>,
    row: u32,
    label: Entity<InputState>,
    pin: Entity<InputState>,
    identity: Option<PathBuf>,
    choosing_key: bool,
    auth_ack: bool,
    duplicate_ack: bool,
    favorite: bool,
}
pub(super) struct ImportDetails {
    ticket: Ticket,
    review: ImportReview,
    source: String,
    page: usize,
    decisions: BTreeMap<u32, RowDecision>,
    editor: Option<RowEditor>,
    placement: Option<Placement>,
    root: Entity<InputState>,
    theme: bool,
    limit: bool,
    initialize: bool,
    theme_available: bool,
    limit_available: bool,
}
#[derive(Default)]
pub(super) enum BackupUi {
    #[default]
    Idle,
    MetadataUpgrade(Ticket, Box<ReviewedPortableUpgrade>),
    ExportSelect(Box<ExportChoices>),
    ExportReview(Box<ExportDetails>),
    ChoosingImport(Ticket),
    ImportPassword(Box<ImportPassword>),
    ImportReview(Box<ImportDetails>),
    Working(Ticket, &'static str),
    SealedReady(Ticket, NewBackupDestination, SealedPortableMetadata),
    Writing(Ticket),
    ApplyReady(Ticket, Box<ImportPlan>, usize, bool, String),
    Remote(Box<webdav_ui::RemoteUi>),
    Mcp(Box<mcp_snapshot_ui::McpUi>),
    McpLive(Box<mcp_live_ui::LiveUi>),
}
impl BackupUi {
    pub(super) fn idle(&self) -> bool {
        matches!(self, Self::Idle)
    }
    fn ticket(&self) -> Option<&Ticket> {
        match self {
            Self::Idle => None,
            Self::ExportSelect(d) => Some(&d.ticket),
            Self::ExportReview(d) => Some(&d.ticket),
            Self::ImportPassword(d) => Some(&d.ticket),
            Self::ImportReview(d) => Some(&d.ticket),
            Self::Remote(d) => Some(&d.ticket),
            Self::Mcp(d) => Some(&d.ticket),
            Self::McpLive(d) => Some(&d.ticket),
            Self::MetadataUpgrade(t, _)
            | Self::ChoosingImport(t)
            | Self::Working(t, _)
            | Self::SealedReady(t, ..)
            | Self::Writing(t)
            | Self::ApplyReady(t, ..) => Some(t),
        }
    }
    fn owns(&self, t: &Ticket) -> bool {
        self.ticket().is_some_and(|current| current.same(t))
    }
    fn take_metadata_upgrade(&mut self, ticket: &Ticket) -> Option<Box<ReviewedPortableUpgrade>> {
        if !self.owns(ticket) || !matches!(self, Self::MetadataUpgrade(..)) {
            return None;
        }
        match std::mem::take(self) {
            Self::MetadataUpgrade(_, review) => Some(review),
            _ => unreachable!("checked upgrade state"),
        }
    }
    fn clear_passwords(&self, window: &mut Window, cx: &mut Context<Workspace>) {
        let clear =
            |field: &Entity<InputState>, window: &mut Window, cx: &mut Context<Workspace>| {
                field.update(cx, |input, cx| input.set_value("", window, cx))
            };
        match self {
            Self::ExportReview(d) => {
                if let Some(fields) = &d.passwords {
                    for field in fields {
                        clear(field, window, cx);
                    }
                }
            }
            Self::ImportPassword(d) => clear(&d.password, window, cx),
            Self::Remote(d) => d.clear_passwords(window, cx),
            _ => {}
        }
    }
    fn credentials_entered(&self, cx: &App) -> bool {
        match self {
            Self::ImportPassword(d) => d.password.read(cx).text().len() != 0,
            Self::Remote(d) => d.credentials_entered(cx),
            Self::ExportReview(d) => d
                .passwords
                .as_ref()
                .is_some_and(|fields| fields.iter().any(|field| field.read(cx).text().len() != 0)),
            _ => false,
        }
    }
}
fn file_error(error: BackupFileError, locale: Locale) -> &'static str {
    match error {
        BackupFileError::InvalidPath => UiMessage::PortableInvalidPath.text(locale),
        BackupFileError::UnsafeFile => UiMessage::PortableUnsafeFile.text(locale),
        BackupFileError::Unavailable => UiMessage::PortableUnavailableFile.text(locale),
        BackupFileError::Changed => UiMessage::PortableChangedFile.text(locale),
        BackupFileError::Limit => UiMessage::PortableFileLimit.text(locale),
        BackupFileError::InvalidEnvelope => UiMessage::PortableInvalidEnvelope.text(locale),
        BackupFileError::Occupied => UiMessage::PortableOccupied.text(locale),
        BackupFileError::WriteUnknown => UiMessage::PortableWriteUnknown.text(locale),
    }
}
fn portable_error(error: PortableError, locale: Locale) -> &'static str {
    match error {
        PortableError::NeedV6 => UiMessage::PortableNeedV6.text(locale),
        PortableError::StaleCatalog => UiMessage::PortableStaleCatalog.text(locale),
        PortableError::AdvancedProfile(_) => UiMessage::PortableAdvancedUnsupported.text(locale),
        PortableError::UnsafeProfile(_) | PortableError::UnsafeGroup(_) => {
            UiMessage::PortableUnsafeMetadata.text(locale)
        }
        PortableError::Conflict(_) => UiMessage::PortableConflict.text(locale),
        PortableError::TrustRequired(_) => UiMessage::PortableTrustRequired.text(locale),
        PortableError::AuthRequired(_) => UiMessage::PortableAuthRequired.text(locale),
        PortableError::GroupConflict => UiMessage::PortableGroupConflict.text(locale),
        PortableError::PreferenceConflict => UiMessage::PortablePreferenceConflict.text(locale),
        PortableError::ExplicitNewCatalogRequired => {
            UiMessage::PortableExplicitNewCatalog.text(locale)
        }
        PortableError::NothingSelected => UiMessage::PortableNothingSelected.text(locale),
        PortableError::Limit => UiMessage::PortablePortableLimit.text(locale),
        _ => UiMessage::PortableUnprocessed.text(locale),
    }
}
fn advanced_summary(row: &session_core::profiles::portable::PortableRow, locale: Locale) -> String {
    advanced_policy_summary(row.advanced_options(), locale)
}
fn advanced_policy_summary(
    options: Option<session_core::ssh_advanced::AdvancedOptions>,
    locale: Locale,
) -> String {
    options.map_or_else(
        || UiMessage::PortableLegacyPolicy.text(locale).to_owned(),
        |options| {
            format!(
                "{}: {} · {}: {} ms · {}: {} ms · {}: {} ms",
                UiMessage::AdvancedSshEncoding.text(locale),
                options.encoding().label(),
                UiMessage::AdvancedSshConnectTimeout.text(locale),
                options.connect_timeout().as_millis(),
                UiMessage::AdvancedSshAuthTimeout.text(locale),
                options.auth_timeout().as_millis(),
                UiMessage::AdvancedSshKeepalive.text(locale),
                options.keepalive_interval().as_millis(),
            )
        },
    )
}
fn metadata_version(
    doc: &session_core::profiles::portable::PortableDocument,
    locale: Locale,
) -> String {
    format!(
        "{} v{}",
        UiMessage::PortableMetadataVersion.text(locale),
        doc.version()
    )
}

fn conflict_text(c: Conflict, locale: Locale) -> &'static str {
    match c {
        Conflict::RouteBlocked => UiMessage::PortableRouteBlocked.text(locale),
        Conflict::VaultBound => UiMessage::PortableVaultBound.text(locale),
        Conflict::ExistingExact => UiMessage::PortableExistingExact.text(locale),
        Conflict::SameName => UiMessage::PortableSameName.text(locale),
        Conflict::SameTarget => UiMessage::PortableSameTarget.text(locale),
        Conflict::ProtectedTarget => UiMessage::PortableProtectedTarget.text(locale),
        Conflict::AdvancedPolicyConflict => UiMessage::PortableAdvancedConflict.text(locale),
        Conflict::HostPinConflict => UiMessage::PortableHostPinConflict.text(locale),
        Conflict::SourceTargetDuplicate => UiMessage::PortableSourceTargetDuplicate.text(locale),
        Conflict::SourcePinConflict => UiMessage::PortableSourcePinConflict.text(locale),
    }
}
fn auth_text(auth: AuthHint, locale: Locale) -> &'static str {
    match auth {
        AuthHint::PromptPassword => UiMessage::PortablePromptPassword.text(locale),
        AuthHint::PrivateKeyNeedsLocalSelection => UiMessage::PortableChoosePrivateKey.text(locale),
        AuthHint::VaultBoundNeedsManualRebind => UiMessage::PortableVaultManualRebind.text(locale),
    }
}
fn route_text(route: RouteHint, locale: Locale) -> &'static str {
    match route {
        RouteHint::Direct => UiMessage::PortableDirect.text(locale),
        RouteHint::ProxyBlocked => UiMessage::PortableProxyBlocked.text(locale),
        RouteHint::JumpBlocked => UiMessage::PortableJumpBlocked.text(locale),
    }
}
fn theme_text(theme: Option<PreviewTheme>, locale: Locale) -> &'static str {
    match theme {
        Some(PreviewTheme::Light) => UiMessage::PortableLight.text(locale),
        Some(PreviewTheme::Dark) => UiMessage::PortableDark.text(locale),
        Some(PreviewTheme::System) => UiMessage::PortableSystem.text(locale),
        None => UiMessage::PortableNone.text(locale),
    }
}
fn pages(count: usize) -> usize {
    count.div_ceil(PAGE).max(1)
}
fn field(value: &str, window: &mut Window, cx: &mut Context<Workspace>) -> Entity<InputState> {
    cx.new(|cx| InputState::new(window, cx).default_value(value.to_owned()))
}
fn secret_field(
    prompt: &'static str,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Entity<InputState> {
    cx.new(|cx| {
        InputState::new(window, cx)
            .masked(true)
            .context_menu(false)
            .placeholder(prompt)
    })
}
fn password_valid(field: &Entity<InputState>, cx: &App, min: usize) -> bool {
    let input = field.read(cx);
    let text = input.text();
    !input.is_composing() && text.len() != 0 && text.len() <= 4096 && text.chars().count() >= min
}
impl Workspace {
    fn backup_current(&self, ticket: &Ticket, window: &Window, active: bool) -> bool {
        self.profiles.portable_backup.owns(ticket)
            && (if active {
                self.profile_test_context(window)
            } else {
                self.profile_import_context(window)
            }) == Some(ticket.context)
    }
    fn backup_fail(
        &mut self,
        message: impl Into<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.invalidate_owner_transition(window);
        self.profiles.portable_backup.clear_passwords(window, cx);
        self.profiles.portable_backup = BackupUi::Idle;
        self.profiles.message = Some(message.into());
        cx.notify();
    }
    pub(crate) fn poll_portable_backup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let locale = active(cx).effective;
        if matches!(self.profiles.portable_backup, BackupUi::Remote(_)) {
            self.poll_remote_backup(window, cx);
            return;
        }
        if matches!(self.profiles.portable_backup, BackupUi::Mcp(_)) {
            self.poll_mcp_snapshot(window, cx);
            return;
        }
        if matches!(self.profiles.portable_backup, BackupUi::McpLive(_)) {
            self.poll_mcp_live(window, cx);
            return;
        }
        let ui = &self.profiles.portable_backup;
        if ui.idle() || matches!(ui, BackupUi::Writing(_)) {
            return;
        }
        let invalid = ui
            .ticket()
            .is_some_and(|t| self.profile_import_context(window) != Some(t.context))
            || ((ui.credentials_entered(cx) || matches!(ui, BackupUi::Working(..)))
                && !window.is_window_active());
        if invalid {
            self.backup_fail(UiMessage::PortableReviewRevoked.text(locale), window, cx);
        }
    }
    pub(crate) fn guard_portable_backup_close(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let locale = active(cx).effective;
        if matches!(self.profiles.portable_backup, BackupUi::Remote(_)) {
            return self.guard_remote_backup_close(window, cx);
        }
        if matches!(self.profiles.portable_backup, BackupUi::McpLive(_)) {
            return self.guard_mcp_live_close(window, cx);
        }
        if matches!(&self.profiles.portable_backup, BackupUi::Mcp(d) if d.writing()) {
            self.profiles.message = Some(UiMessage::PortableMcpWriteWait.text(locale).into());
            cx.notify();
            return false;
        }
        if matches!(self.profiles.portable_backup, BackupUi::Writing(_)) {
            self.profiles.message = Some(UiMessage::PortableWriteWait.text(locale).into());
            cx.notify();
            return false;
        }
        self.profiles.portable_backup.clear_passwords(window, cx);
        self.profiles.portable_backup = BackupUi::Idle;
        true
    }
    fn cancel_backup(&mut self, ticket: &Ticket, window: &mut Window, cx: &mut Context<Self>) {
        let locale = active(cx).effective;
        if matches!(self.profiles.portable_backup, BackupUi::Remote(_)) {
            self.cancel_remote_backup(ticket, window, cx);
            return;
        }
        if matches!(self.profiles.portable_backup, BackupUi::McpLive(_)) {
            self.cancel_mcp_live(ticket, window, cx);
            return;
        }
        if matches!(&self.profiles.portable_backup, BackupUi::Mcp(d) if d.writing()) {
            return;
        }
        if self.profiles.portable_backup.owns(ticket)
            && !matches!(self.profiles.portable_backup, BackupUi::Writing(_))
        {
            self.backup_fail(UiMessage::PortableCancelled.text(locale), window, cx);
        }
    }
    fn begin_metadata_upgrade(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let locale = active(cx).effective;
        if !self.profiles.selection_idle() {
            return;
        }
        let Some(context) = self.profile_test_context(window) else {
            return;
        };
        let Some(store) = self.profiles.store.as_ref() else {
            return;
        };
        let review = match store.review_portable_upgrade() {
            Ok(review) => review,
            Err(err) => {
                self.backup_fail(
                    format!(
                        "{} {err}",
                        UiMessage::PortableUpgradeReviewFailed.text(locale)
                    ),
                    window,
                    cx,
                );
                return;
            }
        };
        self.profiles.pending_delete = None;
        self.profiles.invalidate_organizer_drag();
        self.invalidate_profile_test(window, cx);
        self.profiles.message = None;
        self.invalidate_owner_transition(window);
        self.profiles.portable_backup =
            BackupUi::MetadataUpgrade(Ticket::new(context), Box::new(review));
        cx.notify();
    }

    fn confirm_metadata_upgrade(
        &mut self,
        ticket: &Ticket,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = active(cx).effective;
        if !self.backup_current(ticket, window, true) {
            return;
        }
        let Some(review) = self.profiles.portable_backup.take_metadata_upgrade(ticket) else {
            return;
        };
        let result = self
            .profiles
            .store
            .as_mut()
            .ok_or_else(|| {
                std::io::Error::other(UiMessage::PortableUpgradeCatalogClosed.text(locale))
            })
            .and_then(|store| store.enable_reviewed_portable_metadata(*review));
        self.profiles.message = Some(match result {
            Ok(_) => UiMessage::PortableUpgradeSuccess.text(locale).into(),
            Err(err) => format!(
                "{} {err}",
                UiMessage::PortableUpgradeNotConfirmed.text(locale)
            ),
        });
        self.profiles.invalidate_organizer_drag();
        cx.notify();
    }

    fn begin_backup_export(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let locale = active(cx).effective;
        if !self.profiles.selection_idle() {
            return;
        }
        let Some(context) = self.profile_test_context(window) else {
            return;
        };
        let Some(store) = self.profiles.store.as_ref() else {
            return;
        };
        if store.vault_catalog_revision().is_none() {
            self.backup_fail(portable_error(PortableError::NeedV6, locale), window, cx);
            return;
        }
        let profiles = store
            .search_records("")
            .iter()
            .map(|r| {
                (
                    r.id.clone(),
                    format!(
                        "{} · {}@{}",
                        r.profile.label, r.profile.user, r.profile.address
                    ),
                )
            })
            .collect();
        let groups = store
            .groups()
            .iter()
            .map(|g| (g.id.clone(), g.name.clone()))
            .collect();
        self.profiles.pending_delete = None;
        self.profiles.invalidate_organizer_drag();
        self.invalidate_profile_test(window, cx);
        self.profiles.message = None;
        self.invalidate_owner_transition(window);
        self.profiles.portable_backup = BackupUi::ExportSelect(Box::new(ExportChoices {
            ticket: Ticket::new(context),
            profiles,
            groups,
            selected_profiles: BTreeSet::new(),
            selected_groups: BTreeSet::new(),
            dirs: false,
            theme: false,
            limit: false,
            page: 0,
        }));
        cx.notify();
    }
    fn review_backup_export(
        &mut self,
        ticket: &Ticket,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = active(cx).effective;
        if !self.backup_current(ticket, window, true) {
            return;
        }
        let BackupUi::ExportSelect(d) = std::mem::take(&mut self.profiles.portable_backup) else {
            return;
        };
        let selection = ExportSelection {
            profiles: d.selected_profiles.into_iter().collect(),
            groups: d.selected_groups.into_iter().collect(),
            include_remote_dirs: d.dirs,
            include_theme: d.theme,
            include_recent_limit: d.limit,
        };
        let result = self
            .profiles
            .store
            .as_ref()
            .ok_or(PortableError::StaleCatalog)
            .and_then(|s| s.review_portable_export(selection));
        match result {
            Ok(review) => {
                self.profiles.portable_backup = BackupUi::ExportReview(Box::new(ExportDetails {
                    ticket: Ticket::new(ticket.context),
                    review,
                    page: 0,
                    destination: None,
                    choosing: false,
                    passwords: None,
                }));
                cx.notify();
            }
            Err(e) => self.backup_fail(portable_error(e, locale), window, cx),
        }
    }
    fn choose_backup_destination(
        &mut self,
        ticket: &Ticket,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = active(cx).effective;
        if !self.backup_current(ticket, window, true) {
            return;
        }
        let BackupUi::ExportReview(d) = &mut self.profiles.portable_backup else {
            return;
        };
        if d.choosing || d.destination.is_some() {
            return;
        }
        d.choosing = true;
        let folder = std::env::home_dir().or_else(|| std::env::current_dir().ok());
        let selected = cx.prompt_for_new_path(
            folder.as_deref().unwrap_or(std::path::Path::new("")),
            Some("nexaterm-config.nxpbackup"),
        );
        let ticket = ticket.clone();
        let executor = cx.background_executor().clone();
        cx.spawn_in(window,async move|this,cx|{
            let selected=selected.await;
            let path=match selected{Ok(Ok(Some(path)))=>path,_=>{
                let _=this.update_in(cx,|this,window,cx|{if this.backup_current(&ticket,window,false)&&matches!(&this.profiles.portable_backup,BackupUi::ExportReview(d) if d.choosing){this.backup_fail(UiMessage::PortableNoDestination.text(locale),window,cx);}});return;
            }};
            // Only inspect a path while the original chooser still owns this stage.
            let current=this.update_in(cx,|this,window,_|this.backup_current(&ticket,window,false)&&matches!(&this.profiles.portable_backup,BackupUi::ExportReview(d) if d.choosing)).unwrap_or(false);
            if !current{return;}
            let result=executor.spawn(async move{NewBackupDestination::review(&path)}).await;
            let _=this.update_in(cx,|this,window,cx|{
                if !this.backup_current(&ticket,window,false){return;}
                let BackupUi::ExportReview(d)=&mut this.profiles.portable_backup else{return;};
                if !d.choosing{return;}d.choosing=false;
                match result{
                    Ok(dest)=>{d.destination=Some(dest);d.passwords=Some([secret_field(UiMessage::PortableBackupPassword.text(locale),window,cx),secret_field(UiMessage::PortableRepeatPassword.text(locale),window,cx)]);d.ticket=Ticket::new(ticket.context);cx.notify();}
                    Err(e)=>this.backup_fail(file_error(e, locale),window,cx),
                }
            });
        }).detach();
        cx.notify();
    }
    fn seal_backup_export(&mut self, ticket: &Ticket, window: &mut Window, cx: &mut Context<Self>) {
        let locale = active(cx).effective;
        if !self.backup_current(ticket, window, true) {
            return;
        }
        let BackupUi::ExportReview(d) = &self.profiles.portable_backup else {
            return;
        };
        let Some(fields) = &d.passwords else {
            return;
        };
        if d.destination.is_none()
            || !password_valid(&fields[0], cx, 12)
            || !password_valid(&fields[1], cx, 12)
            || !fields[0]
                .read(cx)
                .text()
                .chars()
                .eq(fields[1].read(cx).text().chars())
        {
            self.profiles.message = Some(UiMessage::PortablePasswordInvalid.text(locale).into());
            cx.notify();
            return;
        }
        let Ok(password) = BackupPassword::from_string(fields[0].read(cx).text().to_string())
        else {
            return;
        };
        self.profiles.portable_backup.clear_passwords(window, cx);
        let BackupUi::ExportReview(d) = std::mem::take(&mut self.profiles.portable_backup) else {
            return;
        };
        let Some(destination) = d.destination else {
            return;
        };
        let review = d.review;
        let result = self
            .profiles
            .store
            .as_ref()
            .ok_or(PortableError::StaleCatalog)
            .and_then(|s| s.confirm_portable_export(review));
        let document = match result {
            Ok(doc) => doc,
            Err(e) => {
                self.backup_fail(portable_error(e, locale), window, cx);
                return;
            }
        };
        let ticket = Ticket::new(ticket.context);
        self.profiles.portable_backup =
            BackupUi::Working(ticket.clone(), UiMessage::PortableEncrypting.text(locale));
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = executor
                .spawn(async move { SealedPortableMetadata::seal(document, password) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if !this.backup_current(&ticket, window, true)
                    || !matches!(&this.profiles.portable_backup, BackupUi::Working(..))
                {
                    return;
                }
                match result {
                    Ok(sealed) => {
                        this.profiles.portable_backup =
                            BackupUi::SealedReady(Ticket::new(ticket.context), destination, sealed);
                        cx.notify();
                    }
                    Err(_) => {
                        this.backup_fail(UiMessage::PortableEncryptFailed.text(locale), window, cx)
                    }
                }
            });
        })
        .detach();
        cx.notify();
    }
    fn write_backup_export(
        &mut self,
        ticket: &Ticket,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = active(cx).effective;
        if !self.backup_current(ticket, window, true) {
            return;
        }
        let BackupUi::SealedReady(_, destination, sealed) =
            std::mem::take(&mut self.profiles.portable_backup)
        else {
            return;
        };
        let ticket = Ticket::new(ticket.context);
        self.profiles.portable_backup = BackupUi::Writing(ticket.clone());
        let executor = cx.background_executor().clone();
        cx.spawn_in(window,async move|this,cx|{
            let result=executor.spawn(async move{destination.write_sealed(sealed)}).await;
            let _=this.update_in(cx,|this,_,cx|{
                if !matches!(&this.profiles.portable_backup,BackupUi::Writing(current) if current.same(&ticket)){return;}
                this.profiles.portable_backup=BackupUi::Idle;
                this.profiles.message=Some(match result{
                    Ok(receipt)=>PortableText::Written([receipt.path.display().to_string(), receipt.bytes.to_string(), receipt.sha256]).text(locale),
                    Err(e)=>file_error(e, locale).into()
                });cx.notify();
            });
        }).detach();
        cx.notify();
    }
    fn begin_backup_import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let locale = active(cx).effective;
        if !self.profiles.selection_idle() || self.profiles.store.is_none() {
            return;
        }
        let Some(context) = self.profile_test_context(window) else {
            return;
        };
        let ticket = Ticket::new(context);
        self.profiles.pending_delete = None;
        self.profiles.invalidate_organizer_drag();
        self.invalidate_profile_test(window, cx);
        self.profiles.message = None;
        self.invalidate_owner_transition(window);
        self.profiles.portable_backup = BackupUi::ChoosingImport(ticket.clone());
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(UiMessage::PortableChooseBackupFile.text(locale).into()),
        });
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |this, cx| {
            let path = match picker.await {
                Ok(Ok(Some(mut paths))) if paths.len() == 1 => paths.remove(0),
                _ => {
                    let _ = this.update_in(cx, |this, window, cx| {
                        if this.backup_current(&ticket, window, false) {
                            this.backup_fail(
                                UiMessage::PortableNoBackupFile.text(locale),
                                window,
                                cx,
                            );
                        }
                    });
                    return;
                }
            };
            let current = this
                .update_in(cx, |this, window, _| {
                    this.backup_current(&ticket, window, false)
                        && matches!(&this.profiles.portable_backup, BackupUi::ChoosingImport(_))
                })
                .unwrap_or(false);
            if !current {
                return;
            }
            let result = executor
                .spawn(async move { SelectedEncryptedFile::read(&path) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if !this.backup_current(&ticket, window, false)
                    || !matches!(&this.profiles.portable_backup, BackupUi::ChoosingImport(_))
                {
                    return;
                }
                match result {
                    Ok(source) => {
                        let password = secret_field(
                            UiMessage::PortableEnterBackupPassword.text(locale),
                            window,
                            cx,
                        );
                        this.profiles.portable_backup =
                            BackupUi::ImportPassword(Box::new(ImportPassword {
                                ticket: Ticket::new(ticket.context),
                                source,
                                password,
                            }));
                        cx.notify();
                    }
                    Err(e) => this.backup_fail(file_error(e, locale), window, cx),
                }
            });
        })
        .detach();
        cx.notify();
    }
    fn unlock_backup_import(
        &mut self,
        ticket: &Ticket,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = active(cx).effective;
        if !self.backup_current(ticket, window, true) {
            return;
        }
        let BackupUi::ImportPassword(d) = &self.profiles.portable_backup else {
            return;
        };
        if !password_valid(&d.password, cx, 1) {
            return;
        }
        let Ok(password) = BackupPassword::from_string(d.password.read(cx).text().to_string())
        else {
            return;
        };
        self.profiles.portable_backup.clear_passwords(window, cx);
        let BackupUi::ImportPassword(d) = std::mem::take(&mut self.profiles.portable_backup) else {
            return;
        };
        let source = format!(
            "{} · SHA256 {}",
            d.source.path().display(),
            d.source.sha256()
        );
        let envelope = d.source.into_envelope();
        let ticket = Ticket::new(ticket.context);
        self.profiles.portable_backup =
            BackupUi::Working(ticket.clone(), UiMessage::PortableDecrypting.text(locale));
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = executor
                .spawn(async move { envelope.unlock(password) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if !this.backup_current(&ticket, window, true)
                    || !matches!(&this.profiles.portable_backup, BackupUi::Working(..))
                {
                    return;
                }
                let document = match result {
                    Ok(doc) => doc,
                    Err(_) => {
                        this.backup_fail(UiMessage::PortableDecryptFailed.text(locale), window, cx);
                        return;
                    }
                };
                this.review_decrypted_portable(document, source, &ticket, window, cx);
            });
        })
        .detach();
        cx.notify();
    }
    // Shared post-AEAD local target review, no catalog mutation.
    fn review_decrypted_portable(
        &mut self,
        document: PortableDocument,
        source: String,
        ticket: &Ticket,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = active(cx).effective;
        let Some(store) = self.profiles.store.as_ref() else {
            self.backup_fail(
                UiMessage::PortableCatalogUnavailable.text(locale),
                window,
                cx,
            );
            return;
        };
        let theme_available = store.theme().is_none() && document.preferences().theme.is_some();
        let limit_available = store.recent_limit() == session_core::profiles::RECENT_LIMIT
            && document.preferences().recent_limit.is_some();
        match store.review_portable_import(document) {
            Ok(review) => {
                let limit_available = limit_available && review.target_empty();
                self.profiles.portable_backup = BackupUi::ImportReview(Box::new(ImportDetails {
                    ticket: Ticket::new(ticket.context),
                    review,
                    source,
                    page: 0,
                    decisions: BTreeMap::new(),
                    editor: None,
                    placement: None,
                    root: field("", window, cx),
                    theme: false,
                    limit: false,
                    initialize: false,
                    theme_available,
                    limit_available,
                }));
                cx.notify();
            }
            Err(e) => self.backup_fail(portable_error(e, locale), window, cx),
        }
    }
    fn edit_backup_row(
        &mut self,
        ticket: &Ticket,
        row: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.backup_current(ticket, window, true) {
            return;
        }
        let BackupUi::ImportReview(d) = &mut self.profiles.portable_backup else {
            return;
        };
        if d.editor.is_some() {
            return;
        }
        let index = row.saturating_sub(1) as usize;
        let (Some(r), Some(review)) = (
            d.review.document().rows().get(index),
            d.review.rows().get(index),
        ) else {
            return;
        };
        if row != r.row || review.blocked() || index / PAGE != d.page {
            return;
        }
        let previous = d.decisions.remove(&row);
        let label = previous.as_ref().map(|p| p.new_label.as_str()).unwrap_or(
            if review.conflicts.contains(&Conflict::SameName) {
                ""
            } else {
                r.label.as_str()
            },
        );
        d.editor = Some(RowEditor {
            ticket: Rc::new(()),
            row,
            label: field(label, window, cx),
            pin: field("", window, cx),
            identity: None,
            choosing_key: false,
            auth_ack: false,
            duplicate_ack: false,
            favorite: false,
        });
        cx.notify();
    }
    fn choose_backup_key(
        &mut self,
        ticket: &Ticket,
        editor: &Rc<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = active(cx).effective;
        if !self.backup_current(ticket, window, true) {
            return;
        }
        let BackupUi::ImportReview(d) = &mut self.profiles.portable_backup else {
            return;
        };
        let Some(e) = d
            .editor
            .as_mut()
            .filter(|e| Rc::ptr_eq(&e.ticket, editor) && !e.choosing_key)
        else {
            return;
        };
        let row = e.row;
        if !d
            .review
            .rows()
            .get(row.saturating_sub(1) as usize)
            .is_some_and(|r| r.local_key_required)
        {
            return;
        }
        e.choosing_key = true;
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(UiMessage::PortableChooseKeyPath.text(locale).into()),
        });
        let ticket = ticket.clone();
        let editor = editor.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = picker.await;
            let _ =
                this.update_in(cx, |this, window, cx| {
                    if !this.backup_current(&ticket, window, false) {
                        return;
                    }
                    let BackupUi::ImportReview(d) = &mut this.profiles.portable_backup else {
                        return;
                    };
                    let Some(e) = d.editor.as_mut().filter(|e| {
                        Rc::ptr_eq(&e.ticket, &editor) && e.row == row && e.choosing_key
                    }) else {
                        return;
                    };
                    e.choosing_key = false;
                    if let Ok(Ok(Some(mut paths))) = result
                        && paths.len() == 1
                    {
                        e.identity = Some(paths.remove(0));
                    }
                    cx.notify();
                });
        })
        .detach();
        cx.notify();
    }
    fn save_backup_row(
        &mut self,
        ticket: &Ticket,
        editor: &Rc<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = active(cx).effective;
        if !self.backup_current(ticket, window, true) {
            return;
        }
        let BackupUi::ImportReview(d) = &mut self.profiles.portable_backup else {
            return;
        };
        let Some(e) = d
            .editor
            .as_ref()
            .filter(|e| Rc::ptr_eq(&e.ticket, editor) && !e.choosing_key)
        else {
            return;
        };
        let index = e.row.saturating_sub(1) as usize;
        let (Some(r), Some(review)) = (
            d.review.document().rows().get(index),
            d.review.rows().get(index),
        ) else {
            return;
        };
        let label = e.label.read(cx).text().to_string();
        let pin = e.pin.read(cx).text().to_string();
        if !e.auth_ack
            || r.row != e.row
            || review.blocked()
            || label.trim() != label
            || label.is_empty()
            || pin != r.host_key
            || (review.local_key_required && e.identity.is_none())
            || (review.duplicate_target() && !e.duplicate_ack)
            || e.label.read(cx).is_composing()
            || e.pin.read(cx).is_composing()
        {
            self.profiles.message = Some(UiMessage::PortableRowIncomplete.text(locale).into());
            cx.notify();
            return;
        }
        let e = d.editor.take().unwrap();
        d.decisions.insert(
            e.row,
            RowDecision {
                row: e.row,
                new_label: label,
                trusted_pin: pin,
                local_identity: e.identity,
                accept_duplicate_target: e.duplicate_ack,
                preserve_favorite: e.favorite,
            },
        );
        d.ticket = Ticket::new(ticket.context);
        self.profiles.message = None;
        cx.notify();
    }
    fn prepare_backup_import(
        &mut self,
        ticket: &Ticket,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = active(cx).effective;
        if !self.backup_current(ticket, window, true) {
            return;
        }
        let BackupUi::ImportReview(d) = &self.profiles.portable_backup else {
            return;
        };
        if d.editor.is_some()
            || d.placement.is_none()
            || (d.review.target_missing() && !d.initialize)
        {
            return;
        }
        let BackupUi::ImportReview(d) = std::mem::take(&mut self.profiles.portable_backup) else {
            return;
        };
        let placement = match d.placement.unwrap() {
            Placement::Ungrouped => GroupPlacement::Ungrouped,
            Placement::EmptyTree => GroupPlacement::RestoreTreeIntoEmpty,
            Placement::NewRoot => GroupPlacement::NewRoot {
                name: d.root.read(cx).text().to_string(),
                color: "#123456".into(),
            },
        };
        let count = d.decisions.len();
        let theme = d.theme;
        let summary = PortableText::ImportSummary([
            (match &placement {
                GroupPlacement::Ungrouped => UiMessage::PortableUngrouped.text(locale).to_owned(),
                GroupPlacement::NewRoot { name, .. } => {
                    PortableText::IndependentGroup([name.to_string()]).text(locale)
                }
                GroupPlacement::RestoreTreeIntoEmpty => {
                    UiMessage::PortableRestoreEmptyTree.text(locale).to_owned()
                }
            }),
            (if d.theme {
                theme_text(d.review.document().preferences().theme, locale)
            } else {
                UiMessage::PortableKeepLocal.text(locale)
            })
            .to_string(),
            (if d.limit {
                d.review.document().preferences().recent_limit.map_or_else(
                    || UiMessage::PortableNone.text(locale).to_owned(),
                    |v| v.to_string(),
                )
            } else {
                UiMessage::PortableKeepLocal.text(locale).to_owned()
            }),
            (if d.initialize {
                UiMessage::PortableCreateCatalog.text(locale)
            } else {
                UiMessage::PortableExistingV6Cas.text(locale)
            })
            .to_string(),
        ])
        .text(locale);

        let selection = ImportSelection {
            rows: d.decisions.into_values().collect(),
            placement,
            apply_theme: theme,
            apply_recent_limit: d.limit,
            initialize_missing_catalog: d.initialize,
        };
        let review = d.review;
        let ticket = Ticket::new(ticket.context);
        self.profiles.portable_backup = BackupUi::Working(
            ticket.clone(),
            UiMessage::PortablePreparingImport.text(locale),
        );
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = executor
                .spawn(async move { review.prepare(selection) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if !this.backup_current(&ticket, window, true)
                    || !matches!(&this.profiles.portable_backup, BackupUi::Working(..))
                {
                    return;
                }
                match result {
                    Ok(plan) => {
                        this.profiles.portable_backup = BackupUi::ApplyReady(
                            Ticket::new(ticket.context),
                            Box::new(plan),
                            count,
                            theme,
                            summary,
                        );
                        cx.notify();
                    }
                    Err(e) => this.backup_fail(portable_error(e, locale), window, cx),
                }
            });
        })
        .detach();
        cx.notify();
    }
    fn apply_backup_import(
        &mut self,
        ticket: &Ticket,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = active(cx).effective;
        if !self.backup_current(ticket, window, true) {
            return;
        }
        let BackupUi::ApplyReady(_, plan, _, theme, _) =
            std::mem::take(&mut self.profiles.portable_backup)
        else {
            return;
        };
        let result = self
            .profiles
            .store
            .as_mut()
            .ok_or(PortableError::StaleCatalog)
            .and_then(|s| s.apply_portable_import(*plan));
        self.profiles.message = Some(match result {
            Ok(receipt) => PortableText::Imported([
                receipt.profiles.len().to_string(),
                receipt.groups.len().to_string(),
                (if theme {
                    UiMessage::PortableApplyThemeRestart.text(locale)
                } else {
                    ""
                })
                .to_string(),
            ])
            .text(locale),
            Err(e) => portable_error(e, locale).into(),
        });
        self.profiles.invalidate_organizer_drag();
        cx.notify();
    }
    fn backup_page(
        &mut self,
        ticket: &Ticket,
        expected: usize,
        next: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.backup_current(ticket, window, true) {
            return;
        }
        let valid = match &mut self.profiles.portable_backup {
            BackupUi::ExportSelect(d)
                if d.page == expected && next < pages(d.profiles.len() + d.groups.len()) =>
            {
                d.page = next;
                d.ticket = Ticket::new(ticket.context);
                true
            }
            BackupUi::ExportReview(d)
                if !d.choosing
                    && d.destination.is_none()
                    && d.page == expected
                    && next
                        < pages(
                            d.review.document().rows().len() + d.review.document().groups().len(),
                        ) =>
            {
                d.page = next;
                d.ticket = Ticket::new(ticket.context);
                true
            }
            BackupUi::ImportReview(d)
                if d.editor.is_none()
                    && d.page == expected
                    && next
                        < pages(
                            d.review.document().rows().len() + d.review.document().groups().len(),
                        ) =>
            {
                d.page = next;
                d.ticket = Ticket::new(ticket.context);
                true
            }
            _ => false,
        };
        if valid {
            cx.notify();
        }
    }
    pub(super) fn portable_backup_buttons(&self, cx: &Context<Self>) -> Div {
        let locale = active(cx).effective;
        let disabled = self.profiles.store.is_none() || !self.profiles.selection_idle();
        let upgrade_available = self
            .profiles
            .store
            .as_ref()
            .is_some_and(|store| store.portable_upgrade_available());
        div()
            .flex()
            .flex_wrap()
            .gap_1()
            .when(upgrade_available, |toolbar| {
                toolbar.child(
                    Button::new("portable-metadata-upgrade")
                        .small()
                        .ghost()
                        .label(UiMessage::PortableUpgradeAction.text(locale))
                        .disabled(disabled)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.begin_metadata_upgrade(window, cx)
                        })),
                )
            })
            .child(
                Button::new("mcp-snapshot-export")
                    .small()
                    .ghost()
                    .label(UiMessage::PortableMcpOffline.text(locale))
                    .disabled(disabled)
                    .on_click(
                        cx.listener(|this, _, window, cx| this.begin_mcp_snapshot(window, cx)),
                    ),
            )
            .child(
                Button::new("mcp-live-manual")
                    .small()
                    .ghost()
                    .label(UiMessage::McpLiveEntry.text(locale))
                    .disabled(disabled)
                    .on_click(cx.listener(|this, _, window, cx| this.begin_mcp_live(window, cx))),
            )
            .child(
                Button::new("portable-backup-export")
                    .small()
                    .ghost()
                    .label(UiMessage::PortableEncryptedBackup.text(locale))
                    .disabled(disabled)
                    .on_click(
                        cx.listener(|this, _, window, cx| this.begin_backup_export(window, cx)),
                    ),
            )
            .child(
                Button::new("portable-backup-import")
                    .small()
                    .ghost()
                    .label(UiMessage::PortableRestoreEncrypted.text(locale))
                    .disabled(disabled)
                    .on_click(
                        cx.listener(|this, _, window, cx| this.begin_backup_import(window, cx)),
                    ),
            )
            .child(
                Button::new("portable-backup-webdav-import")
                    .small()
                    .ghost()
                    .label(UiMessage::PortableWebDavRestore.text(locale))
                    .disabled(disabled)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.begin_remote_backup_import(window, cx)
                    })),
            )
    }
    fn backup_navigation(ticket: &Ticket, page: usize, total: usize, cx: &Context<Self>) -> Div {
        let locale = active(cx).effective;
        let prev = ticket.clone();
        let next = ticket.clone();
        let max = pages(total);
        div()
            .flex()
            .gap_1()
            .items_center()
            .child(
                Button::new("backup-prev")
                    .small()
                    .ghost()
                    .label(UiMessage::PortablePreviousPage.text(locale))
                    .disabled(page == 0)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.backup_page(&prev, page, page.saturating_sub(1), window, cx)
                    })),
            )
            .child(div().text_xs().child(format!("{} / {max}", page + 1)))
            .child(
                Button::new("backup-next")
                    .small()
                    .ghost()
                    .label(UiMessage::PortableNextPage.text(locale))
                    .disabled(page + 1 >= max)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.backup_page(&next, page, page + 1, window, cx)
                    })),
            )
    }
    pub(super) fn render_portable_backup(&self, cx: &Context<Self>) -> Option<Div> {
        let locale = active(cx).effective;
        let ui = &self.profiles.portable_backup;
        let ticket = ui.ticket()?.clone();
        if let BackupUi::Mcp(d) = ui {
            return Some(self.render_mcp_snapshot(d, cx));
        }
        if let BackupUi::McpLive(d) = ui {
            return Some(self.render_mcp_live(d, cx));
        }
        let cancel = ticket.clone();
        let base = div()
            .flex()
            .flex_col()
            .gap_2()
            .p_1()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .text_sm()
                            .child(UiMessage::PortableTitle.text(locale)),
                    )
                    .child(
                        Button::new("backup-cancel")
                            .small()
                            .ghost()
                            .label(match ui {
                                BackupUi::Remote(d) => d.cancel_label(locale),
                                _ => UiMessage::PortableCancel.text(locale),
                            })
                            .disabled(
                                matches!(ui, BackupUi::Writing(_))
                                    || matches!(ui,BackupUi::Remote(d) if !d.can_cancel()),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.cancel_backup(&cancel, window, cx)
                            })),
                    ),
            )
            .child(div().text_xs().child(UiMessage::PortableIntro.text(locale)))
            .children(
                self.profiles
                    .message
                    .iter()
                    .map(|m| div().text_xs().child(m.clone())),
            );
        Some(match ui {
            BackupUi::Idle | BackupUi::Mcp(_) | BackupUi::McpLive(_) => return None,
            BackupUi::Remote(d) => self.render_remote_backup(base, d, cx),
            BackupUi::MetadataUpgrade(t, review) => {
                let t = t.clone();
                base.child(
                    PortableText::MetadataUpgradeReview([review.profile_count().to_string()])
                        .text(locale),
                )
                .child(UiMessage::PortableUpgradeSnapshotWarning.text(locale))
                .child(UiMessage::PortableUpgradeNoSideEffects.text(locale))
                .child(UiMessage::PortableUpgradeReselect.text(locale))
                .child(
                    Button::new("portable-metadata-upgrade-confirm")
                        .small()
                        .label(UiMessage::PortableUpgradeConfirm.text(locale))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.confirm_metadata_upgrade(&t, window, cx)
                        })),
                )
            }
            BackupUi::ChoosingImport(_) => base.child(UiMessage::PortableChoosingFile.text(locale)),
            BackupUi::Working(_, text) => base.child(*text),
            BackupUi::Writing(_) => base.child(UiMessage::PortableWritingFile.text(locale)),
            BackupUi::SealedReady(t, dest, sealed) => {
                let t = t.clone();
                base.child(
                    div().text_xs().child(
                        PortableText::SealedTarget([
                            sealed.as_bytes().len().to_string(),
                            dest.path().display().to_string(),
                        ])
                        .text(locale),
                    ),
                )
                .child(
                    div()
                        .text_xs()
                        .child(UiMessage::PortableWriteReview.text(locale)),
                )
                .child(
                    Button::new("backup-write")
                        .small()
                        .label(UiMessage::PortableConfirmWrite.text(locale))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.write_backup_export(&t, window, cx)
                        })),
                )
            }
            BackupUi::ApplyReady(t, _, count, theme, summary) => {
                let t = t.clone();
                base.child(
                    PortableText::ImportPrepared([
                        count.to_string(),
                        (if *theme {
                            UiMessage::PortableIncludesAppearance.text(locale)
                        } else {
                            ""
                        })
                        .to_string(),
                    ])
                    .text(locale),
                )
                .child(summary.clone())
                .child(UiMessage::PortableImportGuard.text(locale))
                .child(
                    Button::new("backup-apply")
                        .small()
                        .label(UiMessage::PortableConfirmApply.text(locale))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.apply_backup_import(&t, window, cx)
                        })),
                )
            }
            BackupUi::ExportSelect(d) => self.render_backup_export_choices(base, d, cx),
            BackupUi::ExportReview(d) => self.render_backup_export_review(base, d, cx),
            BackupUi::ImportPassword(d) => {
                let t = d.ticket.clone();
                base.child(
                    div().text_xs().child(
                        PortableText::ReadFile([
                            d.source.path().display().to_string(),
                            d.source.bytes().to_string(),
                            d.source.sha256().to_string(),
                        ])
                        .text(locale),
                    ),
                )
                .child(UiMessage::PortableDecryptReview.text(locale))
                .child(Input::new(&d.password).small())
                .child(
                    Button::new("backup-unlock")
                        .small()
                        .label(UiMessage::PortableAuthDecrypt.text(locale))
                        .disabled(!password_valid(&d.password, cx, 1))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.unlock_backup_import(&t, window, cx)
                        })),
                )
            }
            BackupUi::ImportReview(d) => self.render_backup_import_review(base, d, cx),
        })
    }
    fn render_backup_export_choices(
        &self,
        base: Div,
        d: &ExportChoices,
        cx: &Context<Self>,
    ) -> Div {
        let locale = active(cx).effective;
        let select_all = d.ticket.clone();
        let choose_review = d.ticket.clone();
        let dirs = d.ticket.clone();
        let theme = d.ticket.clone();
        let limit = d.ticket.clone();
        let total = d.profiles.len() + d.groups.len();
        base.child(
            div().text_xs().child(
                PortableText::SelectedCounts([
                    d.selected_profiles.len().to_string(),
                    d.selected_groups.len().to_string(),
                ])
                .text(locale),
            ),
        )
        .child(
            Button::new("backup-select-all")
                .small()
                .ghost()
                .label(UiMessage::PortableSelectAll.text(locale))
                .on_click(cx.listener(move |this, _, window, cx| {
                    if !this.backup_current(&select_all, window, true) {
                        return;
                    }
                    if let BackupUi::ExportSelect(s) = &mut this.profiles.portable_backup {
                        s.selected_profiles = s.profiles.iter().map(|r| r.0.clone()).collect();
                        s.selected_groups = s.groups.iter().map(|g| g.0.clone()).collect();
                        s.ticket = Ticket::new(select_all.context);
                        cx.notify();
                    }
                })),
        )
        .child(Self::backup_navigation(&d.ticket, d.page, total, cx))
        .children((d.page * PAGE..(d.page * PAGE + PAGE).min(total)).map(|i| {
            let t = d.ticket.clone();
            if let Some((id, name)) = d.profiles.get(i) {
                let id = id.clone();
                let selected = d.selected_profiles.contains(&id);
                Button::new(("backup-source-profile", i))
                    .small()
                    .ghost()
                    .label(
                        PortableText::ConnectionChoice([
                            (if selected { "✓" } else { "□" }).to_string(),
                            name.to_string(),
                        ])
                        .text(locale),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if !this.backup_current(&t, window, true) {
                            return;
                        }
                        if let BackupUi::ExportSelect(s) = &mut this.profiles.portable_backup {
                            if selected {
                                s.selected_profiles.remove(&id);
                            } else {
                                s.selected_profiles.insert(id.clone());
                            }
                            s.ticket = Ticket::new(t.context);
                            cx.notify();
                        }
                    }))
                    .into_any_element()
            } else {
                let (id, name) = &d.groups[i - d.profiles.len()];
                let id = id.clone();
                let selected = d.selected_groups.contains(&id);
                Button::new(("backup-source-group", i))
                    .small()
                    .ghost()
                    .label(
                        PortableText::GroupChoice([
                            (if selected { "✓" } else { "□" }).to_string(),
                            name.to_string(),
                        ])
                        .text(locale),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if !this.backup_current(&t, window, true) {
                            return;
                        }
                        if let BackupUi::ExportSelect(s) = &mut this.profiles.portable_backup {
                            if selected {
                                s.selected_groups.remove(&id);
                            } else {
                                s.selected_groups.insert(id.clone());
                            }
                            s.ticket = Ticket::new(t.context);
                            cx.notify();
                        }
                    }))
                    .into_any_element()
            }
        }))
        .child(
            Button::new("backup-source-dirs")
                .small()
                .ghost()
                .label(if d.dirs {
                    UiMessage::PortableIncludeDirOn.text(locale)
                } else {
                    UiMessage::PortableIncludeDirOff.text(locale)
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    if !this.backup_current(&dirs, window, true) {
                        return;
                    }
                    if let BackupUi::ExportSelect(s) = &mut this.profiles.portable_backup {
                        s.dirs = !s.dirs;
                        s.ticket = Ticket::new(dirs.context);
                        cx.notify();
                    }
                })),
        )
        .child(
            Button::new("backup-source-theme")
                .small()
                .ghost()
                .label(if d.theme {
                    UiMessage::PortableIncludeThemeOn.text(locale)
                } else {
                    UiMessage::PortableIncludeThemeOff.text(locale)
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    if !this.backup_current(&theme, window, true) {
                        return;
                    }
                    if let BackupUi::ExportSelect(s) = &mut this.profiles.portable_backup {
                        s.theme = !s.theme;
                        s.ticket = Ticket::new(theme.context);
                        cx.notify();
                    }
                })),
        )
        .child(
            Button::new("backup-source-limit")
                .small()
                .ghost()
                .label(if d.limit {
                    UiMessage::PortableIncludeRecentOn.text(locale)
                } else {
                    UiMessage::PortableIncludeRecentOff.text(locale)
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    if !this.backup_current(&limit, window, true) {
                        return;
                    }
                    if let BackupUi::ExportSelect(s) = &mut this.profiles.portable_backup {
                        s.limit = !s.limit;
                        s.ticket = Ticket::new(limit.context);
                        cx.notify();
                    }
                })),
        )
        .child(
            Button::new("backup-review-export")
                .small()
                .label(UiMessage::PortableReviewSelection.text(locale))
                .disabled(
                    d.selected_groups.is_empty()
                        && d.selected_profiles.is_empty()
                        && !d.theme
                        && !d.limit,
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.review_backup_export(&choose_review, window, cx)
                })),
        )
    }
    fn render_backup_export_review(&self, base: Div, d: &ExportDetails, cx: &Context<Self>) -> Div {
        let locale = active(cx).effective;
        let doc = d.review.document();
        let total = doc.rows().len() + doc.groups().len();
        let choose = d.ticket.clone();
        let remote = d.ticket.clone();
        let seal = d.ticket.clone();
        let base = base
            .child(div().text_xs().child(metadata_version(doc, locale)))
            .child(
                div().text_xs().child(
                    PortableText::SourceReview([
                        doc.source_revision().to_string(),
                        doc.rows().len().to_string(),
                        doc.groups().len().to_string(),
                        theme_text(doc.preferences().theme, locale).to_string(),
                        doc.preferences()
                            .recent_limit
                            .map_or_else(
                                || UiMessage::PortableNone.text(locale).to_owned(),
                                |v| v.to_string(),
                            )
                            .to_string(),
                    ])
                    .text(locale),
                ),
            )
            .child(
                div()
                    .text_xs()
                    .child(UiMessage::PortableEncryptionReview.text(locale)),
            );
        if d.destination.is_none() {
            base.child(Self::backup_navigation(&d.ticket, d.page, total, cx))
                .children((d.page * PAGE..(d.page * PAGE + PAGE).min(total)).map(|i| {
                    if let Some(row) = doc.rows().get(i) {
                        let group = row
                            .group
                            .map_or(UiMessage::PortableNone.text(locale).to_owned(), |g| {
                                g.to_string()
                            });
                        div()
                            .text_xs()
                            .child(
                                PortableText::ExportRow([
                                    row.label.to_string(),
                                    row.user.to_string(),
                                    row.address.to_string(),
                                    auth_text(row.auth, locale).to_string(),
                                    route_text(row.route, locale).to_string(),
                                    group.to_string(),
                                ])
                                .text(locale),
                            )
                            .child(row.host_key.clone())
                            .child(advanced_summary(row, locale))
                            .children(row.remote_initial_dir.iter().map(|p| {
                                div().child(PortableText::RemoteDir([p.to_string()]).text(locale))
                            }))
                    } else {
                        let g = &doc.groups()[i - doc.rows().len()];
                        div().text_xs().child(
                            PortableText::ExportGroup([
                                g.group.to_string(),
                                g.name.to_string(),
                                format!("{:?}", g.parent),
                            ])
                            .text(locale),
                        )
                    }
                }))
                .child(
                    Button::new("backup-choose-destination")
                        .small()
                        .label(if d.choosing {
                            UiMessage::PortableAwaitPicker.text(locale)
                        } else {
                            UiMessage::PortableReviewChooseSave.text(locale)
                        })
                        .disabled(d.choosing)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.choose_backup_destination(&choose, window, cx)
                        })),
                )
                .child(
                    Button::new("backup-choose-webdav")
                        .small()
                        .label(UiMessage::PortableReviewWebDav.text(locale))
                        .disabled(
                            d.choosing || !webdav_ui::native_remote_publish_dispatch_allowed(),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.begin_remote_backup_export(&remote, window, cx)
                        })),
                )
                .when(
                    !webdav_ui::native_remote_publish_dispatch_allowed(),
                    |panel| {
                        panel.child(
                            div()
                                .text_xs()
                                .child(UiMessage::DavNativeWriteDisabled.text(locale)),
                        )
                    },
                )
        } else if let (Some(dest), Some(fields)) = (&d.destination, &d.passwords) {
            base.child(div().text_xs().child(
                PortableText::ExplicitTarget([dest.path().display().to_string()]).text(locale),
            ))
            .child(
                div()
                    .text_xs()
                    .child(UiMessage::PortableStrongPassword.text(locale)),
            )
            .child(Input::new(&fields[0]).small())
            .child(Input::new(&fields[1]).small())
            .child(
                Button::new("backup-seal")
                    .small()
                    .label(UiMessage::PortableConfirmEncrypt.text(locale))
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
                        this.seal_backup_export(&seal, window, cx)
                    })),
            )
        } else {
            base.child(UiMessage::PortableDestinationChanged.text(locale))
        }
    }
    fn render_backup_import_review(&self, base: Div, d: &ImportDetails, cx: &Context<Self>) -> Div {
        let locale = active(cx).effective;
        let doc = d.review.document();
        let total = doc.rows().len() + doc.groups().len();
        let base = base
            .child(div().text_xs().child(d.source.clone()))
            .child(div().text_xs().child(metadata_version(doc, locale)))
            .child(
                div().text_xs().child(
                    PortableText::SourceSettings([
                        theme_text(doc.preferences().theme, locale).to_string(),
                        doc.preferences()
                            .recent_limit
                            .map_or_else(
                                || UiMessage::PortableNone.text(locale).to_owned(),
                                |v| v.to_string(),
                            )
                            .to_string(),
                    ])
                    .text(locale),
                ),
            )
            .child(
                div().text_xs().child(
                    PortableText::ImportRevision([
                        doc.source_revision().to_string(),
                        format!("{:?}", d.review.target_revision()),
                        doc.rows().len().to_string(),
                        doc.groups().len().to_string(),
                        d.decisions.len().to_string(),
                    ])
                    .text(locale),
                ),
            )
            .child(
                div()
                    .text_xs()
                    .child(UiMessage::PortableImportReview.text(locale)),
            );
        if let Some(editor) = &d.editor {
            return self.render_backup_row_editor(base, d, editor, cx);
        }
        let prep = d.ticket.clone();
        let mut panel = base
            .child(Self::backup_navigation(&d.ticket, d.page, total, cx))
            .children((d.page * PAGE..(d.page * PAGE + PAGE).min(total)).map(|i| {
                if let (Some(row), Some(review)) = (doc.rows().get(i), d.review.rows().get(i)) {
                    let t = d.ticket.clone();
                    let remove = d.ticket.clone();
                    let ordinal = row.row;
                    let chosen = d.decisions.contains_key(&ordinal);
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .text_xs()
                        .child(
                            PortableText::ImportRow([
                                row.label.to_string(),
                                row.user.to_string(),
                                row.address.to_string(),
                                auth_text(row.auth, locale).to_string(),
                                route_text(row.route, locale).to_string(),
                                format!("{:?}", row.group),
                            ])
                            .text(locale),
                        )
                        .child(row.host_key.clone())
                        .child(advanced_summary(row, locale))
                        .child(format!(
                            "{} {}",
                            if chosen {
                                UiMessage::PortableSelected.text(locale)
                            } else {
                                UiMessage::PortableUnselected.text(locale)
                            },
                            review
                                .conflicts
                                .iter()
                                .copied()
                                .map(|conflict| conflict_text(conflict, locale))
                                .collect::<Vec<_>>()
                                .join("；")
                        ))
                        .children(row.remote_initial_dir.iter().map(|p| {
                            div().child(PortableText::RemoteDir([p.to_string()]).text(locale))
                        }))
                        .child(
                            Button::new(("backup-row-edit", i))
                                .small()
                                .ghost()
                                .label(if review.blocked() {
                                    UiMessage::PortableNotImportable.text(locale)
                                } else {
                                    UiMessage::PortableReviewRow.text(locale)
                                })
                                .disabled(review.blocked())
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.edit_backup_row(&t, ordinal, window, cx)
                                })),
                        )
                        .when(chosen, |p| {
                            p.child(
                                Button::new(("backup-row-remove", i))
                                    .small()
                                    .ghost()
                                    .label(UiMessage::PortableCancelSelection.text(locale))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if !this.backup_current(&remove, window, true) {
                                            return;
                                        }
                                        if let BackupUi::ImportReview(d) =
                                            &mut this.profiles.portable_backup
                                        {
                                            d.decisions.remove(&ordinal);
                                            d.ticket = Ticket::new(remove.context);
                                            cx.notify();
                                        }
                                    })),
                            )
                        })
                } else {
                    let group = &doc.groups()[i - doc.rows().len()];
                    div().text_xs().child(
                        PortableText::ImportGroup([
                            group.group.to_string(),
                            group.name.to_string(),
                            format!("{:?}", group.parent),
                        ])
                        .text(locale),
                    )
                }
            }));
        for (placement, label, disabled) in [
            (
                Placement::Ungrouped,
                UiMessage::PortableNoGroup.text(locale),
                false,
            ),
            (
                Placement::NewRoot,
                UiMessage::PortableNewRoot.text(locale),
                false,
            ),
            (
                Placement::EmptyTree,
                UiMessage::PortableRestoreEmpty.text(locale),
                !d.review.target_empty(),
            ),
        ] {
            let t = d.ticket.clone();
            let id = match placement {
                Placement::Ungrouped => "backup-place-none",
                Placement::NewRoot => "backup-place-new",
                Placement::EmptyTree => "backup-place-empty",
            };
            panel = panel.child(
                Button::new(id)
                    .small()
                    .ghost()
                    .label(format!(
                        "{} {label}",
                        if d.placement == Some(placement) {
                            "✓"
                        } else {
                            "□"
                        }
                    ))
                    .disabled(disabled)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if !this.backup_current(&t, window, true) {
                            return;
                        }
                        if let BackupUi::ImportReview(d) = &mut this.profiles.portable_backup {
                            d.placement = Some(placement);
                            d.ticket = Ticket::new(t.context);
                            cx.notify();
                        }
                    })),
            );
        }
        if d.placement == Some(Placement::NewRoot) {
            panel = panel.child(Input::new(&d.root).small()).child(
                div()
                    .text_xs()
                    .child(UiMessage::PortableRootPlaceholder.text(locale)),
            );
        }
        let theme = d.ticket.clone();
        let limit = d.ticket.clone();
        let initialize = d.ticket.clone();
        panel
            .child(
                Button::new("backup-import-theme")
                    .small()
                    .ghost()
                    .label(if d.theme {
                        UiMessage::PortableApplyThemeOn.text(locale)
                    } else {
                        UiMessage::PortableApplyThemeOff.text(locale)
                    })
                    .disabled(!d.theme_available)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if !this.backup_current(&theme, window, true) {
                            return;
                        }
                        if let BackupUi::ImportReview(d) = &mut this.profiles.portable_backup
                            && d.theme_available
                        {
                            d.theme = !d.theme;
                            d.ticket = Ticket::new(theme.context);
                            cx.notify();
                        }
                    })),
            )
            .child(
                Button::new("backup-import-limit")
                    .small()
                    .ghost()
                    .label(if d.limit {
                        UiMessage::PortableApplyRecentOn.text(locale)
                    } else {
                        UiMessage::PortableApplyRecentOff.text(locale)
                    })
                    .disabled(!d.limit_available)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if !this.backup_current(&limit, window, true) {
                            return;
                        }
                        if let BackupUi::ImportReview(d) = &mut this.profiles.portable_backup
                            && d.limit_available
                        {
                            d.limit = !d.limit;
                            d.ticket = Ticket::new(limit.context);
                            cx.notify();
                        }
                    })),
            )
            .when(d.review.target_missing(), |p| {
                p.child(
                    Button::new("backup-initialize")
                        .small()
                        .ghost()
                        .label(if d.initialize {
                            UiMessage::PortableCreateV5On.text(locale)
                        } else {
                            UiMessage::PortableCreateV5Off.text(locale)
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if !this.backup_current(&initialize, window, true) {
                                return;
                            }
                            if let BackupUi::ImportReview(d) = &mut this.profiles.portable_backup {
                                d.initialize = !d.initialize;
                                d.ticket = Ticket::new(initialize.context);
                                cx.notify();
                            }
                        })),
                )
            })
            .child(
                Button::new("backup-prepare-import")
                    .small()
                    .label(UiMessage::PortablePrepareCommit.text(locale))
                    .disabled(
                        d.placement.is_none()
                            || (d.review.target_missing() && !d.initialize)
                            || (d.placement == Some(Placement::NewRoot)
                                && (!d.root.read(cx).text().chars().any(|c| !c.is_whitespace())
                                    || d.root.read(cx).is_composing())),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.prepare_backup_import(&prep, window, cx)
                    })),
            )
    }
    fn render_backup_row_editor(
        &self,
        base: Div,
        d: &ImportDetails,
        e: &RowEditor,
        cx: &Context<Self>,
    ) -> Div {
        let locale = active(cx).effective;
        let Some(row) = d
            .review
            .document()
            .rows()
            .get(e.row.saturating_sub(1) as usize)
        else {
            return base;
        };
        let info = &d.review.rows()[(e.row - 1) as usize];
        let t = d.ticket.clone();
        let editor = e.ticket.clone();
        let key_t = d.ticket.clone();
        let key_e = e.ticket.clone();
        let auth_t = d.ticket.clone();
        let auth_e = e.ticket.clone();
        let dup_t = d.ticket.clone();
        let dup_e = e.ticket.clone();
        let fav_t = d.ticket.clone();
        let fav_e = e.ticket.clone();
        let cancel_t = d.ticket.clone();
        let cancel_e = e.ticket.clone();
        base.child(
            div().text_xs().child(
                PortableText::NewRow([
                    row.user.to_string(),
                    row.address.to_string(),
                    auth_text(row.auth, locale).to_string(),
                    row.host_key.to_string(),
                ])
                .text(locale),
            ),
        )
        .child(div().text_xs().child(advanced_summary(row, locale)))
        .when(row.advanced.is_some(), |panel| {
            panel.child(
                div()
                    .text_xs()
                    .child(UiMessage::PortableAdvancedPreserved.text(locale)),
            )
        })
        .child(
            div()
                .text_xs()
                .child(UiMessage::PortableNewName.text(locale)),
        )
        .child(Input::new(&e.label).small())
        .child(
            div()
                .text_xs()
                .child(UiMessage::PortableIndependentPin.text(locale)),
        )
        .child(Input::new(&e.pin).small())
        .child(
            Button::new("backup-row-auth")
                .small()
                .ghost()
                .label(if e.auth_ack {
                    UiMessage::PortableAuthAckOn.text(locale)
                } else {
                    UiMessage::PortableAuthAckOff.text(locale)
                })
                .disabled(e.choosing_key)
                .on_click(cx.listener(move |this, _, window, cx| {
                    if !this.backup_current(&auth_t, window, true) {
                        return;
                    }
                    if let BackupUi::ImportReview(d) = &mut this.profiles.portable_backup
                        && let Some(e) =
                            d.editor.as_mut().filter(|e| Rc::ptr_eq(&e.ticket, &auth_e))
                    {
                        e.auth_ack = !e.auth_ack;
                        cx.notify();
                    }
                })),
        )
        .when(info.local_key_required, |p| {
            p.child(
                Button::new("backup-row-key")
                    .small()
                    .label(UiMessage::PortableSelectLocalKey.text(locale))
                    .disabled(e.choosing_key)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.choose_backup_key(&key_t, &key_e, window, cx)
                    })),
            )
            .children(e.identity.iter().map(|p| {
                div()
                    .text_xs()
                    .child(PortableText::SelectedKeyPath([p.display().to_string()]).text(locale))
            }))
        })
        .when(info.duplicate_target(), |p| {
            p.child(
                Button::new("backup-row-duplicate")
                    .small()
                    .ghost()
                    .label(if e.duplicate_ack {
                        UiMessage::PortableDuplicateAckOn.text(locale)
                    } else {
                        UiMessage::PortableDuplicateAckOff.text(locale)
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if !this.backup_current(&dup_t, window, true) {
                            return;
                        }
                        if let BackupUi::ImportReview(d) = &mut this.profiles.portable_backup
                            && let Some(e) =
                                d.editor.as_mut().filter(|e| Rc::ptr_eq(&e.ticket, &dup_e))
                        {
                            e.duplicate_ack = !e.duplicate_ack;
                            cx.notify();
                        }
                    })),
            )
        })
        .when(row.favorite, |p| {
            p.child(
                Button::new("backup-row-favorite")
                    .small()
                    .ghost()
                    .label(if e.favorite {
                        UiMessage::PortableFavoriteOn.text(locale)
                    } else {
                        UiMessage::PortableFavoriteOff.text(locale)
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if !this.backup_current(&fav_t, window, true) {
                            return;
                        }
                        if let BackupUi::ImportReview(d) = &mut this.profiles.portable_backup
                            && let Some(e) =
                                d.editor.as_mut().filter(|e| Rc::ptr_eq(&e.ticket, &fav_e))
                        {
                            e.favorite = !e.favorite;
                            cx.notify();
                        }
                    })),
            )
        })
        .child(
            Button::new("backup-row-confirm")
                .small()
                .label(UiMessage::PortableAddReviewed.text(locale))
                .disabled(
                    e.choosing_key
                        || !e.auth_ack
                        || (info.local_key_required && e.identity.is_none())
                        || (info.duplicate_target() && !e.duplicate_ack),
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.save_backup_row(&t, &editor, window, cx)
                })),
        )
        .child(
            Button::new("backup-row-cancel")
                .small()
                .ghost()
                .label(UiMessage::PortableDiscardRow.text(locale))
                .disabled(e.choosing_key)
                .on_click(cx.listener(move |this, _, window, cx| {
                    if !this.backup_current(&cancel_t, window, true) {
                        return;
                    }
                    if let BackupUi::ImportReview(d) = &mut this.profiles.portable_backup
                        && d.editor
                            .as_ref()
                            .is_some_and(|e| Rc::ptr_eq(&e.ticket, &cancel_e))
                    {
                        d.editor = None;
                        d.ticket = Ticket::new(cancel_t.context);
                        cx.notify();
                    }
                })),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::test_profile_import_context;
    #[::core::prelude::v1::test]
    fn portable_upgrade_ui_cancel_and_reopen_requires_fresh_ticket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut store = session_core::profiles::ProfileStore::at(path.clone()).unwrap();
        store.save_group(None, None, "Metadata", "#123456").unwrap();
        let before = std::fs::read(&path).unwrap();
        let context = test_profile_import_context(7, 1);
        let first = Ticket::new(context);
        let mut state = BackupUi::MetadataUpgrade(
            first.clone(),
            Box::new(store.review_portable_upgrade().unwrap()),
        );
        // The existing cancel/close path resets to Idle and drops the review.
        drop(std::mem::take(&mut state));
        assert!(state.idle());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let fresh = Ticket::new(context);
        state = BackupUi::MetadataUpgrade(
            fresh.clone(),
            Box::new(store.review_portable_upgrade().unwrap()),
        );
        assert!(state.take_metadata_upgrade(&first).is_none());
        let review = state.take_metadata_upgrade(&fresh).unwrap();
        assert!(state.idle());
        assert!(state.take_metadata_upgrade(&fresh).is_none());
        store.enable_reviewed_portable_metadata(*review).unwrap();
        assert_eq!(store.vault_catalog_revision(), Some(1));
    }

    #[::core::prelude::v1::test]
    fn portable_advanced_preview_contains_all_exact_values_in_both_locales() {
        use session_core::{ssh_advanced::AdvancedOptions, terminal_encoding::TerminalEncoding};
        let options = AdvancedOptions::new(12345, 45678, 56789, TerminalEncoding::Gb18030).unwrap();
        for locale in [Locale::English, Locale::SimplifiedChinese] {
            let text = advanced_policy_summary(Some(options), locale);
            for value in ["12345 ms", "45678 ms", "56789 ms", "gb18030"] {
                assert!(text.contains(value));
            }
            assert_eq!(
                advanced_policy_summary(None, locale),
                UiMessage::PortableLegacyPolicy.text(locale)
            );
            assert_ne!(
                conflict_text(Conflict::AdvancedPolicyConflict, locale),
                conflict_text(Conflict::SameTarget, locale)
            );
        }
    }

    #[::core::prelude::v1::test]
    fn backup_receipts_keep_unknown_and_review_failure_distinct_in_both_languages() {
        for locale in [Locale::English, Locale::SimplifiedChinese] {
            let unknown = file_error(BackupFileError::WriteUnknown, locale);
            let occupied = file_error(BackupFileError::Occupied, locale);
            let stale = portable_error(PortableError::StaleCatalog, locale);
            assert_ne!(unknown, occupied);
            assert_ne!(unknown, stale);
            let marker = "local:[file] 雪.nxpbackup";
            let receipt =
                PortableText::Written([marker.into(), "7".into(), "digest-marker".into()])
                    .text(locale);
            assert!(
                receipt.contains(marker)
                    && receipt.contains("7")
                    && receipt.contains("digest-marker")
            );
        }
        assert!(
            file_error(BackupFileError::WriteUnknown, Locale::English)
                .contains("not fully confirmed")
        );
        assert!(
            portable_error(PortableError::StaleCatalog, Locale::English).contains("review again")
        );
    }
    #[::core::prelude::v1::test]
    fn portable_backup_ui_ticket_is_exact_context_and_single_operation() {
        let context = test_profile_import_context(7, 1);
        let first = Ticket::new(context);
        let cloned = first.clone();
        let reopened = Ticket::new(context);
        assert!(first.same(&cloned));
        assert!(!first.same(&reopened));
        let moved = Ticket {
            nonce: first.nonce.clone(),
            context: test_profile_import_context(7, 2),
        };
        assert!(!first.same(&moved));
        let state = BackupUi::ChoosingImport(first);
        assert!(state.owns(&cloned));
        assert!(!state.owns(&reopened));
        assert!(!state.owns(&moved));
        assert!(!BackupUi::Idle.owns(&cloned));
    }
}
