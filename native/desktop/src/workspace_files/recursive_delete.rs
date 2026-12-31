//! Files presentation of the core's opaque, owner-bound recursive-delete plan.
//! Neither a file row nor paging/review can publish a mutation.
use super::{
    FileState, FileTicket, delete_path_label, delete_prompt::DeletePrompt, receipt_action_live,
};
use crate::{
    localization::{self as i18n, FileText, UiMessage as M, file_text, tr},
    workspace::Workspace,
};
use gpui_kit::{
    component::{
        ActiveTheme, Disableable, Sizable,
        button::{Button, ButtonVariants},
    },
    prelude::FluentBuilder,
    *,
};
use session_core::profiles::ui_preferences::Locale;
use session_core::sftp::{
    Entry, Listing, TreeDeleteItem, TreeDeletePhase, TreeDeletePlan, TreeDeletePlanTask,
    TreeDeleteReceipt, TreeDeleteStatus, TreeDeleteTask,
};

const REVIEW_PAGE_SIZE: usize = 25;

#[derive(Clone)]
pub(super) struct TreeRequest {
    pub(super) ticket: FileTicket,
    pub(super) id: u64,
    pub(super) directory: String,
    pub(super) root: Entry,
}

impl TreeRequest {
    fn new(ticket: FileTicket, id: u64, listing: &Listing, root: &Entry) -> Option<Self> {
        if !root.is_dir
            || root.is_regular
            || root.modified.is_none()
            || listing
                .entries
                .iter()
                .filter(|e| e.path == root.path)
                .count()
                != 1
        {
            return None;
        }
        let prompt = DeletePrompt::new(ticket, id, listing, root)?;
        Some(Self {
            ticket,
            id,
            directory: prompt.directory,
            root: prompt.entry,
        })
    }

    fn matches(&self, ticket: FileTicket, id: u64, listing: &Listing) -> bool {
        self.ticket == ticket
            && self.id == id
            && self.directory == listing.path
            && Self::new(ticket, id, listing, &self.root).is_some()
    }
}

#[derive(Default)]
struct ReviewPages {
    current: usize,
    furthest: usize,
}

impl ReviewPages {
    fn count(len: usize) -> usize {
        len.div_ceil(REVIEW_PAGE_SIZE).max(1)
    }

    fn change(&mut self, expected: usize, next: usize, len: usize) -> bool {
        if expected != self.current || next >= Self::count(len) || next.abs_diff(expected) != 1 {
            return false;
        }
        self.current = next;
        self.furthest = self.furthest.max(next);
        true
    }

    fn reviewed(&self, expected_page: usize, len: usize) -> bool {
        len > 0 && expected_page == self.current && self.furthest + 1 == Self::count(len)
    }

    fn rows(&self, items: &[TreeDeleteItem]) -> std::ops::Range<usize> {
        let start = (self.current * REVIEW_PAGE_SIZE).min(items.len());
        start..(start + REVIEW_PAGE_SIZE).min(items.len())
    }
}

pub(super) struct Review {
    request: TreeRequest,
    plan: TreeDeletePlan,
    pages: ReviewPages,
}

pub(super) struct Running {
    request: TreeRequest,
    task: TreeDeleteTask,
    status: TreeDeleteStatus,
    pages: ReviewPages,
    stop_requested: bool,
}

pub(super) struct Report {
    request: TreeRequest,
    items: Vec<TreeDeleteItem>,
    status: TreeDeleteStatus,
    pages: ReviewPages,
}

#[derive(Clone, Copy)]
struct ReceiptTicket {
    owner: EntityId,
    context: u64,
    id: u64,
    terminal: bool,
    page: usize,
}

pub(super) enum TreeDeleteUi {
    Planning(TreeRequest, TreeDeletePlanTask),
    Review(Review),
    Running(Running),
    Report(Report),
}

impl TreeDeleteUi {
    pub(super) fn request(&self) -> &TreeRequest {
        match self {
            Self::Planning(request, _) => request,
            Self::Review(review) => &review.request,
            Self::Running(running) => &running.request,
            Self::Report(report) => &report.request,
        }
    }

    pub(super) fn is_running(&self) -> bool {
        matches!(self, Self::Running(_))
    }
    pub(super) fn is_report(&self) -> bool {
        matches!(self, Self::Report(_))
    }

