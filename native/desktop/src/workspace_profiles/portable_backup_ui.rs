//! Explicit local encrypted metadata export/import UI. All file/KDF work
//! is isolated from the Workspace. Only one reviewed catalog CAS writes profiles.
use super::*;
use crate::workspace::ProfileTestContext;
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
fn file_error(error: BackupFileError) -> &'static str {
    match error {
        BackupFileError::InvalidPath => "请选择绝对普通 .nxpbackup 文件路径。",
        BackupFileError::UnsafeFile => "拒绝链接、重解析点或特殊文件。",
        BackupFileError::Unavailable => "不能安全访问选择的位置。",
        BackupFileError::Changed => "所选文件或目录已变化，请重新选择。",
        BackupFileError::Limit => "加密文件超过 4 MiB 限制。",
        BackupFileError::InvalidEnvelope => "文件不符合原生加密备份格式。",
        BackupFileError::Occupied => "目标已经存在；不会覆盖。",
        BackupFileError::WriteUnknown => {
            "写入未获完整确认，可能有部分或完整密文残留；请手动核对，不自动删除或重试。"
        }
    }
}
fn portable_error(error: PortableError) -> &'static str {
    match error {
        PortableError::NeedV6 => {
            "现有连接库须先单独确认“升级 V6 以便导入/导出资料”；不会自动升级。"
        }
        PortableError::StaleCatalog => "连接库已变化；请重新审阅。",
        PortableError::UnsafeProfile(_) | PortableError::UnsafeGroup(_) => {
            "选中元数据含不支持的字段或字符，请调整选择。"
        }
        PortableError::Conflict(_) => "名称、目标或指纹存在冲突，请重新审阅。",
        PortableError::TrustRequired(_) => "需要独立确认准确的可信主机指纹。",
        PortableError::AuthRequired(_) => "需要明确认证方式及本机私钥选择。",
        PortableError::GroupConflict => "当前分组方案不可应用。",
        PortableError::PreferenceConflict => "当前外观或最近记录设置不可覆盖。",
        PortableError::ExplicitNewCatalogRequired => "缺失连接库必须明确确认创建。",
        PortableError::NothingSelected => "没有选中可应用的内容。",
        PortableError::Limit => "超出便携配置限制。",
        _ => "便携配置未处理；原连接库保持不变。",
    }
}
fn conflict_text(c: Conflict) -> &'static str {
    match c {
        Conflict::RouteBlocked => "代理/跳板无法自动导入",
        Conflict::VaultBound => "凭据库绑定需本机独立配置",
        Conflict::ExistingExact => "已有完全相同配置",
        Conflict::SameName => "同名，须明确新名称",
        Conflict::SameTarget => "同目标，须独立确认",
        Conflict::ProtectedTarget => "目标存在受保护绑定/路由",
        Conflict::HostPinConflict => "目标指纹冲突",
        Conflict::SourceTargetDuplicate => "来源目标重复",
        Conflict::SourcePinConflict => "来源指纹冲突",
    }
}
fn auth_text(auth: AuthHint) -> &'static str {
    match auth {
        AuthHint::PromptPassword => "每次输入密码",
        AuthHint::PrivateKeyNeedsLocalSelection => "须本机重选私钥",
        AuthHint::VaultBoundNeedsManualRebind => "凭据库绑定，不自动导入",
    }
}
fn route_text(route: RouteHint) -> &'static str {
    match route {
        RouteHint::Direct => "直连",
        RouteHint::ProxyBlocked => "代理，不导入",
        RouteHint::JumpBlocked => "跳板，不导入",
    }
}
fn theme_text(theme: Option<PreviewTheme>) -> &'static str {
    match theme {
        Some(PreviewTheme::Light) => "浅色",
        Some(PreviewTheme::Dark) => "深色",
        Some(PreviewTheme::System) => "跟随系统",
        None => "无",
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
        self.profiles.portable_backup.clear_passwords(window, cx);
        self.profiles.portable_backup = BackupUi::Idle;
        self.profiles.message = Some(message.into());
        cx.notify();
    }
    pub(crate) fn poll_portable_backup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.profiles.portable_backup, BackupUi::Remote(_)) {
            self.poll_remote_backup(window, cx);
            return;
        }
        if matches!(self.profiles.portable_backup, BackupUi::Mcp(_)) {
            self.poll_mcp_snapshot(window, cx);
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
            self.backup_fail("加密备份审阅已撤销；未应用配置。", window, cx);
        }
    }
    pub(crate) fn guard_portable_backup_close(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if matches!(self.profiles.portable_backup, BackupUi::Remote(_)) {
            return self.guard_remote_backup_close(window, cx);
        }
        if matches!(&self.profiles.portable_backup, BackupUi::Mcp(d) if d.writing()) {
            self.profiles.message = Some("MCP 明文文件正在写入，请等待收据。".into());
            cx.notify();
            return false;
        }
        if matches!(self.profiles.portable_backup, BackupUi::Writing(_)) {
            self.profiles.message = Some("加密文件正在写入，请等待明确收据。".into());
            cx.notify();
            return false;
        }
        self.profiles.portable_backup.clear_passwords(window, cx);
        self.profiles.portable_backup = BackupUi::Idle;
        true
    }
    fn cancel_backup(&mut self, ticket: &Ticket, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.profiles.portable_backup, BackupUi::Remote(_)) {
            self.cancel_remote_backup(ticket, window, cx);
            return;
        }
        if matches!(&self.profiles.portable_backup, BackupUi::Mcp(d) if d.writing()) {
            return;
        }
        if self.profiles.portable_backup.owns(ticket)
            && !matches!(self.profiles.portable_backup, BackupUi::Writing(_))
        {
            self.backup_fail("已取消；未应用配置。", window, cx);
        }
    }
    fn begin_metadata_upgrade(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
                self.backup_fail(err.to_string(), window, cx);
                return;
            }
        };
        self.profiles.pending_delete = None;
        self.profiles.invalidate_organizer_drag();
        self.invalidate_profile_test(window, cx);
        self.profiles.message = None;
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
            .ok_or_else(|| std::io::Error::other("连接库已关闭。"))
            .and_then(|store| store.enable_reviewed_portable_metadata(*review));
        self.profiles.message = Some(match result {
            Ok(_) => {
                "连接库已明确升级为 V6。尚未导入、导出或写入备份文件，请重新选择所需操作。".into()
            }
            Err(err) => err.to_string(),
        });
        self.profiles.invalidate_organizer_drag();
        cx.notify();
    }

    fn begin_backup_export(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
            self.backup_fail(portable_error(PortableError::NeedV6), window, cx);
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
            Err(e) => self.backup_fail(portable_error(e), window, cx),
        }
    }
    fn choose_backup_destination(
        &mut self,
        ticket: &Ticket,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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
                let _=this.update_in(cx,|this,window,cx|{if this.backup_current(&ticket,window,false)&&matches!(&this.profiles.portable_backup,BackupUi::ExportReview(d) if d.choosing){this.backup_fail("未选择保存位置。",window,cx);}});return;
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
                    Ok(dest)=>{d.destination=Some(dest);d.passwords=Some([secret_field("独立备份口令（至少12字符）",window,cx),secret_field("再次输入备份口令",window,cx)]);d.ticket=Ticket::new(ticket.context);cx.notify();}
                    Err(e)=>this.backup_fail(file_error(e),window,cx),
                }
            });
        }).detach();
        cx.notify();
    }
    fn seal_backup_export(&mut self, ticket: &Ticket, window: &mut Window, cx: &mut Context<Self>) {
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
            self.profiles.message =
                Some("备份口令须一致且至少12字符；结束输入法组合后确认。".into());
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
                self.backup_fail(portable_error(e), window, cx);
                return;
            }
        };
        let ticket = Ticket::new(ticket.context);
        self.profiles.portable_backup =
            BackupUi::Working(ticket.clone(), "正在加密已审阅元数据；不会写文件。");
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
                    Err(_) => this.backup_fail("加密未完成，未写入任何文件。", window, cx),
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
                    Ok(receipt)=>format!("加密备份已写入新文件：{}（{} B，SHA256 {}）。",receipt.path.display(),receipt.bytes,receipt.sha256),
                    Err(e)=>file_error(e).into()
                });cx.notify();
            });
        }).detach();
        cx.notify();
    }
    fn begin_backup_import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
        self.profiles.portable_backup = BackupUi::ChoosingImport(ticket.clone());
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("选择一个原生加密 .nxpbackup 文件".into()),
        });
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |this, cx| {
            let path = match picker.await {
                Ok(Ok(Some(mut paths))) if paths.len() == 1 => paths.remove(0),
                _ => {
                    let _ = this.update_in(cx, |this, window, cx| {
                        if this.backup_current(&ticket, window, false) {
                            this.backup_fail("未选择加密文件。", window, cx);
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
                        let password = secret_field("输入此文件的独立备份口令", window, cx);
                        this.profiles.portable_backup =
                            BackupUi::ImportPassword(Box::new(ImportPassword {
                                ticket: Ticket::new(ticket.context),
                                source,
                                password,
                            }));
                        cx.notify();
                    }
                    Err(e) => this.backup_fail(file_error(e), window, cx),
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
            BackupUi::Working(ticket.clone(), "正在认证解密；不会导入或连接。");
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
                        this.backup_fail(
                            "密码错误、密文损坏或版本不支持；未改动配置，请明确重新选择文件。",
                            window,
                            cx,
                        );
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
        let Some(store) = self.profiles.store.as_ref() else {
            self.backup_fail("连接库不可用。", window, cx);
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
            Err(e) => self.backup_fail(portable_error(e), window, cx),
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
            prompt: Some("选择本机 SSH 私钥路径（不会读取）".into()),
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
            self.profiles.message =
                Some("请补齐新名称、独立核验的精确指纹、认证和重复目标确认。".into());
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
        let summary = format!(
            "分组：{}；外观：{}；最近记录数量：{}；{}。",
            match &placement {
                GroupPlacement::Ungrouped => "不分组".into(),
                GroupPlacement::NewRoot { name, .. } => format!("新独立根组 {name}"),
                GroupPlacement::RestoreTreeIntoEmpty => "空库恢复源组树".into(),
            },
            if d.theme {
                theme_text(d.review.document().preferences().theme)
            } else {
                "保留本地"
            },
            if d.limit {
                d.review
                    .document()
                    .preferences()
                    .recent_limit
                    .map_or_else(|| "无".into(), |v| v.to_string())
            } else {
                "保留本地".into()
            },
            if d.initialize {
                "明确创建新库"
            } else {
                "已存在 V6 库 CAS"
            }
        );

        let selection = ImportSelection {
            rows: d.decisions.into_values().collect(),
            placement,
            apply_theme: theme,
            apply_recent_limit: d.limit,
            initialize_missing_catalog: d.initialize,
        };
        let review = d.review;
        let ticket = Ticket::new(ticket.context);
        self.profiles.portable_backup =
            BackupUi::Working(ticket.clone(), "正在构建本地导入计划；未写入连接库。");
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
                    Err(e) => this.backup_fail(portable_error(e), window, cx),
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
            Ok(receipt) => format!(
                "已一次提交 {} 项新连接、{} 个源组映射。既有配置未覆盖，不会连接。{}",
                receipt.profiles.len(),
                receipt.groups.len(),
                if theme {
                    "重启后应用外观。"
                } else {
                    ""
                }
            ),
            Err(e) => portable_error(e).into(),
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
                        .label("升级 V6 以便导入/导出资料")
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
                    .label("MCP 离线快照")
                    .disabled(disabled)
                    .on_click(
                        cx.listener(|this, _, window, cx| this.begin_mcp_snapshot(window, cx)),
                    ),
            )
            .child(
                Button::new("portable-backup-export")
                    .small()
                    .ghost()
                    .label("导出加密连接资料（不含凭据）")
                    .disabled(disabled)
                    .on_click(
                        cx.listener(|this, _, window, cx| this.begin_backup_export(window, cx)),
                    ),
            )
            .child(
                Button::new("portable-backup-import")
                    .small()
                    .ghost()
                    .label("导入加密连接资料（不含凭据）")
                    .disabled(disabled)
                    .on_click(
                        cx.listener(|this, _, window, cx| this.begin_backup_import(window, cx)),
                    ),
            )
            .child(
                Button::new("portable-backup-webdav-import")
                    .small()
                    .ghost()
                    .label("WebDAV 加密恢复")
                    .disabled(disabled)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.begin_remote_backup_import(window, cx)
                    })),
            )
    }
    fn backup_navigation(ticket: &Ticket, page: usize, total: usize, cx: &Context<Self>) -> Div {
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
                    .label("上一页")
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
                    .label("下一页")
                    .disabled(page + 1 >= max)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.backup_page(&next, page, page + 1, window, cx)
                    })),
            )
    }
    pub(super) fn render_portable_backup(&self, cx: &Context<Self>) -> Option<Div> {
        let ui = &self.profiles.portable_backup;
        let ticket = ui.ticket()?.clone();
        if let BackupUi::Mcp(d) = ui {
            return Some(self.render_mcp_snapshot(d, cx));
        }
        let cancel = ticket.clone();
        let base=div().flex().flex_col().gap_2().p_1()
            .child(div().flex().items_center().gap_2().child(div().flex_1().text_sm().child("加密连接元数据备份"))
                .child(Button::new("backup-cancel").small().ghost().label(match ui{BackupUi::Remote(d)=>d.cancel_label(),_=>"取消"}).disabled(matches!(ui,BackupUi::Writing(_))||matches!(ui,BackupUi::Remote(d) if !d.can_cancel())).on_click(cx.listener(move|this,_,window,cx|this.cancel_backup(&cancel,window,cx)))))
            .child(div().text_xs().child("仅便携连接元数据；不包含 SSH/API 密码、私钥文件/路径、Vault 引用或自动连接。原生加密格式不兼容旧版 Tauri。"))
            .children(self.profiles.message.iter().map(|m|div().text_xs().child(m.clone())));
        Some(match ui {
            BackupUi::Idle | BackupUi::Mcp(_) => return None,
            BackupUi::Remote(d) => self.render_remote_backup(base, d, cx),
            BackupUi::MetadataUpgrade(t, review) => {
                let t = t.clone();
                base.child(format!("独立升级：当前 {} 项连接资料。", review.profile_count()))
                    .child("此操作仅将本机连接库格式从 V5 升级至 V6（版本不兼容）。旧 V5 读取器不再能打开升级后的库；升级前可退出应用并另存当前 V5 文件，旧快照不包含之后的改动。")
                    .child("不会创建凭据关联或读取凭据，不读取密钥、选择文件、执行导入/导出或联网。取消不改连接库；确认后须重新选择并审阅所需操作。")
                    .child(Button::new("portable-metadata-upgrade-confirm").small()
                        .label("确认独立升级为 V6")
                        .on_click(cx.listener(move |this, _, window, cx| this.confirm_metadata_upgrade(&t, window, cx))))
            }
            BackupUi::ChoosingImport(_) => base.child("正在选择并读取有界普通密文文件…"),
            BackupUi::Working(_, text) => base.child(*text),
            BackupUi::Writing(_) => base.child("正在独占创建并校验新密文文件；请等待收据。"),
            BackupUi::SealedReady(t, dest, sealed) => {
                let t = t.clone();
                base.child(div().text_xs().child(format!("已加密 {} B，目标：{}",sealed.as_bytes().len(),dest.path().display())))
                    .child(div().text_xs().child("尚未创建文件。仅创建新文件，目标存在即拒绝；失败可能留下部分密文，不自动删除或重试。"))
                    .child(Button::new("backup-write").small().label("确认写入新密文文件").on_click(cx.listener(move|this,_,window,cx|this.write_backup_export(&t,window,cx))))
            }
            BackupUi::ApplyReady(t, _, count, theme, summary) => {
                let t = t.clone();
                base.child(format!(
                    "已准备一次原子导入：{count} 项新连接。{}",
                    if *theme {
                        "含已明确选择的外观。"
                    } else {
                        ""
                    }
                ))
                .child(summary.clone())
                .child("现有配置不覆盖，不读取私钥、不执行命令、不登录。目标连接库变化即拒绝。")
                .child(
                    Button::new("backup-apply")
                        .small()
                        .label("确认一次提交本地配置")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.apply_backup_import(&t, window, cx)
                        })),
                )
            }
            BackupUi::ExportSelect(d) => self.render_backup_export_choices(base, d, cx),
            BackupUi::ExportReview(d) => self.render_backup_export_review(base, d, cx),
            BackupUi::ImportPassword(d) => {
                let t = d.ticket.clone();
                base.child(div().text_xs().child(format!(
                    "已读取明确文件：{} · {} B · SHA256 {}",
                    d.source.path().display(),
                    d.source.bytes(),
                    d.source.sha256()
                )))
                .child("仅将这一份已读取密文快照认证解密，不重新读取路径或自动导入。")
                .child(Input::new(&d.password).small())
                .child(
                    Button::new("backup-unlock")
                        .small()
                        .label("认证解密并审阅")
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
        let select_all = d.ticket.clone();
        let choose_review = d.ticket.clone();
        let dirs = d.ticket.clone();
        let theme = d.ticket.clone();
        let limit = d.ticket.clone();
        let total = d.profiles.len() + d.groups.len();
        base.child(div().text_xs().child(format!(
            "选中 {} 个连接、{} 个分组（源连接库须为 V6）。",
            d.selected_profiles.len(),
            d.selected_groups.len()
        )))
        .child(
            Button::new("backup-select-all")
                .small()
                .ghost()
                .label("明确选中全部连接和分组")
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
                    .label(format!("{} 连接：{name}", if selected { "✓" } else { "□" }))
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
                    .label(format!("{} 分组：{name}", if selected { "✓" } else { "□" }))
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
                    "✓ 包含远程初始目录"
                } else {
                    "□ 包含远程初始目录"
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
                    "✓ 包含目录库外观"
                } else {
                    "□ 包含目录库外观"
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
                    "✓ 最近记录显示数量"
                } else {
                    "□ 最近记录显示数量"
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
                .label("审阅明确选择")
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
        let doc = d.review.document();
        let total = doc.rows().len() + doc.groups().len();
        let choose = d.ticket.clone();
        let remote = d.ticket.clone();
        let seal = d.ticket.clone();
        let base = base
            .child(div().text_xs().child(format!(
                "来源 revision {}：{} 连接、{} 分组（含祖先）。外观：{}；最近记录数量：{}。",
                doc.source_revision(),
                doc.rows().len(),
                doc.groups().len(),
                theme_text(doc.preferences().theme),
                doc.preferences().recent_limit.map_or_else(||"无".into(),|v|v.to_string())
            )))
            .child(
                div()
                    .text_xs()
                    .child("以下元数据会加密。绑定及路由仅为不可自动恢复提示，绝不包含其凭据。"),
            );
        if d.destination.is_none() {
            base.child(Self::backup_navigation(&d.ticket, d.page, total, cx))
                .children((d.page * PAGE..(d.page * PAGE + PAGE).min(total)).map(|i| {
                    if let Some(row) = doc.rows().get(i) {
                        let group = row.group.map_or("无".into(), |g| g.to_string());
                        div()
                            .text_xs()
                            .child(format!(
                                "{} · {}@{} · {} · {} · 组 {group}",
                                row.label,
                                row.user,
                                row.address,
                                auth_text(row.auth),
                                route_text(row.route)
                            ))
                            .child(row.host_key.clone())
                            .children(
                                row.remote_initial_dir
                                    .iter()
                                    .map(|p| div().child(format!("远程目录 {p}"))),
                            )
                    } else {
                        let g = &doc.groups()[i - doc.rows().len()];
                        div()
                            .text_xs()
                            .child(format!("组 {} · {} · 父组 {:?}", g.group, g.name, g.parent))
                    }
                }))
                .child(
                    Button::new("backup-choose-destination")
                        .small()
                        .label(if d.choosing {
                            "等待系统选择…"
                        } else {
                            "已审阅；选择新的保存文件"
                        })
                        .disabled(d.choosing)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.choose_backup_destination(&choose, window, cx)
                        })),
                )
                .child(
                    Button::new("backup-choose-webdav")
                        .small()
                        .label("已审阅；设置 WebDAV 加密备份目标")
                        .disabled(d.choosing)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.begin_remote_backup_export(&remote, window, cx)
                        })),
                )
        } else if let (Some(dest), Some(fields)) = (&d.destination, &d.passwords) {
            base.child(
                div()
                    .text_xs()
                    .child(format!("明确目标：{}", dest.path().display())),
            )
            .child(
                div()
                    .text_xs()
                    .child("使用独立强口令。无找回功能，不与 SSH/Vault/WebDAV 口令共用。"),
            )
            .child(Input::new(&fields[0]).small())
            .child(Input::new(&fields[1]).small())
            .child(
                Button::new("backup-seal")
                    .small()
                    .label("确认口令并后台加密")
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
            base.child("保存目标或口令输入状态已变化，请重新选择。")
        }
    }
    fn render_backup_import_review(&self, base: Div, d: &ImportDetails, cx: &Context<Self>) -> Div {
        let doc = d.review.document();
        let total = doc.rows().len() + doc.groups().len();
        let base=base.child(div().text_xs().child(d.source.clone()))
            .child(div().text_xs().child(format!("源设置：外观 {}；最近记录数量 {}。仅明确选择且目标允许时应用。",theme_text(doc.preferences().theme),doc.preferences().recent_limit.map_or_else(||"无".into(),|v|v.to_string()))))
            .child(div().text_xs().child(format!("源 revision {} · 目标 revision {:?}；{} 行，{} 组，已审阅选择 {} 行。",doc.source_revision(),d.review.target_revision(),doc.rows().len(),doc.groups().len(),d.decisions.len())))
            .child(div().text_xs().child("仅创建新连接；阻止冲突不会自动覆盖。必须逐行独立确认可信主机指纹、认证和需要的本机私钥路径。"));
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
                        .child(format!(
                            "{} · {}@{} · {} · {} · 组 {:?}",
                            row.label,
                            row.user,
                            row.address,
                            auth_text(row.auth),
                            route_text(row.route),
                            row.group
                        ))
                        .child(row.host_key.clone())
                        .child(format!(
                            "{} {}",
                            if chosen { "已选" } else { "未选" },
                            review
                                .conflicts
                                .iter()
                                .copied()
                                .map(conflict_text)
                                .collect::<Vec<_>>()
                                .join("；")
                        ))
                        .children(
                            row.remote_initial_dir
                                .iter()
                                .map(|p| div().child(format!("远程目录 {p}"))),
                        )
                        .child(
                            Button::new(("backup-row-edit", i))
                                .small()
                                .ghost()
                                .label(if review.blocked() {
                                    "不可导入"
                                } else {
                                    "审阅此连接"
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
                                    .label("取消选择")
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
                    div().text_xs().child(format!(
                        "组 {}：{}，父组 {:?}",
                        group.group, group.name, group.parent
                    ))
                }
            }));
        for (placement, label, disabled) in [
            (Placement::Ungrouped, "新记录不分组", false),
            (Placement::NewRoot, "新建独立根组及源分组树", false),
            (
                Placement::EmptyTree,
                "仅在空连接库复原分组树",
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
                    .child("填写新的独立根组名称，不合并已有组。"),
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
                        "✓ 应用外观设置"
                    } else {
                        "□ 应用外观设置"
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
                        "✓ 应用最近记录数量"
                    } else {
                        "□ 应用最近记录数量"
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
                            "✓ 明确创建缺失连接库（V5）"
                        } else {
                            "□ 明确创建缺失连接库（V5）"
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
                    .label("准备一次本地提交")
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
        base.child(div().text_xs().child(format!(
            "新建：{}@{} · {}。来源指纹 {}；从可信独立渠道核对后手动填写。",
            row.user,
            row.address,
            auth_text(row.auth),
            row.host_key
        )))
        .child(div().text_xs().child("新连接名称"))
        .child(Input::new(&e.label).small())
        .child(
            div()
                .text_xs()
                .child("独立核验的 SHA256 主机指纹（不自动填入）"),
        )
        .child(Input::new(&e.pin).small())
        .child(
            Button::new("backup-row-auth")
                .small()
                .ghost()
                .label(if e.auth_ack {
                    "✓ 明确确认此认证方式"
                } else {
                    "□ 明确确认此认证方式"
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
                    .label("重新选择本机 SSH 私钥路径")
                    .disabled(e.choosing_key)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.choose_backup_key(&key_t, &key_e, window, cx)
                    })),
            )
            .children(e.identity.iter().map(|p| {
                div()
                    .text_xs()
                    .child(format!("选择路径（未读取）：{}", p.display()))
            }))
        })
        .when(info.duplicate_target(), |p| {
            p.child(
                Button::new("backup-row-duplicate")
                    .small()
                    .ghost()
                    .label(if e.duplicate_ack {
                        "✓ 确需同目标独立新配置"
                    } else {
                        "□ 确需同目标独立新配置"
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
                        "✓ 恢复收藏标记"
                    } else {
                        "□ 恢复收藏标记"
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
                .label("加入已审阅导入选择")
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
                .label("放弃此行")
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
