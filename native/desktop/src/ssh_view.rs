use std::{
    cell::{Cell, RefCell},
    ffi::OsString,
    path::PathBuf,
    rc::Rc,
    time::{Duration, Instant},
};

use gpui_kit::{
    component::{
        Disableable, Sizable,
        button::{Button, ButtonCustomVariant, ButtonVariants},
        menu::{ContextMenuExt, PopupMenuItem},
    },
    *,
};
use session_core::{
    Fingerprint, Input, PaneSession, PaneStatus, Paste, PasteError, Target, TargetAuth,
};
use terminal_runtime::{CellPoint, Viewport, display::CellGeometry};

#[path = "ssh_restore.rs"]
mod ssh_restore;
pub(crate) use ssh_restore::{RestoreLane, RestoreLink};

#[path = "ssh_jump.rs"]
mod ssh_jump;
use ssh_jump::JumpLink;
#[path = "ssh_advanced_ui.rs"]
mod ssh_advanced_ui;
use ssh_advanced_ui::AdvancedLink;
#[path = "ssh_mixed_ui.rs"]
mod ssh_mixed_ui;
use ssh_mixed_ui::MixedLink;
#[path = "ssh_vault.rs"]
mod ssh_vault;
use ssh_vault::VaultLink;
#[path = "ssh_telnet.rs"]
mod ssh_telnet;
use ssh_telnet::TelnetLink;
#[path = "ssh_reviewed_serial.rs"]
mod ssh_reviewed_serial;
use ssh_reviewed_serial::SerialReviewLink;
pub(crate) use ssh_reviewed_serial::reviewed_serial_summary;
#[path = "ssh_x11.rs"]
mod ssh_x11;
#[cfg(target_os = "linux")]
use ssh_x11::X11Link;
#[cfg(target_os = "linux")]
pub(crate) use ssh_x11::{X11_TRUST_WARNING, x11_metadata_view};

#[path = "ssh_passphrase.rs"]
mod ssh_passphrase;

#[path = "ssh_keyword.rs"]
mod ssh_keyword;
#[path = "ssh_live_display.rs"]
mod ssh_live_display;
#[path = "ssh_live_search.rs"]
mod ssh_live_search;
#[path = "ssh_reviewed_local.rs"]
mod ssh_reviewed_local;
#[path = "ssh_select_all.rs"]
mod ssh_select_all;
use ssh_reviewed_local::LocalReviewLink;
pub(crate) use ssh_reviewed_local::{LocalReviewPlan, local_review_preview};
#[path = "ssh_ai_context.rs"]
mod ssh_ai_context;
pub(crate) use ssh_ai_context::{AiContextKind, AiContextOffer, RetainedOffer, ai_retained_block};
#[path = "ssh_output_log.rs"]
mod ssh_output_log;
#[path = "ssh_pointer.rs"]
mod ssh_pointer;
#[path = "ssh_special_key.rs"]
mod ssh_special_key;

use crate::ime_state::{ImeState, ImeTicket};
use crate::ssh_selection::Selection;
use crate::{TERMINAL_LINE, render_keyword_rows, terminal_foreground, terminal_frame_surface};
#[cfg(windows)]
use crate::{
    ime_state::Preedit,
    ssh_ime::{TerminalInput, caret_bounds},
};

pub enum Launch {
    Workspace,
    Replay,
    SelfTest,
    Ssh(Target),
    Split([Target; 2]),
    Error(&'static str),
}

pub fn parse(mut args: impl Iterator<Item = OsString>) -> Launch {
    let Some(flag) = args.next() else {
        return Launch::Workspace;
    };
    if flag == "--self-test" && args.next().is_none() {
        return Launch::SelfTest;
    }
    let launch = if flag == "--replay" {
        Ok(Launch::Replay)
    } else if flag == "--ssh" {
        parse_target(&mut args).map(Launch::Ssh)
    } else if flag == "--ssh-split" {
        parse_target(&mut args)
            .and_then(|left| parse_target(&mut args).map(|right| Launch::Split([left, right])))
    } else {
        Err(USAGE)
    };
    match launch {
        Ok(launch) if args.next().is_none() => launch,
        Ok(_) => Launch::Error(USAGE),
        Err(error) => Launch::Error(error),
    }
}

const USAGE: &str = "用法：无参数打开工作区；--replay 打开回放；--ssh HOST:PORT USER IDENTITY SHA256:FINGERPRINT；--ssh-split 后依次填写两组相同格式的参数。";

fn parse_target(args: &mut impl Iterator<Item = OsString>) -> Result<Target, &'static str> {
    let (Some(address), Some(user), Some(key), Some(pin)) = (
        args.next().and_then(|arg| arg.into_string().ok()),
        args.next().and_then(|arg| arg.into_string().ok()),
        args.next(),
        args.next().and_then(|arg| arg.into_string().ok()),
    ) else {
        return Err(USAGE);
    };
    let Some((host, port)) = address.rsplit_once(':') else {
        return Err("SSH 地址必须包含端口。");
    };
    let host_valid = if host.starts_with('[') && host.ends_with(']') {
        host[1..host.len() - 1]
            .parse::<std::net::Ipv6Addr>()
            .is_ok()
    } else {
        !host.is_empty()
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b))
    };
    if !host_valid
        || port.parse::<u16>().ok().is_none_or(|port| port == 0)
        || user.is_empty()
        || user.chars().any(|c| c.is_whitespace() || c.is_control())
        || key.is_empty()
    {
        return Err("SSH 地址、端口、用户名或私钥路径无效。");
    }
    let Ok(host_key) = pin.parse::<Fingerprint>() else {
        return Err("请填写从可信渠道取得的 SSH 主机 SHA256 指纹。");
    };
    if !pin.starts_with("SHA256:") {
        return Err("只接受 SSH 主机 SHA256 指纹。");
    }
    Ok(Target {
        address,
        user,
        auth: TargetAuth::PrivateKey(PathBuf::from(key)),
        host_key,
        proxy: None,
    })
}

pub type SharedIme = Rc<RefCell<ImeState>>;

pub struct SshView {
    label: &'static str,
    ime: SharedIme,
    pane_id: u64,
    focus_epoch: u64,
    #[cfg(windows)]
    last_ime_caret: Rc<Cell<Option<Bounds<Pixels>>>>,
    session: PaneSession,
    saved_origin: Option<session_core::profiles::SavedProfile>,
    temporary_origin: Option<session_core::profiles::TemporaryOrigin>,
    restore: Option<RestoreLink>,
    jump: Option<Box<JumpLink>>,
    advanced: Option<Box<AdvancedLink>>,
    mixed: Option<Box<MixedLink>>,
    vault: Option<Box<VaultLink>>,
    telnet: Option<Box<TelnetLink>>,
    reviewed_serial: Option<Box<SerialReviewLink>>,
    reviewed_local: Option<Box<LocalReviewLink>>,
    #[cfg(target_os = "linux")]
    x11: Option<Box<X11Link>>,
    grid_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    geometry_canvas: Rc<Cell<Option<ssh_live_display::GeometryCanvas>>>,
    geometry_layout_epoch: Rc<Cell<Option<u64>>>,
    mcp_monitor_revocation:
        Rc<RefCell<Option<session_core::mcp_managed::worker::MonitorRevocation>>>,
    selection: Option<Selection>,
    remote_drag: bool,
    last_motion: Option<CellPoint>,
    wheel_remainder: f32,
    wheel_local: Option<bool>,
    notice: Option<&'static str>,
    polling: Option<Task<()>>,
    cursor_blink: crate::cursor_blink::BlinkState,
    history_loading: bool,
    pane_modal_workspace: Option<(WeakEntity<crate::workspace::Workspace>, WindowId)>,
    output_log_path: Option<(session_core::session_log::Ticket, PathBuf)>,
    last_output_log: Option<session_core::session_log::Status>,
    keywords: Option<(u64, terminal_runtime::keyword::Matcher)>,
    auth_prompt: Option<ssh_passphrase::AuthPrompt>,
    special_review: Option<Rc<Cell<bool>>>,
    special_attempt: Option<ssh_special_key::KeyAttempt>,
    display_review: Option<Rc<Cell<bool>>>,
    pending_display: Option<ssh_live_display::Pending>,
    pending_geometry: Option<ssh_live_display::PendingGeometry>,
    display_notice: Option<&'static str>,
    live_search: Option<ssh_live_search::LiveSearch>,
    full_selection: Option<ssh_select_all::FullSelection>,
    search_scope: FocusHandle,
    focus: FocusHandle,
}

impl SshView {
    pub fn new(
        target: Target,
        label: &'static str,
        initially_focused: bool,
        ime: SharedIme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::build(
            PaneSession::new(target),
            label,
            initially_focused,
            ime,
            window,
            cx,
        )
    }

    pub(crate) fn new_parked_ssh(
        target: Target,
        saved: session_core::profiles::SavedProfile,
        label: &'static str,
        ime: SharedIme,
        link: RestoreLink,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut view = Self::build(
            PaneSession::new_parked_ssh(target),
            label,
            false,
            ime,
            window,
            cx,
        );
        view.bind_saved_origin(saved);
        view.restore = Some(link);
        view
    }

    pub(crate) fn new_parked_saved_jump(
        review: session_core::profiles::ReviewedKeyJump,
        workspace: WeakEntity<crate::workspace::Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let parent = review.parent().clone();
        let saved = review.target().clone();
        let mut view = Self::build(
            PaneSession::new_parked_saved_jump(review),
            "",
            true,
            Default::default(),
            window,
            cx,
        );
        view.bind_saved_origin(saved.clone());
        view.jump = Some(Box::new(JumpLink::new(workspace, parent, saved, window)));
        view
    }

    pub(crate) fn new_parked_saved_advanced(
        review: session_core::profiles::ReviewedSavedAdvanced,
        workspace: WeakEntity<crate::workspace::Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let saved = review.target().clone();
        let mut view = Self::build(
            PaneSession::new_parked_saved_advanced(review),
            "",
            true,
            Default::default(),
            window,
            cx,
        );
        view.bind_saved_origin(saved);
        view.advanced = Some(Box::new(AdvancedLink::new(
            workspace,
            view.session.is_ephemeral_advanced_proxy(),
            window,
            cx,
        )));
        view
    }

