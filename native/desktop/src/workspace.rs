use gpui_kit::prelude::FluentBuilder;
use std::{collections::HashMap, time::Duration};

use gpui_kit::{
    component::{
        ActiveTheme, Selectable, Sizable,
        button::{Button, ButtonVariants},
        input::InputState,
    },
    *,
};
use session_core::{Target, profiles::ProfileStore};

use crate::{
    split_view::SplitView,
    ssh_view::{Launch, SshView},
    workspace_files::{FileState, Transfer},
    workspace_profiles::Profiles,
};

pub(crate) struct Workspace {
    pub(crate) profiles: Profiles,
    tabs: Vec<Tab>,
    ordinals: HashMap<String, usize>,
    active_tab: Option<EntityId>,
    pub(crate) show_files: bool,
    pub(crate) files: HashMap<EntityId, FileState>,
    pub(crate) transfers: Vec<Transfer>,
    pub(crate) next_transfer: usize,
    pub(crate) files_context: u64,
    closing: Option<Close>,
    closing_wait: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Close {
    Tab(EntityId),
    Window,
}

struct Tab {
    title: String,
    panes: Vec<Entity<SshView>>,
    active: usize,
    view: TerminalTab,
    focus_hooks: Vec<Subscription>,
}

enum TerminalTab {
    One(Entity<SshView>),
    Split(Entity<SplitView>),
}

impl Tab {
    fn id(&self) -> EntityId {
        match &self.view {
            TerminalTab::One(view) => view.entity_id(),
            TerminalTab::Split(view) => view.entity_id(),
        }
    }

