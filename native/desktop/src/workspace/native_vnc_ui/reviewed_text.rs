//! Concrete VNC host review/receipt surface, isolated from ordinary VNC
//! preview. No OS clipboard APIs, paste/key injection, automatic send or
//! hidden recipient. The manual ASCII keypad intentionally avoids even a
//! generic text editor's built-in clipboard/IME actions in this candidate.
use super::*;
use nexaterm_vnc_gpui_bridge::{ReviewedTextOutcome, VncTextReview};

// Compile-time feature alone is deliberately insufficient. Only change
// after actual focus/paint/confirmation/close lifecycle tests pass on the
// target platforms, including native modal and strict repaint behavior.
const HOST_GUI_ACCEPTED: bool = false;
mod state;
use state::{Edit, MAX_REVIEW_BYTES, ReceiptState, Revision, edit_ascii, visible_ascii};

#[derive(Clone, Eq, PartialEq)]
struct TextTarget {
    window: WindowId,
    mode: u64,
    scope: u64,
    tab: VncTabId,
    summary: Summary,
}

enum DraftPhase {
    Compose(String),
    AwaitPaint {
        text: String,
        prepare_rejected: bool,
    },
    Review(VncTextReview),
}

struct Draft {
    target: TextTarget,
    revision: u64,
    phase: DraftPhase,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Disposition {
    RejectedBeforeAdmission,
    Transport(ReviewedTextOutcome),
}

#[derive(Clone, Eq, PartialEq)]
struct ReceiptKey {
    target: TextTarget,
    revision: u64,
}

#[derive(Default)]
pub(super) struct HostTextFlow {
    destinations: Vec<(VncTabId, Summary)>,
    draft: Option<Draft>,
    revision: Revision,
    receipt: ReceiptState<ReceiptKey, Disposition>,
}

impl HostTextFlow {
    pub(super) fn remember_destination(&mut self, id: VncTabId, summary: Summary) {
        // IDs are nonrecycled. An unexpected duplicate cannot rebind a
        // previously retained recipient snapshot.
        if !self.destinations.iter().any(|(current, _)| *current == id) {
            self.destinations.push((id, summary));
        }
    }

    pub(super) fn forget_destination(&mut self, id: VncTabId) {
        self.destinations.retain(|(current, _)| *current != id);
    }

    pub(super) fn cancel_draft(&mut self) {
        self.draft = None;
    }

    pub(super) fn blocks_navigation(&self) -> bool {
        self.receipt.blocks()
    }

    pub(super) fn blocks_removal(&self, id: VncTabId) -> bool {
        self.receipt.key().is_some_and(|key| key.target.tab == id)
    }

    fn next_revision(&mut self) -> Option<u64> {
        self.revision.advance()
    }

    fn replace_draft(&mut self, target: TextTarget, phase: DraftPhase) -> bool {
        let Some(revision) = self.next_revision() else {
            self.cancel_draft();
            return false;
        };
        self.draft = Some(Draft {
            target,
            revision,
            phase,
        });
        true
    }
}

fn local(locale: Locale, english: &'static str, chinese: &'static str) -> &'static str {
    if locale == Locale::SimplifiedChinese {
        chinese
    } else {
        english
    }
}

impl VncWorkspace {
    fn text_target(&self, id: VncTabId, window: &mut Window, cx: &mut App) -> Option<TextTarget> {
        if !HOST_GUI_ACCEPTED
            || !self.actionable(window, cx)
            || self.busy()
            || self.setup.is_some()
            || self.lane.active() != Some(id)
            || !matches!(self.lane.status(id, cx), Some(PaneStatus::Live))
            || window.has_active_sheet(cx)
            || window.has_active_prompt()
        {
            return None;
        }
        let (_, summary) = self
            .text
            .destinations
            .iter()
            .find(|(current, _)| *current == id)?;
        if summary.access != Access::Interactive
            || !self
                .titles
                .iter()
                .any(|(current, endpoint)| *current == id && *endpoint == summary.endpoint)
        {
            return None;
        }
        Some(TextTarget {
            window: window.window_handle().window_id(),
            mode: self.gate.mode,
            scope: self.scope_revision,
            tab: id,
            summary: summary.clone(),
        })
    }

