use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use gpui_kit::{
    component::{
        Disableable, Selectable, Sizable,
        button::{Button, ButtonVariants},
    },
    *,
};
use session_core::wsl::WslInventory;

use super::{Tab, TerminalTab, Workspace};
use crate::ssh_view::SshView;

pub(super) enum WslPanel {
    Loading(Arc<AtomicBool>),
    Choices(WslInventory),
    Failed(String),
}

impl Drop for WslPanel {
    fn drop(&mut self) {
        if let Self::Loading(stop) = self {
            stop.store(true, Ordering::Release);
        }
    }
}

impl Workspace {
    pub(super) fn wsl_selecting(&self) -> bool {
        self.wsl.is_some()
    }

    pub(super) fn wsl_button(&self, cx: &Context<Self>) -> Option<AnyElement> {
        Some(
            Button::new("native-wsl")
                .label("WSL")
                .small()
                .ghost()
                .selected(self.wsl_selecting())
                .disabled(!self.allows_open_connection())
                .on_click(cx.listener(|this, _, window, cx| this.detect_wsl(window, cx)))
                .into_any_element(),
        )
    }

    pub(super) fn wsl_panel(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let state = self.wsl.as_ref()?;
        let body = div().flex().flex_col().gap_1().p_2();
        let body =
            match state {
                WslPanel::Loading(_) => body.child("正在查找已安装的 WSL 发行版…"),
                WslPanel::Failed(error) => body.child(error.clone()),
                WslPanel::Choices(inventory) if inventory.names().is_empty() => {
                    body.child("未返回已安装的 WSL 发行版。")
                }
                WslPanel::Choices(inventory) => body
                    .child("选择一个已安装的 WSL 发行版：")
                    .children(inventory.names().iter().enumerate().map(|(index, name)| {
                        let name = name.clone();
                        Button::new(("native-wsl-distro", index))
                            .label(name.clone())
                            .small()
                            .disabled(!self.allows_open_connection())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_wsl(&name, window, cx)
                            }))
                    })),
            };
        Some(
            div()
                .id("native-wsl-results")
                .min_h(px(0.))
                .flex_1()
                .overflow_y_scroll()
                .child(body)
                .into_any_element(),
        )
    }

    fn detect_wsl(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.allows_open_connection() || matches!(self.wsl, Some(WslPanel::Loading(_))) {
            return;
        }
        self.serial = None;
        self.show_files = false;
        self.files_context += 1;
        let stop = Arc::new(AtomicBool::new(false));
        self.wsl = Some(WslPanel::Loading(stop.clone()));
        cx.notify();
        let work = stop.clone();
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = executor.spawn(async move { WslInventory::discover(&work) }).await;
            let _ = this.update_in(cx, |this, _, cx| {
                if !this.allows_open_connection()
                    || !matches!(&this.wsl, Some(WslPanel::Loading(current)) if Arc::ptr_eq(current, &stop))
                {
                    return;
                }
                this.wsl = Some(match result {
                    Ok(inventory) => WslPanel::Choices(inventory),
                    Err(error) => WslPanel::Failed(error.to_string()),
                });
                cx.notify();
            });
        }).detach();
    }

    fn open_wsl(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.allows_open_connection() {
            return;
        }
        let Some(WslPanel::Choices(inventory)) = &self.wsl else {
            return;
        };
        let launch = match inventory.select(name) {
            Ok(launch) => launch,
            Err(error) => {
                self.wsl = Some(WslPanel::Failed(error.to_string()));
                cx.notify();
                return;
            }
        };
        let base = format!("WSL · {}", launch.name());
        let ordinal = self.ordinals.entry(base.clone()).or_default();
        *ordinal += 1;
        let title = format!("{base} {}", ordinal);
        let pane = cx.new(|cx| SshView::new_wsl(launch, window, cx));
        self.add(
            Tab {
                title,
                panes: vec![pane.clone()],
                active: 0,
                view: TerminalTab::One(pane),
                focus_hooks: Vec::new(),
            },
            None,
            window,
            cx,
        );
    }
}