    fn view(&self) -> AnyElement {
        match &self.view {
            TerminalTab::One(view) => view.clone().into_any_element(),
            TerminalTab::Split(view) => view.clone().into_any_element(),
        }
    }
}

impl Workspace {
    pub fn new(launch: Launch, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            profiles: Profiles::new(ProfileStore::open(), window, cx),
            tabs: Vec::new(),
            ordinals: HashMap::new(),
            active_tab: None,
            show_files: false,
            files: HashMap::new(),
            transfers: Vec::new(),
            next_transfer: 0,
            files_context: 0,
            closing: None,
            closing_wait: false,
        };
        match launch {
            Launch::Ssh(target) => {
                let title = target.address.clone();
                this.open(target, title, None, window, cx);
            }
            Launch::Split(targets) => {
                let view = cx.new(|cx| SplitView::new(targets, window, cx));
                let panes = view.read(cx).panes().to_vec();
                this.add(
                    Tab {
                        title: "双窗格 SSH".into(),
                        panes,
                        active: 0,
                        view: TerminalTab::Split(view),
                        focus_hooks: Vec::new(),
                    },
                    None,
                    window,
                    cx,
                );
            }
            _ => {}
        }
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |this, cx| {
            loop {
                executor.timer(Duration::from_millis(100)).await;
                if this.update(cx, Self::poll_files).is_err() {
                    break;
                }
            }
        })
        .detach();
        let workspace = cx.weak_entity();
        window.on_window_should_close(cx, move |_, cx| {
            workspace
                .update(cx, |this, cx| {
                    if this.closing.is_some() {
                        return false;
                    }
                    if this.transfers.iter().any(|transfer| !transfer.finished()) {
                        this.closing = Some(Close::Window);
                        this.files_context += 1;
                        cx.notify();
                        false
                    } else {
                        true
                    }
                })
                .unwrap_or(true)
        });
        this
    }

    pub(crate) fn open(
        &mut self,
        target: Target,
        title: String,
        initial_dir: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ordinal = self.ordinals.entry(title.clone()).or_default();
        *ordinal += 1;
        let title = format!("{title} · 终端 {ordinal}");
        let pane = cx.new(|cx| SshView::new(target, "", true, Default::default(), window, cx));
        self.add(
            Tab {
                title,
                panes: vec![pane.clone()],
                active: 0,
                view: TerminalTab::One(pane),
                focus_hooks: Vec::new(),
            },
            initial_dir,
            window,
            cx,
        );
    }

    fn add(
        &mut self,
        mut tab: Tab,
        initial_dir: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab_id = tab.id();
        for (index, pane) in tab.panes.iter().enumerate() {
            let focus = pane.read(cx).focus_handle();
            tab.focus_hooks
                .push(cx.on_focus(&focus, window, move |this, _, cx| {
                    if let Some(tab) = this.tabs.iter_mut().find(|tab| tab.id() == tab_id)
                        && tab.active != index
                    {
                        tab.active = index;
                        this.files_context += 1;
                        cx.notify();
                    }
                }));
            let jump = cx.new(|cx| InputState::new(window, cx).placeholder("远程绝对路径"));
            self.files
                .insert(pane.entity_id(), FileState::new(initial_dir.clone(), jump));
        }
        self.tabs.push(tab);
        self.active_tab = Some(tab_id);
        self.files_context += 1;
        self.show_files = false;
        cx.notify();
    }

    fn active(&self) -> Option<&Tab> {
        self.tabs
            .iter()
            .find(|tab| Some(tab.id()) == self.active_tab)
    }

    pub(crate) fn active_title(&self) -> Option<String> {
        self.active().map(|tab| match tab.view {
            TerminalTab::One(_) => tab.title.clone(),
            TerminalTab::Split(_) => format!(
                "{} · {}",
                tab.title,
                if tab.active == 0 { "左" } else { "右" }
            ),
        })
    }

    pub(crate) fn active_pane(&self) -> Option<&Entity<SshView>> {
        self.active().map(|tab| &tab.panes[tab.active])
    }

    pub(crate) fn panes(&self) -> Vec<Entity<SshView>> {
        self.tabs
            .iter()
            .flat_map(|tab| tab.panes.iter().cloned())
            .collect()
    }

    fn switch(&mut self, id: EntityId, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_tab != Some(id) {
            self.files_context += 1;
        }
        self.active_tab = Some(id);
        if let Some(pane) = self.active_pane() {
            pane.read(cx).focus_handle().focus(window, cx);
        }
        cx.notify();
    }

    fn close_tab(&mut self, id: EntityId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.tabs.iter().position(|tab| tab.id() == id) else {
            return;
        };
        let tab = self.tabs.remove(index);
        for pane in &tab.panes {
            let owner = pane.entity_id();
            self.files.remove(&owner);
            for transfer in self
                .transfers
                .iter_mut()
                .filter(|transfer| transfer.owner == owner)
            {
                transfer.cancel();
            }
        }
        if self.active_tab == Some(id) {
            self.active_tab = None;
            if let Some(tab) = self.tabs.get(index.min(self.tabs.len().saturating_sub(1))) {
                self.switch(tab.id(), window, cx);
            } else {
                self.show_files = false;
            }
        }
        cx.notify();
    }

    fn request_close(&mut self, id: EntityId, window: &mut Window, cx: &mut Context<Self>) {
        if self.closing.is_some() {
            return;
        }
        let busy = self
            .tabs
            .iter()
            .find(|tab| tab.id() == id)
            .is_some_and(|tab| {
                self.transfers.iter().any(|transfer| {
                    !transfer.finished()
                        && tab
                            .panes
                            .iter()
                            .any(|pane| pane.entity_id() == transfer.owner)
                })
            });
        if busy {
            self.closing = Some(Close::Tab(id));
            self.files_context += 1;
            cx.notify();
        } else {
            self.close_tab(id, window, cx);
        }
    }

    fn confirm_close(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = self.closing else {
            return;
        };
        if self.closing_wait {
            return;
        }
        let owners: Vec<_> = match target {
            Close::Tab(id) => self
                .tabs
                .iter()
                .find(|tab| tab.id() == id)
                .map(|tab| tab.panes.iter().map(Entity::entity_id).collect())
                .unwrap_or_default(),
            Close::Window => self.panes().iter().map(Entity::entity_id).collect(),
        };
        for transfer in self
            .transfers
            .iter_mut()
            .filter(|transfer| owners.contains(&transfer.owner))
        {
            transfer.cancel();
        }
        self.closing_wait = true;
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |this, cx| {
            loop {
                executor.timer(Duration::from_millis(100)).await;
                let done =
                    this.update_in(cx, |this, window, cx| {
                        if this.closing != Some(target) {
                            return true;
                        }
                        if this.transfers.iter().any(|transfer| {
                            owners.contains(&transfer.owner) && !transfer.finished()
                        }) {
                            return false;
                        }
                        this.closing = None;
                        this.closing_wait = false;
                        match target {
                            Close::Tab(id) => this.close_tab(id, window, cx),
                            Close::Window => window.remove_window(),
                        }
                        true
                    });
                if done.unwrap_or(true) {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn allows_open_connection(&self) -> bool {
        self.closing.is_none()
    }

    pub(crate) fn allows_file_action(&self) -> bool {
        self.show_files && self.closing.is_none()
    }

    fn tab_strip(&self, cx: &Context<Self>) -> impl IntoElement {
        div()
            .id("native-tabs")
            .flex()
            .gap_1()
            .p_1()
            .border_b_1()
            .border_color(cx.theme().border)
            .overflow_x_scroll()
            .children(self.tabs.iter().map(|tab| {
                let id = tab.id();
                div()
                    .flex()
                    .flex_none()
                    .child(
                        Button::new(("native-tab", id.as_u64()))
                            .xsmall()
                            .ghost()
                            .selected(self.active_tab == Some(id))
                            .label(tab.title.clone())
                            .on_click(
                                cx.listener(move |this, _, window, cx| this.switch(id, window, cx)),
                            ),
                    )
                    .child(
                        Button::new(("native-close-tab", id.as_u64()))
                            .xsmall()
                            .ghost()
                            .label("×")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.request_close(id, window, cx)
                            })),
                    )
            }))
    }
}

