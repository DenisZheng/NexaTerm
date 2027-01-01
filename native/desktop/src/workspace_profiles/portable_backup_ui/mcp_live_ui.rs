//! Manual metadata-only MCP service tied to the exact profile-panel owner.
//! No auto-start, persisted state, raw token field, or implicit clipboard IO.
use super::*;
use gpui_kit::component::WindowExt;
use session_core::{
    mcp_managed::{
        bound::{StartError, WorkerExit},
        client_config::{self, CopyFormat, CopyGate},
        worker::{Event, Final, Ready, RequestId, StopReason, Worker},
    },
    mcp_protocol::MAX_ROWS,
    profiles::mcp_export::{LiveReviewError, ManagedCatalogReview},
};
use std::{net::SocketAddrV4, num::NonZeroU16, time::Instant};

pub(in crate::workspace_profiles) struct LiveUi {
    pub(super) ticket: Ticket,
    phase: Phase,
    worker: Worker,
    remaining: Option<u64>,
    lifetime: Rc<()>,
    _activation: Subscription,
}
#[derive(Clone)]
struct Summary {
    endpoint: SocketAddrV4,
    recipient: String,
    revision: Option<u64>,
    preview: String,
}
#[derive(Clone, Copy, Eq, PartialEq)]
enum Action {
    Copy(CopyFormat),
    Rotate,
}
#[derive(Clone, Copy)]
struct Pending {
    id: RequestId,
    action: Action,
    generation: u64,
}
enum Phase {
    Select {
        rows: Vec<SavedProfile>,
        selected: BTreeSet<ProfileId>,
        page: usize,
        recipient: Entity<InputState>,
        port: Entity<InputState>,
    },
    Review(Box<ManagedCatalogReview>),
    Starting(Summary),
    Ready {
        summary: Summary,
        ready: Ready,
        copied: bool,
        pending: Option<Pending>,
    },
    Stopping,
    Receipt,
}

fn parse_port(text: &str) -> Option<NonZeroU16> {
    if text.is_empty() || text.len() > 5 || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    NonZeroU16::new(text.parse().ok()?)
}
fn review_error(error: LiveReviewError) -> UiMessage {
    match error {
        LiveReviewError::NeedSavedCatalog | LiveReviewError::Stale => {
            UiMessage::McpLiveCatalogStale
        }
        LiveReviewError::Declined => UiMessage::McpLiveCancelled,
        LiveReviewError::InvalidSelection | LiveReviewError::Policy(_) => {
            UiMessage::McpLiveSelectionInvalid
        }
    }
}
fn final_message(final_receipt: Final, locale: Locale) -> String {
    let message = match final_receipt {
        Final::ReviewFailed(error) => review_error(error),
        Final::StartFailed(StartError::BindFailed) => UiMessage::McpLiveBindFailed,
        Final::StartFailed(_) | Final::RuntimeUnavailable => UiMessage::McpLiveStartFailed,
        Final::CancelledBeforeReady => UiMessage::McpLiveCancelled,
        Final::Stopped { reason, receipt } => {
            let message = match receipt.exit() {
                WorkerExit::ListenerFailed | WorkerExit::TaskFailed => {
                    UiMessage::McpLiveWorkerFailure
                }
                WorkerExit::LeaseExpired => UiMessage::McpLiveLeaseExpired,
                WorkerExit::Stopped if reason == StopReason::CatalogChanged => {
                    UiMessage::McpLiveStoppedStale
                }
                WorkerExit::Stopped => UiMessage::McpLiveStopped,
            };
            return format!("{} · {}", message.text(locale), receipt.endpoint());
        }
        Final::StopUnverified(_) | Final::WorkerLost => UiMessage::McpLiveUnverified,
    };
    message.text(locale).into()
}

fn origin_current(same_context: bool, active_window: bool, may_deactivate: bool) -> bool {
    same_context && (active_window || may_deactivate)
}

