//! Standalone device-local protocol catalog manager. Metadata only; no launch.
use super::*;
use crate::localization::{UiMessage as M, tr};
use gpui_kit::component::{
    WindowExt,
    input::{Input, InputEvent},
};
use session_core::{
    profiles::{Group, GroupId},
    telnet::Config,
    telnet_protocol::{BackspaceMode, EnterMode},
};
use std::{collections::HashSet, rc::Rc};
mod organizer;
use organizer::GroupDraft;
use session_core::{
    external_desktop::{Protocol, RunnerKind},
    profiles::protocol_templates::{
        ProtocolDraft, ProtocolInput, ProtocolKind, ProtocolStore, ProtocolTemplate,
    },
    serial::{DataBits, FlowControl, Parity, SerialBackspace, SerialConfig, StopBits},
};
use std::{
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
};

#[derive(Clone, Eq, PartialEq)]
struct RawForm {
    label: String,
    primary: String,
    number: String,
    options: [usize; 5],
    runner: Option<RunnerKind>,
}
impl RawForm {
    fn input(&self, kind: ProtocolKind) -> Option<ProtocolInput> {
        if self.label.trim() != self.label
            || self.number.is_empty()
            || !self.number.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let [a, b, c, d, e] = self.options;
        match kind {
            ProtocolKind::Telnet => ProtocolInput::telnet(
                &self.label,
                &Config::new(
                    &self.primary,
                    self.number.parse().ok()?,
                    *[EnterMode::CrLf, EnterMode::Cr, EnterMode::Lf].get(a)?,
                    *[BackspaceMode::Del, BackspaceMode::CtrlH].get(b)?,
                )
                .ok()?,
            )
            .ok(),
            ProtocolKind::Serial => ProtocolInput::serial(
                &self.label,
                &SerialConfig {
                    port: self.primary.clone(),
                    baud_rate: self.number.parse().ok()?,
                    data_bits: *[
                        DataBits::Eight,
                        DataBits::Seven,
                        DataBits::Six,
                        DataBits::Five,
                    ]
                    .get(a)?,
                    parity: *[Parity::None, Parity::Odd, Parity::Even].get(b)?,
                    stop_bits: *[StopBits::One, StopBits::Two].get(c)?,
                    flow_control: *[
                        FlowControl::None,
                        FlowControl::Software,
                        FlowControl::Hardware,
                    ]
                    .get(d)?,
                    backspace: *[SerialBackspace::Delete, SerialBackspace::Backspace].get(e)?,
                },
            )
            .ok(),
            ProtocolKind::Rdp | ProtocolKind::Vnc => ProtocolInput::external(
                &self.label,
                if kind == ProtocolKind::Rdp {
                    Protocol::Rdp
                } else {
                    Protocol::Vnc
                },
                &self.primary,
                self.number.parse().ok()?,
                self.runner,
            )
            .ok(),
        }
    }
}
fn options(kind: ProtocolKind) -> &'static [(&'static str, &'static [&'static str])] {
    match kind {
        ProtocolKind::Telnet => &[
            ("Enter", &["CRLF", "CR", "LF"]),
            ("Backspace", &["DEL", "Ctrl+H"]),
        ],
        ProtocolKind::Serial => &[
            ("数据位", &["8", "7", "6", "5"]),
            ("校验", &["无", "奇", "偶"]),
            ("停止位", &["1", "2"]),
            ("流控", &["无", "软件", "硬件"]),
            ("退格", &["DEL", "Ctrl+H"]),
        ],
        _ => &[],
    }
}
fn runner_choices(kind: ProtocolKind) -> Vec<Option<RunnerKind>> {
    let mut result = vec![None];
    match kind {
        ProtocolKind::Rdp => {
            #[cfg(windows)]
            result.push(Some(RunnerKind::WindowsMstsc));
            #[cfg(target_os = "macos")]
            result.extend([
                Some(RunnerKind::MacWindowsApp),
                Some(RunnerKind::MacMicrosoftRemoteDesktop),
            ]);
            #[cfg(target_os = "linux")]
            result.extend([
                Some(RunnerKind::LinuxFreeRdpX11),
                Some(RunnerKind::LinuxFreeRdpWayland),
            ]);
        }
        ProtocolKind::Vnc => result.push(Some(RunnerKind::TigerVnc)),
        _ => {}
    }
    result
}
fn runner_label(runner: Option<RunnerKind>) -> &'static str {
    match runner {
        None => "启动时明确选择",
        Some(RunnerKind::WindowsMstsc) => "Windows MSTSC",
        Some(RunnerKind::MacWindowsApp) => "macOS Windows App",
        Some(RunnerKind::MacMicrosoftRemoteDesktop) => "macOS Microsoft Remote Desktop",
        Some(RunnerKind::LinuxFreeRdpX11) => "Linux FreeRDP X11",
        Some(RunnerKind::LinuxFreeRdpWayland) => "Linux FreeRDP Wayland",
        Some(RunnerKind::TigerVnc) => "TigerVNC",
    }
}
fn index<T: PartialEq>(values: &[T], value: T) -> usize {
    values.iter().position(|v| *v == value).unwrap_or(0)
}
fn row_raw(row: &ProtocolTemplate) -> Option<RawForm> {
    let mut raw = RawForm {
        label: row.label().into(),
        primary: String::new(),
        number: String::new(),
        options: [0; 5],
        runner: None,
    };
    match row.preview().ok()? {
        ProtocolDraft::Telnet(c) => {
            raw.primary = c.host().into();
            raw.number = c.port().to_string();
            raw.options[0] = index(&[EnterMode::CrLf, EnterMode::Cr, EnterMode::Lf], c.enter());
            raw.options[1] = index(&[BackspaceMode::Del, BackspaceMode::CtrlH], c.backspace());
        }
        ProtocolDraft::Serial(c) => {
            raw.primary = c.port;
            raw.number = c.baud_rate.to_string();
            raw.options = [
                index(
                    &[
                        DataBits::Eight,
                        DataBits::Seven,
                        DataBits::Six,
                        DataBits::Five,
                    ],
                    c.data_bits,
                ),
                index(&[Parity::None, Parity::Odd, Parity::Even], c.parity),
                index(&[StopBits::One, StopBits::Two], c.stop_bits),
                index(
                    &[
                        FlowControl::None,
                        FlowControl::Software,
                        FlowControl::Hardware,
                    ],
                    c.flow_control,
                ),
                index(
                    &[SerialBackspace::Delete, SerialBackspace::Backspace],
                    c.backspace,
                ),
            ];
        }
        ProtocolDraft::External(c) => {
            raw.primary = c.host().into();
            raw.number = c.port().to_string();
            raw.runner = c.desired_runner();
        }
    }
    Some(raw)
}
fn summary(kind: ProtocolKind, raw: &RawForm) -> String {
    let mut result = format!(
        "{} · {} · {} · {}",
        kind.label(),
        raw.label,
        raw.primary,
        raw.number
    );
    for (i, (name, values)) in options(kind).iter().enumerate() {
        if let Some(value) = values.get(raw.options[i]) {
            result.push_str(&format!(" · {name} {value}"));
        }
    }
    if matches!(kind, ProtocolKind::Rdp | ProtocolKind::Vnc) {
        result.push_str(&format!(" · {}", runner_label(raw.runner)));
    }
    result
}
enum Mode {
    Create,
    Edit(ProtocolTemplate),
    Duplicate(ProtocolTemplate, Option<Vec<Group>>),
}
struct Form {
    ticket: Rc<()>,
    kind: ProtocolKind,
    mode: Mode,
    label: Entity<InputState>,
    primary: Entity<InputState>,
    number: Entity<InputState>,
    options: [usize; 5],
    runner: Option<RunnerKind>,
    review: Option<(Rc<()>, RawForm)>,
    _subscriptions: Vec<Subscription>,
}
impl Form {
    fn raw(&self, cx: &App) -> RawForm {
        RawForm {
            label: self.label.read(cx).value().to_string(),
            primary: self.primary.read(cx).value().to_string(),
            number: self.number.read(cx).value().to_string(),
            options: self.options,
            runner: self.runner,
        }
    }
    fn composing(&self, cx: &App) -> bool {
        [&self.label, &self.primary, &self.number]
            .iter()
            .any(|v| v.read(cx).is_composing())
    }
}
enum Editor {
    Form(Box<Form>),
    Delete(Rc<()>, ProtocolTemplate),
}
#[derive(Clone, Copy, Eq, PartialEq)]
struct Owner {
    tab: Option<TabId>,
    pane: Option<(EntityId, u64)>,
    context: u64,
    close_epoch: u64,
    window: WindowId,
}
pub(super) struct ProtocolCatalogPanel {
    ticket: Rc<()>,
    owner: Owner,
    scope: FocusHandle,
    query: Entity<InputState>,
    catalog: Option<Catalog>,
    _subscriptions: Vec<Subscription>,
}
struct Catalog {
    token: Rc<()>,
    pending: Option<Receiver<std::io::Result<ProtocolStore>>>,
    store: Option<ProtocolStore>,
    editor: Option<Editor>,
    group_draft: Option<GroupDraft>,
    collapsed: HashSet<GroupId>,
    notice: Option<&'static str>,
}
enum Mutation {
    Create(ProtocolInput),
    Duplicate(ProtocolTemplate, Option<Vec<Group>>, ProtocolInput),
    Group(organizer::GroupMutation),
    Replace(ProtocolTemplate, ProtocolInput),
    Remove(ProtocolTemplate),
}
impl Mutation {
    fn apply(self, store: &mut ProtocolStore) -> std::io::Result<()> {
        match self {
            Self::Create(input) => store.create(input).map(|_| ()),
            Self::Duplicate(row, parent, input) => store
                .duplicate_in_group(&row, parent.as_deref(), input)
                .map(|_| ()),
            Self::Group(mutation) => mutation.apply(store),
            Self::Replace(row, input) => store.replace(&row, input).map(|_| ()),
            Self::Remove(row) => store.remove(&row),
        }
    }
}
#[derive(Clone, Copy, Eq, PartialEq)]
enum Outcome {
    Saved,
    FailedOrUnknown,
    NotStarted,
}
pub(in crate::workspace) struct ProtocolCommit {
    ticket: Rc<()>,
    panel: Rc<()>,
    catalog: Rc<()>,
    owner: Owner,
    pending: Option<Receiver<(ProtocolStore, Outcome)>>,
    outcome: Option<Outcome>,
}
impl ProtocolCommit {
    fn acknowledgeable(&self, ticket: &Rc<()>) -> bool {
        Rc::ptr_eq(&self.ticket, ticket) && self.pending.is_none() && self.outcome.is_some()
    }
}

