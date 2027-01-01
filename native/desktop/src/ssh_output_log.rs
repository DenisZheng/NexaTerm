//! Explicit receive-only log workflow for one exact pane. Choosing/preparing
//! never creates a file; the user must review path and risk before start.
use super::*;
use crate::{
    localization::{UiMessage as M, tr},
    workspace::PaneModalToken,
};
use gpui_kit::component::{WindowExt, dialog::DialogId};
use session_core::session_log::{
    Admission, Creation, DEFAULT_LOG_BYTES, Format, Owner, PreparedDestination, State, Status,
    Ticket,
};

pub(super) fn receipt_text(status: Status) -> String {
    let state = match status.state {
        State::Starting => "准备创建文件",
        State::Recording => "正在记录",
        State::Stopping => "停止中，等待写入收尾",
        State::Stopped => "已停止",
        State::LimitReached => "达到100 MiB上限，已停止",
        State::Overflow => "写入队列满，已停止；文件仅含已写前缀",
        State::InvalidEncoding => "收到非有效UTF-8，已停止；文件仅含已写前缀",
        State::Failed(_) => "写入失败；不会自动重试",
    };
    let created = match status.creation {
        Creation::NotCreated => "未创建文件",
        Creation::Created => "新文件已创建",
        Creation::MayHaveCreated => "可能已创建文件，请本地核对",
    };
    format!(
        "{state} · {} 字节 · {created}{}",
        status.bytes_written,
        if status.overflowed {
            " · 有溢出"
        } else {
            ""
        }
    )
}

impl SshView {
    pub(crate) fn bind_pane_modal_workspace(
        &mut self,
        workspace: WeakEntity<crate::workspace::Workspace>,
        window: WindowId,
    ) {
        self.pane_modal_workspace = Some((workspace, window));
    }

