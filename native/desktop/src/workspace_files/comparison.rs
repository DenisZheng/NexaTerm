use super::{FileTicket, Workspace, delete_path_label};
use crate::localization::{UiMessage as M, tr};
use crate::{file_compare, ssh_view::SshView};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    component::{
        ActiveTheme, Disableable, Sizable,
        button::{Button, ButtonVariants},
        diff::{Diff, DiffMode, DiffState},
        input::{Input, InputState},
    },
    *,
};
use session_core::sftp::TextTask;
use std::time::{Duration, Instant};

enum CompareState {
    Choosing,
    PickingLocal,
    CheckingLocal {
        _work: Task<()>,
    },
    Reading {
        right: String,
        _work: Task<()>,
    },
    Ready {
        right: String,
        equal: bool,
        diff: Entity<DiffState>,
        _subscription: Subscription,
    },
    Failed(String),
}

enum RightText {
    Remote(TextTask),
    Local(String),
}

struct ReadPair {
    right_label: String,
    left: TextTask,
    right: RightText,
}

pub(super) struct ComparePrompt {
    ticket: FileTicket,
    id: u64,
    left: String,
    path: Entity<InputState>,
    state: CompareState,
}

fn valid_path(path: &str) -> bool {
    path.strip_prefix('/').is_some_and(|tail| {
        tail.split('/').all(|part| {
            !matches!(part, "" | "." | "..")
                && !part.contains(['\u{fffd}', '\\'])
                && !part.chars().any(char::is_control)
        })
    })
}

impl ComparePrompt {
    fn matches(&self, ticket: FileTicket, id: u64) -> bool {
        self.ticket == ticket && self.id == id
    }
}

impl Workspace {
    pub(super) fn open_file_comparison(
        &mut self,
        ticket: FileTicket,
        left: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.shown_editor.is_some()
            || self.protected_delete_busy(ticket.owner)
            || self.choosing_transfer_path
            || self.ticket_pane(ticket, window, cx).is_none()
        {
            return;
        }
        let Some(files) = self.files.get_mut(&ticket.owner) else {
            return;
        };
        if files.pending.is_some()
            || !files.listing.as_ref().is_some_and(|listing| {
                listing
                    .entries
                    .iter()
                    .any(|entry| entry.path == left && entry.is_regular && !entry.is_dir)
            })
        {
            return;
        }
        let id = files.next_comparison_id;
        files.next_comparison_id = id.checked_add(1).expect("file comparison ID exhausted");
        let path = cx.new(|cx| InputState::new(window, cx).placeholder("另一个远端绝对文件路径"));
        files.comparison = Some(ComparePrompt {
            ticket,
            id,
            left: left.to_owned(),
            path,
            state: CompareState::Choosing,
        });
        cx.notify();
    }

    fn comparison_live(&self, ticket: FileTicket, id: u64, window: &Window, cx: &App) -> bool {
        self.shown_editor.is_none()
            && !self.protected_delete_busy(ticket.owner)
            && self.ticket_pane(ticket, window, cx).is_some()
            && self
                .files
                .get(&ticket.owner)
                .and_then(|f| f.comparison.as_ref())
                .is_some_and(|c| c.matches(ticket, id))
    }

    fn start_file_comparison(
        &mut self,
        ticket: FileTicket,
        id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.choosing_transfer_path || !self.comparison_live(ticket, id, window, cx) {
            return;
        }
        let Some(pane) = self.ticket_pane(ticket, window, cx) else {
            return;
        };
        let prompt = self
            .files
            .get_mut(&ticket.owner)
            .unwrap()
            .comparison
            .as_mut()
            .unwrap();
        if !matches!(
            prompt.state,
            CompareState::Choosing | CompareState::Failed(_)
        ) {
            return;
        }
        let right = prompt.path.read(cx).value().to_string();
        if !valid_path(&right) || right == prompt.left {
            prompt.state = CompareState::Failed("请输入另一个有效的远端绝对文件路径。".into());
            cx.notify();
            return;
        }
        let left = prompt.left.clone();
        let tasks = pane
            .read(cx)
            .read_text(&left)
            .and_then(|a| pane.read(cx).read_text(&right).map(|b| (a, b)));
        let (a, b) = match tasks {
            Ok(tasks) => tasks,
            Err(error) => {
                prompt.state = CompareState::Failed(error);
                cx.notify();
                return;
            }
        };
        self.read_file_comparison(
            ticket,
            id,
            ReadPair {
                right_label: right,
                left: a,
                right: RightText::Remote(b),
            },
            window,
            cx,
        );
    }

