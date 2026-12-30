//! MobaXterm 只读预览 → 单项原生新建表单。导入过程没有连接或保存入口。
use super::*;
use crate::workspace::ProfileTestContext;
use gpui_kit::component::ActiveTheme;
use session_core::mobaxterm_import::{
    Duplicate, Encoding, Notice, Preview, PreviewError, Requirement, Row, SessionKind,
    SourceDigest, Status, preview_selected_file,
};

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
    pub(super) fn validate_save(&self, profile: &Profile, connect: bool) -> io::Result<()> {
        let reject = |message| io::Error::new(io::ErrorKind::InvalidInput, message);
        if connect
            || profile.proxy.is_some()
            || profile.jump_profile_id.is_some()
            || profile.vault_password_ref.is_some()
        {
            return Err(reject(
                "导入草稿只允许仅保存直连配置；不会连接或设置其他路由。",
            ));
        }
        if !self.auth_selected {
            return Err(reject("请明确选择 SSH 认证方式。"));
        }
        if self.must_rename && (profile.label.is_empty() || profile.label == self.source_name) {
            return Err(reject(
                "检测到同名或相同元数据，请明确填写不同的新连接名称。",
            ));
        }
        profile.validate()
    }
    pub(super) fn explanation(&self) -> Div {
        div().flex().flex_col().gap_1().child(div().text_sm().child("MobaXterm 单项新建草稿（未保存）"))
            .child(div().text_xs().child(format!("来源第 {} 行：{}。仅保存可见的连接配置；不会导入认证材料、执行命令、进行连接测试或自动连接。", self.line, self.source_name)))
            .when(self.must_rename, |panel| panel.child(div().text_xs().child("来源或现有配置存在同名/相同元数据，请明确填写不同的新名称。")))
            .when(self.duplicate_target, |panel| panel.child(div().text_xs().child("已发现相同目标；仅在确实需要独立新配置时保存。")))
            .when(self.had_key_reference, |panel| panel.child(div().text_xs().child("原记录包含私钥引用；不会使用原路径。如果选择私钥认证，请重新填写本地私钥路径。")))
            .child(div().text_xs().child("必须明确选择认证方式并从可信独立渠道获得 SHA256 主机指纹。"))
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
fn error_text(error: PreviewError) -> &'static str {
    match error {
        PreviewError::InvalidPath => "请选择绝对普通 .mxtsessions 或 .ini 文件。",
        PreviewError::UnsafeFile => "不支持链接、重解析点或特殊文件，请选择普通文件。",
        PreviewError::Unavailable => "无法安全读取所选文件。",
        PreviewError::FileChanged => "所选文件在读取时发生变化，请重新预览。",
        PreviewError::Limit => "文件超出预览资源限制，请选择较小的会话导出文件。",
        PreviewError::InvalidEncoding => "文件编码无效或不受支持。",
        PreviewError::NoSessions => "没有找到 MobaXterm Bookmark 会话。",
    }
}
fn kind_text(kind: SessionKind) -> &'static str {
    match kind {
        SessionKind::Ssh => "SSH",
        SessionKind::Telnet => "Telnet",
        SessionKind::Rdp => "RDP",
        SessionKind::Vnc => "VNC",
        SessionKind::Sftp => "SFTP",
        SessionKind::Serial => "串口",
        SessionKind::Wsl => "WSL",
        SessionKind::Other => "未知/其他协议",
    }
}
fn encoding_text(encoding: Encoding) -> &'static str {
    match encoding {
        Encoding::Utf8 => "UTF-8",
        Encoding::Utf16Le => "UTF-16 LE",
        Encoding::Utf16Be => "UTF-16 BE",
        Encoding::Windows1252 => "Windows-1252 兼容解码",
    }
}
fn duplicate_text(duplicate: Duplicate) -> Option<&'static str> {
    match duplicate {
        Duplicate::None => None,
        Duplicate::SameTarget => Some("目标可能重复，需核对"),
        Duplicate::SameName => Some("同名，必须改名"),
        Duplicate::ExactMetadata => Some("相同连接元数据，必须改名"),
    }
}
fn notice_text(notice: Notice) -> &'static str {
    match notice {
        Notice::InvalidRecord => "记录格式无效",
        Notice::InvalidName => "名称无效",
        Notice::InvalidFolder => "来源目录标签无效",
        Notice::InvalidHost => "地址无效",
        Notice::InvalidPort => "端口无效",
        Notice::InvalidUsername => "用户名无效",
        Notice::FieldLimit => "字段超出限制",
        Notice::UnsupportedProtocol => "本导入入口暂不支持此协议",
        Notice::PrivateKeyReferenceNotImported => "原私钥路径未导入",
        Notice::CurrentDrivePlaceholder => "原路径含盘符占位符，未展开",
        Notice::StartupCommandNotImported => "原启动命令不导入或执行",
        Notice::GatewayNotImported => "原 SSH 跳板/网关不支持导入，已阻止直连",
        Notice::ProxyNotImported => "原代理不支持导入，已阻止直连",
        Notice::X11NotImported => "原 X11 转发不导入",
    }
}
fn requirement_text(requirement: Requirement) -> &'static str {
    match requirement {
        Requirement::Username => "需填写 SSH 用户名",
        Requirement::TrustedHostFingerprint => "需可信主机指纹",
        Requirement::AuthenticationChoice => "需明确选择认证方式",
        Requirement::SelectPrivateKey => "选择私钥时须重新指定本地路径",
        Requirement::NetworkSettingsReview => "此路由需从普通新建入口手动审核",
    }
}

