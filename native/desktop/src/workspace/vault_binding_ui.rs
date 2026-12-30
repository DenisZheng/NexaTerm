//! Explicit persistent profile binding reviews. No plaintext, no authentication,
//! no implicit migration or retry. Existing one-shot vault launch stays separate.
use super::*;
use crate::workspace::ProfileTestContext;
use session_core::{
    profiles::{ReviewedVaultUnbind, ReviewedVaultUpgrade, VaultBindingReceipt},
    vault::VaultError,
    vault_worker::ReviewedBindingAttempt,
};

const PAGE: usize = 50;
struct Pick {
    token: Rc<()>,
    scope: ProfileTestContext,
    epoch: u64,
    metadata: SecretMetadata,
    page: usize,
}
struct Review {
    token: Rc<()>,
    scope: ProfileTestContext,
    operation: Reviewed,
}
enum Reviewed {
    Upgrade(Box<ReviewedVaultUpgrade>),
    Bind(Box<ReviewedBindingAttempt>),
    Unbind(Box<ReviewedVaultUnbind>),
}
struct BindingGate {
    id: u64,
    epoch: u64,
    panel: Rc<()>,
    scope: ProfileTestContext,
    expected: SavedProfile,
    revision: u64,
    retired: bool,
}
enum BindingResult {
    Applied(Box<VaultBindingReceipt>),
    Failed(VaultError),
    Cancelled,
    CommittedRetired,
    Unknown,
}
impl BindingGate {
    fn exact_bound(&self, bound: &VaultBindingReceipt) -> bool {
        bound.catalog_revision() == self.revision && bound.profile() == &self.expected
    }
    fn current(&self, snapshot: Snapshot, visible: bool) -> bool {
        visible
            && !self.retired
            && !snapshot.busy
            && snapshot.status == Status::Unlocked
            && snapshot.epoch == self.epoch
    }
    fn decide(&self, receipt: Receipt, snapshot: Snapshot, visible: bool) -> BindingResult {
        if receipt.id != self.id || receipt.epoch != self.epoch {
            return BindingResult::Unknown;
        }
        match receipt.outcome {
            Outcome::Completed(Applied::ProfileBound(bound)) => {
                if !self.exact_bound(&bound) {
                    return BindingResult::Unknown;
                }
                if self.current(snapshot, visible) {
                    BindingResult::Applied(bound)
                } else {
                    BindingResult::CommittedRetired
                }
            }
            Outcome::Completed(_) | Outcome::WorkerStopped => BindingResult::Unknown,
            Outcome::Failed(error) => BindingResult::Failed(error),
            Outcome::CancelledBeforeExecution | Outcome::Retired { committed: false } => {
                BindingResult::Cancelled
            }
            Outcome::Retired { committed: true } => BindingResult::CommittedRetired,
        }
    }
}
struct BindingPending {
    gate: BindingGate,
    task: Task,
}
#[derive(Default)]
pub(super) struct BindingUi {
    pick: Option<Pick>,
    review: Option<Review>,
    pending: Option<BindingPending>,
    pub(super) refresh_required: bool,
    bound_page: usize,
}
impl BindingUi {
    pub(super) fn busy(&self) -> bool {
        self.pending.is_some()
    }
    pub(super) fn blocks_new(&self) -> bool {
        self.pick.is_some() || self.review.is_some() || self.busy() || self.refresh_required
    }
    pub(super) fn has_current_review(&self) -> bool {
        self.pick.is_some()
            || self.review.is_some()
            || self.pending.as_ref().is_some_and(|p| !p.gate.retired)
    }
    pub(super) fn clear_metadata(&mut self) {
        self.pick = None;
        if self
            .review
            .as_ref()
            .is_some_and(|review| matches!(&review.operation, Reviewed::Bind(_)))
        {
            self.review = None;
        }
    }
    pub(super) fn retire(&mut self) -> bool {
        self.pick = None;
        self.review = None;
        if let Some(pending) = self.pending.as_mut() {
            let was_current = !pending.gate.retired;
            pending.gate.retired = true;
            pending.task.cancel();
            was_current
        } else {
            false
        }
    }
}
fn eligible(row: &SavedProfile) -> bool {
    row.profile.auth == ProfileAuth::Password
        && row.profile.proxy.is_none()
        && row.profile.jump_profile_id.is_none()
}
fn row_text(row: &SavedProfile) -> String {
    format!(
        "{} · {}@{}",
        row.profile.label.escape_debug(),
        row.profile.user.escape_debug(),
        row.profile.address.escape_debug()
    )
}
fn ref_text(reference: SecretRef) -> String {
    format!("ID {} · 修订 {}", reference.id_hex(), reference.revision())
}
fn page_limit(len: usize) -> usize {
    len.saturating_sub(1) / PAGE
}