    fn matches_receipt(&self, ticket: ReceiptTicket) -> bool {
        self.request().id == ticket.id
            && self.request().ticket.owner == ticket.owner
            && match self {
                Self::Running(running) => !ticket.terminal && running.pages.current == ticket.page,
                Self::Report(report) => ticket.terminal && report.pages.current == ticket.page,
                _ => false,
            }
    }

    fn clear_report(slot: &mut Option<Self>, ticket: ReceiptTicket) -> bool {
        if slot
            .as_ref()
            .is_some_and(|state| state.matches_receipt(ticket))
            && matches!(slot, Some(Self::Report(report)) if report.pages.reviewed(ticket.page, report.items.len()))
        {
            *slot = None;
            true
        } else {
            false
        }
    }

    /// Retire read-only authority synchronously, but NEVER discard an accepted
    /// mutation's receiver or a terminal receipt. The core may already have
    /// started a publication; cancellation stops subsequent publications only.
    pub(super) fn retire(slot: &mut Option<Self>) -> bool {
        match slot {
            Some(Self::Planning(_, _)) | Some(Self::Review(_)) => {
                *slot = None;
                true
            }
            Some(Self::Running(running)) if !running.stop_requested => {
                running.task.cancel_remaining();
                running.stop_requested = true;
                true
            }
            _ => false,
        }
    }

    fn poll(slot: &mut Option<Self>, live: bool) -> TreePoll {
        let mut update = TreePoll::default();
        if !live {
            update.changed |= Self::retire(slot);
        }
        match slot {
            Some(Self::Planning(request, work)) => {
                if let Some(result) = work.poll() {
                    let request = request.clone();
                    *slot = match result {
                        Ok(plan) if plan.root() == request.root.path && !plan.expired() => {
                            Some(Self::Review(Review {
                                request,
                                plan,
                                pages: ReviewPages::default(),
                            }))
                        }
                        Ok(_) => {
                            update.message =
                                Some("目录清单已过期或目标不匹配，未发送删除。".into());
                            None
                        }
                        Err(error) => {
                            update.message = Some(format!("目录检查失败，未发送删除：{error}"));
                            None
                        }
                    };
                    update.changed = true;
                }
            }
            Some(Self::Review(review)) if review.plan.expired() => {
                *slot = None;
                update.message = Some("目录清单已过期，未发送删除；请重新检查。".into());
                update.changed = true;
            }
            Some(Self::Running(running)) => {
                let status = running.task.state();
                if running.status != status {
                    running.status = status;
                    update.changed = true;
                }
                if running.status.phase == TreeDeletePhase::Finished {
                    let report = Report {
                        request: running.request.clone(),
                        items: running.task.items().to_vec(),
                        status: running.status.clone(),
                        // Review the FINAL results from page one, not running states.
                        pages: ReviewPages::default(),
                    };
                    if report
                        .status
                        .receipts
                        .contains(&TreeDeleteReceipt::Complete)
                        && !report.status.receipts.contains(&TreeDeleteReceipt::Unknown)
                    {
                        update.refresh = Some((
                            report.request.ticket.generation,
                            report.request.directory.clone(),
                        ));
                    }
                    *slot = Some(Self::Report(report));
                    update.changed = true;
                }
            }
            _ => {}
        }
        update
    }
}

#[derive(Default)]
struct TreePoll {
    changed: bool,
    message: Option<String>,
    refresh: Option<(u64, String)>,
}

impl FileState {
    pub(super) fn poll_tree_delete(&mut self, live: bool) -> bool {
        let update = TreeDeleteUi::poll(&mut self.tree_delete, live);
        if let Some(message) = update.message {
            self.change_notice = Some(super::ChangeNotice::Message(message));
        }
        if let Some((generation, directory)) = update.refresh
            && self.generation == Some(generation)
            && self
                .listing
                .as_ref()
                .is_some_and(|listing| listing.path == directory)
        {
            self.refresh_after.insert(directory);
        }
        update.changed
    }
}

fn receipt_label(receipt: &TreeDeleteReceipt, locale: Locale) -> String {
    match receipt {
        TreeDeleteReceipt::Waiting => M::NotSent.text(locale).into(),
        TreeDeleteReceipt::Publishing => M::TreePublishing.text(locale).into(),
        TreeDeleteReceipt::Complete => M::ConfirmedSuccess.text(locale).into(),
        TreeDeleteReceipt::Rejected(error) => format!("{}: {error}", M::Rejected.text(locale)),
        TreeDeleteReceipt::Unknown => M::TreeUnknown.text(locale).into(),
        TreeDeleteReceipt::NotSent(reason) => format!("{}: {reason}", M::NotSent.text(locale)),
    }
}