    fn text_draft_current(&self, expected: &TextTarget, window: &mut Window, cx: &mut App) -> bool {
        self.text_target(expected.tab, window, cx).as_ref() == Some(expected)
    }

    fn text_receipt_ack_allowed(
        &self,
        key: &ReceiptKey,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        // The receipt belongs to its original tab, not the current selected
        // one. Close-all and hidden-origin outcomes remain acknowledgeable
        // in the exact original window; no network action is performed.
        self.visible()
            && self.exact_window(window)
            && key.target.window == window.window_handle().window_id()
            && window.is_window_active()
            && window.visibility().is_visible()
            && !window.has_active_dialog(cx)
            && !window.has_active_sheet(cx)
            && !window.has_active_prompt()
            && !cx.has_active_drag()
    }
}

impl Workspace {
    fn discard_text_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let target = self
            .native_vnc
            .text
            .draft
            .as_ref()
            .map(|draft| draft.target.tab);
        self.native_vnc.text.cancel_draft();
        if self.native_vnc.exact_window(window)
            && target.is_some()
            && self.native_vnc.lane.active() == target
        {
            self.native_vnc.lane.disarm_active(window, cx);
        }
    }

    fn start_text_compose(&mut self, id: VncTabId, window: &mut Window, cx: &mut Context<Self>) {
        if self.native_vnc.text_target(id, window, cx).is_none()
            || self.native_vnc.text.draft.is_some()
        {
            return;
        }
        // Inert composition is separate from manual remote input. Revoke old
        // host scope and disarm before the keypad becomes available.
        if !self.native_vnc.bump_scope() {
            return;
        }
        self.native_vnc.lane.disarm_active(window, cx);
        if let Some(target) = self.native_vnc.text_target(id, window, cx) {
            self.native_vnc
                .text
                .replace_draft(target, DraftPhase::Compose(String::new()));
        }
        cx.notify();
    }

    fn edit_text_compose(
        &mut self,
        revision: u64,
        edit: Edit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(draft) = self.native_vnc.text.draft.as_ref() else {
            return;
        };
        if draft.revision != revision || !matches!(&draft.phase, DraftPhase::Compose(_)) {
            return;
        }
        if !self
            .native_vnc
            .text_draft_current(&draft.target, window, cx)
        {
            self.discard_text_draft(window, cx);
            cx.notify();
            return;
        }
        let Some(mut draft) = self.native_vnc.text.draft.take() else {
            return;
        };
        let DraftPhase::Compose(text) = &mut draft.phase else {
            return;
        };
        if edit_ascii(text, edit) {
            self.native_vnc
                .text
                .replace_draft(draft.target, draft.phase);
            cx.notify();
        } else {
            self.native_vnc.text.draft = Some(draft);
        }
    }

    fn arm_text_review(&mut self, revision: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(draft) = self.native_vnc.text.draft.as_ref() else {
            return;
        };
        if draft.revision != revision
            || !matches!(&draft.phase, DraftPhase::Compose(text) if !text.is_empty())
        {
            return;
        }
        if !self
            .native_vnc
            .text_draft_current(&draft.target, window, cx)
        {
            self.discard_text_draft(window, cx);
            cx.notify();
            return;
        }
        let Some(draft) = self.native_vnc.text.draft.take() else {
            return;
        };
        let DraftPhase::Compose(text) = draft.phase else {
            return;
        };
        // This is a distinct explicit physical click to arm interactive
        // input, not a side effect of typing. The earlier composition is
        // inert; new scope must obtain a fresh actual paint.
        let id = draft.target.tab;
        if self.native_vnc.bump_scope()
            && self.native_vnc.lane.activate(id, true, window, cx)
            && let Some(target) = self.native_vnc.text_target(id, window, cx)
            && self.native_vnc.text.replace_draft(
                target,
                DraftPhase::AwaitPaint {
                    text,
                    prepare_rejected: false,
                },
            )
        {
            cx.notify();
            return;
        }
        if self.native_vnc.lane.active() == Some(id) {
            self.native_vnc.lane.disarm_active(window, cx);
        }
        cx.notify();
    }

    fn prepare_text_review(&mut self, revision: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(draft) = self.native_vnc.text.draft.as_ref() else {
            return;
        };
        if draft.revision != revision {
            return;
        }
        let DraftPhase::AwaitPaint { text, .. } = &draft.phase else {
            return;
        };
        if !self
            .native_vnc
            .text_draft_current(&draft.target, window, cx)
        {
            self.discard_text_draft(window, cx);
            cx.notify();
            return;
        }
        let target = draft.target.clone();
        let text = text.clone(); // only an inert local draft, never a grant
        let prepared = self
            .native_vnc
            .lane
            .prepare_text_review(target.tab, text, window, cx);
        match prepared {
            Ok(review) => {
                let id = target.tab;
                if !self
                    .native_vnc
                    .text
                    .replace_draft(target, DraftPhase::Review(review))
                    && self.native_vnc.lane.active() == Some(id)
                {
                    self.native_vnc.lane.disarm_active(window, cx);
                }
            }
            Err(_) => {
                // Nothing queued. Preserve only inert entered text for an
                // explicit later preparation after actual focus/paint.
                if let Some(draft) = &mut self.native_vnc.text.draft
                    && let DraftPhase::AwaitPaint {
                        prepare_rejected, ..
                    } = &mut draft.phase
                {
                    *prepare_rejected = true;
                }
            }
        }
        cx.notify();
    }

    fn confirm_text_review(&mut self, revision: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(draft) = self.native_vnc.text.draft.as_ref() else {
            return;
        };
        if draft.revision != revision || !matches!(&draft.phase, DraftPhase::Review(_)) {
            return;
        }
        if !self
            .native_vnc
            .text_draft_current(&draft.target, window, cx)
        {
            self.discard_text_draft(window, cx);
            cx.notify();
            return;
        }
        let Some(draft) = self.native_vnc.text.draft.take() else {
            return;
        };
        let DraftPhase::Review(review) = draft.phase else {
            return;
        };
        let key = ReceiptKey {
            target: draft.target,
            revision,
        };
        // Reserve exact receipt slot before queue admission. A second
        // callback cannot resend consumed bytes or replace pending result.
        if !self.native_vnc.text.receipt.begin(key.clone()) {
            return;
        }
        if self
            .native_vnc
            .lane
            .confirm_text_review(review, window, cx)
            .is_err()
        {
            self.native_vnc
                .text
                .receipt
                .finish(&key, Disposition::RejectedBeforeAdmission);
            if self.native_vnc.lane.active() == Some(key.target.tab) {
                self.native_vnc.lane.disarm_active(window, cx);
            }
            cx.notify();
        }
        // On accepted queueing, do NOT notify, close the review, refocus,
        // modify layout, or imply success. Strict epoch revocation during
        // any intervening redraw is deliberately fail-closed.
    }

    fn cancel_text_draft(&mut self, revision: u64, window: &mut Window, cx: &mut Context<Self>) {
        if !self.native_vnc.visible()
            || !self.native_vnc.exact_window(window)
            || !self
                .native_vnc
                .text
                .draft
                .as_ref()
                .is_some_and(|draft| draft.revision == revision)
        {
            return;
        }
        self.native_vnc.bump_scope();
        self.native_vnc.lane.disarm_active(window, cx);
        cx.notify();
    }

    pub(super) fn poll_native_vnc_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(draft) = self.native_vnc.text.draft.as_ref()
            && !self
                .native_vnc
                .text_draft_current(&draft.target, window, cx)
        {
            self.discard_text_draft(window, cx);
            cx.notify();
        }
        let ReceiptState::Pending(key) = &self.native_vnc.text.receipt else {
            return;
        };
        let key = key.clone();
        if self.native_vnc.exact_window(window)
            && self.native_vnc.lane.active() == Some(key.target.tab)
            && (!self.native_vnc.actionable(window, cx)
                || self.native_vnc.gate.mode != key.target.mode
                || self.native_vnc.scope_revision != key.target.scope
                || window.has_active_sheet(cx)
                || window.has_active_prompt())
        {
            self.native_vnc.lane.disarm_active(window, cx);
        }
        let outcome = self
            .native_vnc
            .lane
            .take_text_outcome(key.target.tab, cx)
            .or_else(|| match self.native_vnc.lane.status(key.target.tab, cx) {
                None | Some(PaneStatus::Closed(_)) => Some(ReviewedTextOutcome::Unconfirmed(None)),
                _ => None,
            });
        if let Some(outcome) = outcome {
            self.native_vnc
                .text
                .receipt
                .finish(&key, Disposition::Transport(outcome));
            if self.native_vnc.exact_window(window)
                && self.native_vnc.lane.active() == Some(key.target.tab)
            {
                self.native_vnc.lane.disarm_active(window, cx);
            }
            cx.notify();
        }
    }

    fn acknowledge_text_receipt(
        &mut self,
        key: &ReceiptKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.native_vnc.text_receipt_ack_allowed(key, window, cx)
            && self.native_vnc.text.receipt.acknowledge(key)
        {
            cx.notify();
        }
    }

    pub(super) fn render_native_vnc_text(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let locale = active(cx).effective;
        let flow = &self.native_vnc.text;
        // Receipt is always visible even while closing/suspended; do not
        // hide a result behind the feature acceptance gate.
        if let ReceiptState::Terminal(key, disposition) = &flow.receipt {
            let key = key.clone();
            let description = match disposition {
                Disposition::RejectedBeforeAdmission => local(
                    locale,
                    "Rejected before queue admission; no text was queued.",
                    "入队前拒绝，未排队发送文本。",
                ),
                Disposition::Transport(ReviewedTextOutcome::WrittenLocally) => local(
                    locale,
                    "Written/flushed locally. Remote clipboard receipt or paste is not confirmed.",
                    "本地写入并刷新完成，未确认远端剪贴板接收或粘贴。",
                ),
                Disposition::Transport(ReviewedTextOutcome::RejectedBeforeWire) => local(
                    locale,
                    "Rejected before wire admission; no text was sent.",
                    "网络发送前拒绝，未发送文本。",
                ),
                Disposition::Transport(ReviewedTextOutcome::Unconfirmed(_)) => local(
                    locale,
                    "UNCONFIRMED: bytes might have been written. Do not retry automatically.",
                    "未确认：可能已写入部分数据。请勿自动重试。",
                ),
            };
            return Some(
                div()
                    .flex_none()
                    .p_2()
                    .gap_1()
                    .flex()
                    .flex_col()
                    .child(format!(
                        "{} · {:?}\n{}",
                        key.target.summary.endpoint,
                        key.target.tab,
                        key.target.summary.text(locale)
                    ))
                    .child(description)
                    .child(
                        Button::new("vnc-text-ack")
                            .label(local(
                                locale,
                                "Acknowledge this text receipt",
                                "确认此文本发送回执",
                            ))
                            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                                if !event.is_keyboard() {
                                    this.acknowledge_text_receipt(&key, window, cx);
                                }
                            })),
                    )
                    .into_any_element(),
            );
        }
        if let ReceiptState::Pending(key) = &flow.receipt {
            return Some(
                div()
                    .flex_none()
                    .p_2()
                    .child(format!(
                        "{} · {:?}: {}",
                        key.target.summary.endpoint,
                        key.target.tab,
                        local(
                            locale,
                            "Awaiting text receipt; no replay.",
                            "等待文本发送回执，不会重发。"
                        )
                    ))
                    .into_any_element(),
            );
        }
        let id = self.native_vnc.lane.active()?;
        if !HOST_GUI_ACCEPTED {
            return Some(
                div()
                    .flex_none()
                    .p_2()
                    .child(local(
                        locale,
                        "Reviewed remote ASCII text disabled pending actual GUI acceptance.",
                        "远端 ASCII 文本审查发送尚未通过真实界面验收，当前禁用。",
                    ))
                    .into_any_element(),
            );
        }
        let Some(draft) = &flow.draft else {
            let enabled = self.native_vnc.text_target(id, window, cx).is_some();
            return Some(
                div()
                    .flex_none()
                    .p_2()
                    .child(
                        Button::new("vnc-text-compose")
                            .small()
                            .label(local(
                                locale,
                                "Compose remote ASCII text",
                                "编辑远端 ASCII 文本",
                            ))
                            .disabled(!enabled)
                            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                                if !event.is_keyboard() {
                                    this.start_text_compose(id, window, cx);
                                }
                            })),
                    )
                    .into_any_element(),
            );
        };
        let revision = draft.revision;
        // Fixed panel height across compose/await-paint/review, so the review
        // itself need not resize the exact VNC image viewport. Any actual
        // change still invalidates through the bridge.
        let panel = div()
            .id("vnc-text-review-panel")
            .flex_none()
            .h(px(240.))
            .overflow_y_scroll()
            .p_2()
            .gap_2()
            .flex()
            .flex_col()
            .child(format!(
                "{} · {:?}\n{}",
                draft.target.summary.endpoint,
                draft.target.tab,
                draft.target.summary.text(locale)
            ))
            .child(local(
                locale,
                "Remote clipboard text only. No paste or execution. Spaces shown as ␠.",
                "仅发送远端剪贴板文本，不粘贴、不执行。空格以 ␠ 显示。",
            ))
            .child(
                Button::new("vnc-text-cancel")
                    .small()
                    .label(local(locale, "Cancel draft", "取消草稿"))
                    .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                        if !event.is_keyboard() {
                            this.cancel_text_draft(revision, window, cx);
                        }
                    })),
            );
        match &draft.phase {
            DraftPhase::Compose(text) => {
                // Manual on-screen printable ASCII keys only. No clipboard,
                // generic InputState, synthetic keyboard events or IME.
                let keys = (b' '..=b'~').map(|byte| {
                    let label = if byte == b' ' { "␠".to_string() } else { char::from(byte).to_string() };
                    Button::new(SharedString::from(format!("vnc-text-byte-{byte}"))).small().label(label)
                        .disabled(text.len() >= MAX_REVIEW_BYTES)
                        .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                            if !event.is_keyboard() { this.edit_text_compose(revision, Edit::Append(byte), window, cx); }
                        }))
                }).collect::<Vec<_>>();
                Some(panel
                    .child(format!("{} / {} bytes", text.len(), MAX_REVIEW_BYTES))
                    .child(visible_ascii(text))
                    .child(div().flex().flex_wrap().gap_1().children(keys))
                    .child(div().flex().gap_2()
                        .child(Button::new("vnc-text-backspace").small().label(local(locale, "Backspace", "退格"))
                            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                                if !event.is_keyboard() { this.edit_text_compose(revision, Edit::Backspace, window, cx); }
                            })))
                        .child(Button::new("vnc-text-clear").small().label(local(locale, "Clear", "清空"))
                            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                                if !event.is_keyboard() { this.edit_text_compose(revision, Edit::Clear, window, cx); }
                            })))
                        .child(Button::new("vnc-text-arm-review").small().label(local(locale, "Explicitly enable VNC input for review", "明确启用 VNC 输入以准备审查"))
                            .disabled(text.is_empty())
                            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                                if !event.is_keyboard() { this.arm_text_review(revision, window, cx); }
                            })))).into_any_element())
            }
            DraftPhase::AwaitPaint { text, prepare_rejected } => Some(panel
                .child(format!("{} bytes", text.len()))
                .child(visible_ascii(text))
                .child(if *prepare_rejected {
                    local(locale, "No text queued. Exact focused frame not ready; focus the VNC pane and explicitly prepare again.", "未排队发送。精确焦点画面未就绪，请聚焦 VNC 窗格后重新明确准备。")
                } else {
                    local(locale, "Focus the active VNC pane, let its reviewed frame paint, then prepare exact review.", "聚焦当前 VNC 窗格，等待真实画面绘制，再准备精确审查。")
                })
                .child(Button::new("vnc-text-prepare").small().label(local(locale, "Prepare exact review", "准备精确审查"))
                    .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                        if !event.is_keyboard() { this.prepare_text_review(revision, window, cx); }
                    }))).into_any_element()),
            DraftPhase::Review(review) => Some(panel
                .child(format!("{} bytes", review.text().len()))
                .child(visible_ascii(review.text()))
                .child(Button::new("vnc-text-send-reviewed").label(local(locale, "Confirm exact text to this remote clipboard", "确认将此精确文本发送到该远端剪贴板"))
                    .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                        if !event.is_keyboard() { this.confirm_text_review(revision, window, cx); }
                    }))).into_any_element()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[::core::prelude::v1::test]
    fn host_runtime_gui_acceptance_stays_off() {
        assert!(!std::hint::black_box(HOST_GUI_ACCEPTED));
    }
}