impl Workspace {
    fn binding_scope(
        &self,
        panel: &Rc<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<ProfileTestContext> {
        if !self.vault_current(panel, window, cx) {
            return None;
        }
        Some(ProfileTestContext {
            window: window.window_handle().window_id(),
            tab: self.active_tab,
            owner: self.active_pane().map(Entity::entity_id),
            files_context: self.files_context,
            close_epoch: self.close_epoch,
        })
    }
    fn binding_base_idle(&self) -> bool {
        !self.vault_ui.busy()
            && !self.vault_ui.requires_ack
            && !self.vault_ui.bindings.refresh_required
            && self.vault_ui.draft.is_none()
            && self.vault_ui.launch.is_none()
            && self.vault_ui.connect_pick.is_none()
    }
    fn binding_new(&self) -> bool {
        self.binding_base_idle()
            && self.vault_ui.bindings.pick.is_none()
            && self.vault_ui.bindings.review.is_none()
    }
    fn begin_upgrade(&mut self, panel: &Rc<()>, window: &mut Window, cx: &mut Context<Self>) {
        if !self.binding_new() {
            return;
        }
        let Some(scope) = self.binding_scope(panel, window, cx) else {
            return;
        };
        match self
            .profiles
            .snapshot_profile_store()
            .and_then(|store| store.review_vault_upgrade())
        {
            Ok(ticket) => {
                self.vault_ui.bindings.review = Some(Review {
                    token: Rc::new(()),
                    scope,
                    operation: Reviewed::Upgrade(Box::new(ticket)),
                })
            }
            Err(error) => self.vault_ui.notice = Some(error.to_string()),
        }
        cx.notify();
    }
    pub(super) fn begin_binding_pick(
        &mut self,
        panel: &Rc<()>,
        epoch: u64,
        metadata: SecretMetadata,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.binding_new()
            || metadata.reference.kind() != SecretKind::SshPassword
            || !self.vault_ui.exact_row(epoch, &metadata)
        {
            return;
        }
        let Some(scope) = self.binding_scope(panel, window, cx) else {
            return;
        };
        let snap = self.vault_ui.snapshot();
        if snap.status != Status::Unlocked
            || snap.epoch != epoch
            || self
                .profiles
                .snapshot_profile_store()
                .ok()
                .and_then(|store| store.vault_catalog_revision())
                .is_none()
        {
            return;
        }
        self.vault_ui.bindings.pick = Some(Pick {
            token: Rc::new(()),
            scope,
            epoch,
            metadata,
            page: 0,
        });
        cx.notify();
    }
    fn select_binding_profile(
        &mut self,
        panel: &Rc<()>,
        token: &Rc<()>,
        selected: SavedProfile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.binding_base_idle() {
            return;
        }
        let scope = self.binding_scope(panel, window, cx);
        let Some(pick) = self
            .vault_ui
            .bindings
            .pick
            .as_ref()
            .filter(|p| Rc::ptr_eq(&p.token, token))
        else {
            return;
        };
        if scope != Some(pick.scope)
            || !eligible(&selected)
            || selected.profile.vault_password_ref.as_deref() == Some(&pick.metadata.reference)
            || !self.vault_ui.exact_row(pick.epoch, &pick.metadata)
        {
            self.vault_ui.bindings.pick = None;
            cx.notify();
            return;
        }
        let pick = self
            .vault_ui
            .bindings
            .pick
            .take()
            .expect("exact binding picker");
        let attempt = (|| {
            let store = self.profiles.snapshot_profile_store().ok()?;
            self.vault_ui
                .worker
                .as_ref()?
                .review_profile_binding(store, &selected, pick.epoch, pick.metadata)
                .ok()
        })();
        if let Some(ticket) = attempt {
            self.vault_ui.bindings.review = Some(Review {
                token: Rc::new(()),
                scope: pick.scope,
                operation: Reviewed::Bind(Box::new(ticket)),
            });
        } else {
            self.vault_ui.notice = Some("连接配置或凭据审核已变化，未写入；请重新选择。".into());
        }
        cx.notify();
    }
    /// Launch the existing parked/measured one-shot route from an exact bound
    /// metadata row. This only opens review; no socket until pane confirmation.
    fn open_bound_review(
        &mut self,
        panel: &Rc<()>,
        page: usize,
        selected: SavedProfile,
        metadata: SecretMetadata,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.binding_new()
            || self.vault_ui.bindings.bound_page != page
            || self.binding_scope(panel, window, cx).is_none()
            || selected.profile.vault_password_ref.as_deref() != Some(&metadata.reference)
        {
            return;
        }
        let snapshot = self.vault_ui.snapshot();
        if snapshot.status != Status::Unlocked
            || !self.vault_ui.exact_row(snapshot.epoch, &metadata)
        {
            return;
        }
        self.pick_vault_connection(panel, snapshot.epoch, metadata, window, cx);
        if let Some(token) = self.vault_ui.connect_pick.as_ref().map(|p| p.token.clone()) {
            self.open_vault_pane(panel, &token, selected, window, cx);
        }
    }
    fn begin_unbind(
        &mut self,
        panel: &Rc<()>,
        page: usize,
        selected: SavedProfile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.binding_new() || self.vault_ui.bindings.bound_page != page {
            return;
        }
        let Some(scope) = self.binding_scope(panel, window, cx) else {
            return;
        };
        match self
            .profiles
            .snapshot_profile_store()
            .and_then(|store| store.review_vault_unbind(&selected))
        {
            Ok(ticket) => {
                self.vault_ui.bindings.review = Some(Review {
                    token: Rc::new(()),
                    scope,
                    operation: Reviewed::Unbind(Box::new(ticket)),
                })
            }
            Err(error) => self.vault_ui.notice = Some(error.to_string()),
        }
        cx.notify();
    }
    fn cancel_binding_review(
        &mut self,
        panel: &Rc<()>,
        token: &Rc<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.vault_panel_current(panel, window, cx) {
            return;
        }
        if self
            .vault_ui
            .bindings
            .review
            .as_ref()
            .is_some_and(|r| Rc::ptr_eq(&r.token, token))
        {
            self.vault_ui.bindings.review = None;
            self.vault_ui.notice = Some("审核已取消，未写入连接配置。".into());
            cx.notify();
        } else if self
            .vault_ui
            .bindings
            .pick
            .as_ref()
            .is_some_and(|p| Rc::ptr_eq(&p.token, token))
        {
            self.vault_ui.bindings.pick = None;
            cx.notify();
        }
    }
    fn confirm_binding_review(
        &mut self,
        panel: &Rc<()>,
        token: &Rc<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.binding_base_idle() {
            return;
        }
        let scope = self.binding_scope(panel, window, cx);
        let Some(review) = self
            .vault_ui
            .bindings
            .review
            .as_ref()
            .filter(|r| Rc::ptr_eq(&r.token, token))
        else {
            return;
        };
        if scope != Some(review.scope) {
            self.vault_ui.bindings.review = None;
            cx.notify();
            return;
        }
        let review = self.vault_ui.bindings.review.take().expect("exact review");
        match review.operation {
            Reviewed::Upgrade(ticket) => {
                match self
                    .profiles
                    .vault_profile_store_mut()
                    .and_then(|store| store.enable_reviewed_vault_bindings(*ticket))
                {
                    Ok(revision) => {
                        self.vault_ui.notice = Some(format!(
                            "已明确启用 V6（修订 {revision}）；没有绑定任何凭据。旧版本不能读取 V6。"
                        ))
                    }
                    Err(error) => {
                        self.vault_ui.bindings.refresh_required = true;
                        self.vault_ui.notice =
                            Some(format!("升级未获确认：{error}。请明确重新读取连接配置。"));
                    }
                }
            }
            Reviewed::Unbind(ticket) => {
                match self
                    .profiles
                    .vault_profile_store_mut()
                    .and_then(|store| store.unbind_vault_password(*ticket))
                {
                    Ok(receipt) => {
                        self.vault_ui.bindings.bound_page = 0;
                        self.vault_ui.notice = Some(format!(
                            "已解除 {} 的关联（修订 {}）。未删除凭据，之后仅手动密码登录，不会自动连接。",
                            receipt.profile().profile.label.escape_debug(),
                            receipt.catalog_revision()
                        ))
                    }
                    Err(error) => {
                        self.vault_ui.bindings.refresh_required = true;
                        self.vault_ui.notice =
                            Some(format!("解除未获确认：{error}。请明确重新读取连接配置。"));
                    }
                }
            }
            Reviewed::Bind(ticket) => {
                let snapshot = self.vault_ui.snapshot();
                let epoch = ticket.epoch();
                if snapshot.epoch != epoch
                    || snapshot.status != Status::Unlocked
                    || !self.vault_ui.exact_row(epoch, ticket.metadata())
                {
                    self.vault_ui.notice = Some("凭据选择已退役，未写入；请重新解锁审核。".into());
                    cx.notify();
                    return;
                }
                let Some(revision) = ticket.catalog_revision().checked_add(1) else {
                    self.vault_ui.notice = Some("配置修订号已耗尽，未写入。".into());
                    cx.notify();
                    return;
                };
                let mut expected = ticket.profile().clone();
                expected.profile.vault_password_ref = Some(Box::new(ticket.metadata().reference));
                let Some(worker) = self.vault_ui.worker.as_ref() else {
                    return;
                };
                match worker.submit(epoch, Operation::BindProfile(ticket)) {
                    Ok(task) => {
                        self.vault_ui.bindings.pending = Some(BindingPending {
                            gate: BindingGate {
                                id: task.id(),
                                epoch: task.epoch(),
                                panel: panel.clone(),
                                scope: review.scope,
                                expected,
                                revision,
                                retired: false,
                            },
                            task,
                        });
                        self.vault_ui.notice =
                            Some("后台保存关联中；锁定/关闭需等待明确回执。".into());
                    }
                    Err(error) => {
                        self.vault_ui.notice =
                            Some(format!("关联未获准（{error:?}），未写入；请重新审核。"))
                    }
                }
            }
        }
        cx.notify();
    }
    fn refresh_binding_catalog(
        &mut self,
        panel: &Rc<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.binding_scope(panel, window, cx).is_none()
            || self.vault_ui.busy()
            || self.vault_ui.requires_ack
            || self.vault_ui.draft.is_some()
            || self.vault_ui.launch.is_some()
            || self.vault_ui.connect_pick.is_some()
            || self.vault_ui.bindings.pick.is_some()
            || self.vault_ui.bindings.review.is_some()
        {
            return;
        }
        match self
            .profiles
            .vault_profile_store_mut()
            .and_then(|store| store.reload_current_catalog())
        {
            Ok(()) => {
                self.vault_ui.bindings.refresh_required = false;
                self.vault_ui.bindings.bound_page = 0;
                self.vault_ui.notice =
                    Some("已重新读取当前连接配置；不据此声称先前操作成功，不会自动重试。".into());
            }
            Err(error) => {
                self.vault_ui.bindings.refresh_required = true;
                self.vault_ui.notice = Some(format!(
                    "无法重新读取连接配置：{error}。请退出并重新打开应用；不继续使用旧配置。"
                ));
            }
        }
        cx.notify();
    }
    pub(super) fn poll_bindings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Independent from CRUD receipt lanes and from the terminal launch.
        let panel = self.vault_ui.panel.clone();
        let scope = panel
            .as_ref()
            .and_then(|panel| self.binding_scope(panel, window, cx));
        if self
            .vault_ui
            .bindings
            .pick
            .as_ref()
            .is_some_and(|p| scope != Some(p.scope))
            || self
                .vault_ui
                .bindings
                .review
                .as_ref()
                .is_some_and(|r| scope != Some(r.scope))
        {
            self.vault_ui.bindings.pick = None;
            self.vault_ui.bindings.review = None;
            cx.notify();
        }
        if self.vault_ui.bindings.pending.as_ref().is_some_and(|p| {
            !p.gate.retired
                && (scope != Some(p.gate.scope)
                    || panel
                        .as_ref()
                        .is_none_or(|token| !Rc::ptr_eq(token, &p.gate.panel)))
        }) {
            self.vault_ui.request_lock();
            cx.notify();
        }
        let Some(receipt) = self
            .vault_ui
            .bindings
            .pending
            .as_mut()
            .and_then(|p| p.task.poll())
        else {
            return;
        };
        let pending = self
            .vault_ui
            .bindings
            .pending
            .take()
            .expect("exact binding task");
        let visible = scope == Some(pending.gate.scope)
            && panel
                .as_ref()
                .is_some_and(|token| Rc::ptr_eq(token, &pending.gate.panel));
        match pending
            .gate
            .decide(receipt, self.vault_ui.snapshot(), visible)
        {
            BindingResult::Applied(bound) => {
                match self.profiles.vault_profile_store_mut().and_then(|store|store.reload_verified_vault_binding(&bound)){
                    Ok(())=>{self.vault_ui.bindings.refresh_required=false;self.vault_ui.bindings.bound_page=0;self.vault_ui.notice=Some(format!("已保存 {} 的精确凭据关联（配置修订 {}）；未连接任何主机。",bound.profile().profile.label.escape_debug(),bound.catalog_revision()));}
                    Err(error)=>self.binding_unknown(format!("关联已收到提交回执，但当前配置随后变化/无法核验：{error}。请知悉并明确重新读取。")),
                }
            }
            BindingResult::Failed(error) => {
                if error == VaultError::ProfileChanged {
                    self.vault_ui.bindings.refresh_required = true;
                }
                self.vault_ui.notice =
                    Some(format!("关联未完成：{error}。未收到成功回执，不自动重试。"));
            }
            BindingResult::Cancelled => {
                self.vault_ui.notice = Some("关联审核已取消，未收到已提交回执。".into())
            }
            BindingResult::CommittedRetired => self.binding_unknown(
                "关联已提交但审核已退役；请知悉并明确重新读取实际配置，不自动重试。".into(),
            ),
            BindingResult::Unknown => self.binding_unknown(
                "关联回执未知或不匹配；请知悉并明确重新读取实际配置，勿直接重试。".into(),
            ),
        }
        cx.notify();
    }
    fn binding_unknown(&mut self, message: String) {
        self.vault_ui.request_lock();
        self.vault_ui.bindings.refresh_required = true;
        self.vault_ui.requires_ack = true;
        self.vault_ui.notice = Some(message);
    }