impl LiveUi {
    fn set_phase(&mut self, phase: Phase) {
        self.phase = phase;
        self.ticket = Ticket::new(self.ticket.context);
        self.remaining = None;
    }
    fn request_stop(&mut self) -> bool {
        if let Some(task) = self.worker.task() {
            self.worker.cancel(task);
            if !matches!(self.phase, Phase::Stopping) {
                self.set_phase(Phase::Stopping);
            }
            true
        } else {
            false
        }
    }
    fn still_owned(&self, same_context: bool, active_window: bool) -> bool {
        origin_current(
            same_context,
            active_window,
            matches!(
                &self.phase,
                Phase::Ready { pending: None, .. } | Phase::Receipt | Phase::Stopping
            ),
        )
    }
}
impl Workspace {
    pub(super) fn begin_mcp_live(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.profiles.selection_idle() {
            return;
        }
        let Some(context) = self.profile_test_context(window) else {
            return;
        };
        let Some(store) = self.profiles.store.as_ref() else {
            return;
        };
        let rows = store.search_records("").into_iter().cloned().collect();
        let locale = active(cx).effective;
        let recipient = cx.new(|cx| {
            InputState::new(window, cx).placeholder(UiMessage::McpLiveRecipient.text(locale))
        });
        let port = cx
            .new(|cx| InputState::new(window, cx).placeholder(UiMessage::McpLivePort.text(locale)));
        self.profiles.pending_delete = None;
        self.profiles.invalidate_organizer_drag();
        self.invalidate_profile_test(window, cx);
        self.profiles.message = None;
        // Observe the actual deactivation event, not merely 100ms polling.
        // A→inactive→A cannot rescue a pending token/start receipt.
        let lifetime = Rc::new(());
        let activation_owner = lifetime.clone();
        let activation = cx.observe_window_activation(window, move |this, window, cx| {
            if !window.is_window_active() {
                this.mcp_live_on_deactivate(&activation_owner, cx);
            }
        });
        self.profiles.portable_backup = BackupUi::McpLive(Box::new(LiveUi {
            ticket: Ticket::new(context),
            worker: Worker::default(),
            remaining: None,
            lifetime,
            _activation: activation,
            phase: Phase::Select {
                rows,
                selected: BTreeSet::new(),
                page: 0,
                recipient,
                port,
            },
        }));
        cx.notify();
    }
    fn mcp_live_on_deactivate(&mut self, owner: &Rc<()>, cx: &mut Context<Self>) {
        let BackupUi::McpLive(d) = &mut self.profiles.portable_backup else {
            return;
        };
        if !Rc::ptr_eq(&d.lifetime, owner) || d.still_owned(true, false) {
            return;
        }
        if !d.request_stop() {
            d.set_phase(Phase::Receipt);
        }
        self.profiles.message = Some(
            UiMessage::McpLiveScopeLost
                .text(active(cx).effective)
                .into(),
        );
        cx.notify();
    }

