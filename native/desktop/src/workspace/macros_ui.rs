//! Explicit in-memory one-terminal macro sender. No keyboard/output capture.
use super::*;
use gpui_kit::component::{
    WindowExt,
    input::{Input, InputEvent},
};
use session_core::{
    macro_protocol::{
        self as protocol, DispatchId, DraftEdit, DraftOrigin, DraftPlan, DraftStep, Next, Playback,
        RecordStop, RecordTicket, Recorder, ReviewedPlan, Step, WriteOutcome,
    },
    multi_exec::CommandText,
    profiles::SavedProfile,
    reviewed_input::{Receipt, Task},
};
use std::{rc::Rc, time::Instant};

#[derive(Clone, Eq, PartialEq)]
struct Owner {
    tab: TabId,
    pane: EntityId,
    generation: u64,
    view: EntityId,
    files_context: u64,
    close_epoch: u64,
    saved: Option<SavedProfile>,
    label: String,
    identity: protocol::Owner,
}
#[derive(Clone)]
enum Review {
    Send(Rc<()>, String),
    Replay(Rc<()>, Vec<Step>),
}
impl Review {
    fn ticket(&self) -> &Rc<()> {
        match self {
            Self::Send(ticket, _) | Self::Replay(ticket, _) => ticket,
        }
    }
}
enum Purpose {
    Record(RecordTicket),
    Replay(DispatchId),
}
#[derive(Clone, Copy, Eq, PartialEq)]
struct ReceiptKey {
    lane: u128,
    id: u64,
    generation: u64,
}
impl ReceiptKey {
    fn matches(self, r: &Receipt) -> bool {
        (self.lane, self.id, self.generation) == (r.lane, r.id, r.generation)
    }
}
struct Pending {
    task: Task,
    key: ReceiptKey,
    purpose: Purpose,
    retired: bool,
}
impl Pending {
    fn new(task: Task, purpose: Purpose) -> Self {
        Self {
            key: ReceiptKey {
                lane: task.lane(),
                id: task.id(),
                generation: task.generation(),
            },
            task,
            purpose,
            retired: false,
        }
    }
    fn retire(&mut self) {
        if !self.retired {
            self.retired = true;
            self.task.cancel();
        }
    }
    fn accepted(&self, r: &Receipt) -> bool {
        accepted(self.retired, self.key, r)
    }
}
fn accepted(retired: bool, key: ReceiptKey, r: &Receipt) -> bool {
    !retired && key.matches(r) && r.outcome == WriteOutcome::ChannelAccepted
}
fn receipt_notice(retired: bool, key: ReceiptKey, r: &Receipt) -> (&'static str, bool) {
    if !key.matches(r) {
        return ("回执身份不符，可能已写入；已停止，不重试。", true);
    }
    match (retired, r.outcome) {
        (true, WriteOutcome::ChannelAccepted) => {
            ("停止后的旧写入已获通道接受；不录入、不继续回放。", true)
        }
        (_, WriteOutcome::PotentiallyWritten | WriteOutcome::QueuedOnly) => (
            "写入未确认，可能已写入部分或全部字节；已停止，不重试。",
            true,
        ),
        (_, WriteOutcome::NotAdmitted) => ("此次未进入通道写入；已停止。", retired),
        (false, WriteOutcome::ChannelAccepted) => {
            ("SSH 通道接受本次字节（未确认远端执行）。", false)
        }
    }
}
struct Panel {
    ticket: Rc<()>,
    scope: FocusHandle,
    owner: Owner,
    command: Entity<InputState>,
    delay: Entity<InputState>,
    recorder: Recorder,
    draft: DraftPlan,
    review: Option<Review>,
    playback: Option<Playback>,
    pending: Option<Pending>,
    start: Instant,
    notice: String,
    acknowledge: bool,
    _subscriptions: Vec<Subscription>,
}
impl Panel {
    fn busy(&self) -> bool {
        self.pending.is_some() || self.playback.is_some()
    }
    fn editable(&self) -> bool {
        !self.busy() && !self.recorder.recording() && !self.acknowledge && self.review.is_none()
    }
    fn composing(&self, cx: &App) -> bool {
        self.command.read(cx).is_composing() || self.delay.read(cx).is_composing()
    }
    fn clear_draft(&self, w: &mut Window, cx: &mut App) {
        self.command.update(cx, |i, cx| i.set_value("", w, cx));
        self.delay.update(cx, |i, cx| i.set_value("", w, cx));
    }
    fn retire(&mut self, reason: RecordStop) {
        self.review = None;
        if self.recorder.recording() {
            self.recorder.stop(reason);
        }
        if let Some(mut playback) = self.playback.take() {
            playback.cancel();
        }
        if let Some(pending) = &mut self.pending {
            pending.retire();
        }
    }
    fn stop(&mut self, reason: RecordStop, message: &str) {
        self.retire(reason);
        self.notice = message.into();
    }
}
enum EditIntent {
    Append,
    Replace(usize, DraftStep),
    Delay(usize, DraftStep),
    Remove(usize, DraftStep),
}
#[derive(Default)]
pub(super) struct MacroUi {
    panel: Option<Panel>,
}
impl MacroUi {
    pub(super) fn panel_open(&self) -> bool {
        self.panel.is_some()
    }
}