impl Workspace {
    fn protocol_catalog_owner(&self, w: &Window, cx: &App) -> Owner {
        Owner {
            tab: self.active_tab,
            pane: self
                .active_pane()
                .map(|p| (p.entity_id(), p.read(cx).quick_search_generation())),
            context: self.files_context,
            close_epoch: self.close_epoch,
            window: w.window_handle().window_id(),
        }
    }
    fn protocol_catalog_matches(&self, ticket: &Rc<()>) -> bool {
        self.protocol_catalog
            .as_ref()
            .is_some_and(|p| Rc::ptr_eq(&p.ticket, ticket))
    }
    pub(super) fn can_open_protocol_catalog(&self, w: &mut Window, cx: &mut App) -> bool {
        !self.launcher_panel_open()
            && self.launcher_surface_clear(cx)
            && self.protocol_template_commit.is_none()
            && w.is_window_active()
            && !w.has_active_dialog(cx)
            && !cx.has_active_drag()
    }
    fn catalog_live(&self, panel: &Rc<()>, catalog: &Rc<()>, w: &mut Window, cx: &mut App) -> bool {
        self.protocol_template_commit.is_none()
            && self.protocol_catalog.as_ref().is_some_and(|p| {
                Rc::ptr_eq(&p.ticket, panel)
                    && p.owner == self.protocol_catalog_owner(w, cx)
                    && p.scope.contains_focused(w, cx)
                    && !p.query.read(cx).is_composing()
                    && p.catalog
                        .as_ref()
                        .is_some_and(|c| Rc::ptr_eq(&c.token, catalog))
            })
            && self.telnet_setup.is_none()
            && self.external_desktop.is_none()
            && self.local_profiles_setup.is_none()
            && self.launcher_surface_clear(cx)
            && w.is_window_active()
            && !w.has_active_dialog(cx)
            && !cx.has_active_drag()
    }
    pub(super) fn open_protocol_catalog(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if !self.can_open_protocol_catalog(w, cx) {
            return;
        }
        self.cancel_pending_jump_reviews(cx);
        self.cancel_pending_telnet_reviews(cx);
        self.profiles.invalidate_organizer_drag();
        let owner = self.protocol_catalog_owner(w, cx);
        let ticket = Rc::new(());
        let scope = cx.focus_handle();
        let query =
            cx.new(|cx| InputState::new(w, cx).placeholder(tr(cx, M::ProtocolTemplatesSearch)));
        let query_ticket = ticket.clone();
        let query_subscription = cx.subscribe(&query, move |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change)
                && this.protocol_catalog_matches(&query_ticket)
                && let Some(c) = this
                    .protocol_catalog
                    .as_mut()
                    .and_then(|p| p.catalog.as_mut())
            {
                c.token = Rc::new(());
                c.editor = None;
                c.group_draft = None;
                cx.notify();
            }
        });
        let focus_ticket = ticket.clone();
        let focus_subscription = cx.on_focus_out(&scope, w, move |this, _, _, cx| {
            if this.protocol_catalog_matches(&focus_ticket) {
                this.protocol_catalog = None;
                cx.notify();
            }
        });
        let (tx, rx) = mpsc::channel();
        let started = thread::Builder::new()
            .name("native-protocol-catalog-read".into())
            .spawn(move || {
                let _ = tx.send(ProtocolStore::open());
            })
            .is_ok();
        self.protocol_catalog = Some(ProtocolCatalogPanel {
            ticket: ticket.clone(),
            owner,
            scope: scope.clone(),
            query,
            catalog: Some(Catalog {
                token: Rc::new(()),
                pending: started.then_some(rx),
                store: None,
                editor: None,
                group_draft: None,
                collapsed: HashSet::new(),
                notice: (!started).then_some("无法读取协议模板。"),
            }),
            _subscriptions: vec![query_subscription, focus_subscription],
        });
        let weak = cx.weak_entity();
        w.defer(cx, move |w, cx| {
            if w.is_window_active()
                && weak
                    .upgrade()
                    .is_some_and(|v| v.read(cx).protocol_catalog_matches(&ticket))
            {
                scope.focus(w, cx);
            }
        });
        cx.notify();
    }
    pub(super) fn poll_protocol_catalog(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some(p) = self.protocol_catalog.as_ref() else {
            return;
        };
        if p.owner != self.protocol_catalog_owner(w, cx)
            || !self.launcher_surface_clear(cx)
            || self.telnet_setup.is_some()
            || self.external_desktop.is_some()
            || self.local_profiles_setup.is_some()
            || !w.is_window_active()
            || w.has_active_dialog(cx)
            || cx.has_active_drag()
        {
            self.protocol_catalog = None;
            cx.notify();
            return;
        }

        if let Some(c) = self
            .protocol_catalog
            .as_mut()
            .and_then(|p| p.catalog.as_mut())
        {
            if let Some(rx) = &c.pending {
                match rx.try_recv() {
                    Ok(Ok(store)) => {
                        c.store = Some(store);
                        c.pending = None;
                        c.token = Rc::new(());
                        cx.notify();
                    }
                    Ok(Err(_)) | Err(TryRecvError::Disconnected) => {
                        c.pending = None;
                        c.notice = Some("模板读取失败；保留原文件。");
                        cx.notify();
                    }
                    Err(TryRecvError::Empty) => {}
                }
            }
            if let Some(Editor::Form(f)) = &mut c.editor
                && f.composing(cx)
                && f.review.take().is_some()
            {
                cx.notify();
            }
            if let Some(group) = &mut c.group_draft
                && group.composing(cx)
                && group.invalidate_review()
            {
                cx.notify();
            }
        }
    }
    pub(super) fn invalidate_catalog_review(&mut self, cx: &mut Context<Self>) {
        if let Some(Editor::Form(f)) = self
            .protocol_catalog
            .as_mut()
            .and_then(|p| p.catalog.as_mut())
            .and_then(|c| c.editor.as_mut())
            && f.review.take().is_some()
        {
            cx.notify();
        }
    }
    fn open_form(
        &mut self,
        panel: &Rc<()>,
        catalog: &Rc<()>,
        kind: ProtocolKind,
        mode: Mode,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.catalog_live(panel, catalog, w, cx) {
            return;
        }
        let c = self
            .protocol_catalog
            .as_ref()
            .unwrap()
            .catalog
            .as_ref()
            .unwrap();
        let Some(store) = c.store.as_ref() else {
            return;
        };
        if c.editor.is_some() || c.group_draft.is_some() {
            return;
        }
        let raw = match &mode {
            Mode::Create => RawForm {
                label: String::new(),
                primary: String::new(),
                number: match kind {
                    ProtocolKind::Telnet => "23",
                    ProtocolKind::Serial => "9600",
                    ProtocolKind::Rdp => "3389",
                    ProtocolKind::Vnc => "5900",
                }
                .into(),
                options: [0; 5],
                runner: None,
            },
            Mode::Edit(row) | Mode::Duplicate(row, _) => {
                if !store.templates().contains(row) || row.kind() != kind {
                    return;
                }
                let Some(mut raw) = row_raw(row) else {
                    return;
                };
                if matches!(mode, Mode::Duplicate(..)) {
                    raw.label.clear();
                }
                raw
            }
        };
        let label = cx.new(|cx| InputState::new(w, cx).default_value(raw.label));
        let primary = cx.new(|cx| InputState::new(w, cx).default_value(raw.primary));
        let number = cx.new(|cx| InputState::new(w, cx).default_value(raw.number));
        let mut subscriptions = Vec::new();
        let form = Rc::new(());
        for field in [&label, &primary, &number] {
            let id = form.clone();
            subscriptions.push(cx.subscribe(field, move |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) && this.catalog_form_matches(&id) {
                    this.invalidate_catalog_review(cx);
                }
            }));
        }
        self.protocol_catalog
            .as_mut()
            .unwrap()
            .catalog
            .as_mut()
            .unwrap()
            .editor = Some(Editor::Form(Box::new(Form {
            ticket: form,
            kind,
            mode,
            label,
            primary,
            number,
            options: raw.options,
            runner: raw.runner,
            review: None,
            _subscriptions: subscriptions,
        })));
        cx.notify();
    }
    fn catalog_form_matches(&self, ticket: &Rc<()>) -> bool {
        matches!(self.protocol_catalog.as_ref().and_then(|p|p.catalog.as_ref()).and_then(|c|c.editor.as_ref()),Some(Editor::Form(f))if Rc::ptr_eq(&f.ticket,ticket))
    }
    fn start_commit(
        &mut self,
        panel: &Rc<()>,
        catalog: &Rc<()>,
        mutation: Mutation,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.catalog_live(panel, catalog, w, cx) {
            return;
        }
        let owner = self.protocol_catalog_owner(w, cx);
        let c = self
            .protocol_catalog
            .as_mut()
            .unwrap()
            .catalog
            .as_mut()
            .unwrap();
        let Some(mut store) = c.store.take() else {
            return;
        };
        c.editor = None;
        c.group_draft = None;
        let (tx, rx) = mpsc::channel();
        let started = thread::Builder::new()
            .name("native-protocol-catalog-write".into())
            .spawn(move || {
                let outcome = if mutation.apply(&mut store).is_ok() {
                    Outcome::Saved
                } else {
                    Outcome::FailedOrUnknown
                };
                let _ = tx.send((store, outcome));
            })
            .is_ok();
        self.protocol_template_commit = Some(ProtocolCommit {
            ticket: Rc::new(()),
            panel: panel.clone(),
            catalog: catalog.clone(),
            owner,
            pending: started.then_some(rx),
            outcome: (!started).then_some(Outcome::NotStarted),
        });
        cx.notify();
    }
    pub(in crate::workspace) fn poll_protocol_commit(
        &mut self,
        w: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(commit) = self.protocol_template_commit.as_mut() else {
            return;
        };
        let Some(rx) = &commit.pending else {
            return;
        };
        let (store, outcome) = match rx.try_recv() {
            Ok((store, outcome)) => (Some(store), outcome),
            Err(TryRecvError::Disconnected) => (None, Outcome::FailedOrUnknown),
            Err(TryRecvError::Empty) => return,
        };
        commit.pending = None;
        commit.outcome = Some(outcome);
        let (panel, catalog, owner) = (commit.panel.clone(), commit.catalog.clone(), commit.owner);
        if owner == self.protocol_catalog_owner(w, cx)
            && self.protocol_catalog_matches(&panel)
            && let Some(c) = self
                .protocol_catalog
                .as_mut()
                .and_then(|p| p.catalog.as_mut())
            && Rc::ptr_eq(&c.token, &catalog)
        {
            if outcome == Outcome::Saved {
                c.store = store;
                c.token = Rc::new(());
            } else {
                c.notice = Some("请关闭目录后重新打开，读取实际最新模板。");
            }
        }
        cx.notify();
    }
    pub(in crate::workspace) fn guard_protocol_commit_close(
        &mut self,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.protocol_template_commit.is_some() {
            cx.notify();
            false
        } else {
            true
        }
    }
    pub(in crate::workspace) fn render_protocol_commit(
        &self,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let c = self.protocol_template_commit.as_ref()?;
        let ticket = c.ticket.clone();
        Some(
            div()
                .id("protocol-template-receipt")
                .p_2()
                .text_xs()
                .child(match c.outcome {
                    None => "正在写入本机协议模板…请勿关闭窗口。",
                    Some(Outcome::Saved) => "模板元数据已保存；没有启动连接。",
                    Some(Outcome::FailedOrUnknown) => {
                        "保存失败或结果未确认；重新读取核对，不自动重试。"
                    }
                    Some(Outcome::NotStarted) => "写入未启动。",
                })
                .children(c.outcome.map(|_| {
                    Button::new("protocol-template-ack")
                        .small()
                        .label("已核对回执")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this
                                .protocol_template_commit
                                .as_ref()
                                .is_some_and(|c| c.acknowledgeable(&ticket))
                            {
                                this.protocol_template_commit = None;
                                cx.notify();
                            }
                        }))
                }))
                .into_any_element(),
        )
    }
    pub(super) fn render_protocol_catalog(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let p = self.protocol_catalog.as_ref()?;
        let c = p.catalog.as_ref()?;
        Some(self.render_catalog_body(p, c, cx))
    }
    fn render_catalog_body(
        &self,
        p: &ProtocolCatalogPanel,
        c: &Catalog,
        cx: &Context<Self>,
    ) -> AnyElement {
        let panel = p.ticket.clone();
        let catalog = c.token.clone();
        let closepanel = panel.clone();
        let mut body = div()
            .id("protocol-catalog")
            .track_focus(&p.scope)
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_1()
            .p_2()
            .child(tr(cx, M::ProtocolTemplatesTitle))
            .child(tr(cx, M::ProtocolTemplatesNotice))
            .child(
                Button::new("protocol-template-close")
                    .small()
                    .label(tr(cx, M::ProtocolTemplatesClose))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.protocol_catalog_matches(&closepanel) {
                            this.protocol_catalog = None;
                            cx.notify();
                        }
                    })),
            )
            .children(c.notice);
        if self.protocol_template_commit.is_some() {
            return body.child("等待核对协议模板写入回执。").into_any_element();
        }
        let Some(store) = &c.store else {
            return body
                .child(if c.pending.is_some() {
                    "读取中…"
                } else {
                    "目录不可用或写入中；请核对回执。"
                })
                .into_any_element();
        };
        if let Some(draft) = &c.group_draft {
            return body
                .child(self.render_group_draft(p, c, store, draft, cx))
                .into_any_element();
        }
        if let Some(editor) = &c.editor {
            let cancelpanel = panel.clone();
            let cancelcatalog = catalog.clone();
            let id = match editor {
                Editor::Form(f) => f.ticket.clone(),
                Editor::Delete(id, _) => id.clone(),
            };
            body = body.child(
                Button::new("protocol-editor-cancel")
                    .small()
                    .label("取消编辑")
                    .on_click(cx.listener(move |this, _, w, cx| {
                        if this.catalog_live(&cancelpanel, &cancelcatalog, w, cx)
                            && let Some(c) = this
                                .protocol_catalog
                                .as_mut()
                                .and_then(|p| p.catalog.as_mut())
                            && c.editor.as_ref().is_some_and(|e| match e {
                                Editor::Form(f) => Rc::ptr_eq(&f.ticket, &id),
                                Editor::Delete(t, _) => Rc::ptr_eq(t, &id),
                            })
                        {
                            c.editor = None;
                            cx.notify();
                        }
                    })),
            );
            match editor {
                Editor::Delete(id, row) => {
                    let (id, row) = (id.clone(), row.clone());
                    return body.child(format!("删除 {} · {}？仅删除元数据。",row.kind().label(),row.label())).child(Button::new("protocol-delete-confirm").small().label("确认删除").on_click(cx.listener(move|this,_,w,cx|{
                        if this.catalog_live(&panel,&catalog,w,cx)&&matches!(this.protocol_catalog.as_ref().and_then(|p|p.catalog.as_ref()).and_then(|c|c.editor.as_ref()),Some(Editor::Delete(t,r))if Rc::ptr_eq(t,&id)&&r==&row){this.start_commit(&panel,&catalog,Mutation::Remove(row.clone()),w,cx);}
                    }))).into_any_element();
                }
                Editor::Form(f) => {
                    body = body.child(f.kind.label());
                    if let Some((review, raw)) = &f.review {
                        let (review, raw, id) = (review.clone(), raw.clone(), f.ticket.clone());
                        return body
                            .child(summary(f.kind, &raw))
                            .child(
                                Button::new("protocol-save-confirm")
                                    .small()
                                    .primary()
                                    .label("确认保存元数据")
                                    .on_click(cx.listener(move |this, _, w, cx| {
                                        if !this.catalog_live(&panel, &catalog, w, cx)
                                            || !this.catalog_form_matches(&id)
                                        {
                                            return;
                                        }
                                        let Some(Editor::Form(f)) = this
                                            .protocol_catalog
                                            .as_ref()
                                            .and_then(|p| p.catalog.as_ref())
                                            .and_then(|c| c.editor.as_ref())
                                        else {
                                            return;
                                        };
                                        if f.composing(cx)
                                            || f.raw(cx) != raw
                                            || f.review.as_ref().is_none_or(|(t, r)| {
                                                !Rc::ptr_eq(t, &review) || r != &raw
                                            })
                                        {
                                            return;
                                        }
                                        let Some(input) = raw.input(f.kind) else {
                                            return;
                                        };
                                        let mutation = match &f.mode {
                                            Mode::Create => Mutation::Create(input),
                                            Mode::Duplicate(row, parent) => Mutation::Duplicate(
                                                row.clone(),
                                                parent.clone(),
                                                input,
                                            ),
                                            Mode::Edit(row) => {
                                                Mutation::Replace(row.clone(), input)
                                            }
                                        };
                                        this.start_commit(&panel, &catalog, mutation, w, cx);
                                    })),
                            )
                            .into_any_element();
                    }
                    body = body
                        .child("名称（勿填秘密）")
                        .child(Input::new(&f.label))
                        .child(if f.kind == ProtocolKind::Serial {
                            "串口名（仅存文字，不打开设备）"
                        } else {
                            "主机名 / IP"
                        })
                        .child(Input::new(&f.primary))
                        .child(if f.kind == ProtocolKind::Serial {
                            "波特率"
                        } else {
                            "端口"
                        })
                        .child(Input::new(&f.number));
                    for (i, (name, values)) in options(f.kind).iter().enumerate() {
                        let (panel, catalog, id) =
                            (panel.clone(), catalog.clone(), f.ticket.clone());
                        let count = values.len();
                        body = body.child(
                            Button::new(("protocol-option", i))
                                .small()
                                .label(format!("{name}：{}", values[f.options[i]]))
                                .on_click(cx.listener(move |this, _, w, cx| {
                                    if this.catalog_live(&panel, &catalog, w, cx)
                                        && this.catalog_form_matches(&id)
                                        && let Some(Editor::Form(f)) = this
                                            .protocol_catalog
                                            .as_mut()
                                            .and_then(|p| p.catalog.as_mut())
                                            .and_then(|c| c.editor.as_mut())
                                        && f.review.is_none()
                                    {
                                        f.options[i] = (f.options[i] + 1) % count;
                                        cx.notify();
                                    }
                                })),
                        );
                    }
                    if matches!(f.kind, ProtocolKind::Rdp | ProtocolKind::Vnc) {
                        let (panel, catalog, id) =
                            (panel.clone(), catalog.clone(), f.ticket.clone());
                        body = body.child(
                            Button::new("protocol-runner-preference")
                                .small()
                                .label(format!("客户端偏好：{}", runner_label(f.runner)))
                                .on_click(cx.listener(move |this, _, w, cx| {
                                    if this.catalog_live(&panel, &catalog, w, cx)
                                        && this.catalog_form_matches(&id)
                                        && let Some(Editor::Form(f)) = this
                                            .protocol_catalog
                                            .as_mut()
                                            .and_then(|p| p.catalog.as_mut())
                                            .and_then(|c| c.editor.as_mut())
                                        && f.review.is_none()
                                    {
                                        let choices = runner_choices(f.kind);
                                        f.runner = choices
                                            [(index(&choices, f.runner) + 1) % choices.len()];
                                        cx.notify();
                                    }
                                })),
                        );
                    }
                    let id = f.ticket.clone();
                    return body
                        .child(
                            Button::new("protocol-save-review")
                                .small()
                                .label("审核模板")
                                .disabled(f.composing(cx) || f.raw(cx).input(f.kind).is_none())
                                .on_click(cx.listener(move |this, _, w, cx| {
                                    if this.catalog_live(&panel, &catalog, w, cx)
                                        && this.catalog_form_matches(&id)
                                        && let Some(Editor::Form(f)) = this
                                            .protocol_catalog
                                            .as_mut()
                                            .and_then(|p| p.catalog.as_mut())
                                            .and_then(|c| c.editor.as_mut())
                                        && f.review.is_none()
                                        && !f.composing(cx)
                                    {
                                        let raw = f.raw(cx);
                                        if raw.input(f.kind).is_some() {
                                            f.review = Some((Rc::new(()), raw));
                                            cx.notify();
                                        }
                                    }
                                })),
                        )
                        .into_any_element();
                }
            }
        }
        body = body.child(Input::new(&p.query));
        for (i, kind) in [
            ProtocolKind::Telnet,
            ProtocolKind::Serial,
            ProtocolKind::Rdp,
            ProtocolKind::Vnc,
        ]
        .into_iter()
        .enumerate()
        {
            let (panel, catalog) = (panel.clone(), catalog.clone());
            body = body.child(
                Button::new(("protocol-template-create", i))
                    .small()
                    .label(format!("新建 {}", kind.label()))
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.open_form(&panel, &catalog, kind, Mode::Create, w, cx)
                    })),
            );
        }
        body = body.child(self.render_organized_catalog(p, c, store, cx));
        body.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn raw(label: &str, primary: &str, number: &str) -> RawForm {
        RawForm {
            label: label.into(),
            primary: primary.into(),
            number: number.into(),
            options: [0; 5],
            runner: None,
        }
    }
    #[::core::prelude::v1::test]
    fn four_metadata_forms_roundtrip_no_devices_or_network() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = ProtocolStore::at(dir.path().join("protocol-templates.json")).unwrap();
        let serial = if cfg!(windows) {
            "COM42"
        } else {
            "/dev/ttyNexaSynthetic42"
        };
        for (kind, input) in [
            (
                ProtocolKind::Telnet,
                raw("test-telnet", "example.invalid", "23"),
            ),
            (ProtocolKind::Serial, raw("test-serial", serial, "115200")),
            (
                ProtocolKind::Rdp,
                raw("test-rdp", "example.invalid", "3389"),
            ),
            (
                ProtocolKind::Vnc,
                raw("test-vnc", "example.invalid", "5900"),
            ),
        ] {
            let row = store.create(input.input(kind).unwrap()).unwrap();
            assert!(row_raw(&row) == Some(input));
        }
        assert!(
            raw("bad", "host", "-1")
                .input(ProtocolKind::Telnet)
                .is_none()
        );
        assert!(
            raw(" secret prefix", "host", "23")
                .input(ProtocolKind::Telnet)
                .is_none()
        );
    }
    #[::core::prelude::v1::test]
    fn duplicate_edit_delete_cas_and_selected_guard_cannot_resume_stale_model() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("protocol-templates.json");
        let mut a = ProtocolStore::at(path.clone()).unwrap();
        let row = a
            .create(
                raw("A", "example.invalid", "23")
                    .input(ProtocolKind::Telnet)
                    .unwrap(),
            )
            .unwrap();
        let selected = a.prepare(&row).unwrap();
        let mut b = ProtocolStore::at(path).unwrap();
        let duplicate = b.create(row.duplicate_input("B").unwrap()).unwrap();
        assert_ne!(row.id(), duplicate.id());
        assert!(selected.confirm_current().is_err());
        assert!(Mutation::Remove(row.clone()).apply(&mut a).is_err());
        let replacement = raw("A2", "example.invalid", "23")
            .input(ProtocolKind::Telnet)
            .unwrap();
        Mutation::Replace(row.clone(), replacement)
            .apply(&mut b)
            .unwrap();
        assert!(b.prepare(&row).is_err());
        Mutation::Remove(duplicate).apply(&mut b).unwrap();
        assert_eq!(b.templates().len(), 1);
        assert_eq!(b.templates()[0].id(), row.id());
    }
}
