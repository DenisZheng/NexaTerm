//! Standalone device-local protocol catalog manager. Metadata only; no launch.
use super::*;
use crate::localization::{UiMessage as M, active, tr};
use gpui_kit::component::{
    WindowExt,
    input::{Input, InputEvent},
};
use session_core::{
    profiles::{Group, GroupId, ui_preferences::Locale},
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
        StrictRdpAccess, StrictRdpResolution, StrictVncAccess,
    },
    serial::{DataBits, FlowControl, Parity, SerialBackspace, SerialConfig, StopBits},
};
use std::{
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
};

#[derive(Clone, Eq, PartialEq)]
struct StrictRaw {
    san: String,
    ca_sha256: String,
}

#[derive(Clone, Eq, PartialEq)]
struct RawForm {
    label: String,
    primary: String,
    number: String,
    options: [usize; 5],
    runner: Option<RunnerKind>,
    strict: Option<StrictRaw>,
}
impl RawForm {
    fn input(&self, kind: ProtocolKind) -> Option<ProtocolInput> {
        if self.label.trim() != self.label {
            return None;
        }
        if kind == ProtocolKind::StrictVnc {
            let fields = self.strict.as_ref()?;
            if self.runner.is_some() || !self.number.is_empty() || self.options[1..] != [0; 4] {
                return None;
            }
            return ProtocolInput::strict_vnc(
                &self.label,
                &self.primary,
                &fields.san,
                &fields.ca_sha256,
                *[StrictVncAccess::ViewOnly, StrictVncAccess::Interactive].get(self.options[0])?,
            )
            .ok();
        }
        if kind == ProtocolKind::StrictRdp {
            let fields = self.strict.as_ref()?;
            if self.runner.is_some() || self.options[2..] != [0; 3] {
                return None;
            }
            return ProtocolInput::strict_rdp(
                &self.label,
                &self.primary,
                &fields.san,
                &fields.ca_sha256,
                &self.number,
                *[StrictRdpAccess::ViewOnly, StrictRdpAccess::Interactive].get(self.options[0])?,
                *[
                    StrictRdpResolution::Xga,
                    StrictRdpResolution::Hd,
                    StrictRdpResolution::FullHd,
                ]
                .get(self.options[1])?,
            )
            .ok();
        }
        if self.strict.is_some()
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
            ProtocolKind::StrictVnc | ProtocolKind::StrictRdp => None,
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
fn strict_source_current(store: &ProtocolStore, kind: ProtocolKind, mode: &Mode) -> bool {
    let version_current = match kind {
        ProtocolKind::StrictVnc => store.strict_vnc_v3(),
        ProtocolKind::StrictRdp => store.strict_rdp_v4(),
        _ => false,
    };
    if !version_current {
        return false;
    }
    match mode {
        Mode::Create => true,
        Mode::Edit(row) => row.kind() == kind && store.templates().contains(row),
        Mode::Duplicate(row, parent) => {
            row.kind() == kind
                && store.templates().contains(row)
                && store
                    .organization(row)
                    .is_ok_and(|org| match (&org.group, parent) {
                        (None, None) => true,
                        (Some(id), Some(path)) => store.group_path(id).is_ok_and(|p| &p == path),
                        _ => false,
                    })
        }
    }
}
fn strict_label_conflict(store: &ProtocolStore, raw: &RawForm, mode: &Mode) -> bool {
    store.templates().iter().any(|row| {
        row.label() == raw.label && !matches!(mode, Mode::Edit(expected) if row == expected)
    })
}
fn strict_form_available(store: &ProtocolStore, raw: &RawForm, mode: &Mode) -> bool {
    strict_source_current(store, ProtocolKind::StrictVnc, mode)
        && !strict_label_conflict(store, raw, mode)
        && raw.input(ProtocolKind::StrictVnc).is_some()
}
fn rdp_authoring_supported() -> bool {
    cfg!(all(windows, feature = "native-rdp-preview"))
}
fn v3_migration_supported() -> bool {
    cfg!(feature = "native-vnc-preview") || rdp_authoring_supported()
}
fn rdp_form_available(store: &ProtocolStore, raw: &RawForm, mode: &Mode) -> bool {
    strict_source_current(store, ProtocolKind::StrictRdp, mode)
        && !strict_label_conflict(store, raw, mode)
        && raw.input(ProtocolKind::StrictRdp).is_some()
}
fn exact_form_review(
    expected: &Rc<()>,
    shown: &RawForm,
    actual: Option<&(Rc<()>, RawForm)>,
    current: &RawForm,
    composing: bool,
) -> bool {
    !composing
        && shown == current
        && actual.is_some_and(|(ticket, raw)| Rc::ptr_eq(ticket, expected) && raw == shown)
}
fn protocol_kind_message(kind: ProtocolKind) -> M {
    match kind {
        ProtocolKind::Telnet => M::ProtocolKindTelnet,
        ProtocolKind::Serial => M::ProtocolKindSerial,
        ProtocolKind::Rdp => M::ProtocolKindExternalRdp,
        ProtocolKind::Vnc => M::ProtocolKindExternalVnc,
        ProtocolKind::StrictVnc => M::ProtocolKindStrictVnc,
        ProtocolKind::StrictRdp => M::ProtocolKindStrictRdp,
    }
}
// Display only: preserve the same counts and exact positional mapping as RawForm::input.
fn options(kind: ProtocolKind) -> &'static [(M, &'static [M])] {
    match kind {
        ProtocolKind::Telnet => &[
            (
                M::ProtocolOptionEnter,
                &[
                    M::ProtocolOptionCrlf,
                    M::ProtocolOptionCr,
                    M::ProtocolOptionLf,
                ],
            ),
            (
                M::ProtocolOptionBackspace,
                &[M::ProtocolOptionDel, M::ProtocolOptionCtrlH],
            ),
        ],
        ProtocolKind::StrictVnc => &[(
            M::ProtocolOptionAccess,
            &[M::NativeDesktopViewOnly, M::ProtocolOptionInteractive],
        )],
        ProtocolKind::StrictRdp => &[
            (
                M::ProtocolOptionAccess,
                &[M::NativeDesktopViewOnly, M::ProtocolOptionInteractive],
            ),
            (
                M::ProtocolOptionResolution,
                &[
                    M::ProtocolOptionXga,
                    M::ProtocolOptionHd,
                    M::ProtocolOptionFullHd,
                ],
            ),
        ],
        ProtocolKind::Serial => &[
            (
                M::ProtocolOptionDataBits,
                &[
                    M::ProtocolOption8,
                    M::ProtocolOption7,
                    M::ProtocolOption6,
                    M::ProtocolOption5,
                ],
            ),
            (
                M::ProtocolOptionParity,
                &[
                    M::ProtocolOptionNone,
                    M::ProtocolOptionOdd,
                    M::ProtocolOptionEven,
                ],
            ),
            (
                M::ProtocolOptionStopBits,
                &[M::ProtocolOption1, M::ProtocolOption2],
            ),
            (
                M::ProtocolOptionFlow,
                &[
                    M::ProtocolOptionNone,
                    M::ProtocolOptionSoftware,
                    M::ProtocolOptionHardware,
                ],
            ),
            (
                M::ProtocolOptionBackspace,
                &[M::ProtocolOptionDel, M::ProtocolOptionCtrlH],
            ),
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
fn runner_label(runner: Option<RunnerKind>, locale: Locale) -> &'static str {
    match runner {
        None => M::ProtocolRunnerAtLaunch.text(locale),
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
        strict: None,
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
        ProtocolDraft::StrictRdp(c) => {
            raw.primary = c.endpoint().to_string();
            raw.number = c.leaf_sha256().to_owned();
            raw.strict = Some(StrictRaw {
                san: c.san().to_owned(),
                ca_sha256: c.ca_sha256().to_owned(),
            });
            raw.options[0] = index(
                &[StrictRdpAccess::ViewOnly, StrictRdpAccess::Interactive],
                c.access(),
            );
            raw.options[1] = index(
                &[
                    StrictRdpResolution::Xga,
                    StrictRdpResolution::Hd,
                    StrictRdpResolution::FullHd,
                ],
                c.resolution(),
            );
        }
        ProtocolDraft::StrictVnc(c) => {
            raw.primary = c.endpoint().to_string();
            raw.strict = Some(StrictRaw {
                san: c.san().to_owned(),
                ca_sha256: c.ca_sha256().to_owned(),
            });
            raw.options[0] = index(
                &[StrictVncAccess::ViewOnly, StrictVncAccess::Interactive],
                c.access(),
            );
        }
        ProtocolDraft::External(c) => {
            raw.primary = c.host().into();
            raw.number = c.port().to_string();
            raw.runner = c.desired_runner();
        }
    }
    Some(raw)
}
fn summary(kind: ProtocolKind, raw: &RawForm, locale: Locale) -> String {
    let kind_label = protocol_kind_message(kind).text(locale);
    let san_label = M::ProtocolSummarySan.text(locale);
    let ca_label = M::ProtocolSummaryCa.text(locale);
    let leaf_label = M::ProtocolSummaryLeaf.text(locale);
    if kind == ProtocolKind::StrictRdp {
        if let Some(fields) = &raw.strict
            && let Some(access) = options(kind)[0].1.get(raw.options[0])
            && let Some(resolution) = options(kind)[1].1.get(raw.options[1])
        {
            return format!(
                "{kind_label} · {} · {} · {san_label}: {} · {ca_label}: {} · {leaf_label}: {} · {} · {}",
                raw.label,
                raw.primary,
                fields.san,
                fields.ca_sha256,
                raw.number,
                access.text(locale),
                resolution.text(locale)
            );
        }
        return M::ProtocolInvalidStrictRdp.text(locale).into();
    }
    if kind == ProtocolKind::StrictVnc {
        if let Some(fields) = &raw.strict
            && let Some(access) = options(kind)[0].1.get(raw.options[0])
        {
            return format!(
                "{kind_label} · {} · {} · {san_label}: {} · {ca_label}: {} · {}",
                raw.label,
                raw.primary,
                fields.san,
                fields.ca_sha256,
                access.text(locale)
            );
        }
        return M::ProtocolInvalidStrictVnc.text(locale).into();
    }
    let mut result = format!(
        "{kind_label} · {} · {} · {}",
        raw.label, raw.primary, raw.number
    );
    for (i, (name, values)) in options(kind).iter().enumerate() {
        if let Some(value) = values.get(raw.options[i]) {
            result.push_str(&format!(" · {} {}", name.text(locale), value.text(locale)));
        }
    }
    if matches!(kind, ProtocolKind::Rdp | ProtocolKind::Vnc) {
        result.push_str(&format!(" · {}", runner_label(raw.runner, locale)));
    }
    result
}
fn delete_review(row: &ProtocolTemplate, locale: Locale) -> String {
    format!(
        "{} {} · {}? {}",
        M::ProtocolDeletePrompt.text(locale),
        protocol_kind_message(row.kind()).text(locale),
        row.label(),
        M::ProtocolDeleteMetadataOnly.text(locale)
    )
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
    strict: Option<(Entity<InputState>, Entity<InputState>)>,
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
            strict: self.strict.as_ref().map(|(san, ca)| StrictRaw {
                san: san.read(cx).value().to_string(),
                ca_sha256: ca.read(cx).value().to_string(),
            }),
        }
    }
    fn composing(&self, cx: &App) -> bool {
        [&self.label, &self.primary, &self.number]
            .iter()
            .any(|v| v.read(cx).is_composing())
            || self
                .strict
                .as_ref()
                .is_some_and(|(san, ca)| san.read(cx).is_composing() || ca.read(cx).is_composing())
    }
}
enum Editor {
    Form(Box<Form>),
    Delete(Rc<()>, ProtocolTemplate),
    StrictVncMigration(Rc<()>),
    StrictRdpMigration(Rc<()>),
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
    notice: Option<M>,
}
enum Mutation {
    Create(ProtocolInput),
    Duplicate(ProtocolTemplate, Option<Vec<Group>>, ProtocolInput),
    Group(organizer::GroupMutation),
    Replace(ProtocolTemplate, ProtocolInput),
    Remove(ProtocolTemplate),
    StrictVncMigration,
    StrictRdpMigration,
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
            Self::StrictVncMigration => store.migrate_strict_vnc_v3(),
            Self::StrictRdpMigration => store.migrate_strict_rdp_v4(),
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
        self.invalidate_owner_transition(w);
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
        let focus_subscription = cx.on_focus_out(&scope, w, move |this, _, window, cx| {
            if this.protocol_catalog_matches(&focus_ticket) {
                this.invalidate_owner_transition(window);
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
                notice: (!started).then_some(M::ProtocolReadNotStarted),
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
            self.invalidate_owner_transition(w);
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
                        c.notice = Some(M::ProtocolReadFailed);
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
    fn open_strict_vnc_migration(
        &mut self,
        panel: &Rc<()>,
        catalog: &Rc<()>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !v3_migration_supported() || !self.catalog_live(panel, catalog, w, cx) {
            return;
        }
        let Some(c) = self
            .protocol_catalog
            .as_mut()
            .and_then(|p| p.catalog.as_mut())
        else {
            return;
        };
        if c.editor.is_none()
            && c.group_draft.is_none()
            && c.store.as_ref().is_some_and(|s| !s.strict_vnc_v3())
        {
            c.editor = Some(Editor::StrictVncMigration(Rc::new(())));
            cx.notify();
        }
    }
    fn open_strict_rdp_migration(
        &mut self,
        panel: &Rc<()>,
        catalog: &Rc<()>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !rdp_authoring_supported() || !self.catalog_live(panel, catalog, w, cx) {
            return;
        }
        let Some(c) = self
            .protocol_catalog
            .as_mut()
            .and_then(|p| p.catalog.as_mut())
        else {
            return;
        };
        if c.editor.is_none()
            && c.group_draft.is_none()
            && c.store
                .as_ref()
                .is_some_and(|s| s.strict_vnc_v3() && !s.strict_rdp_v4())
        {
            c.editor = Some(Editor::StrictRdpMigration(Rc::new(())));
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
        if kind == ProtocolKind::StrictVnc
            && (!cfg!(feature = "native-vnc-preview") || !strict_source_current(store, kind, &mode))
        {
            return;
        }
        if kind == ProtocolKind::StrictRdp
            && (!rdp_authoring_supported() || !strict_source_current(store, kind, &mode))
        {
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
                    ProtocolKind::StrictVnc | ProtocolKind::StrictRdp => "",
                }
                .into(),
                options: [0; 5],
                runner: None,
                strict: matches!(kind, ProtocolKind::StrictVnc | ProtocolKind::StrictRdp).then(
                    || StrictRaw {
                        san: String::new(),
                        ca_sha256: String::new(),
                    },
                ),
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
        let strict = raw.strict.map(|fields| {
            (
                cx.new(|cx| InputState::new(w, cx).default_value(fields.san)),
                cx.new(|cx| InputState::new(w, cx).default_value(fields.ca_sha256)),
            )
        });
        let mut subscriptions = Vec::new();
        let form = Rc::new(());
        for field in [&label, &primary, &number]
            .into_iter()
            .chain(strict.iter().flat_map(|(san, ca)| [san, ca]))
        {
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
            strict,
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
                c.notice = Some(M::ProtocolReadAgain);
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
                    None => tr(cx, M::ProtocolWriting),
                    Some(Outcome::Saved) => tr(cx, M::ProtocolSaved),
                    Some(Outcome::FailedOrUnknown) => tr(cx, M::ProtocolFailedOrUnknown),
                    Some(Outcome::NotStarted) => tr(cx, M::ProtocolWriteNotStarted),
                })
                .children(c.outcome.map(|_| {
                    Button::new("protocol-template-ack")
                        .small()
                        .label(tr(cx, M::ProtocolReceiptAck))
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
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if this.protocol_catalog_matches(&closepanel) {
                            this.invalidate_owner_transition(window);
                            this.protocol_catalog = None;
                            cx.notify();
                        }
                    })),
            )
            .children(c.notice.map(|message| tr(cx, message)));
        if self.protocol_template_commit.is_some() {
            return body
                .child(tr(cx, M::ProtocolReceiptWaiting))
                .into_any_element();
        }
        let Some(store) = &c.store else {
            return body
                .child(if c.pending.is_some() {
                    tr(cx, M::ProtocolReading)
                } else {
                    tr(cx, M::ProtocolUnavailable)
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
                Editor::Delete(id, _)
                | Editor::StrictVncMigration(id)
                | Editor::StrictRdpMigration(id) => id.clone(),
            };
            body = body.child(
                Button::new("protocol-editor-cancel")
                    .small()
                    .label(tr(cx, M::ProtocolCancelEdit))
                    .on_click(cx.listener(move |this, _, w, cx| {
                        if this.catalog_live(&cancelpanel, &cancelcatalog, w, cx)
                            && let Some(c) = this
                                .protocol_catalog
                                .as_mut()
                                .and_then(|p| p.catalog.as_mut())
                            && c.editor.as_ref().is_some_and(|e| match e {
                                Editor::Form(f) => Rc::ptr_eq(&f.ticket, &id),
                                Editor::Delete(t, _)
                                | Editor::StrictVncMigration(t)
                                | Editor::StrictRdpMigration(t) => Rc::ptr_eq(t, &id),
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
                    return body.child(delete_review(&row, active(cx).effective)).child(Button::new("protocol-delete-confirm").small().label(tr(cx, M::ProtocolDeleteConfirm)).on_click(cx.listener(move|this,_,w,cx|{
                        if this.catalog_live(&panel,&catalog,w,cx)&&matches!(this.protocol_catalog.as_ref().and_then(|p|p.catalog.as_ref()).and_then(|c|c.editor.as_ref()),Some(Editor::Delete(t,r))if Rc::ptr_eq(t,&id)&&r==&row){this.start_commit(&panel,&catalog,Mutation::Remove(row.clone()),w,cx);}
                    }))).into_any_element();
                }
                Editor::StrictVncMigration(id) => {
                    let id = id.clone();
                    return body
                        .child(tr(cx, M::ProtocolV3MigrationWarning))
                        .child(Button::new("protocol-v3-migrate-confirm").small().primary()
                            .label(tr(cx, M::ProtocolV3MigrationConfirm))
                            .on_click(cx.listener(move |this, _, w, cx| {
                                if v3_migration_supported()
                                    && this.catalog_live(&panel, &catalog, w, cx)
                                    && this.protocol_catalog.as_ref().and_then(|p| p.catalog.as_ref()).is_some_and(|c| {
                                        matches!(c.editor.as_ref(), Some(Editor::StrictVncMigration(t)) if Rc::ptr_eq(t, &id))
                                            && c.group_draft.is_none()
                                            && c.store.as_ref().is_some_and(|s| !s.strict_vnc_v3())
                                    })
                                {
                                    this.start_commit(&panel, &catalog, Mutation::StrictVncMigration, w, cx);
                                }
                            })))
                        .into_any_element();
                }
                Editor::StrictRdpMigration(id) => {
                    let id = id.clone();
                    return body
                        .child(tr(cx, M::ProtocolV4MigrationWarning))
                        .child(Button::new("protocol-v4-migrate-confirm").small().primary()
                            .label(tr(cx, M::ProtocolV4MigrationConfirm))
                            .on_click(cx.listener(move |this, _, w, cx| {
                                if rdp_authoring_supported()
                                    && this.catalog_live(&panel, &catalog, w, cx)
                                    && this.protocol_catalog.as_ref().and_then(|p| p.catalog.as_ref()).is_some_and(|c| {
                                        matches!(c.editor.as_ref(), Some(Editor::StrictRdpMigration(t)) if Rc::ptr_eq(t, &id))
                                            && c.group_draft.is_none()
                                            && c.store.as_ref().is_some_and(|s| s.strict_vnc_v3() && !s.strict_rdp_v4())
                                    })
                                {
                                    this.start_commit(&panel, &catalog, Mutation::StrictRdpMigration, w, cx);
                                }
                            })))
                        .into_any_element();
                }
                Editor::Form(f) => {
                    body = body.child(tr(cx, protocol_kind_message(f.kind)));
                    if matches!(f.kind, ProtocolKind::StrictVnc | ProtocolKind::StrictRdp) {
                        match &f.mode {
                            Mode::Create => {
                                body = body.child(if f.kind == ProtocolKind::StrictRdp {
                                    tr(cx, M::ProtocolNewStrictRdp)
                                } else {
                                    tr(cx, M::ProtocolNewStrictVnc)
                                })
                            }
                            Mode::Edit(row) | Mode::Duplicate(row, _) => {
                                body = body.child(if matches!(&f.mode, Mode::Edit(_)) {
                                    tr(cx, M::ProtocolEditKeepId)
                                } else {
                                    tr(cx, M::ProtocolDuplicateNewId)
                                });
                                if let Some(original) = row_raw(row) {
                                    body = body.child(summary(
                                        row.kind(),
                                        &original,
                                        active(cx).effective,
                                    ));
                                }
                            }
                        }
                    }
                    if let Some((review, raw)) = &f.review {
                        let (review, raw, id) = (review.clone(), raw.clone(), f.ticket.clone());
                        return body
                            .child(summary(f.kind, &raw, active(cx).effective))
                            .child(
                                Button::new("protocol-save-confirm")
                                    .small()
                                    .primary()
                                    .label(tr(cx, M::ProtocolSaveMetadata))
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
                                        if !exact_form_review(
                                            &review,
                                            &raw,
                                            f.review.as_ref(),
                                            &f.raw(cx),
                                            f.composing(cx),
                                        ) {
                                            return;
                                        }
                                        if f.kind == ProtocolKind::StrictVnc
                                            && (!cfg!(feature = "native-vnc-preview")
                                                || !this
                                                    .protocol_catalog
                                                    .as_ref()
                                                    .and_then(|p| p.catalog.as_ref())
                                                    .and_then(|c| c.store.as_ref())
                                                    .is_some_and(|s| {
                                                        strict_form_available(s, &raw, &f.mode)
                                                    }))
                                        {
                                            return;
                                        }
                                        if f.kind == ProtocolKind::StrictRdp
                                            && (!rdp_authoring_supported()
                                                || !this
                                                    .protocol_catalog
                                                    .as_ref()
                                                    .and_then(|p| p.catalog.as_ref())
                                                    .and_then(|c| c.store.as_ref())
                                                    .is_some_and(|s| {
                                                        rdp_form_available(s, &raw, &f.mode)
                                                    }))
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
                        .child(tr(cx, M::ProtocolNameNoSecrets))
                        .child(Input::new(&f.label))
                        .child(match f.kind {
                            ProtocolKind::Serial => tr(cx, M::ProtocolSerialName),
                            ProtocolKind::StrictVnc | ProtocolKind::StrictRdp => {
                                tr(cx, M::ProtocolNumericEndpoint)
                            }
                            _ => tr(cx, M::ProtocolHostIp),
                        })
                        .child(Input::new(&f.primary));
                    if let Some((san, ca)) = &f.strict {
                        body = body
                            .child(tr(cx, M::ProtocolSan))
                            .child(Input::new(san))
                            .child(tr(cx, M::ProtocolCaHash))
                            .child(Input::new(ca))
                            .child(tr(cx, M::ProtocolCaReview));
                        if f.kind == ProtocolKind::StrictRdp {
                            body = body
                                .child(tr(cx, M::ProtocolLeafHash))
                                .child(Input::new(&f.number))
                                .child(tr(cx, M::ProtocolRdpMetadataOnly));
                        }
                    } else {
                        body = body
                            .child(if f.kind == ProtocolKind::Serial {
                                tr(cx, M::ProtocolBaud)
                            } else {
                                tr(cx, M::ProtocolPort)
                            })
                            .child(Input::new(&f.number));
                    }
                    for (i, (name, values)) in options(f.kind).iter().enumerate() {
                        let (panel, catalog, id) =
                            (panel.clone(), catalog.clone(), f.ticket.clone());
                        let count = values.len();
                        body = body.child(
                            Button::new(("protocol-option", i))
                                .small()
                                .label(format!(
                                    "{}: {}",
                                    tr(cx, *name),
                                    tr(cx, values[f.options[i]])
                                ))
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
                                .label(format!(
                                    "{}: {}",
                                    tr(cx, M::ProtocolRunnerPreference),
                                    runner_label(f.runner, active(cx).effective)
                                ))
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
                    let raw = f.raw(cx);
                    if matches!(f.kind, ProtocolKind::StrictVnc | ProtocolKind::StrictRdp)
                        && strict_label_conflict(store, &raw, &f.mode)
                    {
                        body = body.child(tr(cx, M::ProtocolLabelExists));
                    }
                    let input_valid = if f.kind == ProtocolKind::StrictVnc {
                        strict_form_available(store, &raw, &f.mode)
                    } else if f.kind == ProtocolKind::StrictRdp {
                        rdp_authoring_supported() && rdp_form_available(store, &raw, &f.mode)
                    } else {
                        raw.input(f.kind).is_some()
                    };
                    return body
                        .child(
                            Button::new("protocol-save-review")
                                .small()
                                .label(tr(cx, M::ProtocolReviewTemplate))
                                .disabled(f.composing(cx) || !input_valid)
                                .on_click(cx.listener(move |this, _, w, cx| {
                                    if this.catalog_live(&panel, &catalog, w, cx)
                                        && this.catalog_form_matches(&id)
                                        && let Some(c) = this
                                            .protocol_catalog
                                            .as_mut()
                                            .and_then(|p| p.catalog.as_mut())
                                        && let Some(Editor::Form(f)) = c.editor.as_mut()
                                        && f.review.is_none()
                                        && !f.composing(cx)
                                    {
                                        let raw = f.raw(cx);
                                        let valid = if f.kind == ProtocolKind::StrictVnc {
                                            cfg!(feature = "native-vnc-preview")
                                                && c.store.as_ref().is_some_and(|s| {
                                                    strict_form_available(s, &raw, &f.mode)
                                                })
                                        } else if f.kind == ProtocolKind::StrictRdp {
                                            rdp_authoring_supported()
                                                && c.store.as_ref().is_some_and(|s| {
                                                    rdp_form_available(s, &raw, &f.mode)
                                                })
                                        } else {
                                            raw.input(f.kind).is_some()
                                        };
                                        if valid {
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
                    .label(format!(
                        "{} {}",
                        tr(cx, M::ProtocolNew),
                        tr(cx, protocol_kind_message(kind))
                    ))
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.open_form(&panel, &catalog, kind, Mode::Create, w, cx)
                    })),
            );
        }
        if v3_migration_supported() {
            let (panel, catalog) = (panel.clone(), catalog.clone());
            let query = p.query.read(cx).value().to_string();
            if store.strict_vnc_v3() && cfg!(feature = "native-vnc-preview") {
                body = body.child(
                    Button::new("protocol-strict-vnc-create")
                        .small()
                        .label(tr(cx, M::ProtocolNewStrictVnc))
                        .on_click(cx.listener(move |this, _, w, cx| {
                            if this.idle_catalog(&panel, &catalog, &query, w, cx) {
                                this.open_form(
                                    &panel,
                                    &catalog,
                                    ProtocolKind::StrictVnc,
                                    Mode::Create,
                                    w,
                                    cx,
                                );
                            }
                        })),
                );
            } else if !store.strict_vnc_v3() {
                body = body.child(
                    Button::new("protocol-v3-review")
                        .small()
                        .label(tr(cx, M::ProtocolReviewV3))
                        .on_click(cx.listener(move |this, _, w, cx| {
                            if this.idle_catalog(&panel, &catalog, &query, w, cx) {
                                this.open_strict_vnc_migration(&panel, &catalog, w, cx);
                            }
                        })),
                );
            }
        }
        if rdp_authoring_supported() && store.strict_vnc_v3() {
            let query = p.query.read(cx).value().to_string();
            let (panel, catalog) = (panel.clone(), catalog.clone());
            if store.strict_rdp_v4() {
                body = body.child(
                    Button::new("protocol-strict-rdp-create")
                        .small()
                        .label(tr(cx, M::ProtocolNewStrictRdp))
                        .on_click(cx.listener(move |this, _, w, cx| {
                            if this.idle_catalog(&panel, &catalog, &query, w, cx) {
                                this.open_form(
                                    &panel,
                                    &catalog,
                                    ProtocolKind::StrictRdp,
                                    Mode::Create,
                                    w,
                                    cx,
                                );
                            }
                        })),
                );
            } else {
                body = body.child(
                    Button::new("protocol-v4-review")
                        .small()
                        .label(tr(cx, M::ProtocolReviewV4))
                        .on_click(cx.listener(move |this, _, w, cx| {
                            if this.idle_catalog(&panel, &catalog, &query, w, cx) {
                                this.open_strict_rdp_migration(&panel, &catalog, w, cx);
                            }
                        })),
                );
            }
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
            strict: None,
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
    fn strict_vnc_metadata_is_not_editable_by_legacy_form() {
        use session_core::profiles::protocol_templates::StrictVncAccess;
        let dir = tempfile::tempdir().unwrap();
        let mut store = ProtocolStore::at(dir.path().join("protocol-templates.json")).unwrap();
        store.migrate_strict_vnc_v3().unwrap();
        let row = store
            .create(
                ProtocolInput::strict_vnc(
                    "strict metadata",
                    "192.0.2.7:5900",
                    "vnc.example.invalid",
                    "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789",
                    StrictVncAccess::ViewOnly,
                )
                .unwrap(),
            )
            .unwrap();
        let shown = row_raw(&row).unwrap();
        assert!(shown.input(ProtocolKind::StrictVnc).is_some());
        assert!(shown.input(ProtocolKind::Vnc).is_none());
        assert!(
            raw("strict", "192.0.2.7", "5900")
                .input(ProtocolKind::StrictVnc)
                .is_none()
        );
        assert_eq!(runner_choices(ProtocolKind::StrictVnc), vec![None]);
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

    fn strict_test_raw(label: &str) -> RawForm {
        let mut value = raw(label, "192.0.2.7:5900", "");
        value.strict = Some(StrictRaw {
            san: "vnc.example.invalid".into(),
            ca_sha256: "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789".into(),
        });
        value
    }

    #[::core::prelude::v1::test]
    fn bilingual_catalog_summary_retains_exact_strict_metadata_and_option_order() {
        for locale in [Locale::English, Locale::SimplifiedChinese] {
            for kind in [ProtocolKind::StrictVnc, ProtocolKind::StrictRdp] {
                let mut raw = strict_test_raw("fixture 雪");
                if kind == ProtocolKind::StrictRdp {
                    raw.primary = "192.0.2.7:3389".into();
                    raw.number = "1".repeat(64);
                }
                for access in 0..2 {
                    raw.options[0] = access;
                    let resolution_count = if kind == ProtocolKind::StrictRdp {
                        3
                    } else {
                        1
                    };
                    for resolution in 0..resolution_count {
                        raw.options[1] = resolution;
                        let before = raw.clone();
                        assert!(raw.input(kind).is_some());
                        let shown = summary(kind, &raw, locale);
                        let fields = raw.strict.as_ref().unwrap();
                        for exact in [
                            raw.label.as_str(),
                            raw.primary.as_str(),
                            fields.san.as_str(),
                            fields.ca_sha256.as_str(),
                            raw.number.as_str(),
                        ] {
                            assert!(shown.contains(exact));
                        }
                        assert!(shown.contains(protocol_kind_message(kind).text(locale)));
                        assert!(
                            shown.contains(
                                [M::NativeDesktopViewOnly, M::ProtocolOptionInteractive][access]
                                    .text(locale)
                            )
                        );
                        if kind == ProtocolKind::StrictRdp {
                            assert!(
                                shown.contains(["1024x768", "1280x720", "1920x1080"][resolution])
                            );
                        }
                        assert!(raw == before);
                    }
                }
            }
            let telnet = options(ProtocolKind::Telnet);
            assert_eq!(
                telnet[0]
                    .1
                    .iter()
                    .map(|m| m.text(locale))
                    .collect::<Vec<_>>(),
                ["CRLF", "CR", "LF"]
            );
            assert_eq!(
                telnet[1]
                    .1
                    .iter()
                    .map(|m| m.text(locale))
                    .collect::<Vec<_>>(),
                ["DEL", "Ctrl+H"]
            );
            let serial = options(ProtocolKind::Serial);
            assert_eq!(
                serial
                    .iter()
                    .map(|(_, values)| values.len())
                    .collect::<Vec<_>>(),
                [4, 3, 2, 3, 2]
            );
            assert_eq!(
                serial[0]
                    .1
                    .iter()
                    .map(|m| m.text(locale))
                    .collect::<Vec<_>>(),
                ["8", "7", "6", "5"]
            );
            assert_eq!(
                serial[2]
                    .1
                    .iter()
                    .map(|m| m.text(locale))
                    .collect::<Vec<_>>(),
                ["1", "2"]
            );
            assert_eq!(
                serial[4]
                    .1
                    .iter()
                    .map(|m| m.text(locale))
                    .collect::<Vec<_>>(),
                ["DEL", "Ctrl+H"]
            );
        }
        assert_eq!(
            options(ProtocolKind::Telnet)[0].0.text(Locale::English),
            "Enter"
        );
        assert_eq!(
            options(ProtocolKind::Telnet)[0]
                .0
                .text(Locale::SimplifiedChinese),
            "回车"
        );
        assert_eq!(
            options(ProtocolKind::Telnet)[1]
                .0
                .text(Locale::SimplifiedChinese),
            "退格"
        );
        assert_ne!(
            runner_label(None, Locale::English),
            runner_label(None, Locale::SimplifiedChinese)
        );
        assert_eq!(
            runner_label(Some(RunnerKind::TigerVnc), Locale::English),
            runner_label(Some(RunnerKind::TigerVnc), Locale::SimplifiedChinese)
        );
    }

    #[::core::prelude::v1::test]
    fn bilingual_catalog_migration_and_receipts_preserve_explicit_safety_warnings() {
        for (locale, permanent, backup, old, network, no_retry, no_connection, original) in [
            (
                Locale::English,
                "Permanently",
                "Back up",
                "Older app versions cannot read",
                "network",
                "No automatic retry",
                "no connection was started",
                "original stays unchanged",
            ),
            (
                Locale::SimplifiedChinese,
                "永久",
                "备份",
                "旧版本应用无法读取",
                "网络",
                "不自动重试",
                "没有启动连接",
                "原模板不变",
            ),
        ] {
            for message in [M::ProtocolV3MigrationWarning, M::ProtocolV4MigrationWarning] {
                let warning = message.text(locale);
                for required in [permanent, backup, old, network, "ID"] {
                    assert!(warning.contains(required));
                }
            }
            assert!(M::ProtocolV4MigrationConfirm.text(locale).contains("V3"));
            assert!(M::ProtocolFailedOrUnknown.text(locale).contains(no_retry));
            assert!(M::ProtocolSaved.text(locale).contains(no_connection));
            assert!(M::ProtocolDuplicateNewId.text(locale).contains(original));
            assert_ne!(
                M::ProtocolFailedOrUnknown.text(locale),
                M::ProtocolSaved.text(locale)
            );
            assert_ne!(
                M::ProtocolWriteNotStarted.text(locale),
                M::ProtocolSaved.text(locale)
            );
        }
    }

    #[::core::prelude::v1::test]
    fn strict_rdp_authoring_requires_separate_v3_and_v4_and_exact_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("protocol-templates.json");
        let mut store = ProtocolStore::at(path.clone()).unwrap();
        let mut raw = strict_test_raw("strict-rdp");
        raw.primary = "192.0.2.7:3389".into();
        raw.number = "1".repeat(64);
        raw.options[1] = 1;
        assert!(raw.input(ProtocolKind::StrictRdp).is_some());
        assert!(!rdp_form_available(&store, &raw, &Mode::Create));
        assert!(Mutation::StrictRdpMigration.apply(&mut store).is_err());
        assert!(!path.exists());
        Mutation::StrictVncMigration.apply(&mut store).unwrap();
        assert!(!rdp_form_available(&store, &raw, &Mode::Create));
        assert!(
            Mutation::Create(raw.input(ProtocolKind::StrictRdp).unwrap())
                .apply(&mut store)
                .is_err()
        );
        let mut stale = ProtocolStore::at(path.clone()).unwrap();
        Mutation::StrictRdpMigration.apply(&mut store).unwrap();
        assert!(Mutation::StrictRdpMigration.apply(&mut stale).is_err());
        assert!(store.templates().is_empty());
        assert!(rdp_form_available(&store, &raw, &Mode::Create));
        let mut invalid = raw.clone();
        invalid.number = "0".repeat(64);
        assert!(invalid.input(ProtocolKind::StrictRdp).is_none());
        let mut invalid = raw.clone();
        invalid.options[1] = 3;
        assert!(invalid.input(ProtocolKind::StrictRdp).is_none());
        let review = Rc::new(());
        let reviewed = Some((review.clone(), raw.clone()));
        assert!(exact_form_review(
            &review,
            &raw,
            reviewed.as_ref(),
            &raw,
            false
        ));
        let mut changed = raw.clone();
        changed.number = "2".repeat(64);
        assert!(!exact_form_review(
            &review,
            &raw,
            reviewed.as_ref(),
            &changed,
            false
        ));
        assert!(!exact_form_review(
            &review,
            &raw,
            reviewed.as_ref(),
            &raw,
            true
        ));
        Mutation::Create(raw.input(ProtocolKind::StrictRdp).unwrap())
            .apply(&mut store)
            .unwrap();
        let row = &store.templates()[0];
        assert!(row.kind() == ProtocolKind::StrictRdp);
        assert!(row_raw(row).as_ref() == Some(&raw));
        assert!(!rdp_form_available(&store, &raw, &Mode::Create));
        assert!(rdp_form_available(&store, &raw, &Mode::Edit(row.clone())));
        assert!(
            summary(ProtocolKind::StrictRdp, &raw, Locale::SimplifiedChinese).contains(&raw.number)
        );
    }

    #[::core::prelude::v1::test]
    fn strict_creation_is_v3_explicit_unique_and_cas_bound() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("protocol-templates.json");
        let mut store = ProtocolStore::at(path.clone()).unwrap();
        let raw = strict_test_raw("strict");
        assert!(!strict_form_available(&store, &raw, &Mode::Create));
        assert!(!path.exists());
        let external = store
            .create(
                ProtocolInput::external("external", Protocol::Vnc, "192.0.2.7", 5900, None)
                    .unwrap(),
            )
            .unwrap();
        let original = std::fs::read(&path).unwrap();
        let mut stale_upgrade = ProtocolStore::at(path.clone()).unwrap();
        assert!(!strict_form_available(&store, &raw, &Mode::Create));
        assert!(
            Mutation::Create(raw.input(ProtocolKind::StrictVnc).unwrap())
                .apply(&mut store)
                .is_err()
        );
        assert_eq!(std::fs::read(&path).unwrap(), original);
        Mutation::StrictVncMigration.apply(&mut store).unwrap();
        assert!(store.strict_vnc_v3());
        assert!(store.templates() == std::slice::from_ref(&external));
        assert!(
            Mutation::StrictVncMigration
                .apply(&mut stale_upgrade)
                .is_err()
        );
        assert!(strict_form_available(&store, &raw, &Mode::Create));
        let mut stale_save = ProtocolStore::at(path.clone()).unwrap();
        Mutation::Create(raw.input(ProtocolKind::StrictVnc).unwrap())
            .apply(&mut store)
            .unwrap();
        let committed = std::fs::read(&path).unwrap();
        assert!(!strict_form_available(&store, &raw, &Mode::Create));
        assert!(
            Mutation::Create(raw.input(ProtocolKind::StrictVnc).unwrap())
                .apply(&mut store)
                .is_err()
        );
        assert!(
            Mutation::Create(
                strict_test_raw("different")
                    .input(ProtocolKind::StrictVnc)
                    .unwrap()
            )
            .apply(&mut stale_save)
            .is_err()
        );
        assert_eq!(std::fs::read(&path).unwrap(), committed);
        assert!(matches!(external.preview(), Ok(ProtocolDraft::External(_))));
        let row = store
            .templates()
            .iter()
            .find(|row| row.kind() == ProtocolKind::StrictVnc)
            .unwrap();
        let ProtocolDraft::StrictVnc(draft) = row.preview().unwrap() else {
            panic!("strict record changed kind")
        };
        assert_eq!(draft.endpoint().to_string(), raw.primary);
        assert_eq!(draft.san(), raw.strict.as_ref().unwrap().san);
        assert_eq!(draft.ca_sha256(), raw.strict.as_ref().unwrap().ca_sha256);
        assert!(draft.access() == StrictVncAccess::ViewOnly);
    }

    #[::core::prelude::v1::test]
    fn strict_rdp_edit_duplicate_original_row_group_and_aba_cas() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("protocol-templates.json");
        let mut store = ProtocolStore::at(path.clone()).unwrap();
        store.migrate_strict_vnc_v3().unwrap();
        store.migrate_strict_rdp_v4().unwrap();
        let external = store
            .create(
                ProtocolInput::external("external", Protocol::Vnc, "192.0.2.7", 5900, None)
                    .unwrap(),
            )
            .unwrap();
        let group = store.save_group(None, None, "fixture", "#123456").unwrap();
        let parent = store.group_path(&group).unwrap();
        let mut raw = strict_test_raw("original");
        raw.primary = "192.0.2.7:3389".into();
        raw.number = "1".repeat(64);
        raw.options[1] = 1;
        let row = store
            .create_in_group(raw.input(ProtocolKind::StrictRdp).unwrap(), Some(&parent))
            .unwrap();
        store.set_favorite(&row, false, true).unwrap();
        let edit = Mode::Edit(row.clone());
        assert!(row_raw(&row).is_some_and(|r| r == raw));
        assert!(rdp_form_available(&store, &raw, &edit)); // unchanged label belongs to self
        let external_edit = Mode::Edit(external.clone());
        assert!(!rdp_form_available(&store, &raw, &external_edit));
        let mut proposed = raw.clone();
        proposed.label = "external".into();
        assert!(!rdp_form_available(&store, &proposed, &edit));
        let before = std::fs::read(&path).unwrap();
        assert!(
            Mutation::Replace(
                row.clone(),
                proposed.input(ProtocolKind::StrictRdp).unwrap()
            )
            .apply(&mut store)
            .is_err()
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);

        // A strict edit preserves its ID and organizer. No legacy conversion.
        proposed.label = raw.label.clone();
        proposed.options[0] = 1;
        proposed.options[1] = 2;
        proposed.number = "2".repeat(64);
        let mut stale = ProtocolStore::at(path.clone()).unwrap();
        assert!(rdp_form_available(&store, &proposed, &edit));
        Mutation::Replace(
            row.clone(),
            proposed.input(ProtocolKind::StrictRdp).unwrap(),
        )
        .apply(&mut store)
        .unwrap();
        let changed = store
            .templates()
            .iter()
            .find(|r| r.id() == row.id())
            .unwrap()
            .clone();
        assert!(row_raw(&changed).is_some_and(|r| r == proposed));
        assert_eq!(
            store.organization(&changed).unwrap().group,
            Some(group.clone())
        );
        assert!(store.organization(&changed).unwrap().favorite);
        assert!(store.organization(&changed).unwrap().recent.is_none());
        assert!(!rdp_form_available(&store, &raw, &edit));

        // Returning to precisely the original row does not restore the old document CAS.
        Mutation::Replace(changed, raw.input(ProtocolKind::StrictRdp).unwrap())
            .apply(&mut store)
            .unwrap();
        assert!(store.templates().contains(&row));
        let before = std::fs::read(&path).unwrap();
        assert!(
            Mutation::Replace(
                row.clone(),
                proposed.input(ProtocolKind::StrictRdp).unwrap()
            )
            .apply(&mut stale)
            .is_err()
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);

        let duplicate = Mode::Duplicate(row.clone(), Some(parent.clone()));
        assert!(!rdp_form_available(&store, &raw, &duplicate));
        proposed.label = "copy".into();
        assert!(!rdp_form_available(
            &store,
            &proposed,
            &Mode::Duplicate(row.clone(), None)
        ));
        assert!(rdp_form_available(&store, &proposed, &duplicate));
        let mut stale = ProtocolStore::at(path.clone()).unwrap();
        Mutation::Duplicate(
            row.clone(),
            Some(parent.clone()),
            proposed.input(ProtocolKind::StrictRdp).unwrap(),
        )
        .apply(&mut store)
        .unwrap();
        let copy = store
            .templates()
            .iter()
            .find(|r| r.label() == "copy")
            .unwrap();
        assert_ne!(copy.id(), row.id());
        assert!(row_raw(copy).is_some_and(|r| r == proposed));
        assert_eq!(store.organization(copy).unwrap().group, Some(group.clone()));
        assert!(!store.organization(copy).unwrap().favorite);
        assert!(store.organization(copy).unwrap().recent.is_none());
        assert!(store.templates().contains(&row));
        assert!(store.templates().contains(&external));
        proposed.label = "stale duplicate".into();
        let before = std::fs::read(&path).unwrap();
        assert!(
            Mutation::Duplicate(
                row.clone(),
                Some(parent),
                proposed.input(ProtocolKind::StrictRdp).unwrap()
            )
            .apply(&mut stale)
            .is_err()
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        store.assign_group(&row, Some(&group), None).unwrap();
        assert!(!rdp_form_available(&store, &proposed, &duplicate));
    }

    #[::core::prelude::v1::test]
    fn strict_edit_duplicate_original_row_group_and_aba_cas() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("protocol-templates.json");
        let mut store = ProtocolStore::at(path.clone()).unwrap();
        store.migrate_strict_vnc_v3().unwrap();
        let external = store
            .create(
                ProtocolInput::external("external", Protocol::Vnc, "192.0.2.7", 5900, None)
                    .unwrap(),
            )
            .unwrap();
        let group = store.save_group(None, None, "fixture", "#123456").unwrap();
        let parent = store.group_path(&group).unwrap();
        let raw = strict_test_raw("original");
        let row = store
            .create_in_group(raw.input(ProtocolKind::StrictVnc).unwrap(), Some(&parent))
            .unwrap();
        store.set_favorite(&row, false, true).unwrap();
        let edit = Mode::Edit(row.clone());
        assert!(row_raw(&row).is_some_and(|r| r == raw));
        assert!(strict_form_available(&store, &raw, &edit)); // unchanged label belongs to self
        let external_edit = Mode::Edit(external.clone());
        assert!(!strict_form_available(&store, &raw, &external_edit));
        let mut proposed = raw.clone();
        proposed.label = "external".into();
        assert!(!strict_form_available(&store, &proposed, &edit));
        let before = std::fs::read(&path).unwrap();
        assert!(
            Mutation::Replace(
                row.clone(),
                proposed.input(ProtocolKind::StrictVnc).unwrap()
            )
            .apply(&mut store)
            .is_err()
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);

        // A strict edit preserves its ID and organizer. No legacy conversion.
        proposed.label = raw.label.clone();
        proposed.options[0] = 1;
        let mut stale = ProtocolStore::at(path.clone()).unwrap();
        assert!(strict_form_available(&store, &proposed, &edit));
        Mutation::Replace(
            row.clone(),
            proposed.input(ProtocolKind::StrictVnc).unwrap(),
        )
        .apply(&mut store)
        .unwrap();
        let changed = store
            .templates()
            .iter()
            .find(|r| r.id() == row.id())
            .unwrap()
            .clone();
        assert!(row_raw(&changed).is_some_and(|r| r == proposed));
        assert_eq!(
            store.organization(&changed).unwrap().group,
            Some(group.clone())
        );
        assert!(store.organization(&changed).unwrap().favorite);
        assert!(!strict_form_available(&store, &raw, &edit));

        // Returning to precisely the original row does not restore the old document CAS.
        Mutation::Replace(changed, raw.input(ProtocolKind::StrictVnc).unwrap())
            .apply(&mut store)
            .unwrap();
        assert!(store.templates().contains(&row));
        let before = std::fs::read(&path).unwrap();
        assert!(
            Mutation::Replace(
                row.clone(),
                proposed.input(ProtocolKind::StrictVnc).unwrap()
            )
            .apply(&mut stale)
            .is_err()
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);

        let duplicate = Mode::Duplicate(row.clone(), Some(parent.clone()));
        assert!(!strict_form_available(&store, &raw, &duplicate));
        proposed.label = "copy".into();
        assert!(!strict_form_available(
            &store,
            &proposed,
            &Mode::Duplicate(row.clone(), None)
        ));
        assert!(strict_form_available(&store, &proposed, &duplicate));
        let mut stale = ProtocolStore::at(path.clone()).unwrap();
        Mutation::Duplicate(
            row.clone(),
            Some(parent.clone()),
            proposed.input(ProtocolKind::StrictVnc).unwrap(),
        )
        .apply(&mut store)
        .unwrap();
        let copy = store
            .templates()
            .iter()
            .find(|r| r.label() == "copy")
            .unwrap();
        assert_ne!(copy.id(), row.id());
        assert!(row_raw(copy).is_some_and(|r| r == proposed));
        assert_eq!(store.organization(copy).unwrap().group, Some(group.clone()));
        assert!(!store.organization(copy).unwrap().favorite);
        assert!(store.organization(copy).unwrap().recent.is_none());
        assert!(store.templates().contains(&row));
        assert!(store.templates().contains(&external));
        proposed.label = "stale duplicate".into();
        let before = std::fs::read(&path).unwrap();
        assert!(
            Mutation::Duplicate(
                row.clone(),
                Some(parent),
                proposed.input(ProtocolKind::StrictVnc).unwrap()
            )
            .apply(&mut stale)
            .is_err()
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        store.assign_group(&row, Some(&group), None).unwrap();
        assert!(!strict_form_available(&store, &proposed, &duplicate));
    }

    #[::core::prelude::v1::test]
    fn strict_creation_validates_metadata_and_review_identity() {
        let raw = strict_test_raw("strict");
        assert!(raw.input(ProtocolKind::StrictVnc).is_some());
        assert!(raw.input(ProtocolKind::Vnc).is_none());
        let shown = summary(ProtocolKind::StrictVnc, &raw, Locale::SimplifiedChinese);
        assert!(
            shown.contains("仅查看")
                && shown.contains("vnc.example.invalid")
                && shown.contains(raw.strict.as_ref().unwrap().ca_sha256.as_str())
        );
        for bad_endpoint in [
            "example.invalid:5900",
            "192.0.2.7:0",
            "[::ffff:192.0.2.7]:5900",
        ] {
            let mut bad = raw.clone();
            bad.primary = bad_endpoint.into();
            assert!(bad.input(ProtocolKind::StrictVnc).is_none());
        }
        for bad_san in [
            "VNC.example.invalid",
            "vnс.example.invalid",
            "vnc.example.invalid.",
            "192.0.2.8",
        ] {
            let mut bad = raw.clone();
            bad.strict.as_mut().unwrap().san = bad_san.into();
            assert!(bad.input(ProtocolKind::StrictVnc).is_none());
        }
        for bad_hash in [
            "CA.pem",
            "password",
            "ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789",
        ] {
            let mut bad = raw.clone();
            bad.strict.as_mut().unwrap().ca_sha256 = bad_hash.into();
            assert!(bad.input(ProtocolKind::StrictVnc).is_none());
        }
        let a = Rc::new(());
        let reviewed = (a.clone(), raw.clone());
        assert!(exact_form_review(&a, &raw, Some(&reviewed), &raw, false));
        assert!(!exact_form_review(&a, &raw, Some(&reviewed), &raw, true));
        let mut changed = raw.clone();
        changed.options[0] = 1;
        assert!(changed.input(ProtocolKind::StrictVnc).is_some());
        assert!(!exact_form_review(
            &a,
            &raw,
            Some(&reviewed),
            &changed,
            false
        ));
        let later = (Rc::new(()), raw.clone());
        assert!(!exact_form_review(&a, &raw, Some(&later), &raw, false));
        assert!(!exact_form_review(&a, &raw, None, &raw, false));
        changed.options[0] = 2;
        assert!(changed.input(ProtocolKind::StrictVnc).is_none());
    }
}
