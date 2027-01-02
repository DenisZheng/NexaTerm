//! MobaXterm 只读预览 → 单项原生新建表单。导入过程没有连接或保存入口。
use super::*;
use crate::localization::{MobaText, UiMessage, active};
use crate::workspace::ProfileTestContext;
use gpui_kit::component::ActiveTheme;
use session_core::mobaxterm_import::{
    Duplicate, Encoding, Notice, Preview, PreviewError, Requirement, Row, SessionKind,
    SourceDigest, Status, preview_selected_file,
};
use session_core::profiles::ui_preferences::Locale;

const PAGE_SIZE: usize = 20;

#[derive(Default)]
pub(super) enum ImportUi {
    #[default]
    Idle,
    Choosing(ReviewTicket),
    Reviewing(Box<Review>),
    Checking(ReviewTicket),
}
#[derive(Clone)]
pub(super) struct ReviewTicket {
    id: Rc<()>,
    context: ProfileTestContext,
}
impl ReviewTicket {
    fn new(context: ProfileTestContext) -> Self {
        Self {
            id: Rc::new(()),
            context,
        }
    }
    fn matches(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.id, &other.id) && self.context == other.context
    }
}
pub(super) struct Review {
    ticket: ReviewTicket,
    path: PathBuf,
    preview: Preview,
    page: usize,
}
impl Review {
    fn pages(&self) -> usize {
        self.preview.rows.len().div_ceil(PAGE_SIZE).max(1)
    }
    fn row_matches(&self, digest: SourceDigest, expected: &Row) -> bool {
        self.preview.digest == digest
            && expected.source_index / PAGE_SIZE == self.page
            && self.preview.rows.get(expected.source_index) == Some(expected)
    }
}
impl ImportUi {
    pub(super) fn idle(&self) -> bool {
        matches!(self, Self::Idle)
    }
    fn ticket(&self) -> Option<&ReviewTicket> {
        match self {
            Self::Idle => None,
            Self::Choosing(ticket) | Self::Checking(ticket) => Some(ticket),
            Self::Reviewing(review) => Some(&review.ticket),
        }
    }
    fn matches_context(&self, context: Option<ProfileTestContext>) -> bool {
        self.ticket()
            .is_some_and(|ticket| Some(ticket.context) == context)
    }
    fn owns(&self, expected: &ReviewTicket) -> bool {
        self.ticket().is_some_and(|ticket| ticket.matches(expected))
    }
}

/// 只保存表单的安全约束和来源行号，不保留源路径、密钥或原始记录。
pub(super) struct ImportDraft {
    context: ProfileTestContext,
    source_name: String,
    line: usize,
    must_rename: bool,
    duplicate_target: bool,
    had_key_reference: bool,
    auth_selected: bool,
}
impl ImportDraft {
    fn from_row(row: &Row, context: ProfileTestContext) -> Option<(Self, [String; 7])> {
        if !eligible(row) {
            return None;
        }
        let name = row.name.as_ref()?;
        let ssh = row.ssh.as_ref()?;
        let must_rename = [row.source_duplicate, row.existing_duplicate]
            .iter()
            .any(|d| matches!(d, Duplicate::SameName | Duplicate::ExactMetadata));
        let duplicate_target = [row.source_duplicate, row.existing_duplicate]
            .iter()
            .any(|d| matches!(d, Duplicate::SameTarget | Duplicate::ExactMetadata));
        let draft = Self {
            context,
            source_name: name.clone(),
            line: row.line_number,
            must_rename,
            duplicate_target,
            had_key_reference: row.requirements.contains(&Requirement::SelectPrivateKey),
            auth_selected: false,
        };
        let mut fields: [String; 7] = Default::default();
        fields[0] = if must_rename {
            String::new()
        } else {
            name.clone()
        };
        fields[1] = ssh.address.clone();
        fields[2] = ssh.username.clone().unwrap_or_default();
        Some((draft, fields))
    }
    pub(super) fn matches_context(&self, context: Option<ProfileTestContext>) -> bool {
        Some(self.context) == context
    }
    pub(super) fn choose_auth(&mut self) {
        self.auth_selected = true;
    }
    pub(super) fn auth_selected(&self) -> bool {
        self.auth_selected
    }
    pub(super) fn validate_save(
        &self,
        profile: &Profile,
        connect: bool,
        locale: Locale,
    ) -> io::Result<()> {
        let reject = |message| io::Error::new(io::ErrorKind::InvalidInput, message);
        if connect
            || profile.proxy.is_some()
            || profile.jump_profile_id.is_some()
            || profile.vault_password_ref.is_some()
        {
            return Err(reject(UiMessage::MobaDirectSaveOnly.text(locale)));
        }
        if !self.auth_selected {
            return Err(reject(UiMessage::MobaAuthRequired.text(locale)));
        }
        if self.must_rename && (profile.label.is_empty() || profile.label == self.source_name) {
            return Err(reject(UiMessage::MobaRenameRequired.text(locale)));
        }
        profile.validate()
    }
    pub(super) fn explanation(&self, locale: Locale) -> Div {
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .text_sm()
                    .child(UiMessage::MobaDraftTitle.text(locale)),
            )
            .child(
                div().text_xs().child(
                    MobaText::DraftSource([self.line.to_string(), self.source_name.to_string()])
                        .text(locale),
                ),
            )
            .when(self.must_rename, |panel| {
                panel.child(
                    div()
                        .text_xs()
                        .child(UiMessage::MobaDraftRename.text(locale)),
                )
            })
            .when(self.duplicate_target, |panel| {
                panel.child(
                    div()
                        .text_xs()
                        .child(UiMessage::MobaDraftDuplicateTarget.text(locale)),
                )
            })
            .when(self.had_key_reference, |panel| {
                panel.child(
                    div()
                        .text_xs()
                        .child(UiMessage::MobaDraftKeyReference.text(locale)),
                )
            })
            .child(
                div()
                    .text_xs()
                    .child(UiMessage::MobaDraftTrust.text(locale)),
            )
    }
}