impl Workspace {
    pub(crate) fn poll_mobaxterm_import(&mut self, window: &Window, cx: &mut Context<Self>) {
        let context = self.profile_import_context(window);
        if !self.profiles.mobaxterm.idle() && !self.profiles.mobaxterm.matches_context(context) {
            self.profiles.mobaxterm = ImportUi::Idle;
            self.profiles.message = Some("导入预览已取消；请重新选择文件。".into());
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
            self.profiles.message = Some("导入草稿已取消；请重新选择文件。".into());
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
        self.profiles.mobaxterm = ImportUi::Choosing(ticket.clone());
        let selected = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("选择 MobaXterm 会话导出文件（.mxtsessions/.ini）".into()),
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
                            this.profiles.message = (!cancelled).then(|| "无法选择单个会话导出文件。".into());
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
                    Err(error) => this.profiles.message = Some(error_text(error).into()),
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
                    this.profiles.message = Some("无法再次核对来源文件，请重新预览。".into()); cx.notify(); return;
                };
                preview.reconcile_existing(&store.search(""));
                if !current_row(&preview, digest, &review_row) {
                    this.profiles.message = Some("来源文件或连接冲突已变化，请重新预览。".into()); cx.notify(); return;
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
        let state = &self.profiles.mobaxterm;
        let ticket = state.ticket()?.clone();
        let panel =
            div()
                .flex()
                .flex_col()
                .gap_2()
                .p_1()
                .child(div().text_sm().child("MobaXterm 导入预览"))
                .child(
                    Button::new("moba-import-cancel")
                        .small()
                        .ghost()
                        .label("取消")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.cancel_mobaxterm_import(&ticket, cx)
                        })),
                );
        let ImportUi::Reviewing(review) = state else {
            return Some(panel.child(div().text_xs().child(
                if matches!(state, ImportUi::Choosing(_)) {
                    "选择并读取会话文件…"
                } else {
                    "正在重新核对选中行与文件摘要…"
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
        Some(panel.child(div().text_xs().child(format!("共 {} 项；SSH 待补充 {}（可生成草稿 {eligible_count}）；不支持 {}；损坏 {}。来源内冲突 {}，现有冲突 {}。编码：{}。", summary.total, summary.needs_input, summary.unsupported, summary.malformed, summary.source_conflicts, summary.existing_conflicts, encoding_text(review.preview.encoding))))
            .child(div().text_xs().child("每次只生成一项新建草稿。不会保存、连接或导入原认证材料；原目录仅为标签。已配置跳板或代理的条目不可直接导入。"))
            .child(div().flex().items_center().gap_1()
                .child(Button::new("moba-import-prev").small().ghost().label("上一页").disabled(page == 0)
                    .on_click(cx.listener(move |this, _, window, cx| this.page_mobaxterm_import(&previous, page, page.saturating_sub(1), window, cx))))
                .child(div().text_xs().child(format!("{} / {pages}", page + 1)))
                .child(Button::new("moba-import-next").small().ghost().label("下一页").disabled(page + 1 >= pages)
                    .on_click(cx.listener(move |this, _, window, cx| this.page_mobaxterm_import(&next, page, page + 1, window, cx)))))
            .children(review.preview.rows.iter().skip(page * PAGE_SIZE).take(PAGE_SIZE).map(|row| {
                let ticket = review.ticket.clone();
                let expected = row.clone();
                let kind = kind_text(row.kind);
                let code = row.source_type_code.map_or(String::new(), |v| format!("（{v}）"));
                div().flex().flex_col().gap_1().p_1().border_b_1().border_color(cx.theme().border).text_xs()
                    .child(div().child(format!("第 {} 行 · {} · {kind}{code}", row.line_number, row.name.as_deref().unwrap_or("无有效名称"))))
                    .children(row.folder.iter().map(|folder| div().child(format!("来源目录：{folder}"))))
                    .children(row.ssh.iter().map(|ssh| div().child(format!("{}@{}", ssh.username.as_deref().unwrap_or("待填写用户"), ssh.address))))
                    .child(div().child(match row.status { Status::NeedsInput if eligible(row) => "需补充信息", Status::NeedsInput => "需人工检查路由，不可生成草稿", Status::Unsupported => "不支持", Status::Malformed => "记录无效" }))
                    .children(duplicate_text(row.source_duplicate).map(|text| div().child(format!("来源内：{text}"))))
                    .children(duplicate_text(row.existing_duplicate).map(|text| div().child(format!("现有连接：{text}"))))
                    .children(row.notices.iter().map(|&notice| div().child(notice_text(notice))))
                    .children(row.requirements.iter().map(|&requirement| div().child(requirement_text(requirement))))
                    .when(eligible(row), |item| item.child(Button::new(("moba-import-row", row.source_index)).small().label("生成新建草稿")
                        .on_click(cx.listener(move |this, _, window, cx| this.choose_mobaxterm_row(&ticket, digest, &expected, window, cx)))))
            })))
    }
    pub(super) fn mobaxterm_import_button(&self, cx: &Context<Self>) -> Button {
        Button::new("profile-import-mobaxterm")
            .label("MobaXterm 导入…")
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
            initial_dir: None,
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
        assert!(draft.validate_save(&p, false).is_err());
        draft.choose_auth();
        p.host_key.clear();
        assert!(draft.validate_save(&p, false).is_err());
        p.host_key = PIN.into();
        p.label = "Existing".into();
        assert!(draft.validate_save(&p, false).is_err());
        p.label = "New name".into();
        assert!(draft.validate_save(&p, false).is_ok());
        assert!(draft.validate_save(&p, true).is_err());
        p.proxy = Some(Box::new(ProxyRoute {
            kind: ProxyKind::Socks5,
            address: "proxy:1080".into(),
            auth_mode: ProxyAuthMode::NoAuth,
        }));
        assert!(draft.validate_save(&p, false).is_err());
        p.proxy = None;
        p.auth = ProfileAuth::PrivateKey;
        p.identity = None;
        assert!(draft.validate_save(&p, false).is_err());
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
        assert!(draft.validate_save(&imported, false).is_ok());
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