    fn choose_local_comparison(
        &mut self,
        ticket: FileTicket,
        id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.choosing_transfer_path || !self.comparison_live(ticket, id, window, cx) {
            return;
        }
        let prompt = self
            .files
            .get_mut(&ticket.owner)
            .unwrap()
            .comparison
            .as_mut()
            .unwrap();
        if !matches!(
            prompt.state,
            CompareState::Choosing | CompareState::Failed(_)
        ) {
            return;
        }
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("选择本地 UTF-8 普通文件（只读比较）".into()),
        });
        self.choosing_transfer_path = true;
        prompt.state = CompareState::PickingLocal;
        cx.notify();
        // Keep the picker task alive independently of the prompt until it
        // returns so the global native-picker guard always gets released.
        cx.spawn_in(window, async move |this, cx| {
            let result = picker.await;
            let _ = cx.update(|window, app| {
                let _ = this.update(app, |this, cx| {
                    this.choosing_transfer_path = false;
                    cx.notify();
                    if !this.comparison_live(ticket, id, window, cx) {
                        return;
                    }
                    let prompt = this
                        .files
                        .get_mut(&ticket.owner)
                        .unwrap()
                        .comparison
                        .as_mut()
                        .unwrap();
                    if !matches!(prompt.state, CompareState::PickingLocal) {
                        return;
                    }
                    match result {
                        Ok(Ok(Some(mut paths))) if paths.len() == 1 => {
                            this.check_local_comparison(ticket, id, paths.remove(0), window, cx);
                        }
                        Ok(Ok(None)) => prompt.state = CompareState::Choosing,
                        _ => prompt.state = CompareState::Failed("无法打开本地文件选择器。".into()),
                    }
                });
            });
        })
        .detach();
    }

    fn check_local_comparison(
        &mut self,
        ticket: FileTicket,
        id: u64,
        path: std::path::PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.comparison_live(ticket, id, window, cx) {
            return;
        }
        let executor = cx.background_executor().clone();
        let work = cx.spawn_in(window, async move |this, cx| {
            let label = format!("本地 {}", path.to_string_lossy());
            let result = executor
                .spawn(async move { file_compare::read_local_text(&path) })
                .await;
            let _ = cx.update(|window, app| {
                let _ = this.update(app, |this, cx| {
                    if !this.comparison_live(ticket, id, window, cx) {
                        return;
                    }
                    let Some(pane) = this.ticket_pane(ticket, window, cx) else {
                        return;
                    };
                    let prompt = this
                        .files
                        .get_mut(&ticket.owner)
                        .unwrap()
                        .comparison
                        .as_mut()
                        .unwrap();
                    if !matches!(prompt.state, CompareState::CheckingLocal { .. }) {
                        return;
                    }
                    // Local validation precedes the FIRST remote request.
                    // Failure or a stale picker result can never send SFTP.
                    match after_local_validation(result, || pane.read(cx).read_text(&prompt.left)) {
                        Ok((a, text)) => this.read_file_comparison(
                            ticket,
                            id,
                            ReadPair {
                                right_label: label,
                                left: a,
                                right: RightText::Local(text),
                            },
                            window,
                            cx,
                        ),
                        Err(error) => prompt.state = CompareState::Failed(error),
                    }
                    cx.notify();
                });
            });
        });
        self.files
            .get_mut(&ticket.owner)
            .unwrap()
            .comparison
            .as_mut()
            .unwrap()
            .state = CompareState::CheckingLocal { _work: work };
        cx.notify();
    }

    fn read_file_comparison(
        &mut self,
        ticket: FileTicket,
        id: u64,
        pair: ReadPair,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.comparison_live(ticket, id, window, cx) {
            return;
        }
        let ReadPair {
            right_label: right,
            left: mut a,
            right: source,
        } = pair;
        let (mut b, mut right_text) = match source {
            RightText::Remote(b) => (Some(b), None),
            RightText::Local(text) => (None, Some(text)),
        };
        let executor = cx.background_executor().clone();
        let expected_right = right.clone();
        let work = cx.spawn_in(window, async move |this, cx| {
            let deadline = Instant::now() + Duration::from_secs(30);
            let mut left_text = None;
            let result = loop {
                if let Err(error) = poll_text(&mut a, &mut left_text)
                    .and_then(|()| match &mut b { Some(b) => poll_text(b, &mut right_text), None => Ok(()) }) {
                    break Err(error);
                }
                if left_text.is_some() && right_text.is_some() {
                    let (left, right) = (left_text.take().unwrap(), right_text.take().unwrap());
                    break executor.spawn(async move {
                        let equal = left == right;
                        file_compare::build_diff(&left, &right).map(|diff| (equal, diff))
                            .map_err(str::to_owned)
                    }).await;
                }
                if Instant::now() >= deadline { break Err("比较读取超时，请重试。".into()); }
                executor.timer(Duration::from_millis(16)).await;
            };
            let _ = cx.update(|window, app| {
                let _ = this.update(app, |this, cx| {
                    if !this.comparison_live(ticket, id, window, cx) { return; }
                    let prompt = this.files.get_mut(&ticket.owner).unwrap().comparison.as_mut().unwrap();
                    if !matches!(&prompt.state, CompareState::Reading { right, .. } if right == &expected_right) {
                        return;
                    }
                    prompt.state = match result {
                        Ok((equal, file)) => {
                            let diff = cx.new(|cx| DiffState::new(vec![file], cx).with_mode(DiffMode::Split).with_context_lines(None).with_inline_unit(None));
                            let subscription = cx.observe(&diff, |_, _, cx| cx.notify());
                            CompareState::Ready { right: expected_right, equal, diff, _subscription: subscription }
                        },
                        Err(error) => CompareState::Failed(error),
                    };
                    cx.notify();
                });
            });
        });
        self.files
            .get_mut(&ticket.owner)
            .unwrap()
            .comparison
            .as_mut()
            .unwrap()
            .state = CompareState::Reading { right, _work: work };
        cx.notify();
    }

    pub(super) fn poll_file_comparison(
        &mut self,
        panes: &[Entity<SshView>],
        window: &Window,
        cx: &App,
    ) -> bool {
        let mut changed = false;
        for pane in panes {
            let owner = pane.entity_id();
            let Some((ticket, id)) = self
                .files
                .get(&owner)
                .and_then(|f| f.comparison.as_ref())
                .map(|c| (c.ticket, c.id))
            else {
                continue;
            };
            if !self.comparison_live(ticket, id, window, cx) {
                changed |= self
                    .files
                    .get_mut(&owner)
                    .unwrap()
                    .comparison
                    .take()
                    .is_some();
            }
        }
        changed
    }

    pub(crate) fn render_file_comparison(
        &self,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let owner = self.active_pane()?.entity_id();
        let prompt = self.files.get(&owner)?.comparison.as_ref()?;
        let (ticket, id) = (prompt.ticket, prompt.id);
        if !self.comparison_live(ticket, id, window, cx) {
            return None;
        }
        let mut panel = div()
            .size_full()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().child(tr(cx, M::RemoteComparison)))
                    .child(
                        Button::new(("close-file-comparison", id))
                            .label(tr(cx, M::ReturnTerminal))
                            .small()
                            .ghost()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if !this.comparison_live(ticket, id, window, cx) {
                                    return;
                                }
                                let pane = this.ticket_pane(ticket, window, cx);
                                this.files.get_mut(&owner).unwrap().comparison = None;
                                if let Some(pane) = pane {
                                    pane.read(cx).focus_handle().focus(window, cx);
                                }
                                cx.notify();
                            })),
                    ),
            )
            .child(div().text_sm().child(format!(
                "{}: {}",
                tr(cx, M::Left),
                delete_path_label(&prompt.left)
            )));
        panel = match &prompt.state {
            CompareState::Choosing | CompareState::Failed(_) => panel
                .child(Input::new(&prompt.path))
                .child(
                    Button::new(("start-file-comparison", id))
                        .label(tr(cx, M::CompareRemote))
                        .small()
                        .disabled(self.choosing_transfer_path)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.start_file_comparison(ticket, id, window, cx);
                        })),
                )
                .child(
                    Button::new(("local-file-comparison", id))
                        .label(tr(cx, M::CompareLocal))
                        .small()
                        .disabled(self.choosing_transfer_path)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.choose_local_comparison(ticket, id, window, cx);
                        })),
                )
                .when_some(
                    match &prompt.state {
                        CompareState::Failed(error) => Some(error.clone()),
                        _ => None,
                    },
                    |el, error| el.child(div().text_sm().child(error)),
                ),
            CompareState::PickingLocal => panel.child(tr(cx, M::WaitingFilePicker)),
            CompareState::CheckingLocal { .. } => panel.child(tr(cx, M::VerifyingLocalFile)),
            CompareState::Reading { right, .. } => panel.child(format!(
                "{}: {} ({})",
                tr(cx, M::Right),
                delete_path_label(right),
                tr(cx, M::Reading)
            )),
            CompareState::Ready {
                right, equal, diff, ..
            } => panel
                .child(div().text_sm().child(format!(
                    "{}: {}",
                    tr(cx, M::Right),
                    delete_path_label(right)
                )))
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(if *equal {
                            tr(cx, M::CompareIdentical)
                        } else {
                            tr(cx, M::CompareDifferent)
                        }),
                )
                .child(
                    div().flex_1().min_h(px(0.)).overflow_hidden().child(
                        Diff::new(diff)
                            .header_visible(false)
                            .syntax_highlight(false)
                            .size_full(),
                    ),
                ),
        };
        Some(panel.into_any_element())
    }
}