    pub(crate) fn new_parked_saved_vault(
        attempt: session_core::vault_worker::ReviewedPasswordAttempt,
        metadata: session_core::vault::SecretMetadata,
        context: (Rc<()>, u64, Rc<Cell<bool>>),
        workspace: WeakEntity<crate::workspace::Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let saved = attempt.profile().clone();
        let mut view = Self::build(
            PaneSession::new_parked_saved_vault(attempt),
            "",
            true,
            Default::default(),
            window,
            cx,
        );
        // Deliberately don't bind saved_origin: snapshots must not transform
        // this one-shot vault route into a normal prompt/direct profile.
        view.vault = Some(Box::new(VaultLink::new(
            workspace, context, saved, metadata, window,
        )));
        view
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn new_parked_saved_x11(
        attempt: session_core::profiles::x11_review::SavedX11Attempt,
        workspace: WeakEntity<crate::workspace::Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let profile = attempt.profile().clone();
        let metadata = attempt.metadata().clone();
        let mut view = Self::build(
            PaneSession::new_parked_saved_x11(attempt),
            "",
            true,
            Default::default(),
            window,
            cx,
        );
        // No saved_origin: snapshot/restore cannot downgrade this one-shot route.
        view.x11 = Some(Box::new(X11Link::new(workspace, window, profile, metadata)));
        view
    }

    pub(crate) fn new_parked_telnet(
        config: session_core::telnet::Config,
        workspace: WeakEntity<crate::workspace::Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut view = Self::build(
            PaneSession::new_parked_telnet(config),
            "",
            true,
            Default::default(),
            window,
            cx,
        );
        view.telnet = Some(Box::new(TelnetLink::new(workspace, window)));
        view
    }

    pub(crate) fn new_parked_saved_serial(
        session: PaneSession,
        workspace: WeakEntity<crate::workspace::Workspace>,
        label: String,
        prepared: session_core::profiles::protocol_templates::PreparedProtocolTemplate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut view = Self::build(session, "", true, Default::default(), window, cx);
        view.reviewed_serial = Some(Box::new(SerialReviewLink::new(
            workspace, window, label, prepared, cx,
        )));
        view
    }

    pub(crate) fn new_local(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::build(
            PaneSession::new_local(),
            "",
            true,
            Default::default(),
            window,
            cx,
        )
    }

    pub(crate) fn new_serial(
        config: session_core::serial::SerialConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::build(
            PaneSession::new_serial(config),
            "",
            true,
            Default::default(),
            window,
            cx,
        )
    }

    #[cfg(windows)]
    pub(crate) fn new_wsl(
        launch: session_core::wsl::WslLaunch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::build(
            PaneSession::new_wsl(launch),
            "",
            true,
            Default::default(),
            window,
            cx,
        )
    }

    fn build(
        mut session: PaneSession,
        label: &'static str,
        initially_focused: bool,
        ime: SharedIme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        let search_scope = cx.focus_handle();
        cx.on_focus_out(&search_scope, window, |pane, _, window, cx| {
            let changed = pane.invalidate_live_search();
            if pane.invalidate_select_all_on_focus_exit(window, cx) || changed {
                cx.notify();
            }
        })
        .detach();
        cx.observe_window_activation(window, |pane, window, cx| {
            if !window.is_window_active() {
                let changed = pane.invalidate_live_search();
                if pane.invalidate_select_all() || changed {
                    cx.notify();
                }
            }
        })
        .detach();
        if initially_focused {
            focus.focus(window, cx);
        }
        cx.on_focus(&focus, window, |_, _, cx| cx.notify()).detach();
        cx.on_blur(&focus, window, |pane, _, cx| {
            pane.abandon_ime();
            cx.notify();
        })
        .detach();
        let _ = session.bind_output_log_pane(cx.entity_id().as_u64());
        let mut view = Self {
            label,
            ime,
            pane_id: cx.entity_id().as_u64(),
            focus_epoch: 0,
            #[cfg(windows)]
            last_ime_caret: Rc::new(Cell::new(None)),
            session,
            saved_origin: None,
            temporary_origin: None,
            restore: None,
            jump: None,
            advanced: None,
            mixed: None,
            vault: None,
            telnet: None,
            reviewed_serial: None,
            reviewed_local: None,
            #[cfg(target_os = "linux")]
            x11: None,
            grid_bounds: Rc::new(Cell::new(None)),
            geometry_canvas: Rc::new(Cell::new(None)),
            geometry_layout_epoch: Rc::new(Cell::new(Some(0))),
            mcp_monitor_revocation: Rc::new(RefCell::new(None)),
            selection: None,
            remote_drag: false,
            last_motion: None,
            wheel_remainder: 0.0,
            wheel_local: None,
            notice: None,
            polling: None,
            cursor_blink: crate::cursor_blink::BlinkState::default(),
            history_loading: false,
            pane_modal_workspace: None,
            output_log_path: None,
            last_output_log: None,
            keywords: None,
            auth_prompt: None,
            special_review: None,
            special_attempt: None,
            display_review: None,
            pending_display: None,
            pending_geometry: None,
            display_notice: None,
            live_search: None,
            full_selection: None,
            search_scope,
            focus,
        };
        view.start_polling(window, cx);
        view
    }

    pub(crate) fn focus_handle(&self) -> FocusHandle {
        self.focus.clone()
    }

    pub(crate) fn shared_ime(&self) -> SharedIme {
        self.ime.clone()
    }

    pub(crate) fn mark_split_left(&mut self, cx: &mut Context<Self>) {
        self.invalidate_special_review();
        self.invalidate_display_review();
        self.invalidate_live_search();
        self.invalidate_select_all();
        self.label = "窗格 A · ";
        cx.notify();
    }

    pub(crate) fn join_split_right(&mut self, shared: SharedIme, cx: &mut Context<Self>) {
        self.invalidate_special_review();
        self.invalidate_display_review();
        self.invalidate_live_search();
        self.invalidate_select_all();
        self.abandon_ime();
        self.ime.borrow_mut().retire_pane(self.pane_id);
        self.ime = shared;
        self.label = "窗格 B · ";
        cx.notify();
    }

    pub(crate) fn mark_single(&mut self, cx: &mut Context<Self>) {
        self.invalidate_special_review();
        self.invalidate_display_review();
        self.invalidate_live_search();
        self.invalidate_select_all();
        self.label = "";
        cx.notify();
    }

    pub(crate) fn retire_from_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.invalidate_interaction_scope();
        self.revoke_mcp_monitor();
        self.invalidate_special_review();
        self.invalidate_display_review();
        self.invalidate_live_search();
        self.invalidate_select_all();
        self.cancel_pending_jump(cx);
        self.cancel_pending_advanced(cx);
        self.cancel_pending_mixed_ui(cx);
        self.retire_vault_launch(cx);
        self.cancel_pending_telnet(cx);
        self.cancel_pending_reviewed_local(cx);
        self.cancel_pending_reviewed_serial(cx);
        self.cancel_pending_x11(cx);
        self.clear_auth_prompt(window, cx);
        self.abandon_ime();
        self.ime.borrow_mut().retire_pane(self.pane_id);
        self.session.disconnect();
        self.finish_restore_attempt();
    }

