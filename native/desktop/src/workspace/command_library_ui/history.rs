//! History management has no command-queue, copy, replay or profile resolver.
//! Text is displayed only after a current explicit click and hidden on scope
//! retirement. Destructive actions use exact catalog/row CAS.
use super::*;
use session_core::profiles::command_history::{ClearReview, Entry, HistoryStore, Source};
#[derive(Clone, Eq, PartialEq)]
enum Review {
    Reveal(Entry),
    Delete(Entry),
    Clear(ClearReview),
}
pub(super) struct HistoryPanel {
    store: Option<HistoryStore>,
    review: Option<Review>,
    notice: Option<M>,
    presentation: Rc<()>,
}
impl HistoryPanel {
    pub(super) fn open() -> Self {
        let store = HistoryStore::open().ok();
        let notice = store.is_none().then_some(M::HistoryReadFailed);
        Self {
            store,
            review: None,
            notice,
            presentation: Rc::new(()),
        }
    }
    fn current_presentation(&self, token: &Rc<()>) -> bool {
        Rc::ptr_eq(&self.presentation, token)
    }
    fn rotate(&mut self) {
        self.presentation = Rc::new(());
    }
    fn current_row(&self, expected: &Entry) -> bool {
        self.store
            .as_ref()
            .is_some_and(|s| s.recent(200).any(|e| e == expected))
    }
    fn prepare(&mut self, review: Review) {
        self.rotate();
        let Some(store) = self.store.as_mut() else {
            return;
        };
        if store.reload().is_err() {
            self.review = None;
            self.notice = Some(M::HistoryChanged);
            return;
        }
        let current = match &review {
            Review::Reveal(e) | Review::Delete(e) => self.current_row(e),
            Review::Clear(plan) => self
                .store
                .as_ref()
                .is_some_and(|s| &s.review_clear() == plan),
        };
        self.review = current.then_some(review);
        self.notice = (!current).then_some(M::HistoryRecordChanged);
    }
    fn confirm(&mut self, expected: &Review) {
        if self.review.as_ref() != Some(expected) {
            return;
        }
        if matches!(expected, Review::Reveal(_)) {
            return;
        }
        self.review = None;
        self.rotate();
        let Some(store) = self.store.as_mut() else {
            return;
        };
        let result = match expected {
            Review::Delete(row) => store.delete(row),
            Review::Clear(plan) => store.clear(plan),
            Review::Reveal(_) => unreachable!(),
        };
        self.notice = Some(if result.is_ok() {
            M::HistoryDeleted
        } else {
            M::HistoryDeleteIncomplete
        });
        if result.is_ok() && store.reload().is_err() {
            self.store = None;
            self.notice = Some(M::HistoryDeletedReloadFailed);
        }
    }
    pub(super) fn render(&self, cx: &mut Context<LibraryView>) -> Div {
        let refresh_token = self.presentation.clone();
        let mut view = div()
            .flex_1()
            .min_h(px(0.))
            .flex()
            .flex_col()
            .gap_2()
            .child(div().text_xs().child(tr(cx, M::HistoryPolicy)))
            .children(self.notice.map(|m| div().text_xs().child(tr(cx, m))))
            .child(
                Button::new("history-refresh")
                    .small()
                    .label(tr(cx, M::HistoryReload))
                    .on_click(cx.listener(move |this, _, w, cx| {
                        if this.live(w, cx)
                            && this
                                .history
                                .as_ref()
                                .is_some_and(|p| p.current_presentation(&refresh_token))
                        {
                            this.history = Some(Self::open());
                            cx.notify();
                        }
                    })),
            );
        if let Some(review) = self.review.clone() {
            let confirm_token = self.presentation.clone();
            let back_token = self.presentation.clone();
            let description = match &review {
                Review::Reveal(e) => format!(
                    "{}: {:?}\n{}\n{} {} {}",
                    tr(cx, M::HistoryEscaped),
                    e.command,
                    if e.append_enter {
                        tr(cx, M::CommandAppendCr)
                    } else {
                        tr(cx, M::CommandNoCr)
                    },
                    tr(cx, M::HistoryAdmitted),
                    e.admitted.len(),
                    tr(cx, M::HistoryRemoteUnknown)
                ),
                Review::Delete(e) => match i18n::active(cx).effective {
                    Locale::English => format!(
                        "Delete history #{} (does not affect command library or send commands)?",
                        e.order()
                    ),
                    Locale::SimplifiedChinese => {
                        format!("删除历史 #{}（不影响命令库、不会发送命令）？", e.order())
                    }
                },
                Review::Clear(p) => match i18n::active(cx).effective {
                    Locale::English => format!(
                        "Explicitly clear all {} history records? This does not affect the command library or terminals.",
                        p.count()
                    ),
                    Locale::SimplifiedChinese => format!(
                        "明确清空全部 {} 条历史记录？此操作不影响命令库与终端。",
                        p.count()
                    ),
                },
            };
            let destructive = !matches!(review, Review::Reveal(_));
            return view
                .child(
                    div()
                        .id("history-review-text")
                        .flex_1()
                        .min_h(px(0.))
                        .overflow_y_scroll()
                        .child(description),
                )
                .when(destructive, |d| {
                    d.child(
                        Button::new("history-confirm")
                            .small()
                            .label(tr(cx, M::HistoryConfirmDelete))
                            .on_click(cx.listener(move |this, event: &ClickEvent, w, cx| {
                                if !event.is_keyboard()
                                    && this.live(w, cx)
                                    && let Some(panel) = this.history.as_mut()
                                    && panel.current_presentation(&confirm_token)
                                {
                                    panel.confirm(&review);
                                    cx.notify();
                                }
                            })),
                    )
                })
                .child(
                    Button::new("history-back")
                        .small()
                        .label(tr(cx, M::HistoryBack))
                        .on_click(cx.listener(move |this, _, w, cx| {
                            if this.live(w, cx)
                                && let Some(panel) = this.history.as_mut()
                                && panel.current_presentation(&back_token)
                            {
                                panel.review = None;
                                panel.rotate();
                                cx.notify();
                            }
                        })),
                );
        }
        let Some(store) = &self.store else {
            return view;
        };
        let plan = store.review_clear();
        let count = plan.count();
        let clear_token = self.presentation.clone();
        view = view.child(
            Button::new("history-clear")
                .small()
                .label(format!(
                    "{} {count} {}…",
                    tr(cx, M::HistoryClearAll),
                    tr(cx, M::CommandGroupRecords)
                ))
                .disabled(count == 0)
                .on_click(cx.listener(move |this, _, w, cx| {
                    if this.live(w, cx)
                        && let Some(panel) = this.history.as_mut()
                        && panel.current_presentation(&clear_token)
                    {
                        panel.prepare(Review::Clear(plan.clone()));
                        cx.notify();
                    }
                })),
        );
        view.child(
            div()
                .id("history-rows")
                .flex_1()
                .min_h(px(0.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap_1()
                .when(count == 0, |d| d.child(tr(cx, M::HistoryEmpty)))
                .children(store.recent(200).map(|e| {
                    let reveal = e.clone();
                    let deletion = e.clone();
                    let reveal_token = self.presentation.clone();
                    let deletion_token = self.presentation.clone();
                    let kind = match e.source {
                        Source::ExplicitSender => "MultiExec",
                        Source::LibrarySnippet => tr(cx, M::HistoryLibrary),
                    };
                    div()
                        .flex()
                        .gap_2()
                        .items_center()
                        .child(div().flex_1().text_xs().child(format!(
                            "#{} · {} · {} {} · {} {}",
                            e.order(),
                            kind,
                            e.command.len() + usize::from(e.append_enter),
                            tr(cx, M::CommandBytes),
                            e.admitted.len(),
                            tr(cx, M::HistoryAdmitted)
                        )))
                        .child(
                            Button::new(SharedString::from(format!("history-reveal-{}", e.id())))
                                .small()
                                .label(tr(cx, M::HistoryReveal))
                                .on_click(cx.listener(move |this, event: &ClickEvent, w, cx| {
                                    if !event.is_keyboard()
                                        && this.live(w, cx)
                                        && let Some(panel) = this.history.as_mut()
                                        && panel.current_presentation(&reveal_token)
                                    {
                                        panel.prepare(Review::Reveal(reveal.clone()));
                                        cx.notify();
                                    }
                                })),
                        )
                        .child(
                            Button::new(SharedString::from(format!("history-delete-{}", e.id())))
                                .small()
                                .label(tr(cx, M::DeleteEllipsis))
                                .on_click(cx.listener(move |this, _, w, cx| {
                                    if this.live(w, cx)
                                        && let Some(panel) = this.history.as_mut()
                                        && panel.current_presentation(&deletion_token)
                                    {
                                        panel.prepare(Review::Delete(deletion.clone()));
                                        cx.notify();
                                    }
                                })),
                        )
                })),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use session_core::{
        multi_exec::QueueReceipt,
        profiles::command_history::{SessionStamp, Target},
    };
    #[::core::prelude::v1::test]
    fn history_review_rotates_presentation_and_stale_clear_never_erases_new_row() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("explicit-command-history.json");
        let stamp = SessionStamp::new();
        let mut store = HistoryStore::at(path.clone()).unwrap();
        let add = |store: &mut HistoryStore, command: &str| {
            store
                .record(
                    true,
                    Source::ExplicitSender,
                    command.into(),
                    false,
                    vec![(
                        Target::new(&stamp, 1, 2, 3, None).unwrap(),
                        QueueReceipt::Queued,
                    )],
                )
                .unwrap()
                .unwrap()
        };
        let a = add(&mut store, "echo A");
        let mut panel = HistoryPanel {
            store: Some(store),
            review: None,
            notice: None,
            presentation: Rc::new(()),
        };
        let token = panel.presentation.clone();
        panel.prepare(Review::Reveal(a.clone()));
        assert!(!panel.current_presentation(&token));
        assert!(matches!(panel.review, Some(Review::Reveal(_))));
        let plan = Review::Clear(panel.store.as_ref().unwrap().review_clear());
        panel.prepare(plan.clone());
        let mut external = HistoryStore::at(path.clone()).unwrap();
        add(&mut external, "echo B");
        panel.confirm(&plan);
        assert_eq!(
            HistoryStore::at(path.clone()).unwrap().recent(200).count(),
            2
        );
        panel.prepare(Review::Delete(a.clone()));
        panel.confirm(&Review::Delete(a));
        assert_eq!(
            HistoryStore::at(path)
                .unwrap()
                .recent(200)
                .next()
                .unwrap()
                .command,
            "echo B"
        );
    }
}