fn eligible(row: &Row) -> bool {
    row.kind == SessionKind::Ssh
        && row.status == Status::NeedsInput
        && row.ssh.is_some()
        && row.name.is_some()
        && !row
            .requirements
            .contains(&Requirement::NetworkSettingsReview)
        && !row
            .notices
            .iter()
            .any(|n| matches!(n, Notice::GatewayNotImported | Notice::ProxyNotImported))
}
fn current_row(preview: &Preview, digest: SourceDigest, expected: &Row) -> bool {
    preview.digest == digest
        && preview.rows.get(expected.source_index) == Some(expected)
        && eligible(expected)
}
fn error_text(error: PreviewError, locale: Locale) -> &'static str {
    match error {
        PreviewError::InvalidPath => UiMessage::MobaInvalidPath.text(locale),
        PreviewError::UnsafeFile => UiMessage::MobaUnsafeFile.text(locale),
        PreviewError::Unavailable => UiMessage::MobaFileUnavailable.text(locale),
        PreviewError::FileChanged => UiMessage::MobaFileChanged.text(locale),
        PreviewError::Limit => UiMessage::MobaFileLimit.text(locale),
        PreviewError::InvalidEncoding => UiMessage::MobaInvalidEncoding.text(locale),
        PreviewError::NoSessions => UiMessage::MobaNoSessions.text(locale),
    }
}
fn kind_text(kind: SessionKind, locale: Locale) -> &'static str {
    match kind {
        SessionKind::Ssh => "SSH",
        SessionKind::Telnet => "Telnet",
        SessionKind::Rdp => "RDP",
        SessionKind::Vnc => "VNC",
        SessionKind::Sftp => "SFTP",
        SessionKind::Serial => UiMessage::MobaSerial.text(locale),
        SessionKind::Wsl => "WSL",
        SessionKind::Other => UiMessage::MobaUnknownProtocol.text(locale),
    }
}
fn encoding_text(encoding: Encoding, locale: Locale) -> &'static str {
    match encoding {
        Encoding::Utf8 => "UTF-8",
        Encoding::Utf16Le => "UTF-16 LE",
        Encoding::Utf16Be => "UTF-16 BE",
        Encoding::Windows1252 => UiMessage::MobaWindows1252.text(locale),
    }
}
fn duplicate_text(duplicate: Duplicate, locale: Locale) -> Option<&'static str> {
    match duplicate {
        Duplicate::None => None,
        Duplicate::SameTarget => Some(UiMessage::MobaPossibleDuplicate.text(locale)),
        Duplicate::SameName => Some(UiMessage::MobaDuplicateName.text(locale)),
        Duplicate::ExactMetadata => Some(UiMessage::MobaDuplicateMetadata.text(locale)),
    }
}
fn notice_text(notice: Notice, locale: Locale) -> &'static str {
    match notice {
        Notice::InvalidRecord => UiMessage::MobaInvalidRecord.text(locale),
        Notice::InvalidName => UiMessage::MobaInvalidName.text(locale),
        Notice::InvalidFolder => UiMessage::MobaInvalidFolder.text(locale),
        Notice::InvalidHost => UiMessage::MobaInvalidHost.text(locale),
        Notice::InvalidPort => UiMessage::MobaInvalidPort.text(locale),
        Notice::InvalidUsername => UiMessage::MobaInvalidUsername.text(locale),
        Notice::FieldLimit => UiMessage::MobaFieldLimit.text(locale),
        Notice::UnsupportedProtocol => UiMessage::MobaUnsupportedProtocol.text(locale),
        Notice::PrivateKeyReferenceNotImported => UiMessage::MobaKeyNotImported.text(locale),
        Notice::CurrentDrivePlaceholder => UiMessage::MobaDrivePlaceholder.text(locale),
        Notice::StartupCommandNotImported => UiMessage::MobaCommandNotImported.text(locale),
        Notice::GatewayNotImported => UiMessage::MobaGatewayBlocked.text(locale),
        Notice::ProxyNotImported => UiMessage::MobaProxyBlocked.text(locale),
        Notice::X11NotImported => UiMessage::MobaX11NotImported.text(locale),
    }
}
fn requirement_text(requirement: Requirement, locale: Locale) -> &'static str {
    match requirement {
        Requirement::Username => UiMessage::MobaUsernameRequired.text(locale),
        Requirement::TrustedHostFingerprint => UiMessage::MobaPinRequired.text(locale),
        Requirement::AuthenticationChoice => UiMessage::MobaSelectAuth.text(locale),
        Requirement::SelectPrivateKey => UiMessage::MobaSelectLocalKey.text(locale),
        Requirement::NetworkSettingsReview => UiMessage::MobaNetworkReview.text(locale),
    }
}