    pub(crate) fn is_ssh(&self) -> bool {
        self.session.is_ssh()
    }
    /// Exact read-only launch identity for the new-terminal shortcut.
    pub(crate) fn is_default_local(&self) -> bool {
        self.session.is_default_local()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn pending_saved_x11(&self) -> bool {
        self.session.pending_saved_x11()
    }

    pub(crate) fn is_saved_x11(&self) -> bool {
        self.session.is_saved_x11()
    }

    pub(crate) fn is_saved_jump(&self) -> bool {
        self.session.is_saved_jump()
    }
    pub(crate) fn is_saved_advanced(&self) -> bool {
        self.session.is_saved_advanced()
    }

    fn connected_generation(&self) -> Option<u64> {
        (self.session.status() == &PaneStatus::Connected).then(|| self.session.generation())
    }

    pub(crate) fn multi_exec_endpoint(&self) -> Option<(u64, &str, &str)> {
        // Advanced owner reviews currently bind only one endpoint, not the
        // entire frozen approved hop chain.
        if self.is_saved_jump()
            || self.session.is_saved_advanced()
            || self.session.is_saved_vault()
            || self.is_saved_x11()
        {
            return None;
        }
        let generation = self.connected_generation()?;
        let (user, address) = self.session.ssh_endpoint()?;
        Some((generation, user, address))
    }

    pub(crate) fn macro_input_ready(&self, generation: u64) -> bool {
        self.quick_search_allowed()
            && self.docker_inventory_route_supported()
            && self
                .saved_origin
                .as_ref()
                .is_none_or(|s| s.profile.vault_password_ref.is_none())
            && self.session.reviewed_input_ready(generation)
    }

    pub(crate) fn macro_input(
        &mut self,
        generation: u64,
        command: session_core::multi_exec::CommandText,
        cx: &mut Context<Self>,
    ) -> Result<session_core::reviewed_input::Task, session_core::reviewed_input::Admission> {
        if !self.macro_input_ready(generation) {
            return Err(session_core::reviewed_input::Admission::Unsupported);
        }
        let result = self.session.reviewed_ssh_input(generation, command);
        if result.is_ok() {
            self.selection = None;
            self.invalidate_select_all();
            self.notice = None;
            cx.notify();
        }
        result
    }

    pub(crate) fn queue_multi_exec(
        &mut self,
        generation: u64,
        command: &session_core::multi_exec::CommandText,
        cx: &mut Context<Self>,
    ) -> session_core::multi_exec::QueueReceipt {
        use session_core::multi_exec::QueueReceipt;
        // A selected sibling is not focused or given a new IME owner. Do not
        // submit into a pane with a live composition/auth prompt.
        if self.auth_prompt.is_some() || self.ime.borrow().marked(self.ticket()).is_some() {
            return QueueReceipt::InputBusy;
        }
        let result = self.session.queue_ssh_command(generation, command);
        if result == QueueReceipt::Queued {
            self.selection = None;
            self.invalidate_select_all();
            self.notice = None;
            cx.notify();
        }
        result
    }

    pub(crate) fn request_host_monitor(
        &self,
        generation: u64,
        detailed: bool,
    ) -> Result<session_core::remote_exec::ExecTask, session_core::remote_exec::Admission> {
        let command = if detailed {
            session_core::remote_monitor::detailed_command()
        } else {
            session_core::remote_monitor::command()
        };
        self.session.exec_reviewed(generation, command)
    }

    pub(crate) fn request_network_diagnostic(
        &self,
        generation: u64,
        request: session_core::network_diagnostic::Request,
    ) -> Result<session_core::network_diagnostic::Task, session_core::remote_exec::Admission> {
        if !self.quick_search_allowed() {
            return Err(session_core::remote_exec::Admission::NotConnected);
        }
        request.start(&self.session, generation)
    }

    pub(crate) fn docker_inventory_route_supported(&self) -> bool {
        !self.is_saved_jump()
            && !self.session.is_saved_advanced()
            && !self.session.is_saved_vault()
            && !self.is_saved_x11()
            && self
                .saved_origin
                .as_ref()
                .is_none_or(|s| s.profile.jump_profile_id.is_none())
            && self
                .temporary_origin
                .as_ref()
                .is_none_or(|t| t.profile().jump_profile_id.is_none())
    }

    pub(crate) fn request_docker_inventory(
        &self,
        generation: u64,
        kind: session_core::docker_inventory::Kind,
    ) -> Result<session_core::docker_inventory::Task, session_core::remote_exec::Admission> {
        if !self.quick_search_allowed() || !self.docker_inventory_route_supported() {
            return Err(session_core::remote_exec::Admission::NotConnected);
        }
        kind.start(&self.session, generation)
    }

    pub(crate) fn request_docker_inventory_operation(
        &self,
        generation: u64,
        review: session_core::docker_inventory::container_ops::Review,
        row: &session_core::docker_inventory::container_ops::OperationRow,
    ) -> Result<
        session_core::docker_inventory::container_ops::Task,
        session_core::docker_inventory::container_ops::StartError,
    > {
        if !self.quick_search_allowed() || !self.docker_inventory_route_supported() {
            return Err(
                session_core::docker_inventory::container_ops::StartError::Admission(
                    session_core::remote_exec::Admission::NotConnected,
                ),
            );
        }
        review.start_row(row, &self.session, generation)
    }

    pub(crate) fn request_scheduled_inventory(
        &self,
        generation: u64,
    ) -> Result<session_core::scheduled_inventory::Task, session_core::remote_exec::Admission> {
        if !self.quick_search_allowed() || !self.docker_inventory_route_supported() {
            return Err(session_core::remote_exec::Admission::NotConnected);
        }
        session_core::scheduled_inventory::start(&self.session, generation)
    }

    pub(crate) fn file_generation(&self) -> Option<u64> {
        self.is_ssh().then(|| self.connected_generation()).flatten()
    }

    pub(crate) fn delete_remote(
        &self,
        directory: &str,
        confirmed: &session_core::sftp::Entry,
    ) -> Result<session_core::sftp::ChangeTask, String> {
        self.session.delete_remote(directory, confirmed)
    }

    pub(crate) fn plan_delete_tree(
        &self,
        directory: &str,
        root: &session_core::sftp::Entry,
    ) -> Result<session_core::sftp::TreeDeletePlanTask, String> {
        self.session.plan_delete_tree(directory, root)
    }

    pub(crate) fn delete_tree(
        &self,
        plan: session_core::sftp::TreeDeletePlan,
    ) -> Result<session_core::sftp::TreeDeleteTask, String> {
        self.session.delete_tree(plan)
    }

    pub(crate) fn create_empty_remote(
        &self,
        directory: &str,
        name: &str,
    ) -> Result<session_core::sftp::ChangeTask, String> {
        self.session.create_empty_remote(directory, name)
    }

    pub(crate) fn change_remote(
        &self,
        directory: &str,
        source: Option<&str>,
        name: &str,
    ) -> Result<session_core::sftp::ChangeTask, String> {
        self.session.change_remote(directory, source, name)
    }

    pub(crate) fn reported_directories(&self) -> session_core::RemoteDirectories {
        self.session.reported_directories()
    }

    pub(crate) fn list_files(&self, path: &str) -> Result<session_core::sftp::ListTask, String> {
        self.session.list(path)
    }

    pub(crate) fn file_properties(
        &self,
        path: &str,
    ) -> Result<session_core::sftp::PropertiesTask, String> {
        self.session.file_properties(path)
    }

    pub(crate) fn read_text(&self, path: &str) -> Result<session_core::sftp::TextTask, String> {
        self.session.read_text(path)
    }

    pub(crate) fn save_text(
        &self,
        path: &str,
        baseline: &session_core::sftp::TextBaseline,
        text: String,
    ) -> Result<session_core::sftp::UploadTask, String> {
        self.session.save_text(path, baseline, text)
    }

    pub(crate) fn save_text_as(
        &self,
        path: &str,
        text: String,
    ) -> Result<session_core::sftp::UploadTask, String> {
        self.session.save_text_as(path, text)
    }

    pub(crate) fn upload_file(
        &self,
        source: session_core::sftp::LocalSourceStamp,
        path: &str,
    ) -> Result<session_core::sftp::UploadTask, String> {
        self.session.upload_stamped(source, path)
    }

    pub(crate) fn upload_tree(
        &self,
        source: session_core::sftp::LocalSourceStamp,
        directory: &str,
    ) -> Result<session_core::sftp::UploadTask, String> {
        self.session.upload_tree_stamped(source, directory)
    }

    pub(crate) fn download_file(
        &self,
        remote: &str,
        local: session_core::sftp::LocalDestinationStamp,
    ) -> Result<session_core::sftp::UploadTask, String> {
        self.session.download_stamped(remote, local)
    }

    pub(crate) fn download_file_checked(
        &self,
        remote: &str,
        local: session_core::sftp::LocalDestinationStamp,
        expected: session_core::sftp::RemoteDownloadStamp,
    ) -> Result<session_core::sftp::UploadTask, String> {
        self.session
            .download_stamped_checked(remote, local, expected)
    }

    pub(crate) fn download_tree(
        &self,
        remote: &str,
        local: session_core::sftp::LocalDestinationStamp,
    ) -> Result<session_core::sftp::UploadTask, String> {
        self.session.download_tree_stamped(remote, local)
    }

    fn open_history(&mut self, generation: u64, window: &mut Window, cx: &mut Context<Self>) {
        if self.geometry_pending()
            || self.connected_generation() != Some(generation)
            || self.history_loading
        {
            return;
        }
        let Ok(mut history) = self.session.request_history() else {
            self.notice = Some("终端历史请求繁忙，请重试。");
            cx.notify();
            return;
        };
        self.focus.focus(window, cx);
        self.history_loading = true;
        let executor = cx.background_executor().clone();
        cx.notify();
        cx.spawn_in(window, async move |view, cx| {
            let deadline = Instant::now() + Duration::from_secs(3);
            let snapshot = loop {
                match history.try_recv() {
                    Ok(value) => break Ok(value),
                    Err(_) if history.is_terminated() || Instant::now() >= deadline => {
                        break Err(());
                    }
                    Err(_) => executor.timer(Duration::from_millis(16)).await,
                }
            };
            let owner = view.clone();
            let _ = cx.update(|window, app| {
                let _ = view.update(app, |pane, cx| {
                    pane.history_loading = false;
                    if pane.connected_generation() == Some(generation)
                        && pane.focus.is_rendered(window)
                        && pane.focus.is_focused(window)
                    {
                        match snapshot {
                            Ok(Some(snapshot)) => {
                                let shown = crate::ssh_history::show(
                                    pane.label, owner, generation, snapshot, window, cx,
                                );
                                pane.notice = (!shown).then_some("请先关闭当前对话框。");
                            }
                            Ok(None) => pane.notice = Some("备用屏没有可导出的主屏历史。"),
                            Err(()) => pane.notice = Some("读取终端历史超时或已中止。"),
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    fn start_polling(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let executor = cx.background_executor().clone();
        // 每格只持有一个任务。替换句柄会取消上一次轮询。
        self.polling = Some(cx.spawn_in(window, async move |view, cx| {
            loop {
                executor.timer(Duration::from_millis(16)).await;
                if !cx
                    .update(|window, app| {
                        view.update(app, |pane, cx| pane.refresh(window, cx))
                            .unwrap_or(false)
                    })
                    .unwrap_or(false)
                {
                    break;
                }
            }
        }));
    }

    pub(crate) fn quick_search_allowed(&self) -> bool {
        !self.geometry_pending()
            && self.auth_prompt.is_none()
            && !self.session.status().awaits_secret()
            && self.ime.borrow().marked(self.ticket()).is_none()
    }
    pub(crate) fn quick_search_generation(&self) -> u64 {
        self.session.generation()
    }

    /// The monitor review only borrows this exact rendered ordinary saved SSH
    /// pane. It does not expose a connection constructor or arbitrary command.
    pub(crate) fn mcp_monitor_owner(
        &self,
        window: &Window,
    ) -> Option<(
        u64,
        u64,
        u64,
        &PaneSession,
        &session_core::profiles::SavedProfile,
    )> {
        let generation = self.connected_generation()?;
        let saved = self.saved_origin()?;
        if !self.macro_input_ready(generation)
            || self.temporary_origin.is_some()
            || !self.session.reviewed_input_ready(generation)
            || self.verified_geometry_canvas(generation, window).is_none()
        {
            return None;
        }
        Some((
            generation,
            self.focus_epoch,
            self.geometry_layout_epoch.get()?,
            &self.session,
            saved,
        ))
    }

    pub(crate) fn set_mcp_monitor_revocation(
        &self,
        revocation: session_core::mcp_managed::worker::MonitorRevocation,
    ) {
        drop(self.mcp_monitor_revocation.borrow_mut().replace(revocation));
    }

    pub(crate) fn revoke_mcp_monitor(&self) {
        drop(self.mcp_monitor_revocation.borrow_mut().take());
    }

    pub(crate) fn saved_origin(&self) -> Option<&session_core::profiles::SavedProfile> {
        if self.session.is_ephemeral_advanced_proxy() {
            return None;
        }
        self.saved_origin.as_ref()
    }

    pub(crate) fn batch_status(&self) -> &PaneStatus {
        self.session.status()
    }

    pub(crate) fn bind_batch(&mut self, batch: session_core::batch_launch::BatchLaunch) -> bool {
        self.session.bind_batch_launch(batch)
    }

    pub(crate) fn matches_batch(&self, batch: &session_core::batch_launch::BatchLaunch) -> bool {
        self.session.matches_batch_launch(batch)
    }

    pub(crate) fn cancel_batch(
        &mut self,
        batch: &session_core::batch_launch::BatchLaunch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.session.cancel_batch_launch(batch) {
            self.clear_auth_prompt(window, cx);
            self.abandon_ime();
            self.reset_pointer();
            self.selection = None;
            self.invalidate_select_all();
            self.notice = None;
            cx.notify();
        }
    }

    pub(crate) fn bind_saved_origin(&mut self, saved: session_core::profiles::SavedProfile) {
        if self.session.is_ssh()
            && !self.is_saved_x11()
            && !self.session.is_ephemeral_advanced_proxy()
            && self.saved_origin.is_none()
            && self.temporary_origin.is_none()
        {
            self.saved_origin = Some(saved);
        }
    }

    pub(crate) fn new_temporary(
        origin: session_core::profiles::TemporaryOrigin,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut pane = Self::new(origin.target(), "", true, Default::default(), window, cx);
        pane.temporary_origin = Some(origin);
        pane
    }
    pub(crate) fn temporary_snapshot(&self) -> Option<(u64, session_core::profiles::Profile)> {
        if !self.session.is_ssh()
            || self.saved_origin.is_some()
            || self.session.status() != &PaneStatus::Connected
        {
            return None;
        }
        Some((
            self.session.generation(),
            self.temporary_origin.as_ref()?.profile().clone(),
        ))
    }
    pub(crate) fn can_promote_temporary(
        &self,
        generation: u64,
        expected: &session_core::profiles::Profile,
    ) -> bool {
        self.temporary_snapshot()
            .is_some_and(|(g, p)| g == generation && &p == expected)
    }
    pub(crate) fn promote_temporary(
        &mut self,
        generation: u64,
        expected: &session_core::profiles::Profile,
        saved: session_core::profiles::SavedProfile,
    ) -> bool {
        if !self.can_promote_temporary(generation, expected)
            || !self
                .temporary_origin
                .as_ref()
                .is_some_and(|o| o.accepts(&saved))
        {
            return false;
        }
        let _ = self.session.take_ssh_ready(); // unsaved prior ACK not a saved launch
        self.temporary_origin = None;
        self.saved_origin = Some(saved);
        true
    }

    pub(crate) fn take_saved_ready(
        &mut self,
    ) -> Option<(Instant, session_core::profiles::SavedProfile)> {
        let saved = self.saved_origin.as_ref()?;
        Some((self.session.take_ssh_ready()?, saved.clone()))
    }

    fn update_cursor_blink(&mut self, window: &Window) -> bool {
        use crate::cursor_blink::{BlinkKey, CursorScope};
        let scope = CursorScope {
            connected: self.session.status() == &PaneStatus::Connected,
            active_window: window.is_window_active(),
            focused_grid: self.focus.is_rendered(window) && self.focus.is_focused(window),
            selection: self.selection.is_some() || self.full_selection.is_some(),
            remote_drag: self.remote_drag,
            input_ready: self.quick_search_allowed(),
        };
        let key = BlinkKey::for_frame(self.session.frame(), self.session.generation(), scope);
        self.cursor_blink.update(key, Instant::now())
    }

    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.check_pending_geometry_layout(window);
        self.poll_mixed_auth_prompt(window, cx);
        self.poll_ephemeral_proxy_lifetime(window, cx);
        // The reviewed worker owns size admission. While waiting for its
        // exact receipt and visible frame, poll for data but post no ordinary
        // size watch value derived from an older or mismatched painted grid.
        let size = (!self.geometry_pending())
            .then(|| self.grid_bounds.get())
            .flatten()
            .and_then(|bounds| grid_size_for(bounds.size, self.session.frame().display.geometry()));
        let connected = self.session.status() == &PaneStatus::Connected;
        if self.session.poll(size) {
            if connected && self.session.status() != &PaneStatus::Connected {
                self.keywords = None;
                self.invalidate_special_review();
                self.invalidate_display_review();
                self.invalidate_live_search();
                self.invalidate_select_all();
                self.abandon_ime();
                self.reset_pointer();
            }
            if let Some(notice) = self.session.take_notice() {
                self.notice = Some(notice.message());
            }
            cx.notify();
        }
        if self.session.status().can_reconnect() {
            self.finish_restore_attempt();
        }
        self.poll_special_key(cx);
        self.poll_live_display(cx);
        self.poll_live_geometry(cx);
        self.poll_live_search(window, cx);
        self.poll_select_all(window, cx);
        let log = self.log_status();
        if log != self.last_output_log {
            self.last_output_log = log;
            cx.notify();
        }
        if self.update_cursor_blink(window) {
            cx.notify();
        }
        (!self.session.status().can_reconnect() && !self.session.status().awaits_secret())
            || log.is_some_and(|s| s.state.active())
            || self
                .special_key_status()
                .is_some_and(|s| s.outcome.is_none())
            || self.pending_display.is_some()
            || self.geometry_pending()
            || (self.mixed.is_some() && self.auth_prompt.is_some())
            || self.ephemeral_proxy_poll_needed()
    }

    fn reconnect(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.invalidate_interaction_scope();
        drop(self.mcp_monitor_revocation.borrow_mut().take());
        self.invalidate_special_review();
        self.invalidate_display_review();
        self.invalidate_live_search();
        self.invalidate_select_all();
        self.clear_auth_prompt(window, cx);
        if self.session.reconnect() {
            self.display_notice = None;
            self.keywords = None;
            self.selection = None;
            self.invalidate_select_all();
            self.notice = None;
            self.reset_pointer();
            self.focus.focus(window, cx);
            self.start_polling(window, cx);
            cx.notify();
        }
    }

    fn disconnect(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.invalidate_interaction_scope();
        self.revoke_mcp_monitor();
        self.invalidate_special_review();
        self.invalidate_display_review();
        self.invalidate_live_search();
        self.invalidate_select_all();
        self.clear_auth_prompt(window, cx);
        if self.session.disconnect() {
            self.keywords = None;
            self.abandon_ime();
            self.reset_pointer();
            self.selection = None;
            self.invalidate_select_all();
            self.notice = None;
            cx.notify();
        }
    }

    fn ticket(&self) -> ImeTicket {
        ImeTicket {
            pane: self.pane_id,
            connection: self.session.generation(),
            focus: self.focus_epoch,
        }
    }

    fn abandon_ime(&mut self) {
        drop(self.mcp_monitor_revocation.borrow_mut().take());
        self.ime.borrow_mut().abandon(self.ticket());
        self.focus_epoch += 1;
        #[cfg(windows)]
        self.last_ime_caret.set(None);
    }

    #[cfg(windows)]
    pub fn accepts_native_input(&self, ticket: ImeTicket, window: &Window) -> bool {
        !self.geometry_pending()
            && self.ticket() == ticket
            && self.focus.is_focused(window)
            && self.session.status() == &PaneStatus::Connected
    }

    #[cfg(windows)]
    pub fn ime_marked(&self) -> Option<Preedit> {
        self.ime.borrow().marked(self.ticket()).cloned()
    }

    #[cfg(windows)]
    pub fn ime_mark(
        &mut self,
        ticket: ImeTicket,
        text: &str,
        selected: Option<std::ops::Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.accepts_native_input(ticket, window) {
            return;
        }
        if !text.is_empty() && self.session.frame().display_offset > 0 {
            self.session.input(Input::FollowOutput);
        }
        self.ime.borrow_mut().mark(ticket, text, selected);
        self.selection = None;
        self.invalidate_select_all();
        window.invalidate_character_coordinates();
        cx.notify();
    }

    #[cfg(windows)]
    pub fn ime_commit(
        &mut self,
        ticket: ImeTicket,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.accepts_native_input(ticket, window) {
            self.ime.borrow_mut().forget_stale_result(ticket);
            return;
        }
        let accepted = self.ime.borrow_mut().finish(ticket);
        if accepted && let Some(input) = committed_input(text, self.session.is_saved_advanced()) {
            self.selection = None;
            self.invalidate_select_all();
            self.notice = None;
            self.session.input(input);
        }
        cx.notify();
    }

    fn copy(&mut self, generation: u64, cx: &mut Context<Self>) {
        if self.geometry_pending() || self.session.generation() != generation {
            return;
        }
        if let Some(selection) = self.selection.take() {
            if let Some(text) = selection.text() {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }
            cx.notify();
        }
    }

    fn paste(&mut self, generation: u64, window: &mut Window, cx: &mut Context<Self>) {
        if self.geometry_pending()
            || self.session.generation() != generation
            || self.session.status() != &PaneStatus::Connected
        {
            return;
        }
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        self.paste_text(text, window, cx);
    }

    pub(crate) fn paste_text(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        self.submit_paste(Paste::new(text), window, cx);
    }

    /// Inserts a quoted remote path only with live bracketed-paste mode enabled.
    pub(crate) fn paste_path_token(
        &mut self,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_ssh() {
            if self.session.saved_advanced_options().is_some_and(|policy| {
                policy.encoding() != session_core::terminal_encoding::TerminalEncoding::Utf8
            }) {
                self.notice = Some(PasteError::LegacyPathUnsupported.message());
                cx.notify();
                return;
            }
            self.submit_paste(Paste::path_token(text), window, cx);
        }
    }

    fn submit_paste(
        &mut self,
        paste: Result<Option<Paste>, PasteError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.geometry_pending()
            || self.session.status() != &PaneStatus::Connected
            || self.ime.borrow().marked(self.ticket()).is_some()
        {
            return;
        }
        self.selection = None;
        self.invalidate_select_all();
        self.notice = None;
        match paste {
            Ok(Some(paste)) => {
                self.focus.focus(window, cx);
                self.session.input(Input::Paste(paste));
            }
            Ok(None) => {}
            Err(error) => self.notice = Some(error.message()),
        }
        cx.notify();
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.focus.is_focused(window) {
            return;
        }
        if self.geometry_pending() {
            cx.stop_propagation();
            return;
        }
        // 组合中由平台处理候选键，不能同时送给 PTY。
        if self.ime.borrow().marked(self.ticket()).is_some() {
            return;
        }
        if self.live_search_shortcut(event, window, cx) {
            cx.stop_propagation();
            return;
        }
        let key = &event.keystroke;
        if key.modifiers.control
            && key.modifiers.shift
            && !key.modifiers.alt
            && !key.modifiers.platform
        {
            let generation = self.session.generation();
            match key.key.as_str() {
                "c" => {
                    if self.full_selection.is_some() {
                        if !event.is_held && !event.prefer_character_input {
                            self.copy_select_all_from_key(window, cx);
                        }
                    } else {
                        self.copy(generation, cx);
                    }
                    cx.stop_propagation();
                    return;
                }
                "v" => {
                    self.paste(generation, window, cx);
                    cx.stop_propagation();
                    return;
                }
                _ => {}
            }
        }
        if key.key == "escape" && (self.selection.take().is_some() | self.invalidate_select_all()) {
            cx.notify();
            cx.stop_propagation();
            return;
        }
        // Windows 的 WM_CHAR 和 IME 提交只走 NativeInput。控制键仍使用终端编码。
        #[cfg(windows)]
        if !key.modifiers.platform
            && ((!key.modifiers.control && !key.modifiers.alt) || event.prefer_character_input)
            && (key.key_char.is_some() || key.key == "space")
        {
            return;
        }
        if let Some(input) = encode_for_route(key, self.session.is_saved_advanced()) {
            let cleared = self.selection.take().is_some() | self.invalidate_select_all();
            if self.session.input(input) {
                if self.notice.take().is_some()
                    || self.session.status() == &PaneStatus::Disconnecting
                {
                    cx.notify();
                }
                cx.stop_propagation();
            }
            if cleared {
                cx.notify();
            }
        }
    }
}

impl Render for SshView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.update_cursor_blink(window);
        let cursor_visible = self.cursor_blink.visible();
        let focus_marker = if self.label.is_empty() {
            ""
        } else if self.focus.is_focused(window) {
            "● "
        } else {
            "○ "
        };
        let restore_proof = self.restore_render(window, cx);
        let jump_proof = self.jump_render(window, cx);
        let advanced_proof = self.advanced_render(window, cx);
        let mixed_proof = self.mixed_render(window, cx);
        let mixed_measurement_epoch = self.mixed_measurement_epoch(mixed_proof);
        let auth_proof = restore_proof.or(advanced_proof).or(mixed_proof);
        let vault_proof = self.vault_render(window, cx);
        let telnet_proof = self.telnet_render(window, cx);
        let reviewed_local_proof = self.reviewed_local_render(window, cx);
        let reviewed_serial_proof = self.reviewed_serial_render(window, cx);
        let x11_proof = self.x11_render(window, cx);
        let admission_canvas = self
            .restore_canvas(restore_proof)
            .or_else(|| self.jump_canvas(jump_proof))
            .or_else(|| self.advanced_canvas(advanced_proof))
            .or_else(|| self.mixed_canvas(mixed_proof))
            .or_else(|| self.vault_canvas(vault_proof))
            .or_else(|| self.telnet_canvas(telnet_proof))
            .or_else(|| self.reviewed_local_canvas(reviewed_local_proof))
            .or_else(|| self.reviewed_serial_canvas(reviewed_serial_proof))
            .or_else(|| self.x11_canvas(x11_proof));
        use crate::localization::{UiMessage as M, tr};
        let state = self.session.status();
        let local = !self.is_ssh();
        let serial = self.session.is_serial();
        let telnet = self.session.is_telnet();
        let status = match state {
            PaneStatus::Closed(None) if self.session.pending_reviewed_local_review().is_some() => {
                "本地 Shell：等待明确启动确认".into()
            }
            PaneStatus::Closed(None) if self.session.is_reviewed_local() => {
                "本地 Shell：已关闭/取消，请重新选择".into()
            }
            PaneStatus::Closed(None) if self.session.pending_saved_x11() => {
                "SSH X11：等待明确连接确认".into()
            }
            PaneStatus::Closed(_) if self.is_saved_x11() => "SSH X11：已关闭，请重新选择".into(),
            PaneStatus::Connected if self.is_saved_x11() => {
                "SSH X11：SSH 已连接（已授权 X11；未证明出图）".into()
            }
            PaneStatus::Connecting if self.is_saved_x11() => {
                "SSH X11：校验指纹、认证并请求 X11…".into()
            }
            PaneStatus::Failed(e) if self.is_saved_x11() => format!("SSH X11：{e}"),
            PaneStatus::WaitingForLayout if telnet => "Telnet：等待明确审核".into(),
            PaneStatus::Connecting if telnet => "Telnet（明文）：正在连接 TCP…".into(),
            PaneStatus::Connected if telnet => "Telnet（明文）：TCP 已连接，未验证身份".into(),
            PaneStatus::Disconnecting if telnet => "Telnet：正在断开…".into(),
            PaneStatus::Closed(_) if telnet && self.session.pending_telnet_review().is_some() => {
                "Telnet：等待明确明文确认，尚未连接".into()
            }
            PaneStatus::Closed(_) if telnet => "Telnet：已断开/取消；可重新审核".into(),
            PaneStatus::Failed(e) if telnet => format!("Telnet：{e}"),
            PaneStatus::Closed(None) if self.session.pending_reviewed_serial_review().is_some() => {
                "串口：等待明确确认，尚未打开".into()
            }
            PaneStatus::WaitingForLayout if serial => "串口：等待窗格布局…".into(),
            PaneStatus::Connecting if serial => "串口：正在打开…".into(),
            PaneStatus::Connected if serial => "串口：已连接".into(),
            PaneStatus::Disconnecting if serial => "串口：正在关闭…".into(),
            PaneStatus::Closed(_) if serial => "串口：已关闭；重新选择端口可连接。".into(),
            PaneStatus::WaitingForLayout if local => "本地终端：等待窗格布局…".into(),
            PaneStatus::Connecting if local => "本地终端：正在启动 Shell…".into(),
            PaneStatus::Connected if local => "本地终端：运行中".into(),
            PaneStatus::Disconnecting if local => "本地终端：正在关闭…".into(),
            PaneStatus::Closed(Some(code)) if local => format!("本地终端：已退出（退出码 {code}）"),
            PaneStatus::Closed(None) if local => "本地终端：已关闭".into(),
            PaneStatus::WaitingForLayout => "SSH：等待窗格布局…".into(),
            PaneStatus::Connecting => "SSH：正在连接、校验指纹并登录…".into(),
            PaneStatus::Connected => "SSH：已连接".into(),
            PaneStatus::Disconnecting => "SSH：正在断开…".into(),
            PaneStatus::Closed(None) if self.session.pending_saved_vault() => {
                "SSH 凭据库：等待明确审核，尚未连接".into()
            }
            PaneStatus::Closed(None) if self.session.is_saved_vault() => {
                "SSH 凭据库：已关闭/取消，请重新选择凭据".into()
            }
            PaneStatus::Closed(_) if self.mixed.is_some() => tr(cx, M::MixedWaiting).into(),
            PaneStatus::Closed(None) if self.session.pending_saved_advanced() => {
                tr(cx, M::AdvancedSshWaiting).into()
            }
            PaneStatus::Closed(_) if self.session.is_saved_advanced() => {
                tr(cx, M::AdvancedSshClosed).into()
            }
            PaneStatus::Closed(None) if self.session.pending_saved_jump() => {
                "SSH 跳板：等待明确审核，尚未连接".into()
            }
            PaneStatus::Closed(None) if self.session.is_saved_jump() => {
                "SSH 跳板：已关闭/取消，请重新选择保存连接".into()
            }
            PaneStatus::Closed(Some(code)) => format!("SSH：已断开（退出码 {code}）"),
            PaneStatus::Closed(None) if self.session.is_restore_controlled() => {
                "SSH：已恢复布局，等待手动连接".into()
            }
            PaneStatus::Closed(None) => "SSH：已断开".into(),
            PaneStatus::PassphraseRequired => "SSH：加密私钥需要口令。".into(),
            PaneStatus::PassphraseRejected => "SSH：无法解锁私钥，请核对口令后再试。".into(),
            PaneStatus::PasswordRequired => "SSH：主机指纹已核验，等待单次密码。".into(),
            PaneStatus::PasswordRejected => "SSH：服务器拒绝密码，可手动重新输入。".into(),
            PaneStatus::ProxyCredentialRequired => {
                "SSH：代理需本次用户名和密码；尚未建立 SSH。".into()
            }
            PaneStatus::ProxyCredentialRejected => "SSH：代理未通过所选认证；未尝试直连。".into(),
            PaneStatus::Failed(error) => error.clone(),
        };
        let control_style = ButtonCustomVariant::new(cx)
            .color(rgb(TERMINAL_LINE).into())
            .foreground(rgb(terminal_foreground()).into())
            .hover(rgb(TERMINAL_LINE).into())
            .active(rgb(TERMINAL_LINE).into());
        let action = if self.mixed.is_some() && state.can_reconnect() {
            self.mixed_action(mixed_proof, cx)
        } else if self.session.pending_saved_x11() {
            self.x11_connect_button(x11_proof, cx)
        } else if let Some(review_id) = self.session.pending_reviewed_local_review() {
            let generation = self.session.generation();
            Some(
                Button::new("local-shell-start-reviewed")
                    .label("确认启动此程序")
                    .disabled(!self.reviewed_local_environment_ready(
                        window,
                        cx,
                        reviewed_local_proof,
                    ))
                    .on_click(cx.listener(move |pane, _, window, cx| {
                        pane.start_reviewed_local(
                            generation,
                            review_id,
                            reviewed_local_proof,
                            window,
                            cx,
                        )
                    })),
            )
        } else if let Some(review_id) = self.session.pending_reviewed_serial_review() {
            let generation = self.session.generation();
            Some(
                Button::new("serial-start-reviewed")
                    .label("确认打开此串口")
                    .disabled(reviewed_serial_proof.is_none())
                    .on_click(cx.listener(move |pane, _, w, cx| {
                        pane.start_reviewed_serial(
                            generation,
                            review_id,
                            reviewed_serial_proof,
                            w,
                            cx,
                        )
                    })),
            )
        } else if let Some(review_id) = self.session.pending_telnet_review() {
            let generation = self.session.generation();
            Some(
                Button::new("telnet-connect-reviewed")
                    .label("确认明文并连接")
                    .disabled(telnet_proof.is_none())
                    .on_click(cx.listener(move |pane, _, window, cx| {
                        pane.start_reviewed_telnet(generation, review_id, telnet_proof, window, cx)
                    })),
            )
        } else if telnet && state.can_reconnect() {
            let generation = self.session.generation();
            let previous = self.session.telnet_review_id().expect("Telnet route");
            Some(
                Button::new("telnet-reopen-review")
                    .label("重新审核 Telnet")
                    .on_click(cx.listener(move |pane, _, window, cx| {
                        pane.reopen_telnet_review(generation, previous, window, cx)
                    })),
            )
        } else if self.session.pending_saved_vault() {
            let generation = self.session.generation();
            Some(
                Button::new("ssh-vault-connect")
                    .label("确认本次凭据并连接")
                    .disabled(vault_proof.is_none())
                    .on_click(cx.listener(move |pane, _, window, cx| {
                        pane.start_reviewed_vault(generation, vault_proof, window, cx)
                    })),
            )
        } else if self.session.pending_saved_jump() {
            let generation = self.session.generation();
            Some(
                Button::new("ssh-saved-jump-connect")
                    .label("确认两节点并连接")
                    .disabled(jump_proof.is_none())
                    .on_click(cx.listener(move |pane, _, window, cx| {
                        pane.start_reviewed_jump(generation, jump_proof, window, cx)
                    })),
            )
        } else if self.session.pending_saved_advanced()
            || (self.session.is_saved_advanced()
                && !self.session.is_ephemeral_advanced_proxy()
                && state.can_reconnect()
                && self.session.generation() > 0)
        {
            let generation = self.session.generation();
            let review_id = self
                .session
                .saved_advanced_review_id()
                .expect("advanced route");
            Some(
                Button::new("ssh-advanced-review-connect")
                    .label(tr(
                        cx,
                        if self.session.pending_saved_advanced() {
                            if self.session.is_ephemeral_advanced_proxy() {
                                M::EphemeralProxyPrepareCredentials
                            } else {
                                M::AdvancedSshConfirm
                            }
                        } else {
                            M::AdvancedSshReconnect
                        },
                    ))
                    .disabled(advanced_proof.is_none())
                    .on_click(cx.listener(move |pane, _, window, cx| {
                        pane.start_saved_advanced_ui(
                            generation,
                            review_id,
                            advanced_proof,
                            window,
                            cx,
                        )
                    })),
            )
        } else if state.awaits_secret() && self.auth_prompt.is_none() {
            let generation = self.session.generation();
            Some(
                Button::new("ssh-request-passphrase")
                    .label(
                        if matches!(
                            state,
                            PaneStatus::ProxyCredentialRequired
                                | PaneStatus::ProxyCredentialRejected
                        ) {
                            "输入代理凭据…"
                        } else if self.session.requires_proxy_credential() {
                            "输入代理及 SSH 凭据…"
                        } else if matches!(
                            state,
                            PaneStatus::PasswordRequired | PaneStatus::PasswordRejected
                        ) {
                            "输入密码…"
                        } else {
                            "输入口令…"
                        },
                    )
                    .disabled(
                        (self.session.is_restore_controlled()
                            || self.session.is_saved_advanced()
                            || self.mixed.is_some())
                            && auth_proof.is_none(),
                    )
                    .on_click(cx.listener(move |pane, _, window, cx| {
                        pane.open_auth_prompt(generation, auth_proof, window, cx)
                    })),
            )
        } else if state.awaits_secret() {
            None
        } else if self.session.is_restore_controlled() && state.can_reconnect() {
            let generation = self.session.generation();
            Some(
                Button::new("ssh-restored-connect")
                    .label("连接恢复窗格")
                    .disabled(restore_proof.is_none())
                    .on_click(cx.listener(move |pane, _, window, cx| {
                        pane.start_restored(generation, restore_proof, window, cx)
                    })),
            )
        } else if self.session.may_reconnect() {
            Some(
                Button::new("ssh-reconnect")
                    .label(if local { "重启" } else { "重连" })
                    .on_click(cx.listener(Self::reconnect)),
            )
        } else if state.can_disconnect() {
            Some(
                Button::new("ssh-disconnect")
                    .label(if local && !self.session.is_serial() && !telnet {
                        "停止"
                    } else {
                        "断开"
                    })
                    .on_click(cx.listener(Self::disconnect)),
            )
        } else {
            None
        }
        .map(|button| button.custom(control_style).xsmall().compact().flex_none());
        let status = if self.history_loading {
            format!("{status} · 正在读取历史…")
        } else if let Some(notice) = self.notice.or(self.display_notice) {
            format!("{status} · {notice}")
        } else if self.selection.is_some() {
            format!("{status} · 选区快照")
        } else if self.session.frame().display_offset > 0 {
            format!("{status} · 回看")
        } else {
            status
        };
        let cancel_restored_auth = ((self.session.is_restore_controlled()
            || self.session.is_saved_advanced()
            || self.mixed.is_some())
            && state.awaits_secret()
            && self.auth_prompt.is_none())
        .then(|| {
            let generation = self.session.generation();
            Button::new("cancel-restored-waiting")
                .label("取消连接")
                .xsmall()
                .compact()
                .flex_none()
                .on_click(cx.listener(move |pane, _, window, cx| {
                    if pane.session.generation() == generation
                        && pane.session.status().awaits_secret()
                    {
                        pane.clear_auth_prompt(window, cx);
                        pane.session.disconnect();
                        pane.finish_restore_attempt();
                        cx.notify();
                    }
                }))
        });
        let cancel_advanced = self.session.pending_saved_advanced().then(|| {
            Button::new("ssh-advanced-review-cancel")
                .label(tr(cx, M::AdvancedSshCancel))
                .xsmall()
                .compact()
                .flex_none()
                .on_click(cx.listener(|pane, _, _, cx| pane.cancel_pending_advanced(cx)))
        });
        let cancel_jump = self.session.pending_saved_jump().then(|| {
            Button::new("ssh-saved-jump-cancel")
                .label("取消审核")
                .xsmall()
                .compact()
                .flex_none()
                .on_click(cx.listener(|pane, _, _, cx| pane.cancel_pending_jump(cx)))
        });
        let cancel_vault = self.session.pending_saved_vault().then(|| {
            Button::new("ssh-vault-cancel")
                .label("取消审核")
                .xsmall()
                .compact()
                .flex_none()
                .on_click(cx.listener(|pane, _, _, cx| pane.retire_vault_launch(cx)))
        });
        let cancel_reviewed_local = self
            .session
            .pending_reviewed_local_review()
            .map(|review_id| {
                Button::new("local-shell-cancel-reviewed")
                    .label("取消审核")
                    .xsmall()
                    .compact()
                    .flex_none()
                    .on_click(cx.listener(move |pane, _, _, cx| {
                        if pane.session.pending_reviewed_local_review() == Some(review_id) {
                            pane.cancel_pending_reviewed_local(cx);
                        }
                    }))
            });
        let cancel_reviewed_serial =
            self.session
                .pending_reviewed_serial_review()
                .map(|review_id| {
                    Button::new("serial-cancel-reviewed")
                        .label("取消审核")
                        .xsmall()
                        .compact()
                        .flex_none()
                        .on_click(cx.listener(move |pane, _, _, cx| {
                            if pane.session.pending_reviewed_serial_review() == Some(review_id) {
                                pane.cancel_pending_reviewed_serial(cx);
                            }
                        }))
                });
        let cancel_telnet = self.session.pending_telnet_review().map(|review_id| {
            Button::new("telnet-cancel-review")
                .label("取消审核")
                .xsmall()
                .compact()
                .flex_none()
                .on_click(cx.listener(move |pane, _, _, cx| {
                    if pane.session.pending_telnet_review() == Some(review_id) {
                        pane.cancel_pending_telnet(cx);
                    }
                }))
        });
        let log_button = (self.session.output_log_owner().is_some() || self.log_status().is_some())
            .then(|| {
                let label = match self.log_status() {
                    Some(s) if s.state.active() => "日志记录中…",
                    Some(_) => "日志回执…",
                    None => "会话日志…",
                };
                Button::new("pane-output-log")
                    .label(label)
                    .xsmall()
                    .compact()
                    .flex_none()
                    .on_click(cx.listener(|pane, _, window, cx| pane.open_output_log(window, cx)))
            });
        let live_search_panel = self.render_live_search(window, cx);
        let all_selection_panel = self.render_select_all_panel(window, cx);
        let all_selection_overlay = self.select_all_overlay(window, cx);
        let grid_bounds = self.grid_bounds.clone();
        let geometry_canvas = self.geometry_canvas.clone();
        let prepaint_epoch = self.geometry_layout_epoch.clone();
        let mcp_monitor_revocation = self.mcp_monitor_revocation.clone();
        let paint_epoch = self.geometry_layout_epoch.clone();
        let canvas_generation = self.session.generation();
        let canvas_frame = self
            .selection
            .as_ref()
            .map(|selection| selection.frame.clone())
            .unwrap_or_else(|| self.session.snapshot());
        let selection = self.selection.clone();
        let shown = self
            .selection
            .as_ref()
            .map(|selection| &*selection.frame)
            .unwrap_or_else(|| self.session.frame());
        let search_overlays = self.search_overlays(shown, window, cx);
        let search_display = shown.display;
        let shown_geometry = shown.display.geometry();
        let search_geometry = shown.grid_dimensions();
        let pane = cx.weak_entity();
        let menu_focus = self.focus.clone();
        #[cfg(windows)]
        let native_input =
            (state == &PaneStatus::Connected && !self.geometry_pending()).then(|| {
                (
                    self.focus.clone(),
                    pane.clone(),
                    self.ticket(),
                    self.session.frame().cursor_cell,
                    self.session.frame().display.geometry(),
                    self.last_ime_caret.clone(),
                    self.ime_marked().is_some(),
                )
            });
        #[cfg(windows)]
        let preedit = self
            .ime_marked()
            .map(|marked| (self.session.frame().cursor_cell, marked.text));

        let mixed_auth_overlay = if self.mixed.is_some() {
            self.render_auth_prompt(auth_proof, cx).map(|prompt| {
                div()
                    .id(("ssh-mixed-auth-overlay", cx.entity_id()))
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .bg(rgb(TERMINAL_LINE))
                    .p_2()
                    .overflow_y_scroll()
                    .occlude()
                    .child(prompt)
            })
        } else {
            None
        };
        let inline_auth = if self.mixed.is_none() {
            self.render_auth_prompt(auth_proof, cx)
        } else {
            None
        };
        let surface = terminal_frame_surface(shown);
        let surface = if let Some(scope) = self.ephemeral_advanced_focus_scope() {
            surface.track_focus(&scope)
        } else if let Some(scope) = self.reviewed_local_focus_scope() {
            surface.track_focus(&scope)
        } else if let Some(scope) = self.reviewed_serial_focus_scope() {
            surface.track_focus(&scope)
        } else {
            surface
        };
        surface
            .on_key_down(cx.listener(Self::key_down))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .flex_none()
                    .h(px(24.0))
                    .text_size(px(16.0))
                    .line_height(px(24.0))
                    .child(
                        div()
                            .min_w(px(0.0))
                            .flex_1()
                            .overflow_hidden()
                            .child(format!("{focus_marker}{}{status}", self.label)),
                    )
                    .children(log_button)
                    .children(action)
                    .children(cancel_restored_auth)
                    .children(cancel_jump)
                    .children(cancel_advanced)
                    .children(cancel_vault)
                    .children(cancel_telnet)
                    .children(cancel_reviewed_local)
                    .children(cancel_reviewed_serial)
                    .children(self.x11_cancel_button(cx)),
            )
            .children(self.special_key_banner(cx))
            .children(self.jump_review_panel())
            .children(if self.mixed.is_none() {
                self.advanced_review_panel(cx)
            } else {
                None
            })
            .children(self.mixed_review_panel(cx))
            .children(self.vault_review_panel())
            .children(self.telnet_review_panel())
            .children(self.reviewed_serial_review_panel())
            .children(self.reviewed_local_review_panel(window, cx, reviewed_local_proof))
            .children(self.x11_review_panel())
            .children(inline_auth)
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_hidden()
                    .track_focus(&self.search_scope)
                    .child(
                        div()
                            .id(("ssh-grid", cx.entity_id()))
                            .track_focus(&self.focus)
                            .relative()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_h(px(0.0))
                            .overflow_hidden()
                            .on_mouse_down(MouseButton::Left, cx.listener(Self::begin_selection))
                            .on_mouse_move(cx.listener(Self::update_selection))
                            .on_scroll(cx.listener(Self::wheel))
                            .on_mouse_up(MouseButton::Left, cx.listener(Self::finish_selection))
                            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::finish_selection))
                            .children(render_keyword_rows(
                                shown,
                                self.current_keywords(),
                                state == &PaneStatus::Connected,
                                cursor_visible,
                            ))
                            .children({
                                #[cfg(windows)]
                                let overlay = preedit.map(|(cursor, text)| {
                                    div()
                                        .absolute()
                                        .left(px(cursor.col as f32 * shown_geometry.width()))
                                        .top(px(cursor.row as f32 * shown_geometry.height()))
                                        .h(px(shown_geometry.height()))
                                        .bg(rgb(TERMINAL_LINE))
                                        .underline()
                                        .child(text)
                                });
                                #[cfg(not(windows))]
                                let overlay: Option<Div> = None;
                                overlay
                            })
                            .child(
                                canvas(
                                    move |bounds, window, _| {
                                        if grid_bounds.get() != Some(bounds) {
                                            // Layout ownership changes before publication of
                                            // the new geometry, never on unchanged paint.
                                            window.invalidate_interaction_scope();
                                            drop(mcp_monitor_revocation.borrow_mut().take());
                                            grid_bounds.set(Some(bounds));
                                            prepaint_epoch.set(
                                                prepaint_epoch
                                                    .get()
                                                    .and_then(|epoch| epoch.checked_add(1)),
                                            );
                                        }
                                        if let Some((stamp, proof)) = &admission_canvas {
                                            stamp.measure(*proof, bounds.size, shown_geometry);
                                        }
                                        if let Some((measured, proof)) = &mixed_measurement_epoch {
                                            measured.set(
                                                prepaint_epoch.get().map(|epoch| (*proof, epoch)),
                                            );
                                        }
                                    },
                                    move |bounds, (), window, _cx| {
                                        geometry_canvas.set(paint_epoch.get().and_then(|epoch| {
                                            ssh_live_display::GeometryCanvas::from_frame(
                                                canvas_generation,
                                                &canvas_frame,
                                                bounds,
                                                epoch,
                                            )
                                        }));
                                        #[cfg(windows)]
                                        if let Some((
                                            focus,
                                            pane,
                                            ticket,
                                            cursor,
                                            geometry,
                                            last,
                                            marked,
                                        )) = native_input
                                            && focus.is_focused(window)
                                            && geometry == shown_geometry
                                            && grid_size_for(bounds.size, geometry).is_some()
                                        {
                                            let caret = caret_bounds(bounds, cursor, geometry);
                                            window.handle_input(
                                                &focus,
                                                TerminalInput {
                                                    pane,
                                                    ticket,
                                                    caret,
                                                },
                                                _cx,
                                            );
                                            if last.replace(Some(caret)) != Some(caret) && marked {
                                                window.invalidate_character_coordinates();
                                            }
                                        }
                                        ssh_live_search::paint_overlays(
                                            &search_overlays,
                                            search_display,
                                            search_geometry,
                                            bounds,
                                            window,
                                        );
                                        if let Some(selection) = selection {
                                            selection.paint(bounds, window);
                                        } else if let Some(all) = all_selection_overlay
                                            && grid_size_for(
                                                bounds.size,
                                                all.frame.display.geometry(),
                                            )
                                            .is_some_and(|size| {
                                                (
                                                    usize::from(size.columns()),
                                                    usize::from(size.rows()),
                                                ) == all.frame.grid_dimensions()
                                            })
                                        {
                                            all.paint(bounds, window);
                                        }
                                    },
                                )
                                .absolute()
                                .top_0()
                                .left_0()
                                .size_full(),
                            )
                            .context_menu(move |menu, window, cx| {
                                let Some(view) = pane.upgrade() else {
                                    return menu;
                                };
                                let model = view.read(cx);
                                let generation = model.session.generation();
                                let all_mode = model.full_selection.is_some();
                                let popup_focus = menu.focus_handle(cx);
                                let all_menu =
                                    model.register_select_all_menu(popup_focus.clone(), window, cx);
                                let has_selection = if all_mode {
                                    all_menu.is_some() && model.select_all_copy_ready()
                                } else {
                                    model.selection.is_some()
                                };
                                let expected_stamp = model.session.frame().grid_stamp();
                                let connected = model.session.status() == &PaneStatus::Connected
                                    && !model.geometry_pending();
                                let copy = pane.clone();
                                let paste = pane.clone();
                                let select_all = pane.clone();
                                let history = pane.clone();
                                let find = pane.clone();
                                let keyword = pane.clone();
                                let keyword_allowed = model.is_ssh() && connected;
                                let loading = model.history_loading;
                                let special_allowed = model.special_key_ready(generation);
                                let display_allowed = model.live_display_ready(generation);
                                let display = pane.clone();
                                let interrupt = pane.clone();
                                let suspend = pane.clone();
                                let eof = pane.clone();
                                menu.action_context(menu_focus.clone())
                                    .item(
                                        PopupMenuItem::new("复制")
                                            .disabled(!has_selection)
                                            .on_click(move |_, window, app| {
                                                let _ = copy.update(app, |pane, cx| {
                                                    if let Some(proof) = &all_menu {
                                                        pane.copy_select_all_from_menu(
                                                            proof, window, cx,
                                                        );
                                                    } else if !all_mode
                                                        && pane.full_selection.is_none()
                                                    {
                                                        pane.copy(generation, cx);
                                                    }
                                                });
                                            }),
                                    )
                                    .item(
                                        PopupMenuItem::new("全选当前终端")
                                            .disabled(!connected || expected_stamp.is_none())
                                            .on_click(move |_, window, app| {
                                                if let Some(stamp) = expected_stamp {
                                                    let _ = select_all.update(app, |pane, cx| {
                                                        pane.open_select_all_from_menu(
                                                            generation,
                                                            stamp,
                                                            &popup_focus,
                                                            window,
                                                            cx,
                                                        )
                                                    });
                                                }
                                            }),
                                    )
                                    .item(PopupMenuItem::new("粘贴").disabled(!connected).on_click(
                                        move |_, window, app| {
                                            let _ = paste.update(app, |pane, cx| {
                                                pane.paste(generation, window, cx)
                                            });
                                        },
                                    ))
                                    .item(
                                        PopupMenuItem::new("当前窗格显示…")
                                            .disabled(!display_allowed)
                                            .on_click(move |_, window, app| {
                                                let _ = display.update(app, |p, cx| {
                                                    p.open_live_display(generation, window, cx)
                                                });
                                            }),
                                    )
                                    .item(
                                        PopupMenuItem::new("关键词高亮…")
                                            .disabled(!keyword_allowed)
                                            .on_click(move |_, window, app| {
                                                let _ = keyword.update(app, |pane, cx| {
                                                    pane.open_keywords(generation, window, cx)
                                                });
                                            }),
                                    )
                                    .item(
                                        PopupMenuItem::new("特殊键 Ctrl+C…")
                                            .disabled(!special_allowed)
                                            .on_click(move |_, window, app| {
                                                let _ = interrupt.update(app, |p, cx| {
                                                    p.open_special_key(
                                                generation,
                                                session_core::reviewed_input::SpecialKey::Interrupt,
                                                window,
                                                cx,
                                            )
                                                });
                                            }),
                                    )
                                    .item(
                                        PopupMenuItem::new("特殊键 Ctrl+Z…")
                                            .disabled(!special_allowed)
                                            .on_click(move |_, window, app| {
                                                let _ = suspend.update(app, |p, cx| {
                                                    p.open_special_key(
                                                generation,
                                                session_core::reviewed_input::SpecialKey::Suspend,
                                                window,
                                                cx,
                                            )
                                                });
                                            }),
                                    )
                                    .item(
                                        PopupMenuItem::new("特殊键 Ctrl+D…")
                                            .disabled(!special_allowed)
                                            .on_click(move |_, window, app| {
                                                let _ = eof.update(app, |p, cx| {
                                                    p.open_special_key(
                                                generation,
                                                session_core::reviewed_input::SpecialKey::Eof,
                                                window,
                                                cx,
                                            )
                                                });
                                            }),
                                    )
                                    .item(
                                        PopupMenuItem::new("查找当前终端…")
                                            .disabled(!connected)
                                            .on_click(move |_, window, app| {
                                                let _ = find.update(app, |pane, cx| {
                                                    pane.open_live_search(generation, window, cx);
                                                });
                                            }),
                                    )
                                    .item(
                                        PopupMenuItem::new("查找／导出滚动区…")
                                            .disabled(!connected || loading)
                                            .on_click(move |_, window, app| {
                                                let _ = history.update(app, |pane, cx| {
                                                    pane.open_history(generation, window, cx);
                                                });
                                            }),
                                    )
                            })
                            .occlude(true),
                    )
                    .children(live_search_panel)
                    .children(all_selection_panel)
                    .children(mixed_auth_overlay),
            )
    }
}

#[cfg(test)]
fn grid_size(size: Size<Pixels>) -> Option<Viewport> {
    grid_size_for(
        size,
        terminal_runtime::display::process_display().geometry(),
    )
}
fn grid_size_for(size: Size<Pixels>, geometry: CellGeometry) -> Option<Viewport> {
    geometry.viewport_for(f32::from(size.width), f32::from(size.height))
}

#[cfg(test)]
fn encode(key: &Keystroke) -> Option<Input> {
    encode_for_route(key, false)
}

fn encode_for_route(key: &Keystroke, advanced: bool) -> Option<Input> {
    let modifiers = key.modifiers;
    if modifiers.platform || modifiers.alt {
        return None;
    }
    if modifiers.control {
        let [letter] = key.key.as_bytes() else {
            return None;
        };
        return letter
            .is_ascii_alphabetic()
            .then(|| Input::Bytes(vec![letter.to_ascii_lowercase() - b'a' + 1]));
    }
    let text: &[u8] = match key.key.as_str() {
        "enter" => b"\r",
        "tab" if modifiers.shift => b"\x1b[Z",
        "tab" => b"\t",
        "backspace" => b"\x7f",
        "escape" => b"\x1b",
        "space" if advanced => return typed_printable(" "),
        "space" => b" ",
        "delete" => b"\x1b[3~",
        "up" => return Some(Input::Cursor(b'A')),
        "down" => return Some(Input::Cursor(b'B')),
        "right" => return Some(Input::Cursor(b'C')),
        "left" => return Some(Input::Cursor(b'D')),
        "home" => return Some(Input::Cursor(b'H')),
        "end" => return Some(Input::Cursor(b'F')),
        "pageup" => b"\x1b[5~",
        "pagedown" => b"\x1b[6~",
        _ => {
            let text = key.key_char.as_deref()?;
            if text.is_empty() || text.chars().any(char::is_control) {
                return None;
            }
            if advanced {
                return typed_printable(text);
            }
            text.as_bytes()
        }
    };
    Some(Input::Bytes(text.to_vec()))
}

fn typed_printable(text: &str) -> Option<Input> {
    if text.is_empty() || text.chars().any(char::is_control) {
        return None;
    }
    session_core::terminal_encoding::TerminalText::new(text.into())
        .ok()
        .map(Input::Text)
}

#[cfg(any(windows, test))]
fn committed_input(text: &str, advanced: bool) -> Option<Input> {
    if advanced {
        typed_printable(text)
    } else {
        crate::ime_state::committed_bytes(text).map(Input::Bytes)
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use gpui_kit::Keystroke;
    use session_core::Input;

    use super::{Launch, committed_input, encode, encode_for_route};

    #[test]
    fn each_key_maps_to_one_expected_input() {
        let mut key = Keystroke {
            key: "c".into(),
            key_char: Some("C".into()),
            ..Default::default()
        };
        assert_eq!(encode(&key), Some(Input::Bytes(vec![b'C'])));
        key.modifiers.control = true;
        assert_eq!(encode(&key), Some(Input::Bytes(vec![3])));
        key.modifiers.control = false;
        key.key = "up".into();
        assert_eq!(encode(&key), Some(Input::Cursor(b'A')));
        key.key = "enter".into();
        assert_eq!(encode(&key), Some(Input::Bytes(vec![b'\r'])));
    }

    #[test]
    fn advanced_printable_and_ime_are_typed_but_controls_stay_raw() {
        use session_core::terminal_encoding::TerminalText;
        let mut key = Keystroke {
            key: "a".into(),
            key_char: Some("你好".into()),
            ..Default::default()
        };
        assert_eq!(
            encode_for_route(&key, true),
            Some(Input::Text(TerminalText::new("你好".into()).unwrap()))
        );
        assert_eq!(
            encode_for_route(&key, false),
            Some(Input::Bytes("你好".as_bytes().to_vec()))
        );
        key.modifiers.control = true;
        assert_eq!(encode_for_route(&key, true), Some(Input::Bytes(vec![1])));
        key.modifiers.control = false;
        key.key = "space".into();
        assert_eq!(
            encode_for_route(&key, true),
            Some(Input::Text(TerminalText::new(" ".into()).unwrap()))
        );
        key.key = "enter".into();
        assert_eq!(
            encode_for_route(&key, true),
            Some(Input::Bytes(vec![b'\r']))
        );
        assert_eq!(
            committed_input("雪", true),
            Some(Input::Text(TerminalText::new("雪".into()).unwrap()))
        );
        assert_eq!(
            committed_input("雪", false),
            Some(Input::Bytes("雪".as_bytes().to_vec()))
        );
        assert!(committed_input("a\x1b", true).is_none());
        assert!(committed_input("", true).is_none());
    }

    #[test]
    fn split_launch_requires_two_independently_valid_targets() {
        let pin = "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let mut args = vec![
            "--ssh-split",
            "left:22",
            "a",
            "left-key",
            pin,
            "right:2200",
            "b",
            "right-key",
            pin,
        ];
        let parse = |args: &[&str]| super::parse(args.iter().copied().map(OsString::from));
        let Launch::Split([left, right]) = parse(&args) else {
            panic!("expected two targets")
        };
        assert_eq!((&*left.address, &*right.address), ("left:22", "right:2200"));
        assert_eq!((&*left.user, &*right.user), ("a", "b"));
        args[5] = "right:0";
        assert!(matches!(parse(&args), Launch::Error(_)));
        assert!(matches!(parse(&args[..5]), Launch::Error(_)));
        args[5] = "right:22";
        args.push("extra");
        assert!(matches!(parse(&args), Launch::Error(_)));
    }

    #[test]
    fn each_grid_uses_its_own_content_size() {
        use gpui_kit::{px, size};
        let cells = |w, h| super::grid_size(size(px(w), px(h))).map(|v| (v.columns(), v.rows()));
        assert_eq!(cells(310.0, 251.0), Some((34, 10)));
        assert_eq!(cells(506.0, 251.0), Some((56, 10)));
        assert_eq!(cells(0.0, 251.0), None);
        assert_eq!(cells(506.0, 0.0), None);
    }

    #[test]
    fn display_scale_controls_both_grid_dimensions() {
        use gpui_kit::{px, size};
        use terminal_runtime::display::{CursorMode, DisplayConfig, Scheme};
        let metrics = DisplayConfig::new(12, CursorMode::Bar, Scheme::NexaTerm)
            .unwrap()
            .geometry();
        let v = super::grid_size_for(size(px(310.), px(251.)), metrics).unwrap();
        assert_eq!((v.columns(), v.rows()), (44, 13));
        assert!(super::grid_size_for(size(px(13.), px(100.)), metrics).is_none());
    }
    #[test]
    fn measured_grid_exact_fractional_dimensions_and_invalid_canvas() {
        use gpui_kit::px;
        let geometry = terminal_runtime::display::CellGeometry::new(7.5, 18.25).unwrap();
        let a = super::grid_size_for(gpui_kit::size(px(150.), px(73.)), geometry).unwrap();
        let b = super::grid_size_for(gpui_kit::size(px(225.), px(109.5)), geometry).unwrap();
        assert_eq!((a.columns(), a.rows()), (20, 4));
        assert_eq!((b.columns(), b.rows()), (30, 6));
        assert!(super::grid_size_for(gpui_kit::size(px(14.99), px(73.)), geometry).is_none());
        assert!(super::grid_size_for(gpui_kit::size(px(f32::NAN), px(73.)), geometry).is_none());
    }
    #[test]
    fn explicit_launch_requires_valid_address_and_pin() {
        let parse = |args: &[&str]| super::parse(args.iter().copied().map(OsString::from));
        let pin = "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        assert!(matches!(
            parse(&["--ssh", "[::1]:22", "test", "dummy", pin]),
            Launch::Ssh(_)
        ));
        for address in [
            "host:0",
            "host:65536",
            "host:22:33",
            "host",
            "https://host:22",
        ] {
            assert!(matches!(
                parse(&["--ssh", address, "test", "dummy", pin]),
                Launch::Error(_)
            ));
        }
        assert!(matches!(
            parse(&["--ssh", "host:22", "test", "dummy", "no"]),
            Launch::Error(_)
        ));
    }
}