impl Workspace {
    pub(super) fn tree_delete_can_start(&self, ticket: FileTicket) -> bool {
        // Same owner-wide destructive admission constraints as ninth batch.
        self.batch_delete_can_start(ticket)
    }

    pub(super) fn request_tree_delete(
        &mut self,
        ticket: FileTicket,
        root: &Entry,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pane) = self.ticket_pane(ticket, window, cx) else {
            return;
        };
        if !self.tree_delete_can_start(ticket) {
            self.editor_notice(
                ticket.owner,
                "请关闭本窗格编辑器/比较，等待传输及刷新结束并核对回执。编辑草稿不会自动丢弃。",
            );
            cx.notify();
            return;
        }
        let Some(files) = self.files.get_mut(&ticket.owner) else {
            return;
        };
        let Some(listing) = &files.listing else {
            return;
        };
        let Some(request) = TreeRequest::new(ticket, files.next_delete_id, listing, root) else {
            files.change_notice = Some(super::ChangeNotice::Message(
                "目录类型、路径或修改时间不确定；未发送删除。".into(),
            ));
            cx.notify();
            return;
        };
        files.next_delete_id = files
            .next_delete_id
            .checked_add(1)
            .expect("delete prompt ID exhausted");
        files.change_draft = None;
        files.delete_prompt = None;
        files.batch_delete_prompt = None;
        files.batch = None;
        files.change_notice = None;
        match pane
            .read(cx)
            .plan_delete_tree(&request.directory, &request.root)
        {
            Ok(task) => files.tree_delete = Some(TreeDeleteUi::Planning(request, task)),
            Err(error) => {
                files.change_notice = Some(super::ChangeNotice::Message(format!(
                    "无法检查目录，未发送删除：{error}"
                )))
            }
        }
        cx.notify();
    }

    pub(super) fn tree_delete_live(&self, ticket: FileTicket, window: &Window, cx: &App) -> bool {
        self.ticket_pane(ticket, window, cx).is_some()
            && !self.choosing_transfer_path
            && !self.documents.contains_key(&ticket.owner)
            && self
                .pending_editor
                .as_ref()
                .is_none_or(|pending| pending.owner() != ticket.owner)
            && !self
                .transfers
                .iter()
                .any(|row| row.owner == ticket.owner && !row.finished())
            && self.files.get(&ticket.owner).is_some_and(|files| {
                files.pending.is_none()
                    && files.refresh_after.is_empty()
                    && files.cwd_probe.is_none()
                    && files.comparison.is_none()
                    && files.change.is_none()
                    && files.delete_batch.is_none()
                    && files.tree_delete.as_ref().is_some_and(|state| {
                        files.listing.as_ref().is_some_and(|listing| {
                            let request = state.request();
                            request.matches(ticket, request.id, listing)
                        })
                    })
            })
            && {
                #[cfg(windows)]
                {
                    !self.external_copy_busy
                }
                #[cfg(not(windows))]
                {
                    true
                }
            }
    }

    fn review_action(
        &mut self,
        ticket: FileTicket,
        id: u64,
        expected: usize,
        next: usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if !self.tree_delete_live(ticket, window, cx) {
            return;
        }
        if let Some(files) = self.files.get_mut(&ticket.owner)
            && let Some(TreeDeleteUi::Review(review)) = &mut files.tree_delete
            && review.request.id == id
            && review.request.ticket == ticket
            && !review.plan.expired()
            && review
                .pages
                .change(expected, next, review.plan.items().len())
        {
            cx.notify();
        }
    }

    fn cancel_tree_review(
        &mut self,
        ticket: FileTicket,
        id: u64,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.ticket_pane(ticket, window, cx).is_none() {
            return;
        }
        if let Some(files) = self.files.get_mut(&ticket.owner)
            && files.tree_delete.as_ref().is_some_and(|state| {
                matches!(
                    state,
                    TreeDeleteUi::Planning(_, _) | TreeDeleteUi::Review(_)
                ) && state.request().ticket == ticket
                    && state.request().id == id
            })
        {
            TreeDeleteUi::retire(&mut files.tree_delete);
            files.change_notice = Some(super::ChangeNotice::Message(
                "目录检查已取消，未发送删除。".into(),
            ));
            cx.notify();
        }
    }

    fn confirm_tree_delete(
        &mut self,
        ticket: FileTicket,
        id: u64,
        page: usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if !self.tree_delete_live(ticket, window, cx) {
            return;
        }
        let Some(pane) = self.ticket_pane(ticket, window, cx) else {
            return;
        };
        let Some(files) = self.files.get_mut(&ticket.owner) else {
            return;
        };
        if !matches!(&files.tree_delete, Some(TreeDeleteUi::Review(review)) if
            review.request.ticket == ticket && review.request.id == id && !review.plan.expired()
                && review.pages.reviewed(page, review.plan.items().len()))
        {
            return;
        }
        let Some(TreeDeleteUi::Review(review)) = files.tree_delete.take() else {
            unreachable!("checked review")
        };
        let items = review.plan.items().to_vec();
        // Only this callback consumes the immutable plan. Even on admission
        // failure it is never reusable, and the exact items remain reviewable.
        files.tree_delete = Some(match pane.read(cx).delete_tree(review.plan) {
            Ok(task) => TreeDeleteUi::Running(Running {
                request: review.request,
                status: task.state(),
                task,
                pages: ReviewPages::default(),
                stop_requested: false,
            }),
            Err(error) => TreeDeleteUi::Report(Report {
                request: review.request,
                status: TreeDeleteStatus {
                    phase: TreeDeletePhase::Finished,
                    receipts: vec![TreeDeleteReceipt::NotSent(error.clone()); items.len()],
                    stop_reason: Some(error),
                },
                items,
                pages: ReviewPages::default(),
            }),
        });
        cx.notify();
    }

    fn receipt_live(&self, ticket: ReceiptTicket, window: &Window, cx: &App) -> bool {
        receipt_action_live(
            self.allows_file_action(),
            self.files_context,
            ticket.context,
            self.active_pane().map(Entity::entity_id),
            ticket.owner,
            self.panes().iter().any(|other| {
                other.entity_id() != ticket.owner
                    && other.read(cx).focus_handle().is_focused(window)
            }),
        ) && self
            .files
            .get(&ticket.owner)
            .and_then(|files| files.tree_delete.as_ref())
            .is_some_and(|state| state.matches_receipt(ticket))
    }

    fn receipt_page(
        &mut self,
        ticket: ReceiptTicket,
        next: usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if !self.receipt_live(ticket, window, cx) {
            return;
        }
        if let Some(state) = self
            .files
            .get_mut(&ticket.owner)
            .and_then(|files| files.tree_delete.as_mut())
        {
            let changed = match state {
                TreeDeleteUi::Running(running) => {
                    running
                        .pages
                        .change(ticket.page, next, running.task.items().len())
                }
                TreeDeleteUi::Report(report) => {
                    report.pages.change(ticket.page, next, report.items.len())
                }
                _ => false,
            };
            if changed {
                cx.notify();
            }
        }
    }

    fn tree_receipt_action(
        &mut self,
        ticket: ReceiptTicket,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if !self.receipt_live(ticket, window, cx) {
            return;
        }
        let Some(files) = self.files.get_mut(&ticket.owner) else {
            return;
        };
        let changed = if ticket.terminal {
            TreeDeleteUi::clear_report(&mut files.tree_delete, ticket)
        } else {
            TreeDeleteUi::retire(&mut files.tree_delete)
        };
        if changed {
            cx.notify();
        }
    }

    pub(super) fn render_tree_review(
        &self,
        ticket: FileTicket,
        files: &FileState,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let state = files.tree_delete.as_ref()?;
        if state.request().ticket != ticket {
            return None;
        }
        let id = state.request().id;
        let title = format!(
            "{}: {}",
            tr(cx, M::RecursiveDelete),
            delete_path_label(&state.request().root.path)
        );
        let directory = state.request().directory.clone();
        let mut panel = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(0.))
            .gap_1()
            .child(div().text_xs().truncate().child(title));
        match state {
            TreeDeleteUi::Planning(_, _) => {
                panel = panel.child(div().text_xs().child(tr(cx, M::TreeInspectOnly)));
            }
            TreeDeleteUi::Review(review) => {
                let items = review.plan.items();
                let dirs = items.iter().filter(|item| item.is_dir).count();
                let page = review.pages.current;
                let total = ReviewPages::count(items.len());
                panel = panel
                    .child(div().text_xs().child(file_text(
                        cx,
                        FileText::TreeDeleteReview {
                            files: items.len() - dirs,
                            dirs,
                            bytes: review.plan.total_bytes(),
                        },
                    )))
                    .child(div().text_xs().child(tr(cx, M::TreeReviewPolicy)))
                    .child(
                        div()
                            .id(("tree-review-paths", page))
                            .flex_1()
                            .min_h(px(0.))
                            .overflow_y_scroll()
                            .overflow_x_scroll()
                            .children(review.pages.rows(items).map(|i| {
                                let item = &items[i];
                                let kind = if item.is_dir {
                                    tr(cx, M::Directory).into()
                                } else {
                                    item.size.map_or_else(
                                        || tr(cx, M::FileSizeUnknown).into(),
                                        |size| format!("{} {size} B", tr(cx, M::File)),
                                    )
                                };
                                div().text_xs().whitespace_nowrap().child(format!(
                                    "{} {kind} {}",
                                    i + 1,
                                    delete_path_label(&item.path)
                                ))
                            })),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                Button::new("tree-review-prev")
                                    .label(tr(cx, M::PreviousPage))
                                    .xsmall()
                                    .disabled(page == 0)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.review_action(
                                            ticket,
                                            id,
                                            page,
                                            page.saturating_sub(1),
                                            window,
                                            cx,
                                        )
                                    })),
                            )
                            .child(div().text_xs().child(format!("{}/{}", page + 1, total)))
                            .child(
                                Button::new("tree-review-next")
                                    .label(tr(cx, M::NextPage))
                                    .xsmall()
                                    .disabled(page + 1 >= total)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.review_action(ticket, id, page, page + 1, window, cx)
                                    })),
                            ),
                    )
                    .child(
                        Button::new("tree-delete-confirm")
                            .label(tr(cx, M::ConfirmRecursiveDelete))
                            .danger()
                            .xsmall()
                            .disabled(
                                review.plan.expired() || !review.pages.reviewed(page, items.len()),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.confirm_tree_delete(ticket, id, page, window, cx)
                            })),
                    );
            }
            _ => return None,
        }
        Some(
            panel
                .child(
                    Button::new("tree-review-cancel")
                        .label(tr(cx, M::CancelInspectionBack))
                        .xsmall()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.cancel_tree_review(ticket, id, window, cx)
                        })),
                )
                .child(
                    Button::new("tree-review-refresh")
                        .label(tr(cx, M::CancelInspectionRefresh))
                        .xsmall()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            // Exact ticket and nonce before retiring read-only state;
                            // an old refresh callback must not cancel a newer review.
                            if this
                                .files
                                .get(&ticket.owner)
                                .and_then(|f| f.tree_delete.as_ref())
                                .is_some_and(|state| {
                                    matches!(
                                        state,
                                        TreeDeleteUi::Planning(_, _) | TreeDeleteUi::Review(_)
                                    ) && state.request().id == id
                                        && state.request().ticket == ticket
                                })
                            {
                                this.navigate(ticket, &directory, window, cx)
                            }
                        })),
                )
                .into_any_element(),
        )
    }

    pub(super) fn render_tree_receipt(
        &self,
        owner: EntityId,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let state = self.files.get(&owner)?.tree_delete.as_ref()?;
        let (items, status, pages, terminal, stop_requested) = match state {
            TreeDeleteUi::Running(running) => (
                running.task.items(),
                &running.status,
                &running.pages,
                false,
                running.stop_requested,
            ),
            TreeDeleteUi::Report(report) => (
                report.items.as_slice(),
                &report.status,
                &report.pages,
                true,
                false,
            ),
            _ => return None,
        };
        let request = state.request();
        let page = pages.current;
        let ticket = ReceiptTicket {
            owner,
            context: self.files_context,
            id: request.id,
            terminal,
            page,
        };
        let total = ReviewPages::count(items.len());
        let complete = status
            .receipts
            .iter()
            .filter(|r| **r == TreeDeleteReceipt::Complete)
            .count();
        let unknown = status.receipts.contains(&TreeDeleteReceipt::Unknown);
        let label = match status.phase {
            TreeDeletePhase::Queued => tr(cx, M::Queued),
            TreeDeletePhase::Rechecking => tr(cx, M::TreeRechecking),
            TreeDeletePhase::Running => tr(cx, M::TreeProcessing),
            TreeDeletePhase::Finished if terminal => tr(cx, M::FinalReceipt),
            TreeDeletePhase::Finished => tr(cx, M::WaitingFinalReceipt),
        };
        Some(
            div()
                .flex()
                .flex_col()
                .flex_none()
                .gap_1()
                .border_t_1()
                .border_color(cx.theme().border)
                .child(div().text_xs().truncate().child(format!(
                    "{} {label}: {}",
                    tr(cx, M::RecursiveDelete),
                    delete_path_label(&request.root.path)
                )))
                .child(div().text_xs().child(file_text(
                    cx,
                    FileText::TreeDeleteProgress {
                        complete,
                        total: items.len(),
                        generation: request.ticket.generation,
                    },
                )))
                .child(
                    div()
                        .id("tree-delete-original-parent")
                        .overflow_x_scroll()
                        .text_xs()
                        .whitespace_nowrap()
                        .child(format!(
                            "{} {}",
                            tr(cx, M::OriginalDirectory),
                            delete_path_label(&request.directory)
                        )),
                )
                .when(stop_requested, |panel| {
                    panel.child(div().text_xs().child(tr(cx, M::TreeStopPending)))
                })
                .when(unknown, |panel| {
                    panel.child(div().text_xs().child(tr(cx, M::TreeUnknownReview)))
                })
                .children(
                    status
                        .stop_reason
                        .as_ref()
                        .map(|reason| div().text_xs().child(reason.clone())),
                )
                .child(
                    div()
                        .id(("tree-delete-receipts", page))
                        .max_h(px(140.))
                        .overflow_y_scroll()
                        .overflow_x_scroll()
                        .children(pages.rows(items).map(|i| {
                            div().text_xs().whitespace_nowrap().child(format!(
                                "{} {}：{}",
                                i + 1,
                                delete_path_label(&items[i].path),
                                receipt_label(&status.receipts[i], i18n::active(cx).effective)
                            ))
                        })),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(
                            Button::new("tree-receipt-prev")
                                .label(tr(cx, M::PreviousPage))
                                .xsmall()
                                .disabled(page == 0)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.receipt_page(ticket, page.saturating_sub(1), window, cx)
                                })),
                        )
                        .child(div().text_xs().child(format!("{}/{}", page + 1, total)))
                        .child(
                            Button::new("tree-receipt-next")
                                .label(tr(cx, M::NextPage))
                                .xsmall()
                                .disabled(page + 1 >= total)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.receipt_page(ticket, page + 1, window, cx)
                                })),
                        ),
                )
                .child(
                    Button::new("tree-receipt-action")
                        .label(if terminal {
                            tr(cx, M::ClearAllReviewed)
                        } else {
                            tr(cx, M::StopRemainingWait)
                        })
                        .xsmall()
                        .disabled(if terminal {
                            !pages.reviewed(page, items.len())
                        } else {
                            stop_requested
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.tree_receipt_action(ticket, window, cx)
                        })),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[::core::prelude::v1::test]
    fn exact_request_rejects_changed_owner_context_generation_revision_nonce_and_root() {
        let ticket = FileTicket {
            owner: EntityId::from(7_u64),
            context: 2,
            generation: 3,
            revision: 4,
        };
        let root = Entry {
            name: "tree".into(),
            path: "/work/tree".into(),
            is_dir: true,
            is_regular: false,
            size: None,
            modified: Some(8),
        };
        let listing = Listing {
            path: "/work".into(),
            entries: vec![root.clone()],
            skipped: 0,
        };
        let request = TreeRequest::new(ticket, 5, &listing, &root).unwrap();
        assert!(request.matches(ticket, 5, &listing));
        for stale in [
            FileTicket {
                owner: EntityId::from(8_u64),
                ..ticket
            },
            FileTicket {
                context: 4,
                ..ticket
            }, // A→B→A
            FileTicket {
                generation: 4,
                ..ticket
            },
            FileTicket {
                revision: 5,
                ..ticket
            },
        ] {
            assert!(!request.matches(stale, 5, &listing));
        }
        assert!(!request.matches(ticket, 6, &listing));
        let mut changed = listing.clone();
        changed.entries[0].modified = Some(9);
        assert!(!request.matches(ticket, 5, &changed));
        changed.entries[0] = root.clone();
        changed.entries.push(root.clone());
        assert!(!request.matches(ticket, 5, &changed));
        changed.entries.pop();
        changed.path = "/other".into();
        assert!(!request.matches(ticket, 5, &changed));
        let mut unsupported = root;
        unsupported.is_dir = false;
        assert!(TreeRequest::new(ticket, 5, &listing, &unsupported).is_none());
    }

    #[::core::prelude::v1::test]
    fn unknown_final_report_survives_retirement_and_requires_exact_terminal_review() {
        let owner = EntityId::from(7_u64);
        let request = TreeRequest {
            ticket: FileTicket {
                owner,
                context: 2,
                generation: 3,
                revision: 4,
            },
            id: 9,
            directory: "/work".into(),
            root: Entry {
                name: "tree".into(),
                path: "/work/tree".into(),
                is_dir: true,
                is_regular: false,
                size: None,
                modified: Some(8),
            },
        };
        let items = (0..=REVIEW_PAGE_SIZE)
            .map(|i| TreeDeleteItem {
                path: format!("/work/tree/{i}"),
                is_dir: false,
                size: Some(1),
            })
            .collect::<Vec<_>>();
        let mut receipts = vec![TreeDeleteReceipt::NotSent("stopped".into()); items.len()];
        receipts[0] = TreeDeleteReceipt::Complete;
        receipts[1] = TreeDeleteReceipt::Unknown;
        let mut slot = Some(TreeDeleteUi::Report(Report {
            request,
            items,
            status: TreeDeleteStatus {
                phase: TreeDeletePhase::Finished,
                receipts: receipts.clone(),
                stop_reason: Some("stopped".into()),
            },
            pages: ReviewPages::default(),
        }));
        let t = ReceiptTicket {
            owner,
            context: 6,
            id: 9,
            terminal: true,
            page: 0,
        };
        assert!(!TreeDeleteUi::retire(&mut slot));
        assert!(!TreeDeleteUi::poll(&mut slot, false).changed); // hidden, disconnected, new context
        assert!(!TreeDeleteUi::clear_report(&mut slot, t)); // final second page not yet reviewed
        assert!(matches!(&slot, Some(TreeDeleteUi::Report(r)) if r.status.receipts == receipts));
        let Some(TreeDeleteUi::Report(report)) = &mut slot else {
            panic!("receipt lost")
        };
        assert!(report.pages.change(0, 1, report.items.len()));
        let final_ticket = ReceiptTicket { page: 1, ..t };
        for stale in [
            t,
            ReceiptTicket {
                terminal: false,
                ..final_ticket
            },
            ReceiptTicket {
                id: 10,
                ..final_ticket
            },
            ReceiptTicket {
                owner: EntityId::from(8_u64),
                ..final_ticket
            },
        ] {
            assert!(!TreeDeleteUi::clear_report(&mut slot, stale));
        }
        assert!(TreeDeleteUi::clear_report(&mut slot, final_ticket));
        assert!(!TreeDeleteUi::clear_report(&mut slot, final_ticket));
    }

    #[::core::prelude::v1::test]
    fn pages_require_sequential_review_and_reject_stale_clicks() {
        let mut p = ReviewPages::default();
        assert_eq!(ReviewPages::count(1000), 40);
        assert!(!p.reviewed(0, 51));
        assert!(!p.change(0, 2, 51)); // cannot skip page
        assert!(p.change(0, 1, 51));
        assert!(!p.change(0, 1, 51)); // stale callback
        assert!(!p.reviewed(1, 51));
        assert!(p.change(1, 2, 51));
        assert!(p.reviewed(2, 51));
        assert!(!p.reviewed(1, 51));
        assert!(p.change(2, 1, 51));
        assert!(p.reviewed(1, 51));
        assert!(!p.change(1, 3, 51));
        // Final receipt must start fresh even if all earlier pages were visited.
        let final_pages = ReviewPages::default();
        assert!(!final_pages.reviewed(0, 51));
        assert!(final_pages.reviewed(0, 1));
        assert!(!final_pages.reviewed(0, 0));
    }
}