fn after_local_validation<T>(
    local: Result<String, String>,
    remote: impl FnOnce() -> Result<T, String>,
) -> Result<(T, String), String> {
    let text = local?;
    Ok((remote()?, text))
}

fn poll_text(task: &mut TextTask, result: &mut Option<String>) -> Result<(), String> {
    if result.is_none()
        && let Some(read) = task.poll()
    {
        *result = Some(read?);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{after_local_validation, valid_path};

    #[::core::prelude::v1::test]
    fn invalid_local_source_never_invokes_remote_request() {
        let mut calls = 0;
        let invalid = after_local_validation(Err("invalid".into()), || {
            calls += 1;
            Ok(42)
        });
        assert_eq!(invalid, Err("invalid".into()));
        assert_eq!(calls, 0);
        let valid = after_local_validation(Ok("中文".into()), || {
            calls += 1;
            Ok(42)
        });
        assert_eq!(valid, Ok((42, "中文".into())));
        assert_eq!(calls, 1);
    }

    #[::core::prelude::v1::test]
    fn rejects_relative_paths_root_and_traversal() {
        for bad in [
            "",
            "/",
            "/a//b",
            "a",
            "/a/../b",
            "/a/.",
            "/a\n",
            "/a\\b",
            "/a\u{fffd}",
        ] {
            assert!(!valid_path(bad), "{bad:?}");
        }
        assert!(valid_path("/目录/file name"));
    }
}