    fn review_mcp_live(&mut self, ticket: &Ticket, window: &mut Window, cx: &mut Context<Self>) {
        if !self.backup_current(ticket, window, true) {
            return;
        }
        let BackupUi::McpLive(d) = &self.profiles.portable_backup else {
            return;
        };
        let Phase::Select {
            rows,
            selected,
            recipient,
            port,
            ..
        } = &d.phase
        else {
            return;
        };
        let recipient = recipient.read(cx);
        let port = port.read(cx);
        let locale = active(cx).effective;
        let parsed = (!port.is_composing() && !recipient.is_composing())
            .then(|| parse_port(&port.text().to_string()))
            .flatten();
        let Some(parsed) = parsed else {
            self.profiles.message = Some(UiMessage::McpLiveSelectionInvalid.text(locale).into());
            cx.notify();
            return;
        };
        let chosen = rows
            .iter()
            .filter(|r| selected.contains(&r.id))
            .cloned()
            .collect::<Vec<_>>();
        let Some(store) = self.profiles.store.as_ref() else {
            return;
        };
        let review = store.draft_mcp_live(&chosen, recipient.text().to_string(), parsed);
        let BackupUi::McpLive(d) = &mut self.profiles.portable_backup else {
            return;
        };
        match review {
            Ok(review) => {
                d.set_phase(Phase::Review(Box::new(review)));
                self.profiles.message = None;
            }
            Err(error) => self.profiles.message = Some(review_error(error).text(locale).into()),
        }
        cx.notify();
    }
    fn start_mcp_live(&mut self, ticket: &Ticket, window: &mut Window, cx: &mut Context<Self>) {
        if !self.backup_current(ticket, window, true) {
            return;
        }
        let BackupUi::McpLive(d) = &mut self.profiles.portable_backup else {
            return;
        };
        if !matches!(d.phase, Phase::Review(_)) {
            return;
        }
        let Phase::Review(review) = std::mem::replace(&mut d.phase, Phase::Receipt) else {
            return;
        };
        let summary = Summary {
            endpoint: review.endpoint(),
            recipient: review.recipient().into(),
            revision: review.revision(),
            preview: review.preview().into(),
        };
        let locale = active(cx).effective;
        match d.worker.start(*review, true) {
            Ok(_) => {
                d.set_phase(Phase::Starting(summary));
                self.profiles.message = None;
            }
            Err(_) => {
                d.set_phase(Phase::Receipt);
                self.profiles.message = Some(UiMessage::McpLiveStartFailed.text(locale).into());
            }
        }
        cx.notify();
    }
    fn command_mcp_live(
        &mut self,
        ticket: &Ticket,
        action: Action,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.backup_current(ticket, window, true)
            || window.has_active_dialog(cx)
            || cx.has_active_drag()
        {
            return;
        }
        let BackupUi::McpLive(d) = &mut self.profiles.portable_backup else {
            return;
        };
        let Some(task) = d.worker.task() else {
            return;
        };
        let Phase::Ready {
            ready,
            copied,
            pending,
            ..
        } = &mut d.phase
        else {
            return;
        };
        if pending.is_some() || (matches!(action, Action::Copy(_)) && *copied) {
            return;
        }
        let result = match action {
            Action::Copy(_) => d.worker.copy(task, ready.generation),
            Action::Rotate => d.worker.rotate(task, ready.generation),
        };
        match result {
            Ok(id) => {
                *pending = Some(Pending {
                    id,
                    action,
                    generation: ready.generation,
                });
                d.ticket = Ticket::new(d.ticket.context);
                self.profiles.message = None;
            }
            Err(_) => {
                self.profiles.message = Some(
                    UiMessage::McpLiveUnavailable
                        .text(active(cx).effective)
                        .into(),
                );
            }
        }
        cx.notify();
    }
    pub(super) fn cancel_mcp_live(
        &mut self,
        ticket: &Ticket,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let BackupUi::McpLive(d) = &mut self.profiles.portable_backup else {
            return;
        };
        if !d.ticket.same(ticket) {
            return;
        }
        if d.request_stop() {
            self.profiles.message =
                Some(UiMessage::McpLiveStopping.text(active(cx).effective).into());
            cx.notify();
        } else {
            self.backup_fail(
                UiMessage::McpLiveCancelled.text(active(cx).effective),
                window,
                cx,
            );
        }
    }
    pub(super) fn guard_mcp_live_close(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let BackupUi::McpLive(d) = &mut self.profiles.portable_backup else {
            return true;
        };
        if d.request_stop() {
            self.profiles.message = Some(
                UiMessage::McpLiveCloseWait
                    .text(active(cx).effective)
                    .into(),
            );
            cx.notify();
            return false;
        }
        self.profiles.portable_backup = BackupUi::Idle;
        true
    }
    fn ack_mcp_live(&mut self, ticket: &Ticket, cx: &mut Context<Self>) {
        if matches!(&self.profiles.portable_backup,BackupUi::McpLive(d) if d.ticket.same(ticket)&&matches!(d.phase,Phase::Receipt)&&d.worker.task().is_none())
        {
            self.profiles.portable_backup = BackupUi::Idle;
            self.profiles.message = None;
            cx.notify();
        }
    }
    pub(super) fn poll_mcp_live(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let context = self.profile_import_context(window);
        let active_window = window.is_window_active();
        let disclosure_live =
            active_window && !window.has_active_dialog(cx) && !cx.has_active_drag();
        let locale = active(cx).effective;
        let BackupUi::McpLive(d) = &mut self.profiles.portable_backup else {
            return;
        };
        let same_context = context == Some(d.ticket.context);
        let owned = d.still_owned(same_context, active_window);
        if let Some(task) = d.worker.task() {
            if let Some(receipt) = d.worker.take_finished(task) {
                d.set_phase(Phase::Receipt);
                self.profiles.message = Some(final_message(receipt, locale));
                cx.notify();
                return;
            }
            if !owned && !matches!(d.phase, Phase::Stopping) {
                d.request_stop();
                self.profiles.message = Some(UiMessage::McpLiveScopeLost.text(locale).into());
                cx.notify();
                return;
            }
            if matches!(d.phase, Phase::Stopping) {
                return;
            }
            if let Some(event) = d.worker.take_event(task) {
                let mut invalid = false;
                match event {
                    Event::Ready(ready) => {
                        if let Phase::Starting(summary) = &d.phase
                            && ready.endpoint == summary.endpoint
                            && ready.generation == 1
                            && active_window
                            && same_context
                            && ready.deadline > Instant::now()
                        {
                            d.set_phase(Phase::Ready {
                                summary: summary.clone(),
                                ready,
                                copied: false,
                                pending: None,
                            });
                            self.profiles.message =
                                Some(UiMessage::McpLiveReady.text(locale).into());
                        } else {
                            invalid = true;
                        }
                    }
                    Event::Token {
                        request,
                        ready: receipt,
                        secret,
                    } => {
                        if let Phase::Ready {
                            ready,
                            copied,
                            pending,
                            ..
                        } = &mut d.phase
                            && let Some(format) = pending.and_then(|p| match p.action {
                                Action::Copy(format)
                                    if p.id == request && p.generation == ready.generation =>
                                {
                                    Some(format)
                                }
                                _ => None,
                            })
                            && (CopyGate {
                                same_context,
                                active_window: disclosure_live,
                                exact_pending: true,
                                exact_ready: receipt == *ready,
                                unexpired: ready.deadline > Instant::now(),
                            })
                            .claim(copied, ready.endpoint)
                        {
                            // Both formats consume the same claim and same
                            // one-shot worker receipt. The secret's live
                            // owner and generation are checked again.
                            if secret
                                .disclose(|s| {
                                    format.deliver(ready.endpoint, s, |payload| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(payload))
                                    })
                                })
                                .is_ok_and(|delivered| delivered)
                            {
                                *pending = None;
                                d.ticket = Ticket::new(d.ticket.context);
                                self.profiles.message = Some(
                                    match format {
                                        CopyFormat::RawBearer => UiMessage::McpLiveCopied,
                                        CopyFormat::StreamableHttp => {
                                            UiMessage::McpLiveConfigCopied
                                        }
                                    }
                                    .text(locale)
                                    .into(),
                                );
                            } else {
                                invalid = true;
                            }
                        } else {
                            invalid = true;
                        }
                    }
                    Event::Rotated {
                        request,
                        ready: receipt,
                    } => {
                        if let Phase::Ready {
                            ready,
                            copied,
                            pending,
                            ..
                        } = &mut d.phase
                            && pending.is_some_and(|p| {
                                p.id == request
                                    && p.action == Action::Rotate
                                    && p.generation == ready.generation
                            })
                            && ready.generation.checked_add(1) == Some(receipt.generation)
                            && ready.endpoint == receipt.endpoint
                            && ready.deadline == receipt.deadline
                            && active_window
                            && same_context
                            && receipt.deadline > Instant::now()
                        {
                            *ready = receipt;
                            *copied = false;
                            *pending = None;
                            d.ticket = Ticket::new(d.ticket.context);
                            self.profiles.message =
                                Some(UiMessage::McpLiveRotated.text(locale).into());
                        } else {
                            invalid = true;
                        }
                    }
                    Event::Denied { request, .. } => {
                        if let Phase::Ready { pending, .. } = &mut d.phase
                            && pending.is_some_and(|p| p.id == request)
                            && active_window
                            && same_context
                        {
                            *pending = None;
                            d.ticket = Ticket::new(d.ticket.context);
                            self.profiles.message =
                                Some(UiMessage::McpLiveUnavailable.text(locale).into());
                        } else {
                            invalid = true;
                        }
                    }
                }
                if invalid {
                    d.request_stop();
                    self.profiles.message = Some(UiMessage::McpLiveScopeLost.text(locale).into());
                }
                cx.notify();
            }
            if let Phase::Ready { ready, .. } = &d.phase {
                let remaining = ready
                    .deadline
                    .saturating_duration_since(Instant::now())
                    .as_secs();
                if d.remaining != Some(remaining) {
                    d.remaining = Some(remaining);
                    cx.notify();
                }
            }
        } else if !owned && !matches!(d.phase, Phase::Receipt) {
            self.backup_fail(UiMessage::McpLiveCancelled.text(locale), window, cx);
        }
    }

    pub(super) fn render_mcp_live(&self, d: &LiveUi, cx: &Context<Self>) -> Div {
        let locale = active(cx).effective;
        let t = d.ticket.clone();
        let label = match d.phase {
            Phase::Receipt => UiMessage::McpLiveReceipt,
            Phase::Starting(_) | Phase::Ready { .. } | Phase::Stopping => UiMessage::McpLiveStop,
            _ => UiMessage::PortableCancel,
        };
        let base=div().flex().flex_col().gap_2().p_1()
            .child(div().flex().gap_1().child(div().flex_1().child(UiMessage::McpLiveTitle.text(locale)))
                .child(Button::new("mcp-live-close").small().ghost().label(label.text(locale))
                    .disabled(matches!(d.phase,Phase::Stopping))
                    .on_click(cx.listener(move|this,_,window,cx|{
                        if matches!(&this.profiles.portable_backup,BackupUi::McpLive(d) if matches!(d.phase,Phase::Receipt)){
                            this.ack_mcp_live(&t,cx);
                        }else{this.cancel_mcp_live(&t,window,cx);}
                    }))))
            .child(div().text_xs().child(UiMessage::McpLiveIntro.text(locale)))
            .children(self.profiles.message.iter().map(|m|div().text_xs().child(m.clone())));
        match &d.phase {
            Phase::Select {
                rows,
                selected,
                page,
                recipient,
                port,
            } => {
                let t = d.ticket.clone();
                let count = rows.len();
                let page = *page;
                base.child(Input::new(recipient).small())
                    .child(Input::new(port).small())
                    .child(div().text_xs().child(format!(
                        "{} / {MAX_ROWS} · {} / {}",
                        selected.len(),
                        page + 1,
                        pages(count)
                    )))
                    .child(
                        div()
                            .flex()
                            .gap_1()
                            .children([false, true].into_iter().map(|next| {
                                let t = t.clone();
                                Button::new(("mcp-live-page", usize::from(next)))
                                    .small()
                                    .label(if next {
                                        UiMessage::PortableNextPage.text(locale)
                                    } else {
                                        UiMessage::PortablePreviousPage.text(locale)
                                    })
                                    .disabled(if next {
                                        page + 1 >= pages(count)
                                    } else {
                                        page == 0
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if !this.backup_current(&t, window, true) {
                                            return;
                                        }
                                        if let BackupUi::McpLive(d) =
                                            &mut this.profiles.portable_backup
                                            && let Phase::Select { page, .. } = &mut d.phase
                                        {
                                            *page = if next {
                                                page.saturating_add(1)
                                            } else {
                                                page.saturating_sub(1)
                                            };
                                            d.ticket = Ticket::new(t.context);
                                            cx.notify();
                                        }
                                    }))
                            })),
                    )
                    .children(rows.iter().enumerate().skip(page * PAGE).take(PAGE).map(
                        |(i, row)| {
                            let t = t.clone();
                            let id = row.id.clone();
                            let on = selected.contains(&id);
                            Button::new(("mcp-live-profile", i))
                                .small()
                                .ghost()
                                .label(format!(
                                    "{} {} · {}@{}",
                                    if on { "✓" } else { "□" },
                                    row.profile.label,
                                    row.profile.user,
                                    row.profile.address
                                ))
                                .disabled(!on && selected.len() >= MAX_ROWS)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if !this.backup_current(&t, window, true) {
                                        return;
                                    }
                                    if let BackupUi::McpLive(d) = &mut this.profiles.portable_backup
                                        && let Phase::Select { selected, .. } = &mut d.phase
                                    {
                                        if on {
                                            selected.remove(&id);
                                        } else if selected.len() < MAX_ROWS {
                                            selected.insert(id.clone());
                                        }
                                        d.ticket = Ticket::new(t.context);
                                        cx.notify();
                                    }
                                }))
                        },
                    ))
                    .child(
                        Button::new("mcp-live-review")
                            .small()
                            .label(UiMessage::McpLiveReview.text(locale))
                            .disabled(selected.is_empty())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.review_mcp_live(&t, window, cx)
                            })),
                    )
            }
            Phase::Review(review) => {
                let t = d.ticket.clone();
                let summary = Summary {
                    endpoint: review.endpoint(),
                    recipient: review.recipient().into(),
                    revision: review.revision(),
                    preview: review.preview().into(),
                };
                render_summary(base, &summary, locale)
                    .child(
                        div()
                            .text_xs()
                            .child(UiMessage::McpLiveReviewWarning.text(locale)),
                    )
                    .child(
                        Button::new("mcp-live-confirm")
                            .small()
                            .label(UiMessage::McpLiveConfirm.text(locale))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.start_mcp_live(&t, window, cx)
                            })),
                    )
            }
            Phase::Starting(summary) => {
                render_summary(base, summary, locale).child(UiMessage::McpLiveStarting.text(locale))
            }
            Phase::Ready {
                summary,
                ready,
                copied,
                pending,
            } => {
                let copy = d.ticket.clone();
                let rotate = copy.clone();
                let copy_config = copy.clone();
                let preview = client_config::preview(ready.endpoint);
                render_summary(base, summary, locale)
                    .child(format!(
                        "{} · gen {} · {} s",
                        ready.endpoint,
                        ready.generation,
                        ready
                            .deadline
                            .saturating_duration_since(Instant::now())
                            .as_secs()
                    ))
                    .child(
                        div()
                            .text_xs()
                            .child(UiMessage::McpLiveClipboardWarning.text(locale)),
                    )
                    .when(pending.is_some(), |base| {
                        base.child(UiMessage::McpLivePending.text(locale))
                    })
                    .child(
                        Button::new("mcp-live-copy")
                            .small()
                            .label(UiMessage::McpLiveCopy.text(locale))
                            .disabled(
                                *copied || pending.is_some() || ready.deadline <= Instant::now(),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.command_mcp_live(
                                    &copy,
                                    Action::Copy(CopyFormat::RawBearer),
                                    window,
                                    cx,
                                )
                            })),
                    )
                    .child(
                        div()
                            .text_xs()
                            .child(UiMessage::McpLiveConfigPreview.text(locale)),
                    )
                    .children(preview.as_ref().map(|json| {
                        div()
                            .text_xs()
                            .children(json.lines().map(|line| div().child(line.to_owned())))
                    }))
                    .child(
                        Button::new("mcp-live-copy-config")
                            .small()
                            .label(UiMessage::McpLiveCopyConfig.text(locale))
                            .disabled(
                                *copied
                                    || pending.is_some()
                                    || preview.is_none()
                                    || ready.deadline <= Instant::now(),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.command_mcp_live(
                                    &copy_config,
                                    Action::Copy(CopyFormat::StreamableHttp),
                                    window,
                                    cx,
                                )
                            })),
                    )
                    .child(
                        Button::new("mcp-live-rotate")
                            .small()
                            .label(UiMessage::McpLiveRotate.text(locale))
                            .disabled(pending.is_some() || ready.deadline <= Instant::now())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.command_mcp_live(&rotate, Action::Rotate, window, cx)
                            })),
                    )
            }
            Phase::Stopping => base.child(UiMessage::McpLiveStopping.text(locale)),
            Phase::Receipt => base,
        }
    }
}
fn render_summary(base: Div, summary: &Summary, locale: Locale) -> Div {
    let version = summary.revision.map_or_else(
        || match locale {
            Locale::English => "V5 exact content".to_owned(),
            Locale::SimplifiedChinese => "V5 内容相等核对".to_owned(),
        },
        |r| format!("V6 {r}"),
    );
    base.child(format!(
        "http://{} · {} · {}",
        summary.endpoint, summary.recipient, version
    ))
    .child(
        div().text_xs().children(
            summary
                .preview
                .lines()
                .map(|line| div().child(line.to_owned())),
        ),
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    #[::core::prelude::v1::test]
    fn strict_numeric_nonzero_port_only() {
        for bad in [
            "",
            "0",
            "65536",
            "-1",
            "+1",
            "1 ",
            " 1",
            "127.0.0.1:3",
            "１",
        ] {
            assert!(parse_port(bad).is_none());
        }
        assert_eq!(parse_port("1").unwrap().get(), 1);
        assert_eq!(parse_port("65535").unwrap().get(), 65535);
    }
    #[::core::prelude::v1::test]
    fn focus_loss_only_allowed_for_idle_ready_not_sensitive_receipts() {
        assert!(origin_current(true, false, true));
        assert!(!origin_current(true, false, false));
        assert!(!origin_current(false, true, true));
    }
}
