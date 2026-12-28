use super::{FileTicket, Workspace, delete_path_label};
use crate::external_text_copy::{self, CopyApp};
use gpui_kit::*;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

fn parent_hwnd(window: &Window) -> Option<usize> {
    let handle = HasWindowHandle::window_handle(window).ok()?.as_raw();
    match handle {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get() as usize),
        _ => None,
    }
}

impl Workspace {
    pub(super) fn start_external_copy(
        &mut self,
        ticket: FileTicket,
        path: &str,
        app: CopyApp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.external_copy_busy
            || self.choosing_transfer_path
            || self.protected_delete_busy(ticket.owner)
        {
            return;
        }
        let Some(pane) = self.ticket_pane(ticket, window, cx) else {
            return;
        };
        if !self.files.get(&ticket.owner).is_some_and(|files| {
            files.pending.is_none()
                && files.listing.as_ref().is_some_and(|listing| {
                    listing
                        .entries
                        .iter()
                        .any(|entry| entry.path == path && entry.is_regular && !entry.is_dir)
                })
        }) {
            return;
        }
        let mut task = match pane.read(cx).read_text(path) {
            Ok(task) => task,
            Err(error) => {
                self.external_copy_notice = Some(error);
                cx.notify();
                return;
            }
        };
        self.external_copy_busy = true;
        self.external_copy_notice = Some("正在读取远端文本副本…".into());
        cx.notify();
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |this, cx| {
            let deadline = Instant::now() + Duration::from_secs(30);
            let result = loop {
                if let Some(reply) = task.poll() {
                    break reply;
                }
                if Instant::now() >= deadline {
                    break Err("远端文本读取超时。".into());
                }
                executor.timer(Duration::from_millis(16)).await;
            };
            let _ = cx.update(|window, app_context| {
                let _ = this.update(app_context, |this, cx| {
                    if this.ticket_pane(ticket, window, cx).is_none() || this.choosing_transfer_path
                    {
                        this.finish_external_copy(
                            "文件来源已改变或系统选择器正忙，未保存副本。",
                            cx,
                        );
                        return;
                    }
                    match result {
                        Ok(text) => this.pick_external_copy(ticket, text, app, window, cx),
                        Err(error) => this.finish_external_copy(error, cx),
                    }
                });
            });
        })
        .detach();
    }

    fn pick_external_copy(
        &mut self,
        ticket: FileTicket,
        text: String,
        app: CopyApp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let directory = std::env::home_dir().or_else(|| std::env::current_dir().ok());
        let Some(directory) = directory else {
            self.finish_external_copy("无法确定保存目录。", cx);
            return;
        };
        let picker = cx.prompt_for_new_path(&directory, Some("nexaterm-local-copy.txt"));
        self.choosing_transfer_path = true;
        self.external_copy_notice = Some("请选择新的 .txt 文件，不会覆盖现有文件。".into());
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = picker.await;
            let _ = cx.update(|window, app_context| {
                let _ = this.update(app_context, |this, cx| {
                    this.choosing_transfer_path = false;
                    if this.ticket_pane(ticket, window, cx).is_none() {
                        this.finish_external_copy("文件来源已改变，未保存副本。", cx);
                        return;
                    }
                    match result {
                        Ok(Ok(Some(path))) => {
                            this.save_external_copy(ticket, path, text, app, window, cx)
                        }
                        Ok(Ok(None)) => this.finish_external_copy("已取消本地文本副本。", cx),
                        _ => this.finish_external_copy("无法打开系统保存对话框。", cx),
                    }
                });
            });
        })
        .detach();
    }

    fn save_external_copy(
        &mut self,
        ticket: FileTicket,
        path: PathBuf,
        text: String,
        app: CopyApp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.external_copy_notice = Some("正在保存新的本地文本副本…".into());
        cx.notify();
        let executor = cx.background_executor().clone();
        let target = path.clone();
        cx.spawn_in(window, async move |this, cx| {
            let saved = executor
                .spawn(async move { external_text_copy::save_copy(&target, &text) })
                .await;
            let _ = cx.update(|window, app_context| {
                let _ = this.update(app_context, |this, cx| {
                    if let Err(error) = saved {
                        this.finish_external_copy(error, cx);
                        return;
                    }
                    let Some(parent) = parent_hwnd(window)
                        .filter(|_| this.ticket_pane(ticket, window, cx).is_some())
                    else {
                        this.finish_external_copy(
                            format!(
                                "已保存本地副本 {}；来源已改变或窗口不可用，未打开。",
                                delete_path_label(&path.to_string_lossy())
                            ),
                            cx,
                        );
                        return;
                    };
                    this.launch_external_copy(path, app, parent, window, cx);
                });
            });
        })
        .detach();
    }

    fn launch_external_copy(
        &mut self,
        path: PathBuf,
        app: CopyApp,
        parent: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.external_copy_notice = Some("本地副本已保存，正在打开…".into());
        cx.notify();
        let executor = cx.background_executor().clone();
        let target = path.clone();
        cx.spawn_in(window, async move |this, cx| {
            let opened = executor
                .spawn(async move { external_text_copy::launch_copy(&target, app, parent) })
                .await;
            let _ = cx.update(|_, app_context| {
                let _ = this.update(app_context, |this, cx| {
                    let label = delete_path_label(&path.to_string_lossy());
                    let notice = if opened {
                        format!("已保存并请求打开本地副本 {label}。")
                    } else {
                        format!("已保存本地副本 {label}，未能打开；文件已保留。")
                    };
                    this.finish_external_copy(notice, cx);
                });
            });
        })
        .detach();
    }

    fn finish_external_copy(&mut self, notice: impl Into<String>, cx: &mut Context<Self>) {
        self.external_copy_busy = false;
        self.external_copy_notice = Some(notice.into());
        cx.notify();
    }
}