impl Workspace {
    fn macro_surface_clear(&self, cx: &App) -> bool {
        !(self.launcher_panel_open()
            || self.ai_ui.panel_open()
            || self.display_settings.panel_open()
            || self.vault_ui.panel_open()
            || self.show_files
            || self.closing.is_some()
            || self.close_notice.is_some()
            || self.monitor_panel.is_some()
            || self.snapshot_panel.is_some()
            || self.command_panel.is_some()
            || self.network_diagnostic.panel_open()
            || self.docker_inventory.panel_open()
            || self.scheduled_inventory.panel_open()
            || self.forwarding.panel_open()
            || self.quick_search.is_some()
            || self.multi_exec.is_some()
            || self.group_connect.preview_open()
            || self.group_connect.has_active_attempt()
            || self.serial.is_some()
            || self.wsl_selecting()
            || self.grow.is_some()
            || self.moving.is_some()
            || self.shown_editor.is_some()
            || self.pending_editor.is_some()
            || self.choosing_transfer_path
            || !self.profiles.selection_idle()
            || self.profiles.search_composing(cx))
    }
    fn macro_owner(&self, cx: &App) -> Option<Owner> {
        if !self.macro_surface_clear(cx) {
            return None;
        }
        let tab = self.active()?;
        let TerminalTab::One(view) = &tab.view else {
            return None;
        };
        let pane = self.active_pane()?;
        let ssh = pane.read(cx);
        let (generation, _, _) = ssh.multi_exec_endpoint()?;
        if tab.panes.len() != 1 || !ssh.macro_input_ready(generation) {
            return None;
        }
        let saved = ssh.saved_origin().cloned();
        let label = self.active_single_command_target(cx)?.label().to_string();
        Some(Owner {
            tab: tab.id,
            pane: pane.entity_id(),
            generation,
            view: view.entity_id(),
            files_context: self.files_context,
            close_epoch: self.close_epoch,
            saved,
            label,
            identity: protocol::Owner::new(
                &self.command_history_stamp,
                tab.id.0,
                pane.entity_id().as_u64(),
                generation,
            ),
        })
    }
    fn macro_profile_current(&self, o: &Owner) -> bool {
        o.saved.as_ref().is_none_or(|s| {
            self.profiles
                .verify_profile_selection(std::slice::from_ref(s))
                .is_ok()
        })
    }
    pub(super) fn can_open_macro(&self, w: &mut Window, cx: &mut App) -> bool {
        !self.macro_ui.panel_open()
            && w.is_window_active()
            && !w.has_active_dialog(cx)
            && !cx.has_active_drag()
            && self.macro_owner(cx).is_some()
    }
    pub(super) fn open_macro(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if !self.can_open_macro(w, cx) {
            return;
        }
        let Some(owner) = self.macro_owner(cx) else {
            return;
        };
        if !self.macro_profile_current(&owner) {
            return;
        }
        let scope = cx.focus_handle();
        let ticket = Rc::new(());
        let command = cx.new(|cx| InputState::new(w, cx).placeholder("单行普通命令（不输入秘密）"));
        let delay = cx.new(|cx| InputState::new(w, cx).placeholder("步骤延迟 ms（0–60000）"));
        let token = ticket.clone();
        let mut subscriptions = vec![cx.on_focus_out(&scope, w, move |this, _, w, cx| {
            if this.macro_matches(&token) {
                this.suspend_macro(w, cx);
            }
        })];
        for field in [&command, &delay] {
            let token = ticket.clone();
            subscriptions.push(cx.subscribe_in(
                field,
                w,
                move |this, _, event: &InputEvent, w, cx| {
                    if matches!(event, InputEvent::Change) && this.macro_matches(&token) {
                        if let Some(p) = &mut this.macro_ui.panel {
                            p.review = None;
                            if p.busy() {
                                p.stop(RecordStop::User, "输入变化，停止后续派发。");
                            }
                            if p.command.read(cx).text().len()
                                > session_core::multi_exec::MAX_COMMAND_BYTES
                                || p.delay.read(cx).text().len() > 8
                            {
                                p.stop(RecordStop::Invalid, "输入超过限制，已清除；未派发新命令。");
                                p.clear_draft(w, cx);
                            }
                        }
                        cx.notify();
                    }
                },
            ));
        }
        let draft = DraftPlan::new(owner.identity.clone());
        self.macro_ui.panel = Some(Panel {
            ticket: ticket.clone(),
            scope: scope.clone(),
            owner,
            command,
            delay,
            recorder: Default::default(),
            draft,
            review: None,
            playback: None,
            pending: None,
            start: Instant::now(),
            notice: String::new(),
            acknowledge: false,
            _subscriptions: subscriptions,
        });
        self.profiles.invalidate_organizer_drag();
        let weak = cx.weak_entity();
        w.defer(cx, move |w, cx| {
            if w.is_window_active()
                && weak
                    .upgrade()
                    .is_some_and(|e| e.read(cx).macro_matches(&ticket))
            {
                scope.focus(w, cx);
            }
        });
        cx.notify();
    }
    fn macro_matches(&self, ticket: &Rc<()>) -> bool {
        self.macro_ui
            .panel
            .as_ref()
            .is_some_and(|p| Rc::ptr_eq(&p.ticket, ticket))
    }
    fn macro_live(&self, w: &mut Window, cx: &mut App) -> bool {
        self.macro_ui.panel.as_ref().is_some_and(|p| {
            w.is_window_active()
                && !w.has_active_dialog(cx)
                && !cx.has_active_drag()
                && p.scope.contains_focused(w, cx)
                && (!p.busy() || !p.composing(cx))
                && self.macro_owner(cx).as_ref() == Some(&p.owner)
        })
    }
    fn macro_current(&self, ticket: &Rc<()>, w: &mut Window, cx: &mut App) -> bool {
        self.macro_matches(ticket)
            && self.macro_live(w, cx)
            && self
                .macro_ui
                .panel
                .as_ref()
                .is_some_and(|p| !p.composing(cx) && self.macro_profile_current(&p.owner))
    }
    pub(super) fn suspend_macro(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if let Some(p) = &mut self.macro_ui.panel {
            let active = p.recorder.recording()
                || p.playback.is_some()
                || p.review.is_some()
                || p.pending.as_ref().is_some_and(|r| !r.retired)
                || !p.command.read(cx).value().is_empty()
                || !p.delay.read(cx).value().is_empty();
            if active {
                p.stop(
                    RecordStop::StaleOwner,
                    "焦点或连接范围变化，已停止；不会自动恢复。",
                );
                p.clear_draft(w, cx);
                cx.notify();
            }
        }
    }
    fn start_record(&mut self, t: &Rc<()>, w: &mut Window, cx: &mut Context<Self>) {
        if !self.macro_current(t, w, cx) {
            return;
        }
        let p = self.macro_ui.panel.as_mut().unwrap();
        if p.editable() && p.draft.rows().is_empty() {
            p.recorder.clear();
            if p.recorder.start(p.owner.identity.clone()).is_ok() {
                p.start = Instant::now();
                p.notice = "录制已开始；仅记录此处明确发送并获通道接受的命令。".into();
            }
            cx.notify();
        }
    }
    fn stop_macro(&mut self, t: &Rc<()>, w: &mut Window, cx: &mut Context<Self>) {
        if self.macro_matches(t) {
            let p = self.macro_ui.panel.as_mut().unwrap();
            p.stop(RecordStop::User, "已停止；在途写入可能已经发生，等待回执。");
            p.clear_draft(w, cx);
            cx.notify();
        }
    }
    fn review_record(&mut self, t: &Rc<()>, w: &mut Window, cx: &mut Context<Self>) {
        if !self.macro_current(t, w, cx) {
            return;
        }
        let p = self.macro_ui.panel.as_mut().unwrap();
        if p.busy() || p.acknowledge || !p.recorder.recording() || p.review.is_some() {
            return;
        }
        let command = p.command.read(cx).value().to_string();
        if let Err(error) = Step::new(command.clone(), Duration::ZERO) {
            p.stop(
                if error == protocol::Validation::Sensitive {
                    RecordStop::Sensitive
                } else {
                    RecordStop::Invalid
                },
                "命令不符合单行/长度/隐私规则；未发送，已停止录制。",
            );
            p.clear_draft(w, cx);
        } else {
            p.scope.focus(w, cx);
            p.review = Some(Review::Send(Rc::new(()), command));
        }
        cx.notify();
    }
    fn review_replay(&mut self, t: &Rc<()>, w: &mut Window, cx: &mut Context<Self>) {
        if !self.macro_current(t, w, cx) {
            return;
        }
        let p = self.macro_ui.panel.as_mut().unwrap();
        if !p.editable() {
            return;
        }
        if ReviewedPlan::new(p.owner.identity.clone(), p.draft.steps()).is_ok() {
            p.scope.focus(w, cx);
            p.clear_draft(w, cx);
            p.review = Some(Review::Replay(Rc::new(()), p.draft.steps()));
        }
        cx.notify();
    }
    fn send_macro(
        &mut self,
        owner: &Owner,
        command: CommandText,
        cx: &mut Context<Self>,
    ) -> Option<Task> {
        let pane = self.active_pane()?;
        if self.macro_owner(cx).as_ref() != Some(owner)
            || !self.macro_profile_current(owner)
            || pane.entity_id() != owner.pane
        {
            return None;
        }
        pane.update(cx, |ssh, cx| ssh.macro_input(owner.generation, command, cx))
            .ok()
    }
    fn confirm_macro(&mut self, t: &Rc<()>, r: &Rc<()>, w: &mut Window, cx: &mut Context<Self>) {
        if !self.macro_current(t, w, cx) {
            return;
        }
        let p = self.macro_ui.panel.as_mut().unwrap();
        if p.busy() || p.acknowledge || p.review.as_ref().is_none_or(|v| !Rc::ptr_eq(v.ticket(), r))
        {
            return;
        }
        match p.review.take().unwrap() {
            Review::Replay(_, steps) => {
                if p.recorder.recording() || p.draft.steps() != steps {
                    return;
                }
                if let Ok(plan) = ReviewedPlan::new(p.owner.identity.clone(), steps) {
                    p.start = Instant::now();
                    p.playback = Some(Playback::start(plan, Duration::ZERO));
                    p.notice = "回放已开始；只在确切回执及延迟之后派发下一步。".into();
                }
            }
            Review::Send(_, text) => {
                if !p.recorder.recording() || &*p.command.read(cx).value() != text.as_str() {
                    return;
                }
                let owner = p.owner.clone();
                let Some(record) =
                    p.recorder
                        .begin(&owner.identity, &text, true, p.start.elapsed())
                else {
                    p.notice = "录制边界拒绝该命令（长度、隐私、步数或间隔），未发送。".into();
                    p.clear_draft(w, cx);
                    cx.notify();
                    return;
                };
                let Some(command) = CommandText::new(&text, true) else {
                    p.stop(RecordStop::Invalid, "命令无效，未发送。");
                    p.clear_draft(w, cx);
                    cx.notify();
                    return;
                };
                // Clear before issuing. A change notification may retire any
                // future draft review, but never starts or duplicates a write.
                p.clear_draft(w, cx);
                let task = self.send_macro(&owner, command, cx);
                let p = self.macro_ui.panel.as_mut().unwrap();
                if let Some(task) = task {
                    p.pending = Some(Pending::new(task, Purpose::Record(record)));
                    p.notice = "等待真实 SSH 通道写入回执…".into();
                } else {
                    p.stop(RecordStop::WriteUnconfirmed, "本次未进入写入，已停止。");
                }
            }
        }
        cx.notify();
    }
    fn edit_macro(
        &mut self,
        t: &Rc<()>,
        intent: EditIntent,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.macro_current(t, w, cx) {
            return;
        }
        let p = self.macro_ui.panel.as_mut().unwrap();
        if !p.editable() {
            return;
        }
        let delay = || {
            p.delay
                .read(cx)
                .value()
                .parse::<u64>()
                .ok()
                .map(Duration::from_millis)
        };
        let step = || {
            let text = p.command.read(cx).value().to_string();
            Step::new(text, delay()?).ok()
        };
        let action = match intent {
            EditIntent::Append => step().map(DraftEdit::Append),
            EditIntent::Replace(index, expected) => step().map(|step| DraftEdit::Replace {
                index,
                expected,
                step,
            }),
            EditIntent::Delay(index, expected) => delay().map(|delay| DraftEdit::Delay {
                index,
                expected,
                delay,
            }),
            EditIntent::Remove(index, expected) => Some(DraftEdit::Remove { index, expected }),
        };
        let Some(action) = action else {
            p.notice = "步骤无效（单行普通命令、延迟 0–60000 ms），未加入或发送。".into();
            p.clear_draft(w, cx);
            cx.notify();
            return;
        };
        if p.draft.edit(&p.owner.identity, action).is_ok() {
            p.clear_draft(w, cx);
            p.notice = "已编辑内存计划；此操作不发送命令，回放必须重新审核。".into();
        } else {
            p.notice = "编辑被拒绝（步骤、计划总限制或状态变化），未发送。".into();
        }
        cx.notify();
    }
    pub(super) fn poll_macro(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if !self.macro_ui.panel_open() {
            return;
        }
        let live = self.macro_live(w, cx);
        let owner_current = self
            .macro_ui
            .panel
            .as_ref()
            .is_some_and(|p| self.macro_profile_current(&p.owner));
        if !live || !owner_current {
            self.suspend_macro(w, cx);
        }
        let p = self.macro_ui.panel.as_mut().unwrap();
        if let Some(receipt) = p.pending.as_mut().and_then(|p| p.task.poll()) {
            let pending = p.pending.take().unwrap();
            let (notice, ack) = receipt_notice(pending.retired, pending.key, &receipt);
            p.notice = notice.into();
            p.acknowledge |= ack;
            if pending.accepted(&receipt) && live && owner_current {
                match pending.purpose {
                    Purpose::Record(ticket) => {
                        // Only the accepted recorder receipt can populate recorded rows.
                        if !(p
                            .recorder
                            .finish(&p.owner.identity, &ticket, receipt.outcome)
                            && p.draft
                                .copy_recorded(&p.owner.identity, &p.recorder)
                                .is_ok())
                        {
                            p.stop(
                                RecordStop::WriteUnconfirmed,
                                "记录票据已失效；通道接受的旧写入不录入。",
                            );
                            p.acknowledge = true;
                        }
                    }
                    Purpose::Replay(id) => {
                        if p.playback.as_mut().is_none_or(|play| {
                            !play.finish(
                                Some(&p.owner.identity),
                                &id,
                                receipt.outcome,
                                p.start.elapsed(),
                            )
                        }) {
                            p.stop(RecordStop::WriteUnconfirmed, "回放票据已失效；已停止。");
                            p.acknowledge = true;
                        }
                    }
                }
            } else {
                p.retire(RecordStop::WriteUnconfirmed);
            }
            cx.notify();
            // Give the receipt a separate poll before any next write.
            return;
        }
        if !live || !owner_current || p.pending.is_some() || p.acknowledge {
            return;
        }
        let Some(play) = &mut p.playback else { return };
        match play.next(Some(&p.owner.identity), p.start.elapsed()) {
            Next::Wait(_) | Next::AwaitReceipt => {}
            Next::Done(done) => {
                p.playback = None;
                p.notice = format!("回放停止：{done:?}。通道接受不代表远端命令执行成功。");
                cx.notify();
            }
            Next::Dispatch(d) => {
                let owner = p.owner.clone();
                let task = self.send_macro(&owner, d.command, cx);
                let p = self.macro_ui.panel.as_mut().unwrap();
                if let Some(task) = task {
                    p.pending = Some(Pending::new(task, Purpose::Replay(d.id)));
                    p.notice = "等待真实 SSH 通道写入回执…".into();
                } else {
                    p.stop(
                        RecordStop::WriteUnconfirmed,
                        "本步未进入写入；停止回放，不重试。",
                    );
                }
                cx.notify();
            }
        }
    }
    pub(super) fn guard_macro_close(&mut self, w: &mut Window, cx: &mut Context<Self>) -> bool {
        self.suspend_macro(w, cx);
        if self
            .macro_ui
            .panel
            .as_ref()
            .is_some_and(|p| p.pending.is_some() || p.acknowledge)
        {
            return false;
        }
        self.macro_ui.panel = None;
        true
    }
    pub(super) fn render_macro(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let p = self.macro_ui.panel.as_ref()?;
        let t = p.ticket.clone();
        let start = t.clone();
        let stop = t.clone();
        let clear = t.clone();
        let append = t.clone();
        let review = t.clone();
        let replay = t.clone();
        let close = t.clone();
        let ack = t.clone();
        let running = p.recorder.recording();
        let busy = p.busy();
        let blocked = busy || p.acknowledge || p.review.is_some();
        Some(div().id("macro-panel").flex_1().min_h(px(0.)).overflow_y_scroll().flex().flex_col().gap_2().p_2().track_focus(&p.scope)
            .child(div().text_sm().child("宏 · 单窗格 · 仅内存"))
            .child(div().text_xs().child(p.owner.label.clone()))
            .child(div().text_xs().child("仅用于已登录的普通命令 shell。请确认当前不是密码/交互输入提示。不要输入秘密；隐私匹配仅是启发式。不会捕获终端键盘、输出或认证，不保证远端执行。失焦立即停止。"))
            .child(div().text_xs().child(p.notice.clone()))
            .child(div().text_xs().child("可以直接创建手工计划；录制与手工编辑互斥，新增/编辑均不发送。"))
            .child(Button::new("macro-start").small().label("开始录制").disabled(blocked||running||!p.draft.rows().is_empty())
                .on_click(cx.listener(move|this,_,w,cx|this.start_record(&start,w,cx))))
            .child(Button::new("macro-stop").small().label("停止录制/回放").disabled(!running&&!busy&&p.review.is_none())
                .on_click(cx.listener(move|this,_,w,cx|this.stop_macro(&stop,w,cx))))
            .children((!blocked).then(||div().flex().flex_col().gap_1()
                .child(Input::new(&p.command)).child(Input::new(&p.delay))
                .child(Button::new("macro-review-send").small().label("审核一次发送（追加 CR）").disabled(!running)
                    .on_click(cx.listener(move|this,_,w,cx|this.review_record(&review,w,cx))))
                .child(Button::new("macro-append").small().label("添加手工步骤（不发送）").disabled(!p.editable())
                    .on_click(cx.listener(move|this,_,w,cx|this.edit_macro(&append,EditIntent::Append,w,cx))))))
            .children(p.draft.rows().iter().enumerate().map(|(index,row)|{
                let replace=t.clone(); let remove=t.clone(); let update_delay=t.clone();
                let replace_row=row.clone(); let remove_row=row.clone(); let delay_row=row.clone();
                let step=row.step();
                let origin=match row.origin(){DraftOrigin::Recorded=>"录制 · 通道已接受",DraftOrigin::Authored=>"手工/已编辑 · 不代表已发送"};
                div().flex().flex_col().gap_1().border_1().border_color(cx.theme().border).p_1()
                    .child(div().text_xs().child(format!("{} · 延迟 {} ms · 追加 CR · {}",index+1,step.delay().as_millis(),origin)))
                    .child(div().text_xs().child(step.command().escape_debug().to_string()))
                    .child(Button::new(("macro-replace",index)).small().label("用上方输入替换本步").disabled(!p.editable())
                        .on_click(cx.listener(move|this,_,w,cx|this.edit_macro(&replace,EditIntent::Replace(index,replace_row.clone()),w,cx))))
                    .child(Button::new(("macro-delay",index)).small().label("仅替换本步延迟").disabled(!p.editable())
                        .on_click(cx.listener(move|this,_,w,cx|this.edit_macro(&update_delay,EditIntent::Delay(index,delay_row.clone()),w,cx))))
                    .child(Button::new(("macro-remove",index)).small().label("删除本步").disabled(!p.editable())
                        .on_click(cx.listener(move|this,_,w,cx|this.edit_macro(&remove,EditIntent::Remove(index,remove_row.clone()),w,cx))))
            }))
            .child(Button::new("macro-clear").small().label("清空内存计划").disabled(!p.editable())
                .on_click(cx.listener(move|this,_,w,cx|{
                    if this.macro_current(&clear,w,cx){let p=this.macro_ui.panel.as_mut().unwrap();if p.editable(){p.recorder.clear();p.draft.clear();p.clear_draft(w,cx);cx.notify();}}
                })))
            .child(Button::new("macro-review-playback").small().label("审核整个回放计划").disabled(!p.editable()||p.draft.rows().is_empty())
                .on_click(cx.listener(move|this,_,w,cx|this.review_replay(&replay,w,cx))))
            .children(p.review.as_ref().map(|r|{
                let confirm=t.clone();let token=r.ticket().clone();
                let mut preview=div().flex().flex_col().gap_1().border_1().border_color(cx.theme().border).p_1().child(div().text_xs().child(p.owner.label.clone()));
                match r{
                    Review::Send(_,text)=>{preview=preview.child(div().text_xs().child(format!("一次发送，追加 CR：{}",text.escape_debug())));}
                    Review::Replay(_,steps)=>{for (i,s) in steps.iter().enumerate(){preview=preview.child(div().text_xs().child(format!("{} · 等待 {} ms · {} + CR",i+1,s.delay().as_millis(),s.command().escape_debug())));}}
                }
                preview.child(Button::new("macro-confirm").small().primary().label("确认执行此审核（单窗格）")
                    .on_click(cx.listener(move|this,_,w,cx|this.confirm_macro(&confirm,&token,w,cx))))
            }))
            .children(p.acknowledge.then(||Button::new("macro-ack").small().label("知悉旧回执/写入不确定（不重试）").disabled(p.pending.is_some())
                .on_click(cx.listener(move|this,_,_,cx|{if this.macro_matches(&ack){let p=this.macro_ui.panel.as_mut().unwrap();if p.pending.is_none(){p.acknowledge=false;cx.notify();}}}))))
            .child(Button::new("macro-close").small().ghost().label("关闭并丢弃内存计划").disabled(p.pending.is_some()||p.acknowledge)
                .on_click(cx.listener(move|this,_,w,cx|{if this.macro_matches(&close)&&this.guard_macro_close(w,cx){cx.notify();}})))
            .into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[::core::prelude::v1::test]
    fn late_receipt_cannot_advance_another_lane_or_revive() {
        let key = ReceiptKey {
            lane: 123,
            id: 1,
            generation: 9,
        };
        let mut r = Receipt {
            lane: 123,
            id: 1,
            generation: 9,
            outcome: WriteOutcome::ChannelAccepted,
        };
        assert!(accepted(false, key, &r));
        assert!(!accepted(true, key, &r));
        assert!(receipt_notice(true, key, &r).1);
        r.lane = 124;
        assert!(!accepted(false, key, &r));
        assert!(receipt_notice(false, key, &r).1);
        r.lane = 123;
        r.outcome = WriteOutcome::QueuedOnly;
        assert!(!accepted(false, key, &r));
        assert!(receipt_notice(false, key, &r).1);
        r.outcome = WriteOutcome::PotentiallyWritten;
        assert!(receipt_notice(false, key, &r).1);
        r.outcome = WriteOutcome::NotAdmitted;
        assert!(!accepted(false, key, &r));
    }
}
