use super::{FileTicket, Workspace, delete_path_label};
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
        let (mut a, mut b) = match tasks {
            Ok(tasks) => tasks,
            Err(error) => {
                prompt.state = CompareState::Failed(error);
                cx.notify();
                return;
            }
        };
        let executor = cx.background_executor().clone();
        let expected_right = right.clone();
        let work = cx.spawn_in(window, async move |this, cx| {
            let deadline = Instant::now() + Duration::from_secs(30);
            let (mut left_text, mut right_text) = (None, None);
            let result = loop {
                if let Err(error) = poll_text(&mut a, &mut left_text)
                    .and_then(|()| poll_text(&mut b, &mut right_text)) {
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
        prompt.state = CompareState::Reading { right, _work: work };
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
                    .child(div().flex_1().child("远端文件比较（只读）"))
                    .child(
                        Button::new(("close-file-comparison", id))
                            .label("返回终端")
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
            .child(
                div()
                    .text_sm()
                    .child(format!("左侧：{}", delete_path_label(&prompt.left))),
            );
        panel = match &prompt.state {
            CompareState::Choosing | CompareState::Failed(_) => panel
                .child(Input::new(&prompt.path))
                .child(
                    Button::new(("start-file-comparison", id))
                        .label("开始比较")
                        .small()
                        .disabled(self.choosing_transfer_path)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.start_file_comparison(ticket, id, window, cx);
                        })),
                )
                .when_some(
                    match &prompt.state {
                        CompareState::Failed(error) => Some(error.clone()),
                        _ => None,
                    },
                    |el, error| el.child(div().text_sm().child(error)),
                ),
            CompareState::Reading { right, .. } => {
                panel.child(format!("右侧：{}（正在读取…）", delete_path_label(right)))
            }
            CompareState::Ready {
                right, equal, diff, ..
            } => panel
                .child(
                    div()
                        .text_sm()
                        .child(format!("右侧：{}", delete_path_label(right))),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(if *equal {
                            "两个文件原始 UTF-8 内容完全一致。"
                        } else {
                            "内容不同；按行比较，复杂差异的行对齐可能近似。"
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
    use super::valid_path;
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