    pub(super) fn render_binding_section(&self, panel: &Rc<()>, cx: &Context<Self>) -> AnyElement {
        let state = &self.vault_ui.bindings;
        let store = self.profiles.snapshot_profile_store().ok();
        let revision = store.and_then(|store| store.vault_catalog_revision());
        let profiles = store
            .map(|store| store.search_records(""))
            .unwrap_or_default();
        let new_allowed = self.binding_new();
        let mut root=div().flex().flex_col().gap_1().border_b_1().p_1()
            .child(div().text_sm().child("保存的 SSH 凭据关联"))
            .child(div().text_xs().child("仅保存精确凭据 ID/修订；每次登录仍需解锁并明确审核，不会静默改用新凭据或普通密码。"));
        if state.refresh_required {
            let panel = panel.clone();
            root = root
                .child(
                    div().text_xs().child(
                        "需要重新读取实际连接配置；不能继续使用旧配置。可退出并重新打开应用。",
                    ),
                )
                .child(
                    Button::new("vault-refresh-catalog")
                        .xsmall()
                        .label("重新读取实际连接配置")
                        .disabled(self.vault_ui.busy() || self.vault_ui.requires_ack)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.refresh_binding_catalog(&panel, window, cx)
                        })),
                );
            return root.into_any_element();
        }
        let refresh_panel = panel.clone();
        root = root.child(
            Button::new("vault-catalog-refresh-manual")
                .xsmall()
                .label("重新读取连接配置")
                .disabled(!new_allowed || store.is_none())
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.refresh_binding_catalog(&refresh_panel, window, cx)
                })),
        );
        match revision {
            None => {
                let panel = panel.clone();
                let has_eligible = profiles.iter().any(|row| eligible(row));
                root=root.child(div().text_xs().child("当前仍为 V5。只有明确升级才启用保存关联；旧版本应用不能读取 V6。如需回退，请在无写入时另存升级前的 V5 配置；回退不包含升级后的更改。"))
                    .child(Button::new("vault-enable-v6").xsmall().label("审核启用 V6…").disabled(!new_allowed||!has_eligible).on_click(cx.listener(move|this,_,window,cx|this.begin_upgrade(&panel,window,cx))));
                if !has_eligible {
                    root =
                        root.child(div().text_xs().child(
                            "先保存至少一个直连 SSH 密码连接；不会迁移空配置或私钥/代理连接。",
                        ));
                }
            }
            Some(revision) => {
                root = root.child(div().text_xs().child(format!("V6 · 配置修订 {revision}")));
                let rows: Vec<_> = profiles
                    .iter()
                    .copied()
                    .filter(|row| row.profile.vault_password_ref.is_some())
                    .collect();
                let page = state.bound_page.min(page_limit(rows.len()));
                let pages = page_limit(rows.len());
                root = root
                    .child(
                        div()
                            .text_xs()
                            .child(format!("已保存关联 {} 条", rows.len())),
                    )
                    .children(rows.iter().skip(page * PAGE).take(PAGE).map(|row| {
                        let row = (*row).clone();
                        let reference = *row
                            .profile
                            .vault_password_ref
                            .as_deref()
                            .expect("bound row");
                        let panel = panel.clone();let launch_panel=panel.clone();let launch_row=row.clone();
                        let snapshot=self.vault_ui.snapshot();
                        let current_metadata=(snapshot.status==Status::Unlocked && self.vault_ui.rows_epoch==Some(snapshot.epoch)).then(||self.vault_ui.rows.iter().find(|m|m.reference==reference).cloned()).flatten();
                        let status = if snapshot.status != Status::Unlocked || self.vault_ui.rows_epoch != Some(snapshot.epoch) {
                            "未核验（未解锁或元数据未刷新）"
                        } else if current_metadata.is_some() {"当前元数据列表含此精确引用（登录时仍重新核验）"}
                        else {"当前元数据列表无此引用（可能已替换/删除或不同凭据库）；必须明确换绑或解绑"};
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .p_1()
                            .border_b_1()
                            .child(div().text_xs().child(row_text(&row)))
                            .child(div().text_xs().child(ref_text(reference)))
                            .child(div().text_xs().child(status))
                            .children(current_metadata.map(|metadata|Button::new(format!("vault-bound-open-{}",launch_row.id.as_str())).xsmall().label("审核本次已绑定连接…").disabled(!new_allowed).on_click(cx.listener(move|this,_,window,cx|this.open_bound_review(&launch_panel,page,launch_row.clone(),metadata.clone(),window,cx)))))
                            .child(
                                Button::new(format!("vault-unbind-{}", row.id.as_str()))
                                    .xsmall()
                                    .label("解除关联…")
                                    .disabled(!new_allowed)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.begin_unbind(&panel, page, row.clone(), window, cx)
                                    })),
                            )
                    }));
                if pages > 0 {
                    let prev = panel.clone();
                    let next = panel.clone();
                    root = root.child(
                        div()
                            .flex()
                            .gap_1()
                            .child(
                                Button::new("vault-bound-prev")
                                    .xsmall()
                                    .label("上一页")
                                    .disabled(!new_allowed || page == 0)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if this.binding_new()
                                            && this.binding_scope(&prev, window, cx).is_some()
                                        {
                                            this.vault_ui.bindings.bound_page =
                                                page.saturating_sub(1);
                                            cx.notify();
                                        }
                                    })),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .child(format!("{} / {}", page + 1, pages + 1)),
                            )
                            .child(
                                Button::new("vault-bound-next")
                                    .xsmall()
                                    .label("下一页")
                                    .disabled(!new_allowed || page >= pages)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if this.binding_new()
                                            && this.binding_scope(&next, window, cx).is_some()
                                        {
                                            this.vault_ui.bindings.bound_page = page + 1;
                                            cx.notify();
                                        }
                                    })),
                            ),
                    );
                }
            }
        }
        if let Some(pick) = &state.pick {
            let rows: Vec<_> = profiles
                .iter()
                .copied()
                .filter(|row| {
                    eligible(row)
                        && row.profile.vault_password_ref.as_deref()
                            != Some(&pick.metadata.reference)
                })
                .collect();
            let page = pick.page.min(page_limit(rows.len()));
            let pages = page_limit(rows.len());
            let token = pick.token.clone();
            let cancel = token.clone();
            let cancel_panel = panel.clone();
            root = root
                .child(div().text_xs().child(format!(
                    "为 {} 选择要保存关联的连接；先审核，尚未写入。",
                    pick.metadata.label.escape_debug()
                )))
                .child(
                    Button::new("vault-bind-pick-cancel")
                        .xsmall()
                        .label("取消选择")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.cancel_binding_review(&cancel_panel, &cancel, window, cx)
                        })),
                )
                .children(rows.iter().skip(page * PAGE).take(PAGE).map(|row| {
                    let row = (*row).clone();
                    let token = token.clone();
                    let panel = panel.clone();
                    Button::new(format!("vault-bind-profile-{}", row.id.as_str()))
                        .xsmall()
                        .label(row_text(&row))
                        .disabled(!self.binding_base_idle())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.select_binding_profile(&panel, &token, row.clone(), window, cx)
                        }))
                }));
            if rows.is_empty() {
                root = root.child(div().text_xs().child("无可关联的保存直连密码连接。"));
            }
            if pages > 0 {
                let previous = token.clone();
                let next = token.clone();
                let p = panel.clone();
                let n = panel.clone();
                root =
                    root.child(
                        div()
                            .flex()
                            .gap_1()
                            .child(
                                Button::new("vault-bind-prev")
                                    .xsmall()
                                    .label("上一页")
                                    .disabled(page == 0)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if this.binding_scope(&p, window, cx).is_some()
                                            && let Some(pick) =
                                                this.vault_ui.bindings.pick.as_mut().filter(
                                                    |pick| Rc::ptr_eq(&pick.token, &previous),
                                                )
                                        {
                                            pick.page = page.saturating_sub(1);
                                            pick.token = Rc::new(());
                                            cx.notify();
                                        }
                                    })),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .child(format!("{} / {}", page + 1, pages + 1)),
                            )
                            .child(
                                Button::new("vault-bind-next")
                                    .xsmall()
                                    .label("下一页")
                                    .disabled(page >= pages)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if this.binding_scope(&n, window, cx).is_some()
                                            && let Some(pick) = this
                                                .vault_ui
                                                .bindings
                                                .pick
                                                .as_mut()
                                                .filter(|pick| Rc::ptr_eq(&pick.token, &next))
                                        {
                                            pick.page = page + 1;
                                            pick.token = Rc::new(());
                                            cx.notify();
                                        }
                                    })),
                            ),
                    );
            }
        }
        if let Some(review) = &state.review {
            let mut detail = div()
                .flex()
                .flex_col()
                .gap_1()
                .p_1()
                .border_1()
                .child(div().text_sm().child("明确审核（尚未写入）"));
            match &review.operation {
                Reviewed::Upgrade(ticket) => {
                    detail=detail.child(div().text_xs().child(format!("将 {} 条保存连接的目录升级为 V6，保留 ID、配置、分组和主题，不保存任何凭据关联。旧版 V5 应用不能读取新目录；解绑最后一个关联也不会降级。请在无写入时另存升级前的 V5 配置；旧版仅能恢复该快照，不包含后续更改。",ticket.profile_count())))
                        .child(div().text_xs().child("以后若要恢复 V6 已绑定凭据，需要同一静止状态的 profiles.json、加密凭据库 nexaterm-native-vault-v1.enc 及解锁能力。请在退出应用、无其他写入时另存对应文件；仅配置或普通导出不能恢复凭据，本操作不创建备份。"));
                }
                Reviewed::Bind(ticket) => {
                    let row = ticket.profile();
                    detail = detail
                        .child(div().text_xs().child(row_text(row)))
                        .child(div().text_xs().child(format!(
                            "可信指纹 {} · 配置修订 {}",
                            row.profile.host_key,
                            ticket.catalog_revision()
                        )))
                        .child(div().text_xs().child(
                            if let Some(old) = row.profile.vault_password_ref.as_deref() {
                                format!("原关联：{}（只替换引用，不删除旧凭据）", ref_text(*old))
                            } else {
                                "原关联：无".into()
                            },
                        ))
                        .child(div().text_xs().child(format!(
                            "新关联：{} · {}",
                            ticket.metadata().label.escape_debug(),
                            ref_text(ticket.metadata().reference)
                        )))
                        .child(div().text_xs().child(
                            "只保存精确引用，不认证、不连接；以后必须解锁并明确核对此主机。恢复关联需同一静止状态的配置和加密凭据库及解锁能力；仅配置或普通导出不足。",
                        ));
                }
                Reviewed::Unbind(ticket) => {
                    let row = ticket.profile();
                    detail=detail.child(div().text_xs().child(row_text(row))).child(div().text_xs().child(format!("可信指纹 {} · 配置修订 {}",row.profile.host_key,ticket.catalog_revision())))
                    .child(div().text_xs().child(format!("解除原关联：{}；不会删除凭据库记录，允许以后手动输入密码；不会自动连接。",ref_text(*row.profile.vault_password_ref.as_deref().expect("reviewed bound")))));
                }
            }
            let confirm = review.token.clone();
            let cancel = review.token.clone();
            let c = panel.clone();
            let d = panel.clone();
            root = root.child(
                detail.child(
                    div()
                        .flex()
                        .gap_1()
                        .child(
                            Button::new("vault-binding-confirm")
                                .xsmall()
                                .primary()
                                .label("确认此项写入")
                                .disabled(!self.binding_base_idle())
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.confirm_binding_review(&c, &confirm, window, cx)
                                })),
                        )
                        .child(
                            Button::new("vault-binding-cancel")
                                .xsmall()
                                .label("取消审核")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.cancel_binding_review(&d, &cancel, window, cx)
                                })),
                        ),
                ),
            );
        }
        root.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use session_core::profiles::{Profile, ProfileStore};
    use std::time::{Duration, Instant};
    fn receipt(task: &mut Task) -> Receipt {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(r) = task.poll() {
                return r;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    fn wait_locked(worker: &VaultWorker) -> u64 {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let snap = worker.snapshot();
            if snap.status == Status::Locked && !snap.busy {
                return snap.epoch;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    #[::core::prelude::v1::test]
    fn binding_gate_exact_real_metadata_receipt_and_current_owner_only() {
        let tmp = tempfile::tempdir().unwrap();
        let worker = VaultWorker::start(tmp.path().to_owned()).unwrap();
        let epoch = wait_locked(&worker);
        let mut task = worker
            .submit(
                epoch,
                Operation::Create(MasterPassword::from_string("synthetic master".into()).unwrap()),
            )
            .ok()
            .unwrap();
        assert!(matches!(
            receipt(&mut task).outcome,
            Outcome::Completed(Applied::Created)
        ));
        let mut task = worker
            .submit(
                epoch,
                Operation::Insert {
                    kind: SecretKind::SshPassword,
                    label: "fixture metadata".into(),
                    value: SecretValue::from_string("synthetic test credential".into()).unwrap(),
                },
            )
            .ok()
            .unwrap();
        let Outcome::Completed(Applied::Inserted(reference)) = receipt(&mut task).outcome else {
            panic!("fixture insert")
        };
        let mut store = ProfileStore::at(tmp.path().join("profiles.json")).unwrap();
        store
            .insert(Profile {
                label: "fixture".into(),
                address: "127.0.0.1:2222".into(),
                user: "fixture".into(),
                auth: ProfileAuth::Password,
                identity: None,
                host_key: session_core::Fingerprint::Sha256([7; 32]).to_string(),
                proxy: None,
                jump_profile_id: None,
                vault_password_ref: None,
                initial_dir: None,
            })
            .unwrap();
        let upgrade = store.review_vault_upgrade().unwrap();
        store.enable_reviewed_vault_bindings(upgrade).unwrap();
        let row = store.get_record("fixture").unwrap().clone();
        let ticket = worker
            .review_profile_binding(
                &store,
                &row,
                epoch,
                SecretMetadata {
                    reference,
                    label: "fixture metadata".into(),
                },
            )
            .unwrap();
        let revision = ticket.catalog_revision() + 1;
        let mut expected = row;
        expected.profile.vault_password_ref = Some(Box::new(reference));
        let mut task = worker
            .submit(epoch, Operation::BindProfile(Box::new(ticket)))
            .ok()
            .unwrap();
        let id = task.id();
        let r = receipt(&mut task);
        let Outcome::Completed(Applied::ProfileBound(bound)) = r.outcome else {
            panic!("fixture bind")
        };
        let scope = crate::workspace::test_profile_import_context(7, 3);
        let mut gate = BindingGate {
            id,
            epoch,
            panel: Rc::new(()),
            scope,
            expected,
            revision,
            retired: false,
        };
        let snap = worker.snapshot();
        assert!(gate.exact_bound(&bound));
        assert!(gate.current(snap, true));
        assert!(!gate.current(snap, false));
        assert!(!gate.current(
            Snapshot {
                epoch: epoch + 1,
                ..snap
            },
            true
        ));
        assert!(!gate.current(Snapshot { busy: true, ..snap }, true));
        gate.retired = true;
        assert!(!gate.current(snap, true));
        gate.retired = false;
        gate.revision += 1;
        assert!(!gate.exact_bound(&bound));
        gate.revision -= 1;
        let old = gate.expected.profile.label.clone();
        gate.expected.profile.label = "other".into();
        assert!(!gate.exact_bound(&bound));
        gate.expected.profile.label = old;
        assert!(matches!(
            gate.decide(
                Receipt {
                    id: id + 1,
                    epoch,
                    outcome: Outcome::WorkerStopped
                },
                snap,
                true
            ),
            BindingResult::Unknown
        ));
        assert!(matches!(
            gate.decide(
                Receipt {
                    id,
                    epoch,
                    outcome: Outcome::Completed(Applied::Listed(Vec::new()))
                },
                snap,
                true
            ),
            BindingResult::Unknown
        ));
        assert!(matches!(
            gate.decide(
                Receipt {
                    id,
                    epoch,
                    outcome: Outcome::Retired { committed: true }
                },
                snap,
                false
            ),
            BindingResult::CommittedRetired
        ));
        assert!(matches!(
            gate.decide(
                Receipt {
                    id,
                    epoch,
                    outcome: Outcome::Retired { committed: false }
                },
                snap,
                false
            ),
            BindingResult::Cancelled
        ));
        assert!(matches!(
            gate.decide(
                Receipt {
                    id,
                    epoch,
                    outcome: Outcome::WorkerStopped
                },
                snap,
                true
            ),
            BindingResult::Unknown
        ));
        let BindingResult::Applied(bound) = gate.decide(
            Receipt {
                id,
                epoch,
                outcome: Outcome::Completed(Applied::ProfileBound(bound)),
            },
            snap,
            true,
        ) else {
            panic!("current receipt")
        };
        assert_eq!(store.vault_catalog_revision(), Some(1));
        store.reload_verified_vault_binding(&bound).unwrap();
        assert_eq!(store.vault_catalog_revision(), Some(2));
    }
    #[::core::prelude::v1::test]
    fn refresh_required_remains_blocking_after_ack_and_review_cancel_is_inert() {
        let mut state = BindingUi {
            refresh_required: true,
            ..Default::default()
        };
        assert!(state.blocks_new());
        assert!(!state.busy());
        assert!(!state.retire());
        assert!(state.blocks_new());
        state.refresh_required = false;
        assert!(!state.blocks_new());
        let tmp = tempfile::tempdir().unwrap();
        let mut store = ProfileStore::at(tmp.path().join("profiles.json")).unwrap();
        store
            .insert(Profile {
                label: "fixture".into(),
                address: "127.0.0.1:2222".into(),
                user: "fixture".into(),
                auth: ProfileAuth::Password,
                identity: None,
                host_key: session_core::Fingerprint::Sha256([7; 32]).to_string(),
                proxy: None,
                jump_profile_id: None,
                vault_password_ref: None,
                initial_dir: None,
            })
            .unwrap();
        let review = store.review_vault_upgrade().unwrap();
        let scope = crate::workspace::test_profile_import_context(1, 1);
        state.review = Some(Review {
            token: Rc::new(()),
            scope,
            operation: Reviewed::Upgrade(Box::new(review)),
        });
        assert!(state.blocks_new());
        assert!(state.has_current_review());
        assert!(!state.retire());
        assert!(!state.blocks_new());
        assert_eq!(store.vault_catalog_revision(), None);
        assert_eq!(page_limit(0), 0);
        assert_eq!(page_limit(PAGE), 0);
        assert_eq!(page_limit(PAGE + 1), 1);
    }
}