    pub(super) fn begin_pane_modal(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<PaneModalToken> {
        let (workspace, bound_window) = self.pane_modal_workspace.clone()?;
        if bound_window != window.window_handle().window_id() {
            return None;
        }
        // The pane listener owns this SshView entity; Workspace only checks
        // exact tab membership and takes the window-bound Files admission gate.
        let owner = cx.entity_id();
        workspace
            .update(cx, |workspace, cx| {
                workspace.begin_pane_modal(owner, window, cx)
            })
            .ok()
            .flatten()
    }

    pub(crate) fn log_status(&self) -> Option<Status> {
        self.session.output_log_status()
    }
    pub(crate) fn log_description(&self, status: Status) -> String {
        format!(
            "{}：{}",
            self.log_destination(status.ticket)
                .map_or_else(|| "会话日志".to_owned(), |p| p.display().to_string()),
            receipt_text(status)
        )
    }
    pub(crate) fn log_destination(&self, ticket: Ticket) -> Option<&std::path::Path> {
        self.output_log_path
            .as_ref()
            .filter(|(t, _)| *t == ticket)
            .map(|(_, p)| p.as_path())
    }
    pub(crate) fn stop_log(&mut self, ticket: Ticket, cx: &mut Context<Self>) -> bool {
        if self
            .log_status()
            .is_none_or(|s| s.ticket != ticket || !s.state.active())
        {
            return false;
        }
        let ok = self.session.stop_output_log(ticket).is_ok();
        cx.notify();
        ok
    }
    pub(crate) fn acknowledge_log(&mut self, ticket: Ticket, cx: &mut Context<Self>) -> bool {
        if self
            .log_status()
            .is_none_or(|s| s.ticket != ticket || s.state.active())
        {
            return false;
        }
        if self.session.clear_output_log(ticket).is_err() {
            return false;
        }
        self.output_log_path = None;
        self.last_output_log = None;
        cx.notify();
        true
    }
    pub(super) fn open_output_log(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.focus.is_rendered(window)
            || !window.is_window_active()
            || window.has_active_dialog(cx)
            || (self.log_status().is_none() && self.session.output_log_owner().is_none())
        {
            return;
        }
        // A pane button may open the modal while Files is visible.
        let Some(closed) = self.begin_pane_modal(window, cx) else {
            return;
        };
        self.abandon_ime();
        let owner = cx.entity();
        let weak = owner.downgrade();
        let receipt = self.log_status().map(|s| s.ticket);
        let reviewed_owner = self.session.output_log_owner();
        let format = self.session.output_log_format();
        let child = cx.new(|cx| {
            let sub = cx.observe(&owner, |_, _, cx| cx.notify());
            LogDialog {
                owner: weak,
                reviewed_owner,
                format_choice: LogFormatChoice::new(format),
                receipt,
                prepared: None,
                choosing: false,
                closed: closed.clone(),
                dialog: None,
                notice: None,
                _subscription: sub,
            }
        });
        let child_render = child.clone();
        let closed_render = closed.clone();
        let dialog = window.open_dialog(cx, move |dialog, window, _cx| {
            let closed = closed_render.clone();
            dialog
                .title("当前窗格会话日志")
                .width((window.viewport_size().width - px(48.)).clamp(px(360.), px(630.)))
                .child(child_render.clone())
                .on_close(move |_, _, _| closed.close())
        });
        child.update(cx, |draft, _| draft.dialog = Some(dialog));
        cx.notify();
    }
}
#[derive(Clone, Copy)]
struct LogFormatChoice {
    format: Format,
    selected: bool,
}
impl LogFormatChoice {
    fn new(format: Format) -> Self {
        Self {
            format,
            selected: format == Format::Utf8,
        }
    }
    fn ready(self, actual: Format) -> bool {
        self.selected && self.format == actual
    }
    fn select_raw(&mut self) {
        if self.format == Format::RawBytes {
            self.selected = true;
        }
    }
}

struct LogDialog {
    owner: WeakEntity<SshView>,
    reviewed_owner: Option<Owner>,
    format_choice: LogFormatChoice,
    receipt: Option<Ticket>,
    prepared: Option<PreparedDestination>,
    choosing: bool,
    closed: PaneModalToken,
    dialog: Option<DialogId>,
    notice: Option<&'static str>,
    _subscription: Subscription,
}
impl LogDialog {
    fn available(&self, window: &Window, cx: &App) -> bool {
        !self.closed.is_closed()
            && self.reviewed_owner.is_some()
            && self.receipt.is_none()
            && self.owner.upgrade().is_some_and(|p| {
                if !self
                    .closed
                    .matches(p.entity_id(), window.window_handle().window_id())
                {
                    return false;
                }
                let p = p.read(cx);
                p.focus.is_rendered(window)
                    && p.session.output_log_owner() == self.reviewed_owner
                    && p.session.output_log_format() == self.format_choice.format
                    && p.log_status().is_none()
            })
    }
    fn choose(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.available(window, cx)
            || !self.format_choice.ready(self.format_choice.format)
            || self.choosing
            || !window.is_window_active()
        {
            return;
        }
        self.prepared = None;
        self.choosing = true;
        self.notice = None;
        let folder = std::env::home_dir().or_else(|| std::env::current_dir().ok());
        let response = cx.prompt_for_new_path(
            folder.as_deref().unwrap_or(std::path::Path::new("")),
            Some(if self.format_choice.format == Format::RawBytes {
                "nexaterm-session-raw.bin"
            } else {
                "nexaterm-session.log"
            }),
        );
        let executor = cx.background_executor().clone();
        cx.notify();
        cx.spawn_in(window, async move |draft, cx| {
            let chosen = response.await;
            let still_current = draft
                .update_in(cx, |d, window, cx| d.available(window, cx))
                .unwrap_or(false);
            if !still_current {
                let _ = draft.update(cx, |d, cx| {
                    d.choosing = false;
                    d.notice = Some("本次审阅已撤销；没有读取或创建日志文件。");
                    cx.notify();
                });
                return;
            }
            let result = match chosen {
                Ok(Ok(Some(path))) => executor
                    .spawn(async move { PreparedDestination::prepare(path) })
                    .await
                    .map(Some)
                    .map_err(|_| "无法安全准备新文件；请核对路径、父目录和现有文件。"),
                Ok(Ok(None)) => Ok(None),
                _ => Err("无法完成系统保存位置选择。"),
            };
            let _ = draft.update_in(cx, |d, window, cx| {
                d.choosing = false;
                if !d.available(window, cx) {
                    d.prepared = None;
                    d.notice = Some("原窗格已变化，没有创建文件。");
                    cx.notify();
                    return;
                }
                match result {
                    Ok(Some(p)) => {
                        d.prepared = Some(p);
                        d.notice = None;
                    }
                    Ok(None) => d.notice = Some("已取消，没有创建文件。"),
                    Err(e) => d.notice = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
    }
    fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.available(window, cx)
            || !self.format_choice.ready(self.format_choice.format)
            || !window.is_window_active()
            || self.choosing
        {
            return;
        }
        let Some(owner) = self.reviewed_owner else {
            return;
        };
        let Some(prepared) = self.prepared.take() else {
            return;
        };
        let path = prepared.path().to_path_buf();
        let format = self.format_choice.format;
        let result = self
            .owner
            .update(cx, |p, cx| {
                if p.session.output_log_owner() != Some(owner)
                    || p.session.output_log_format() != format
                    || !p.focus.is_rendered(window)
                    || p.log_status().is_some()
                {
                    return Err(Admission::Stale);
                }
                let reviewed = prepared
                    .review_with_format(owner, true, DEFAULT_LOG_BYTES, format)
                    .map_err(|_| Admission::Stale)?;
                let ticket = p.session.start_output_log(reviewed)?;
                p.output_log_path = Some((ticket, path));
                p.last_output_log = p.log_status();
                p.start_polling(window, cx);
                cx.notify();
                Ok(ticket)
            })
            .unwrap_or(Err(Admission::Stale));
        match result {
            Ok(ticket) => {
                self.receipt = Some(ticket);
                self.notice = None;
            }
            Err(_) => self.notice = Some("未接纳日志任务；请重新选择并审核。"),
        };
        cx.notify();
    }
    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.prepared = None;
        if let Some(id) = self.dialog.take() {
            window.close_dialog_by_id(id, cx);
        }
        self.closed.close();
        cx.notify();
    }
}
impl Render for LogDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let available = self.available(window, cx);
        let current = self
            .owner
            .upgrade()
            .and_then(|p| p.read(cx).log_status())
            .filter(|s| Some(s.ticket) == self.receipt);
        let path = current.and_then(|s| {
            self.owner.upgrade().and_then(|p| {
                p.read(cx)
                    .log_destination(s.ticket)
                    .map(|p| p.display().to_string())
            })
        });
        let mut body=div().flex().flex_col().gap_2().child("日志只记录开始后收到的终端输出。远端或本地终端可能回显密码、令牌或其他敏感文本；请自行核对保存位置与权限。不记录输入、认证、历史或其他窗格；不会自动启动、覆盖或重试。");
        if self.format_choice.format == Format::RawBytes {
            body = body.child(tr(cx, M::AdvancedSshRawLog));
        }
        if let Some(status) = current {
            body = body
                .child(path.unwrap_or_else(|| "已选定的新文件".into()))
                .child(receipt_text(status));
            if status.state.active() {
                let ticket = status.ticket;
                body = body.child(
                    Button::new("log-stop")
                        .label("停止记录")
                        .disabled(status.state == State::Stopping)
                        .on_click(cx.listener(move |d, _, _, cx| {
                            if !d.closed.is_closed() && d.receipt == Some(ticket) {
                                let _ = d.owner.update(cx, |p, cx| p.stop_log(ticket, cx));
                                cx.notify();
                            }
                        })),
                );
            } else {
                let ticket = status.ticket;
                body = body.child(
                    Button::new("log-ack")
                        .label("已核对回执，清除记录状态（不删除文件）")
                        .on_click(cx.listener(move |d, _, w, cx| {
                            if !d.closed.is_closed()
                                && d.receipt == Some(ticket)
                                && d.owner
                                    .update(cx, |p, cx| p.acknowledge_log(ticket, cx))
                                    .unwrap_or(false)
                            {
                                d.close(w, cx);
                            }
                        })),
                );
            }
        } else if self.receipt.is_some() {
            body = body.child("原回执已变化或窗格已关闭，没有操作新记录。");
        } else {
            if self.format_choice.format == Format::RawBytes && !self.format_choice.selected {
                body = body.child(
                    Button::new("log-select-raw")
                        .label(tr(cx, M::AdvancedSshRawLogSelect))
                        .disabled(!available || self.choosing)
                        .on_click(cx.listener(|d, _, w, cx| {
                            if d.available(w, cx)
                                && d.format_choice.format == Format::RawBytes
                                && !d.choosing
                                && w.is_window_active()
                            {
                                d.format_choice.select_raw();
                                cx.notify();
                            }
                        })),
                );
            }
            body = body.child(
                Button::new("log-choose")
                    .label(if self.choosing {
                        "等待文件选择…"
                    } else {
                        "选择新的日志文件…"
                    })
                    .disabled(!available || self.choosing || !self.format_choice.selected)
                    .on_click(cx.listener(|d, _, w, cx| d.choose(w, cx))),
            );
            if let Some(prepared) = &self.prepared {
                body = body
                    .child(format!(
                        "新文件：{}（最多100 MiB）",
                        prepared.path().display()
                    ))
                    .child(
                        Button::new("log-start")
                            .label(if self.format_choice.format == Format::RawBytes {
                                tr(cx, M::AdvancedSshRawLogStart)
                            } else {
                                "已阅读风险，确认开始记录"
                            })
                            .disabled(!available || self.choosing || !self.format_choice.selected)
                            .on_click(cx.listener(|d, _, w, cx| d.start(w, cx))),
                    );
            }
        }
        if let Some(notice) = self.notice {
            body = body.child(div().text_sm().child(notice));
        }
        body.child(
            Button::new("log-close")
                .label(if current.is_some_and(|s| s.state.active()) {
                    "关闭此窗口（继续记录）"
                } else {
                    "关闭"
                })
                .on_click(cx.listener(|d, _, w, cx| d.close(w, cx))),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[::core::prelude::v1::test]
    fn raw_log_requires_explicit_choice_and_exact_current_format() {
        let utf8 = LogFormatChoice::new(Format::Utf8);
        assert!(utf8.ready(Format::Utf8));
        assert!(!utf8.ready(Format::RawBytes));
        let mut raw = LogFormatChoice::new(Format::RawBytes);
        assert!(!raw.ready(Format::RawBytes));
        raw.select_raw();
        assert!(raw.ready(Format::RawBytes));
        assert!(!raw.ready(Format::Utf8));
    }

    #[::core::prelude::v1::test]
    fn receipt_distinguishes_unknown_creation_and_prefix_failure() {
        let ticket = Ticket {
            owner: Owner {
                pane: 1,
                generation: 2,
            },
            capture_id: 3,
        };
        let base = Status {
            ticket,
            state: State::Stopped,
            bytes_written: 12,
            creation: Creation::Created,
            overflowed: false,
        };
        assert!(receipt_text(base).contains("12 字节"));
        let overflow = Status {
            state: State::Overflow,
            overflowed: true,
            ..base
        };
        assert!(receipt_text(overflow).contains("前缀"));
        assert!(receipt_text(overflow).contains("溢出"));
        let unknown = Status {
            state: State::Failed(session_core::session_log::Fault::WorkerStopped),
            creation: Creation::MayHaveCreated,
            ..base
        };
        assert!(receipt_text(unknown).contains("可能已创建"));
        assert!(receipt_text(unknown).contains("不会自动重试"));
    }
}