impl Render for Workspace {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let sidebar = div()
            .flex()
            .flex_col()
            .w(px(284.))
            .flex_none()
            .overflow_hidden()
            .border_r_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().background)
            .child(
                div()
                    .flex()
                    .gap_1()
                    .p_2()
                    .child(
                        Button::new("sessions")
                            .label("会话")
                            .small()
                            .ghost()
                            .selected(!self.show_files)
                            .on_click(cx.listener(|this, _, _, cx| {
                                if this.show_files {
                                    this.show_files = false;
                                    this.files_context += 1;
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        Button::new("files")
                            .label("远程文件")
                            .small()
                            .ghost()
                            .selected(self.show_files)
                            .on_click(cx.listener(|this, _, _, cx| {
                                if !this.show_files {
                                    this.show_files = true;
                                    this.files_context += 1;
                                    cx.notify();
                                }
                            })),
                    ),
            )
            .child(if self.show_files {
                self.render_files(cx)
            } else {
                self.render_profiles(cx)
            });
        let confirm = self.closing.map(|close| {
            let destination = match close {
                Close::Window => "整个窗口".to_owned(),
                Close::Tab(id) => self
                    .tabs
                    .iter()
                    .find(|tab| tab.id() == id)
                    .map(|tab| tab.title.clone())
                    .unwrap_or_else(|| "指定标签".into()),
            };
            div()
                .flex()
                .items_center()
                .gap_2()
                .p_2()
                .border_b_1()
                .border_color(cx.theme().border)
                .child(if self.closing_wait {
                    format!("{destination}：正在收尾上传…")
                } else {
                    format!("{destination}有未结束的上传。确认取消并关闭？")
                })
                .when(!self.closing_wait, |row| {
                    row.child(
                        Button::new("close-confirm")
                            .label("取消上传并关闭")
                            .small()
                            .on_click(cx.listener(Self::confirm_close)),
                    )
                    .child(
                        Button::new("close-keep")
                            .label("返回")
                            .small()
                            .ghost()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.closing = None;
                                cx.notify();
                            })),
                    )
                })
        });
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .children(confirm)
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.))
                    .flex()
                    .overflow_hidden()
                    .child(sidebar)
                    .child(
                        div()
                            .min_w(px(0.))
                            .flex_1()
                            .flex()
                            .flex_col()
                            .child(self.tab_strip(cx))
                            .child(div().flex_1().min_h(px(0.)).overflow_hidden().child(
                                self.active().map(Tab::view).unwrap_or_else(|| {
                                    div()
                                        .p_6()
                                        .child("从左侧保存或打开 SSH 连接。")
                                        .into_any_element()
                                }),
                            )),
                    ),
            )
    }
}