impl Workspace {
    pub(crate) fn poll_mobaxterm_import(&mut self, window: &Window, cx: &mut Context<Self>) {
        let locale = active(cx).effective;
        let context = self.profile_import_context(window);
        if !self.profiles.mobaxterm.idle() && !self.profiles.mobaxterm.matches_context(context) {
            self.profiles.mobaxterm = ImportUi::Idle;
            self.profiles.message = Some(UiMessage::MobaPreviewCancelled.text(locale).into());
            cx.notify();
        }
        if self
            .profiles
            .form
            .as_ref()
            .and_then(|f| f.mobaxterm.as_ref())
            .is_some_and(|draft| !draft.matches_context(context))
        {
            self.profiles.form = None;
            self.profiles.message = Some(UiMessage::MobaDraftCancelled.text(locale).into());
            cx.notify();
        }
    }
    pub(crate) fn retire_mobaxterm_import(&mut self, cx: &mut Context<Self>) {
        let mut changed = !self.profiles.mobaxterm.idle();
        self.profiles.mobaxterm = ImportUi::Idle;
        // 普通 Profile 草稿不受影响；关闭工作区时仅撤销导入来源草稿。
        if self
            .profiles
            .form
            .as_ref()
            .is_some_and(|form| form.mobaxterm.is_some())
        {
            self.profiles.form = None;
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }
    fn choose_mobaxterm_import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let locale = active(cx).effective;
        if !self.profiles.selection_idle() || self.profiles.store.is_none() {
            return;
        }
        let Some(context) = self.profile_test_context(window) else {
            return;
        };
        let ticket = ReviewTicket::new(context);
        self.profiles.pending_delete = None;
        self.profiles.invalidate_organizer_drag();
        self.invalidate_profile_test(window, cx);
        self.profiles.message = None;
        self.invalidate_owner_transition(window);
        self.profiles.mobaxterm = ImportUi::Choosing(ticket.clone());
        let selected = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(UiMessage::MobaChooseFile.text(locale).into()),
        });
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |this, cx| {
            let path = match selected.await {
                Ok(Ok(Some(mut paths))) if paths.len() == 1 => paths.remove(0),
                other => {
                    let cancelled = matches!(other, Ok(Ok(None)));
                    let _ = this.update_in(cx, |this, _, cx| {
                        if this.profiles.mobaxterm.owns(&ticket) {
                            this.profiles.mobaxterm = ImportUi::Idle;
                            this.profiles.message = (!cancelled).then(|| UiMessage::MobaChooseFailed.text(locale).into());
                            cx.notify();
                        }
                    });
                    return;
                }
            };
            // 用户已明确选择，且选择仍属当前窗口/视图，才读取文件字节。
            let still_owned = this.update_in(cx, |this, window, _| {
                matches!(&this.profiles.mobaxterm, ImportUi::Choosing(current) if current.matches(&ticket))
                    && this.profile_import_context(window) == Some(ticket.context)
                    && this.profiles.store.is_some()
            }).unwrap_or(false);
            if !still_owned {
                let _ = this.update_in(cx, |this, _, cx| {
                    if this.profiles.mobaxterm.owns(&ticket) {
                        this.profiles.mobaxterm = ImportUi::Idle;
                        cx.notify();
                    }
                });
                return;
            }
            let read_path = path.clone();
            let result = executor.spawn(async move { preview_selected_file(&read_path, &[]) }).await;
            let _ = this.update_in(cx, |this, window, cx| {
                if !matches!(&this.profiles.mobaxterm, ImportUi::Choosing(current) if current.matches(&ticket)) { return; }
                this.profiles.mobaxterm = ImportUi::Idle;
                if this.profile_import_context(window) != Some(ticket.context) { cx.notify(); return; }
                match result {
                    Ok(mut preview) => {
                        if let Some(store) = this.profiles.store.as_ref() {
                            preview.reconcile_existing(&store.search(""));
                            this.profiles.mobaxterm = ImportUi::Reviewing(Box::new(Review { ticket, path, preview, page: 0 }));
                        }
                    }
                    Err(error) => this.profiles.message = Some(error_text(error, locale).into()),
                }
                cx.notify();
            });
        }).detach();
        cx.notify();
    }
    fn cancel_mobaxterm_import(&mut self, ticket: &ReviewTicket, cx: &mut Context<Self>) {
        if self.profiles.mobaxterm.owns(ticket) {
            self.profiles.mobaxterm = ImportUi::Idle;
            self.profiles.message = None;
            cx.notify();
        }
    }
    fn page_mobaxterm_import(
        &mut self,
        ticket: &ReviewTicket,
        expected: usize,
        page: usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let current_context = self.profile_import_context(window);
        if let ImportUi::Reviewing(review) = &mut self.profiles.mobaxterm
            && review.ticket.matches(ticket)
            && Some(ticket.context) == current_context
            && review.page == expected
            && page < review.pages()
        {
            review.page = page;
            // 页面往返 A→B→A 也不能复用上次页面控件的回调。
            review.ticket = ReviewTicket::new(ticket.context);
            cx.notify();
        }
    }
    fn choose_mobaxterm_row(
        &mut self,
        ticket: &ReviewTicket,
        digest: SourceDigest,
        expected: &Row,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = active(cx).effective;
        if self.profile_test_context(window) != Some(ticket.context) || !eligible(expected) {
            return;
        }
        let ImportUi::Reviewing(review) = &self.profiles.mobaxterm else {
            return;
        };
        // 旧页控件、重复点击、取消后的回调及不同来源均不能生成草稿。
        if !review.ticket.matches(ticket) || !review.row_matches(digest, expected) {
            return;
        }
        let path = review.path.clone();
        let review_row = expected.clone();
        let check = ReviewTicket::new(ticket.context);
        self.profiles.mobaxterm = ImportUi::Checking(check.clone());
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = executor.spawn(async move { preview_selected_file(&path, &[]) }).await;
            let _ = this.update_in(cx, |this, window, cx| {
                if !matches!(&this.profiles.mobaxterm, ImportUi::Checking(current) if current.matches(&check)) { return; }
                this.profiles.mobaxterm = ImportUi::Idle;
                if this.profile_test_context(window) != Some(check.context) || !this.profiles.selection_idle() { cx.notify(); return; }
                let Some(store) = this.profiles.store.as_ref() else { cx.notify(); return; };
                let Ok(mut preview) = result else {
                    this.profiles.message = Some(UiMessage::MobaRecheckFailed.text(locale).into()); cx.notify(); return;
                };
                preview.reconcile_existing(&store.search(""));
                if !current_row(&preview, digest, &review_row) {
                    this.profiles.message = Some(UiMessage::MobaSourceChanged.text(locale).into()); cx.notify(); return;
                }
                if let Some((draft, fields)) = ImportDraft::from_row(&review_row, check.context) {
                    let mut form = Form::new(fields, None, ProfileAuth::PrivateKey, false, window, cx);
                    form.mobaxterm = Some(draft);
                    this.profiles.form = Some(form);
                    this.profiles.pending_delete = None;
                    this.profiles.message = None;
                    cx.notify();
                }
            });
        }).detach();
        cx.notify();
    }
    pub(super) fn render_mobaxterm_import(&self, cx: &Context<Self>) -> Option<Div> {
        let locale = active(cx).effective;
        let state = &self.profiles.mobaxterm;
        let ticket = state.ticket()?.clone();
        let panel =
            div()
                .flex()
                .flex_col()
                .gap_2()
                .p_1()
                .child(
                    div()
                        .text_sm()
                        .child(UiMessage::MobaPreviewTitle.text(locale)),
                )
                .child(
                    Button::new("moba-import-cancel")
                        .small()
                        .ghost()
                        .label(UiMessage::MobaCancel.text(locale))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.cancel_mobaxterm_import(&ticket, cx)
                        })),
                );
        let ImportUi::Reviewing(review) = state else {
            return Some(panel.child(div().text_xs().child(
                if matches!(state, ImportUi::Choosing(_)) {
                    UiMessage::MobaChoosing.text(locale)
                } else {
                    UiMessage::MobaRechecking.text(locale)
                },
            )));
        };
        let summary = review.preview.summary;
        let eligible_count = review
            .preview
            .rows
            .iter()
            .filter(|row| eligible(row))
            .count();
        let page = review.page;
        let pages = review.pages();
        let previous = review.ticket.clone();
        let next = review.ticket.clone();
        let digest = review.preview.digest;
        Some(
            panel
                .child(
                    div().text_xs().child(
                        MobaText::Summary([
                            summary.total.to_string(),
                            summary.needs_input.to_string(),
                            eligible_count.to_string(),
                            summary.unsupported.to_string(),
                            summary.malformed.to_string(),
                            summary.source_conflicts.to_string(),
                            summary.existing_conflicts.to_string(),
                            encoding_text(review.preview.encoding, locale).to_string(),
                        ])
                        .text(locale),
                    ),
                )
                .child(
                    div()
                        .text_xs()
                        .child(UiMessage::MobaReviewGuard.text(locale)),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(
                            Button::new("moba-import-prev")
                                .small()
                                .ghost()
                                .label(UiMessage::MobaPreviousPage.text(locale))
                                .disabled(page == 0)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.page_mobaxterm_import(
                                        &previous,
                                        page,
                                        page.saturating_sub(1),
                                        window,
                                        cx,
                                    )
                                })),
                        )
                        .child(div().text_xs().child(format!("{} / {pages}", page + 1)))
                        .child(
                            Button::new("moba-import-next")
                                .small()
                                .ghost()
                                .label(UiMessage::MobaNextPage.text(locale))
                                .disabled(page + 1 >= pages)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.page_mobaxterm_import(&next, page, page + 1, window, cx)
                                })),
                        ),
                )
                .children(
                    review
                        .preview
                        .rows
                        .iter()
                        .skip(page * PAGE_SIZE)
                        .take(PAGE_SIZE)
                        .map(|row| {
                            let ticket = review.ticket.clone();
                            let expected = row.clone();
                            let kind = kind_text(row.kind, locale);
                            let code = row
                                .source_type_code
                                .map_or(String::new(), |v| format!("（{v}）"));
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .p_1()
                                .border_b_1()
                                .border_color(cx.theme().border)
                                .text_xs()
                                .child(
                                    div().child(
                                        MobaText::Row([
                                            row.line_number.to_string(),
                                            row.name
                                                .as_deref()
                                                .unwrap_or(UiMessage::MobaNoName.text(locale))
                                                .to_string(),
                                            kind.to_string(),
                                            code,
                                        ])
                                        .text(locale),
                                    ),
                                )
                                .children(row.folder.iter().map(|folder| {
                                    div().child(
                                        MobaText::SourceFolder([folder.to_string()]).text(locale),
                                    )
                                }))
                                .children(row.ssh.iter().map(|ssh| {
                                    div().child(format!(
                                        "{}@{}",
                                        ssh.username
                                            .as_deref()
                                            .unwrap_or(UiMessage::MobaMissingUser.text(locale)),
                                        ssh.address
                                    ))
                                }))
                                .child(div().child(match row.status {
                                    Status::NeedsInput if eligible(row) => {
                                        UiMessage::MobaNeedsInput.text(locale)
                                    }
                                    Status::NeedsInput => UiMessage::MobaRouteReview.text(locale),
                                    Status::Unsupported => UiMessage::MobaUnsupported.text(locale),
                                    Status::Malformed => UiMessage::MobaMalformed.text(locale),
                                }))
                                .children(duplicate_text(row.source_duplicate, locale).map(
                                    |text| {
                                        div().child(
                                            MobaText::SourceDuplicate([text.to_string()])
                                                .text(locale),
                                        )
                                    },
                                ))
                                .children(duplicate_text(row.existing_duplicate, locale).map(
                                    |text| {
                                        div().child(
                                            MobaText::ExistingDuplicate([text.to_string()])
                                                .text(locale),
                                        )
                                    },
                                ))
                                .children(
                                    row.notices
                                        .iter()
                                        .map(|&notice| div().child(notice_text(notice, locale))),
                                )
                                .children(row.requirements.iter().map(|&requirement| {
                                    div().child(requirement_text(requirement, locale))
                                }))
                                .when(eligible(row), |item| {
                                    item.child(
                                        Button::new(("moba-import-row", row.source_index))
                                            .small()
                                            .label(UiMessage::MobaCreateDraft.text(locale))
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.choose_mobaxterm_row(
                                                    &ticket, digest, &expected, window, cx,
                                                )
                                            })),
                                    )
                                })
                        }),
                ),
        )
    }
    pub(super) fn mobaxterm_import_button(&self, cx: &Context<Self>) -> Button {
        let locale = active(cx).effective;
        Button::new("profile-import-mobaxterm")
            .label(UiMessage::MobaImportButton.text(locale))
            .small()
            .disabled(self.profiles.store.is_none() || !self.profiles.selection_idle())
            .on_click(cx.listener(|this, _, window, cx| this.choose_mobaxterm_import(window, cx)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::test_profile_import_context;
    use std::fs;

    const PIN: &str = "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    fn fixture(dir: &tempfile::TempDir, content: &str) -> PathBuf {
        #[cfg(unix)]
        let root = dir.path().canonicalize().unwrap();
        #[cfg(windows)]
        let root = dir.path().to_path_buf();
        let path = root.join("synthetic.mxtsessions");
        fs::write(&path, content).unwrap();
        path
    }
    fn profile(label: &str, address: &str) -> Profile {
        Profile {
            label: label.into(),
            address: address.into(),
            user: "ops".into(),
            auth: ProfileAuth::Password,
            identity: None,
            host_key: PIN.into(),
            proxy: None,
            jump_profile_id: None,
            vault_password_ref: None,
            advanced: None,
            initial_dir: None,
        }
    }
    #[::core::prelude::v1::test]
    fn localized_mobaxterm_route_and_source_warnings_preserve_review_evidence() {
        for locale in [Locale::English, Locale::SimplifiedChinese] {
            assert_ne!(
                notice_text(Notice::GatewayNotImported, locale),
                notice_text(Notice::PrivateKeyReferenceNotImported, locale)
            );
            assert_ne!(
                error_text(PreviewError::FileChanged, locale),
                error_text(PreviewError::InvalidEncoding, locale)
            );
            let marker = "source:[label] 雪";
            let rendered = MobaText::DraftSource(["12".into(), marker.into()]).text(locale);
            assert!(rendered.contains("12") && rendered.contains(marker));
            let draft = ImportDraft {
                context: test_profile_import_context(1, 1),
                source_name: "source".into(),
                line: 12,
                must_rename: false,
                duplicate_target: false,
                had_key_reference: false,
                auth_selected: false,
            };
            let profile = profile("new", "host:22");
            let reject = draft.validate_save(&profile, true, locale).unwrap_err();
            assert_eq!(
                reject.to_string(),
                UiMessage::MobaDirectSaveOnly.text(locale)
            );
            let auth_reject = draft.validate_save(&profile, false, locale).unwrap_err();
            assert_eq!(
                auth_reject.to_string(),
                UiMessage::MobaAuthRequired.text(locale)
            );
        }
    }
    #[::core::prelude::v1::test]
    fn mobaxterm_ui_nonce_scope_digest_and_source_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = fixture(&dir, "[Bookmarks]\nA=#109#0%host%22%ops\n");
        let preview = preview_selected_file(&path, &[]).unwrap();
        let row = preview.rows[0].clone();
        let digest = preview.digest;
        let context = test_profile_import_context(7, 1);
        let same_ticket = ReviewTicket::new(context);
        let replacement = ReviewTicket::new(context);
        let changed = test_profile_import_context(8, 1);
        let close = test_profile_import_context(7, 2);
        let review = Review {
            ticket: same_ticket.clone(),
            path: path.clone(),
            preview,
            page: 0,
        };
        assert!(review.row_matches(digest, &row));
        let state = ImportUi::Reviewing(Box::new(review));
        assert!(state.owns(&same_ticket) && state.matches_context(Some(context)));
        assert!(!state.owns(&replacement));
        assert!(
            !state.matches_context(Some(changed))
                && !state.matches_context(Some(close))
                && !state.matches_context(None)
        );
        assert!(!ImportUi::Idle.owns(&same_ticket));
        let checking = ImportUi::Checking(replacement.clone());
        assert!(!checking.owns(&same_ticket));
        let rechecked = preview_selected_file(&path, &[]).unwrap();
        assert!(current_row(&rechecked, digest, &row));
        fs::write(
            &path,
            "[Bookmarks]\nA=#109#0%host%22%ops\n; changed only bytes\n",
        )
        .unwrap();
        let changed_file = preview_selected_file(&path, &[]).unwrap();
        assert_eq!(changed_file.rows[0], row);
        assert!(!current_row(&changed_file, digest, &row));
        let (draft, _) = ImportDraft::from_row(&row, context).unwrap();
        assert!(draft.matches_context(Some(context)));
        assert!(
            !draft.matches_context(Some(changed))
                && !draft.matches_context(Some(close))
                && !draft.matches_context(None)
        );
    }
    #[::core::prelude::v1::test]
    fn mobaxterm_ui_unsupported_invalid_and_routed_rows_cannot_create_draft() {
        let dir = tempfile::tempdir().unwrap();
        let mut fields = vec![""; 20];
        fields[0] = "0";
        fields[1] = "host";
        fields[2] = "22";
        fields[3] = "ops";
        fields[8] = "gateway";
        let gateway = fields.join("%");
        fields[8] = "";
        fields[19] = "1";
        let path = fixture(
            &dir,
            &format!(
                "[Bookmarks]\nA=#109#99%host%22%ops\nTelnet=#98#1%host%23%ops\nBad=#109#0%%0%ops\nVia=#109#{gateway}\nProxy=#109#{}\nGood=#109#0%host%22%ops\n",
                fields.join("%")
            ),
        );
        let p = preview_selected_file(&path, &[]).unwrap();
        let ctx = test_profile_import_context(1, 1);
        assert_eq!(p.rows.len(), 6);
        for row in &p.rows[..5] {
            assert!(!eligible(row));
            assert!(ImportDraft::from_row(row, ctx).is_none());
        }
        assert!(eligible(&p.rows[5]));
    }
    #[::core::prelude::v1::test]
    fn mobaxterm_ui_explicit_auth_pin_rename_and_only_save() {
        let dir = tempfile::tempdir().unwrap();
        let mut fields = vec![""; 20];
        fields[0] = "0";
        fields[1] = "host";
        fields[2] = "22";
        fields[3] = "ops";
        fields[14] = "synthetic-private-key-ref";
        let path = fixture(
            &dir,
            &format!("[Bookmarks]\nExisting=#109#{}\n", fields.join("%")),
        );
        let mut preview = preview_selected_file(&path, &[]).unwrap();
        let original_row = preview.rows[0].clone();
        let existing = profile("Existing", "host:22");
        preview.reconcile_existing(&[&existing]);
        assert_eq!(preview.rows[0].existing_duplicate, Duplicate::ExactMetadata);
        assert_eq!(preview.summary.existing_conflicts, 1);
        assert!(!current_row(&preview, preview.digest, &original_row));
        let (mut draft, values) =
            ImportDraft::from_row(&preview.rows[0], test_profile_import_context(1, 1)).unwrap();
        assert!(draft.must_rename && draft.duplicate_target && draft.had_key_reference);
        assert!(!draft.auth_selected());
        assert_eq!(
            values,
            ["", "host:22", "ops", "", "", "", ""].map(str::to_owned)
        );
        let mut p = profile("New name", "host:22");
        assert!(
            draft
                .validate_save(&p, false, Locale::SimplifiedChinese)
                .is_err()
        );
        draft.choose_auth();
        p.host_key.clear();
        assert!(
            draft
                .validate_save(&p, false, Locale::SimplifiedChinese)
                .is_err()
        );
        p.host_key = PIN.into();
        p.label = "Existing".into();
        assert!(
            draft
                .validate_save(&p, false, Locale::SimplifiedChinese)
                .is_err()
        );
        p.label = "New name".into();
        assert!(
            draft
                .validate_save(&p, false, Locale::SimplifiedChinese)
                .is_ok()
        );
        assert!(
            draft
                .validate_save(&p, true, Locale::SimplifiedChinese)
                .is_err()
        );
        p.proxy = Some(Box::new(ProxyRoute {
            kind: ProxyKind::Socks5,
            address: "proxy:1080".into(),
            auth_mode: ProxyAuthMode::NoAuth,
        }));
        assert!(
            draft
                .validate_save(&p, false, Locale::SimplifiedChinese)
                .is_err()
        );
        p.proxy = None;
        p.auth = ProfileAuth::PrivateKey;
        p.identity = None;
        assert!(
            draft
                .validate_save(&p, false, Locale::SimplifiedChinese)
                .is_err()
        );
        preview.reconcile_existing(&[]);
        assert_eq!(preview.rows[0], original_row);
        assert_eq!(preview.summary.existing_conflicts, 0);
    }
    #[::core::prelude::v1::test]
    fn mobaxterm_ui_pagination_and_actual_profile_store_cas() {
        let dir = tempfile::tempdir().unwrap();
        let content = format!(
            "[Bookmarks]\n{}",
            (0..41)
                .map(|i| format!("Name{i}=#109#0%host{i}%22%ops\n"))
                .collect::<String>()
        );
        let path = fixture(&dir, &content);
        let preview = preview_selected_file(&path, &[]).unwrap();
        let review = Review {
            ticket: ReviewTicket::new(test_profile_import_context(1, 1)),
            path,
            preview,
            page: 2,
        };
        assert_eq!(review.pages(), 3);
        let row = review.preview.rows[40].clone();
        assert!(review.row_matches(review.preview.digest, &row));
        assert!(!review.row_matches(review.preview.digest, &review.preview.rows[0]));
        let (mut draft, fields) = ImportDraft::from_row(&row, review.ticket.context).unwrap();
        draft.choose_auth();
        let imported = profile(&fields[0], &fields[1]);
        assert!(
            draft
                .validate_save(&imported, false, Locale::SimplifiedChinese)
                .is_ok()
        );
        let db = dir.path().join("profiles.json");
        let mut competing = ProfileStore::at(db.clone()).unwrap();
        let mut stale = ProfileStore::at(db.clone()).unwrap();
        competing.insert(profile("Other", "other:22")).unwrap();
        assert!(stale.insert_in_group(imported.clone(), None).is_err());
        let mut fresh = ProfileStore::at(db.clone()).unwrap();
        assert_eq!(fresh.search("").len(), 1);
        fresh.insert_in_group(imported.clone(), None).unwrap();
        assert!(fresh.insert_in_group(imported, None).is_err());
        let persisted = ProfileStore::at(db.clone()).unwrap();
        assert_eq!(persisted.search("").len(), 2);
        assert_eq!(persisted.get("Other").unwrap().address, "other:22");
        assert_eq!(persisted.get("Name40").unwrap().address, "host40:22");
    }
}
