//! Local candidates from an immutable completed AI result. Review before
//! deliberate copy or inert local draft handoff; no clipboard on selection,
//! API call, PTY input or automatic command library persistence.
use super::*;
use crate::localization::{UiMessage, active};
use session_core::ai_suggestions::{Risk, Suggestions};

pub(super) struct Batch {
    task: TaskId,
    revision: u64,
    suggestions: Suggestions,
}
impl Batch {
    pub(super) fn from_snapshot(s: &Snapshot, task: TaskId) -> Option<Self> {
        if s.task != task || s.outcome != Some(Outcome::Stream(StreamOutcome::Completed)) {
            return None;
        }
        Some(Self {
            task,
            revision: s.revision,
            suggestions: Suggestions::extract(&s.output),
        })
    }
}
#[derive(Clone, Copy, Eq, PartialEq)]
struct Binding {
    owner: Owner,
    task: TaskId,
    revision: u64,
    candidate: usize,
}
pub(super) struct CopyReview {
    nonce: Rc<()>,
    binding: Binding,
}

/// The exact review is consumed on its own confirmation, even if it has
/// become stale. A wrong old nonce cannot clear or authorize a new review.
/// The injectable sink is called only for the admitted deliberate action.
fn consume_review(
    review: &mut Option<CopyReview>,
    nonce: &Rc<()>,
    actual: Binding,
    live: bool,
    text: Option<&str>,
    sink: impl FnOnce(&str),
) -> bool {
    if !review.as_ref().is_some_and(|r| Rc::ptr_eq(&r.nonce, nonce)) {
        return false;
    }
    let Some(review) = review.take() else {
        return false;
    };
    if !live || review.binding != actual {
        return false;
    }
    let Some(text) = text else {
        return false;
    };
    sink(text);
    true
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HandoffOutcome {
    OpenFailed,
    ClearFailed,
    Opened,
}

#[derive(Clone, Copy)]
enum DraftDestination {
    Sender,
    Snippet,
}

/// The old explicit completed receipt can only be cleared after its new
/// inert draft actually opened, never on a failed modal preflight.
fn complete_handoff(opened: bool, clear: impl FnOnce() -> bool) -> HandoffOutcome {
    if !opened {
        return HandoffOutcome::OpenFailed;
    }
    if !clear() {
        return HandoffOutcome::ClearFailed;
    }
    HandoffOutcome::Opened
}

impl Run {
    fn suggestion_binding(&self, index: usize) -> Option<(Binding, &str)> {
        let snapshot = self.result.as_ref()?;
        let batch = self.suggestions.as_ref()?;
        if snapshot.task != self.task
            || batch.task != self.task
            || batch.revision != snapshot.revision
            || snapshot.outcome != Some(Outcome::Stream(StreamOutcome::Completed))
        {
            return None;
        }
        let row = batch.suggestions.rows().get(index)?;
        let text = row.text(&snapshot.output)?;
        Some((
            Binding {
                owner: self.owner,
                task: self.task,
                revision: batch.revision,
                candidate: index,
            },
            text,
        ))
    }
}
fn risk_message(risk: Risk) -> UiMessage {
    match risk {
        Risk::Deletion => UiMessage::AiSuggestionDeletion,
        Risk::DiskWrite => UiMessage::AiSuggestionDisk,
        Risk::DownloadExecute => UiMessage::AiSuggestionDownload,
        Risk::Power => UiMessage::AiSuggestionPower,
        Risk::NetworkOrService => UiMessage::AiSuggestionNetwork,
        Risk::PermissionsOrAuth => UiMessage::AiSuggestionPermission,
        Risk::Composition => UiMessage::AiSuggestionComposition,
        Risk::Mutation => UiMessage::AiSuggestionMutation,
    }
}
fn warnings(
    row: &session_core::ai_suggestions::Suggestion,
    locale: session_core::profiles::ui_preferences::Locale,
) -> String {
    if row.risks().is_empty() {
        return UiMessage::AiSuggestionNoFlags.text(locale).into();
    }
    row.risks()
        .iter()
        .map(|r| risk_message(*r).text(locale))
        .collect::<Vec<_>>()
        .join(" · ")
}
fn short_command(text: &str) -> String {
    let mut chars = text.chars();
    let mut shown = chars.by_ref().take(160).collect::<String>();
    if chars.next().is_some() {
        shown.push('…');
    }
    visible_text(&shown)
}

impl Workspace {
    pub(super) fn poll_ai_suggestion_review(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let invalid = self.ai_ui.run.as_ref().is_some_and(|run| {
            run.suggestion_review.is_some()
                && (run.owner != self.ai_owner(cx) || !self.ai_live(&run.panel, window, cx))
        });
        if invalid {
            self.invalidate_ai_review(window, cx);
        }
    }
    fn ai_review_suggestion(
        &mut self,
        panel: &Rc<()>,
        task: TaskId,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.ai_live(panel, window, cx) {
            return;
        }
        let owner = self.ai_owner(cx);
        let Some(run) = self.ai_ui.run.as_mut().filter(|r| {
            r.task == task
                && Rc::ptr_eq(&r.panel, panel)
                && r.owner == owner
                && r.suggestion_review.is_none()
                && r.save_review.is_none()
        }) else {
            return;
        };
        let Some((binding, _)) = run.suggestion_binding(index) else {
            return;
        };
        run.suggestion_review = Some(CopyReview {
            nonce: Rc::new(()),
            binding,
        });
        cx.notify();
    }
    fn ai_cancel_suggestion(
        &mut self,
        panel: &Rc<()>,
        task: TaskId,
        nonce: &Rc<()>,
        cx: &mut Context<Self>,
    ) {
        if self.ai_panel_matches(panel)
            && let Some(run) = self.ai_ui.run.as_mut()
            && run.task == task
            && Rc::ptr_eq(&run.panel, panel)
            && run
                .suggestion_review
                .as_ref()
                .is_some_and(|r| Rc::ptr_eq(&r.nonce, nonce))
        {
            run.suggestion_review = None;
            cx.notify();
        }
    }
    fn ai_copy_suggestion(
        &mut self,
        panel: &Rc<()>,
        task: TaskId,
        nonce: &Rc<()>,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.ai_panel_matches(panel) {
            return;
        }
        let live = self.ai_live(panel, window, cx);
        let owner = self.ai_owner(cx);
        let Some(run) = self
            .ai_ui
            .run
            .as_mut()
            .filter(|r| r.task == task && Rc::ptr_eq(&r.panel, panel))
        else {
            return;
        };
        // Reject an old button without invalidating a newer review.
        if !run
            .suggestion_review
            .as_ref()
            .is_some_and(|r| Rc::ptr_eq(&r.nonce, nonce))
        {
            return;
        }
        let Some((binding, command)) = run
            .suggestion_binding(index)
            .map(|(b, s)| (b, s.to_owned()))
        else {
            run.suggestion_review = None;
            cx.notify();
            return;
        };
        let actual = Binding { owner, ..binding };
        let copied = consume_review(
            &mut run.suggestion_review,
            nonce,
            actual,
            live && owner == binding.owner,
            Some(&command),
            |text| {
                // Sole clipboard operation, only after explicit second
                // user action at exact original owner/result/task/review.
                cx.write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
            },
        );
        if let Some(p) = self.ai_ui.panel.as_mut() {
            let locale = active(cx).effective;
            p.notice = Some(if copied {
                UiMessage::AiSuggestionCopied.text(locale)
            } else {
                UiMessage::AiSuggestionStale.text(locale)
            });
        }
        cx.notify();
    }

    fn ai_handoff_suggestion(
        &mut self,
        panel: &Rc<()>,
        task: TaskId,
        nonce: &Rc<()>,
        destination: (DraftDestination, usize),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.ai_panel_matches(panel) {
            return;
        }
        let live = self.ai_live(panel, window, cx);
        let owner = self.ai_owner(cx);
        let (destination, index) = destination;
        let target = self.active_single_command_target(cx);
        let available = match destination {
            DraftDestination::Sender => target.is_some(),
            DraftDestination::Snippet => self.command_panel.is_none(),
        };
        let Some(run) = self
            .ai_ui
            .run
            .as_mut()
            .filter(|r| r.task == task && Rc::ptr_eq(&r.panel, panel))
        else {
            return;
        };
        if !run
            .suggestion_review
            .as_ref()
            .is_some_and(|r| Rc::ptr_eq(&r.nonce, nonce))
        {
            return;
        }
        let Some((binding, command)) = run
            .suggestion_binding(index)
            .map(|(b, s)| (b, s.to_owned()))
        else {
            run.suggestion_review = None;
            cx.notify();
            return;
        };
        let actual = Binding { owner, ..binding };
        let mut handoff = None;
        let admitted = consume_review(
            &mut run.suggestion_review,
            nonce,
            actual,
            live && owner == binding.owner && available,
            Some(&command),
            |text| handoff = Some(text.to_owned()),
        );
        let locale = active(cx).effective;
        let Some(text) = handoff.filter(|_| admitted) else {
            if let Some(p) = self.ai_ui.panel.as_mut() {
                p.notice = Some(UiMessage::AiSuggestionStale.text(locale));
            }
            cx.notify();
            return;
        };
        // The normal destination excludes an open AI panel. Temporarily park the
        // exact panel in this same synchronous UI action; keep worker/run
        // untouched until the actual *new inert modal* has opened. No
        // ordinary-sender gates are bypassed and no task is ever sent here.
        let Some(mut parked) = self.ai_ui.panel.take() else {
            return;
        };
        let failed = match destination {
            DraftDestination::Sender => UiMessage::AiSuggestionSenderFailed,
            DraftDestination::Snippet => UiMessage::AiSuggestionSnippetFailed,
        };
        let opened = match destination {
            DraftDestination::Sender => {
                target.is_some_and(|target| self.open_ai_command_draft(&target, text, window, cx))
            }
            DraftDestination::Snippet => {
                let shown = self.open_ai_snippet_draft(text, window, cx);
                if shown && self.ai_owner(cx) != owner {
                    self.discard_uncommitted_ai_snippet_draft(window, cx);
                    false
                } else {
                    shown
                }
            }
        };
        match complete_handoff(opened, || self.ai_ui.worker.clear(task)) {
            HandoffOutcome::Opened => {
                // User explicitly chose this destination including clearing
                // the old terminal receipt. Conversation save is separate.
                self.ai_ui.run = None;
                if matches!(destination, DraftDestination::Snippet) {
                    self.advance_files_context();
                    self.profiles.invalidate_organizer_drag();
                }
            }
            HandoffOutcome::OpenFailed => {
                parked.notice = Some(failed.text(locale));
                let scope = parked.scope.clone();
                self.ai_ui.panel = Some(parked);
                if window.is_window_active()
                    && !window.has_active_dialog(cx)
                    && self.ai_owner(cx) == owner
                {
                    scope.focus(window, cx);
                }
            }
            HandoffOutcome::ClearFailed => {
                // Defensive rollback: no confirmation or selection can
                // occur during this same synchronous handler.
                match destination {
                    DraftDestination::Sender => self.close_multi_exec_on_window_close(window, cx),
                    DraftDestination::Snippet => {
                        self.discard_uncommitted_ai_snippet_draft(window, cx)
                    }
                }
                parked.notice = Some(failed.text(locale));
                let scope = parked.scope.clone();
                self.ai_ui.panel = Some(parked);
                if window.is_window_active()
                    && !window.has_active_dialog(cx)
                    && self.ai_owner(cx) == owner
                {
                    scope.focus(window, cx);
                }
            }
        }
        cx.notify();
    }

    pub(super) fn render_ai_suggestions(&self, run: &Run, cx: &Context<Self>) -> AnyElement {
        let Some(batch) = &run.suggestions else {
            return div().into_any_element();
        };
        let locale = active(cx).effective;
        let owner_current = run.owner == self.ai_owner(cx);
        let omitted = batch.suggestions.omitted();
        let rows = batch.suggestions.rows();
        let mut base = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .text_sm()
                    .child(UiMessage::AiSuggestionTitle.text(locale)),
            )
            .child(
                div()
                    .text_xs()
                    .child(UiMessage::AiSuggestionIntro.text(locale)),
            );
        if !owner_current {
            base = base.child(
                div()
                    .text_xs()
                    .child(UiMessage::AiSuggestionStale.text(locale)),
            );
        }

        if omitted != Default::default() {
            let counts = match locale {
                session_core::profiles::ui_preferences::Locale::English => format!(
                    "Omitted: unsupported {} · incomplete {} · invalid {} · sensitive {} · duplicate {} · limit {}",
                    omitted.unsupported,
                    omitted.incomplete,
                    omitted.invalid,
                    omitted.sensitive,
                    omitted.duplicate,
                    omitted.limit
                ),
                session_core::profiles::ui_preferences::Locale::SimplifiedChinese => format!(
                    "省略：不支持 {} · 未闭合 {} · 无效 {} · 疑似敏感 {} · 重复 {} · 超限 {}",
                    omitted.unsupported,
                    omitted.incomplete,
                    omitted.invalid,
                    omitted.sensitive,
                    omitted.duplicate,
                    omitted.limit
                ),
            };
            base = base
                .child(
                    div()
                        .text_xs()
                        .child(UiMessage::AiSuggestionOmitted.text(locale)),
                )
                .child(div().text_xs().child(counts));
        }
        for (index, row) in rows.iter().enumerate() {
            let Some((_, text)) = run.suggestion_binding(index) else {
                continue;
            };
            let panel = run.panel.clone();
            let task = run.task;
            base = base.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().text_xs().child(short_command(text)))
                    .child(div().text_xs().child(warnings(row, locale)))
                    .child(
                        Button::new(("ai-suggestion-review", index))
                            .small()
                            .label(UiMessage::AiSuggestionReview.text(locale))
                            .disabled(
                                !owner_current
                                    || run.suggestion_review.is_some()
                                    || run.save_review.is_some(),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.ai_review_suggestion(&panel, task, index, window, cx)
                            })),
                    ),
            );
        }
        if let Some(review) = &run.suggestion_review
            && let Some((current, text)) = run.suggestion_binding(review.binding.candidate)
            && current == review.binding
            && let Some(row) = rows.get(current.candidate)
        {
            let panel = run.panel.clone();
            let panel2 = panel.clone();
            let panel3 = panel.clone();
            let panel4 = panel.clone();
            let nonce = review.nonce.clone();
            let nonce2 = nonce.clone();
            let nonce3 = nonce.clone();
            let nonce4 = nonce.clone();
            let source_target = owner_current
                .then(|| self.active_single_command_target(cx))
                .flatten();
            let sender_available = source_target.is_some()
                && self.multi_exec.is_none()
                && self.multi_exec_receipt.is_none();
            let snippet_available = owner_current
                && self.command_panel.is_none()
                && session_core::command_library::CommandLibrary::ai_draft_eligible(text);
            let task = run.task;
            let index = current.candidate;
            base = base.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .child(UiMessage::AiSuggestionCopyWarning.text(locale)),
                    )
                    .child(div().text_xs().child(visible_text(text)))
                    .child(div().text_xs().child(warnings(row, locale)))
                    .child(
                        div()
                            .text_xs()
                            .child(UiMessage::AiSuggestionSenderWarning.text(locale)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .child(UiMessage::AiSuggestionSnippetWarning.text(locale)),
                    )
                    .children(
                        source_target
                            .as_ref()
                            .map(|target| div().text_xs().child(visible_text(target.label()))),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_1()
                            .flex_wrap()
                            .child(
                                Button::new("ai-suggestion-copy")
                                    .small()
                                    .label(UiMessage::AiSuggestionCopy.text(locale))
                                    .disabled(!owner_current)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.ai_copy_suggestion(
                                            &panel, task, &nonce, index, window, cx,
                                        )
                                    })),
                            )
                            .child(
                                Button::new("ai-suggestion-sender")
                                    .small()
                                    .label(UiMessage::AiSuggestionSender.text(locale))
                                    .disabled(!sender_available)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.ai_handoff_suggestion(
                                            &panel3,
                                            task,
                                            &nonce3,
                                            (DraftDestination::Sender, index),
                                            window,
                                            cx,
                                        )
                                    })),
                            )
                            .child(
                                Button::new("ai-suggestion-snippet")
                                    .small()
                                    .label(UiMessage::AiSuggestionSnippet.text(locale))
                                    .disabled(!snippet_available)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.ai_handoff_suggestion(
                                            &panel4,
                                            task,
                                            &nonce4,
                                            (DraftDestination::Snippet, index),
                                            window,
                                            cx,
                                        )
                                    })),
                            )
                            .child(
                                Button::new("ai-suggestion-cancel")
                                    .small()
                                    .label(UiMessage::AiSuggestionCancel.text(locale))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.ai_cancel_suggestion(&panel2, task, &nonce2, cx)
                                    })),
                            ),
                    ),
            );
        }
        base.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn owner() -> Owner {
        Owner {
            tab: Some(TabId(1)),
            pane: None,
            files_context: 2,
            close_epoch: 3,
        }
    }
    fn binding() -> Binding {
        Binding {
            owner: owner(),
            task: TaskId { epoch: 1, id: 2 },
            revision: 3,
            candidate: 4,
        }
    }
    #[::core::prelude::v1::test]
    fn only_completed_exact_task_has_candidates() {
        let task = TaskId { epoch: 1, id: 2 };
        let mut s = Snapshot {
            task,
            revision: 1,
            output: "```sh\nls\n```".into(),
            outcome: None,
            elapsed_ms: 0,
        };
        assert!(Batch::from_snapshot(&s, task).is_none());
        s.outcome = Some(Outcome::Stream(StreamOutcome::Completed));
        assert!(Batch::from_snapshot(&s, TaskId { epoch: 2, id: 2 }).is_none());
        assert_eq!(
            Batch::from_snapshot(&s, task)
                .unwrap()
                .suggestions
                .rows()
                .len(),
            1
        );
    }
    #[::core::prelude::v1::test]
    fn fake_sink_exact_review_is_one_shot_and_stale_identity_never_copies() {
        let expected = binding();
        let nonce = Rc::new(());
        let review = || {
            Some(CopyReview {
                nonce: nonce.clone(),
                binding: expected,
            })
        };
        let mut writes = Vec::new();
        let mut current = review();
        assert!(!consume_review(
            &mut current,
            &Rc::new(()),
            expected,
            true,
            Some("ls"),
            |s| writes.push(s.to_owned())
        ));
        assert!(current.is_some());
        assert!(consume_review(
            &mut current,
            &nonce,
            expected,
            true,
            Some("ls"),
            |s| writes.push(s.to_owned())
        ));
        assert!(!consume_review(
            &mut current,
            &nonce,
            expected,
            true,
            Some("ls"),
            |s| writes.push(s.to_owned())
        ));
        for actual in [
            Binding {
                owner: Owner {
                    files_context: 9,
                    ..owner()
                },
                ..expected
            },
            Binding {
                owner: Owner {
                    close_epoch: 9,
                    ..owner()
                },
                ..expected
            },
            Binding {
                revision: 9,
                ..expected
            },
            Binding {
                task: TaskId { epoch: 9, id: 2 },
                ..expected
            },
            Binding {
                candidate: 9,
                ..expected
            },
        ] {
            let mut current = review();
            assert!(!consume_review(
                &mut current,
                &nonce,
                actual,
                true,
                Some("ls"),
                |s| writes.push(s.to_owned())
            ));
            assert!(current.is_none());
        }
        let mut current = review();
        assert!(!consume_review(
            &mut current,
            &nonce,
            expected,
            false,
            Some("ls"),
            |s| writes.push(s.to_owned())
        ));
        let mut current = review();
        assert!(!consume_review(
            &mut current,
            &nonce,
            expected,
            true,
            None,
            |s| writes.push(s.to_owned())
        ));
        assert_eq!(writes, vec!["ls"]);
    }
    #[::core::prelude::v1::test]
    fn handoff_only_clears_old_receipt_after_actual_new_modal() {
        let clears = std::cell::Cell::new(0);
        assert_eq!(
            complete_handoff(false, || {
                clears.set(clears.get() + 1);
                true
            }),
            HandoffOutcome::OpenFailed
        );
        assert_eq!(clears.get(), 0);
        assert_eq!(
            complete_handoff(true, || {
                clears.set(clears.get() + 1);
                false
            }),
            HandoffOutcome::ClearFailed
        );
        assert_eq!(clears.get(), 1);
        assert_eq!(
            complete_handoff(true, || {
                clears.set(clears.get() + 1);
                true
            }),
            HandoffOutcome::Opened
        );
        assert_eq!(clears.get(), 2);
        // The same review nonce cannot seed twice or be reused by Copy.
        let binding = binding();
        let nonce = Rc::new(());
        let mut review = Some(CopyReview {
            nonce: nonce.clone(),
            binding,
        });
        let mut seeded = Vec::new();
        assert!(consume_review(
            &mut review,
            &nonce,
            binding,
            true,
            Some("ls"),
            |text| seeded.push(text.to_owned())
        ));
        assert!(!consume_review(
            &mut review,
            &nonce,
            binding,
            true,
            Some("ls"),
            |text| seeded.push(text.to_owned())
        ));
        assert_eq!(seeded, vec!["ls"]);
    }
}
