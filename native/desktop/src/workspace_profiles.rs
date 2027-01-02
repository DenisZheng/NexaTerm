use gpui_kit::prelude::FluentBuilder;
use std::{io, path::PathBuf, rc::Rc};

use gpui_kit::{
    component::{
        Disableable, Sizable,
        button::{Button, ButtonVariants},
        input::{Input, InputEvent, InputState},
        theme::{Theme, ThemeMode},
    },
    *,
};
use session_core::{
    migration::Migration,
    profiles::{
        PreviewTheme, Profile, ProfileAuth, ProfileId, ProfileStore, QuickError, QuickTarget,
        SavedProfile, offer_quick, parse_quick, quad_targets, split_targets,
    },
    proxy::{ProxyAuthMode, ProxyKind, ProxyRoute},
};

use crate::{
    localization::{ConnectionText, LanguageRuntime, UiMessage as M, connection_text, tr},
    workspace::Workspace,
};
mod advanced_editor;
mod advanced_policy;
pub(crate) mod batch_connect;
mod connection_test;
mod ephemeral_advanced_proxy;
use advanced_editor::AdvancedDraft;
use session_core::ssh_advanced::AdvancedOptions;
mod mobaxterm_ui;
mod organizer_ui;
mod portable_backup_ui;
use organizer_ui::OrganizerUi;

pub(crate) struct Profiles {
    store: Option<ProfileStore>,
    search: Entity<InputState>,
    form: Option<Form>,
    ephemeral_proxy: Option<Box<ephemeral_advanced_proxy::Draft>>,
    promote: Option<PromoteDraft>,
    test: Option<connection_test::TestDraft>,
    message: Option<String>,
    pending_delete: Option<SavedProfile>,
    migration: Option<Migration>,
    choosing_migration: bool,
    migration_page: usize,
    mobaxterm: mobaxterm_ui::ImportUi,
    portable_backup: portable_backup_ui::BackupUi,
    split: Option<SplitDraft>,
    organizer_ui: OrganizerUi,
}

#[derive(Clone, Copy)]
enum SplitMode {
    Pair,
    Quad,
}

const PANE_LABELS: [&str; 4] = ["A", "B", "C", "D"];

impl SplitMode {
    fn count(self) -> usize {
        match self {
            Self::Pair => 2,
            Self::Quad => 4,
        }
    }
}

struct SplitDraft {
    mode: SplitMode,
    ticket: Rc<()>,
    selected: Vec<SavedProfile>,
}

impl SplitDraft {
    fn uses_parked_review(&self) -> bool {
        self.selected
            .iter()
            .any(|row| row.profile.advanced_options().is_some())
    }

    fn confirmation_ready(&self, can_choose: bool) -> bool {
        can_choose && self.selected.len() == self.mode.count()
    }

    fn matches(&self, ticket: &Rc<()>, expected: &[SavedProfile]) -> bool {
        Rc::ptr_eq(&self.ticket, ticket)
            && expected.len() == self.mode.count()
            && self.selected.as_slice() == expected
    }
}

#[derive(Clone)]
enum JumpChoice {
    Selected(Box<SavedProfile>),
    Unresolved(ProfileId),
}
impl JumpChoice {
    fn id(&self) -> &ProfileId {
        match self {
            Self::Selected(row) => &row.id,
            Self::Unresolved(id) => id,
        }
    }
}

struct Form {
    fields: [Entity<InputState>; 7],
    expected: Option<SavedProfile>,
    duplicate: Option<SavedProfile>,
    temporary: bool,
    ticket: Rc<()>,
    auth: ProfileAuth,
    proxy_kind: Option<ProxyKind>,
    proxy_auth_mode: ProxyAuthMode,
    jump: Option<JumpChoice>,
    jump_picker: bool,
    jump_picker_ticket: Rc<()>,
    advanced: Option<AdvancedOptions>,
    advanced_edit: Option<AdvancedDraft>,
    group: Option<Vec<session_core::profiles::Group>>,
    mobaxterm: Option<mobaxterm_ui::ImportDraft>,
    _test_edits: Vec<Subscription>,
}

struct PromoteDraft {
    ticket: Rc<()>,
    source: crate::workspace::TemporaryTicket,
    label: Entity<InputState>,
}

impl Form {
    fn new(
        values: [String; 7],
        expected: Option<SavedProfile>,
        auth: ProfileAuth,
        temporary: bool,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Self {
        let fields: [Entity<InputState>; 7] = values
            .into_iter()
            .map(|value| cx.new(|cx| InputState::new(window, cx).default_value(value)))
            .collect::<Vec<_>>()
            .try_into()
            .expect("fixed seven fields");
        let ticket = Rc::new(());
        let test_edits = fields
            .iter()
            .map(|field| {
                let form = ticket.clone();
                cx.subscribe_in(
                    field,
                    window,
                    move |this, _, event: &InputEvent, window, cx| {
                        if matches!(event, InputEvent::Change)
                            && this
                                .profiles
                                .form
                                .as_ref()
                                .is_some_and(|f| Rc::ptr_eq(&f.ticket, &form))
                        {
                            this.invalidate_profile_test(window, cx);
                        }
                    },
                )
            })
            .collect();
        let proxy_kind = expected
            .as_ref()
            .and_then(|p| p.profile.proxy.as_ref().map(|r| r.kind));
        let proxy_auth_mode = expected
            .as_ref()
            .and_then(|p| p.profile.proxy.as_ref().map(|r| r.auth_mode))
            .unwrap_or_default();
        let jump = preserved_jump_id(expected.as_ref(), None).map(JumpChoice::Unresolved);
        let advanced = expected.as_ref().and_then(|p| p.profile.advanced_options());
        Self {
            fields,
            expected,
            duplicate: None,
            temporary,
            ticket,
            auth,
            proxy_kind,
            proxy_auth_mode,
            jump,
            jump_picker: false,
            jump_picker_ticket: Rc::new(()),
            advanced,
            advanced_edit: None,
            group: None,
            mobaxterm: None,
            _test_edits: test_edits,
        }
    }
    fn jump_profile_id(&self) -> Option<ProfileId> {
        self.jump.as_ref().map(|choice| choice.id().clone())
    }

    fn vault_bound(&self) -> bool {
        self.expected
            .as_ref()
            .is_some_and(|row| row.profile.vault_password_ref.is_some())
    }
    fn can_choose_jump(&self) -> bool {
        !self.vault_bound()
            && self.mobaxterm.is_none()
            && !self.temporary
            && self.auth == ProfileAuth::PrivateKey
            && self.proxy_kind.is_none()
            && self.advanced.is_none()
            && self.advanced_edit.is_none()
    }

    fn profile(&self, cx: &App) -> Profile {
        let [
            label,
            address,
            user,
            identity,
            host_key,
            initial_dir,
            proxy_address,
        ] = self
            .fields
            .each_ref()
            .map(|field| field.read(cx).value().to_string());
        Profile {
            label: label.trim().to_owned(),
            address: address.trim().into(),
            user: user.trim().into(),
            auth: self.auth,
            identity: (self.auth == ProfileAuth::PrivateKey).then(|| PathBuf::from(identity)),
            host_key: host_key.trim().into(),
            proxy: self.proxy_kind.map(|kind| {
                Box::new(ProxyRoute {
                    kind,
                    address: proxy_address.trim().into(),
                    auth_mode: self.proxy_auth_mode,
                })
            }),
            jump_profile_id: self.jump_profile_id().map(Box::new),
            vault_password_ref: self
                .expected
                .as_ref()
                .and_then(|row| row.profile.vault_password_ref.clone()),
            advanced: self.advanced.map(Box::new),
            initial_dir: (!initial_dir.is_empty()).then_some(initial_dir),
        }
    }
}

fn preserved_jump_id(
    expected: Option<&SavedProfile>,
    duplicate: Option<&SavedProfile>,
) -> Option<ProfileId> {
    expected
        .or(duplicate)
        .and_then(|row| row.profile.jump_profile_id.as_deref().cloned())
}

// Metadata-only eligibility. Encrypted keys are never opened at selection;
// the real worker rejects extra authentication only after each node pin.
fn eligible_jump_parent(
    parent: &SavedProfile,
    target_id: Option<&ProfileId>,
    target: &Profile,
) -> bool {
    target.auth == ProfileAuth::PrivateKey
        && target.proxy.is_none()
        && target_id != Some(&parent.id)
        && parent.profile.auth == ProfileAuth::PrivateKey
        && parent.profile.proxy.is_none()
        && parent.profile.advanced.is_none()
        && parent.profile.jump_profile_id.is_none()
        && parent.profile.validate().is_ok()
        && !parent.profile.address.eq_ignore_ascii_case(&target.address)
}
fn verify_jump_choice(
    store: &ProfileStore,
    choice: Option<&JumpChoice>,
    target_id: Option<&ProfileId>,
    profile: &Profile,
) -> io::Result<()> {
    match (choice, profile.jump_profile_id.as_deref()) {
        (None, None) => Ok(()),
        (Some(JumpChoice::Selected(parent)), Some(id))
            if &parent.id == id
                && eligible_jump_parent(parent, target_id, profile)
                && store.get_by_id(id) == Some(parent.as_ref()) =>
        {
            store.verify_records(std::slice::from_ref(parent.as_ref()))
        }
        _ => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "跳板关系或父连接已变化；请明确重新选择或解除跳板。",
        )),
    }
}

pub(crate) fn profile_route_suffix(profile: &Profile) -> String {
    profile_route_suffix_for(
        profile,
        session_core::profiles::ui_preferences::Locale::SimplifiedChinese,
    )
}

fn profile_route_suffix_localized(profile: &Profile, cx: &App) -> String {
    profile_route_suffix_for(profile, crate::localization::active(cx).effective)
}

fn profile_route_suffix_for(
    profile: &Profile,
    locale: session_core::profiles::ui_preferences::Locale,
) -> String {
    use session_core::profiles::ui_preferences::Locale;
    if let Some(options) = profile.advanced_options() {
        let mut summary = format!(
            " · {} ({})",
            M::AdvancedSshSavedPolicy.text(locale),
            options.encoding().label()
        );
        if let Some(route) = &profile.proxy {
            summary.push_str(&format!(
                " · {} {} ({})",
                match route.kind {
                    ProxyKind::HttpConnect => "HTTP CONNECT",
                    ProxyKind::Socks5 => "SOCKS5",
                },
                route.address.escape_debug(),
                M::NoAuth.text(locale)
            ));
        }
        return summary;
    }
    if profile.jump_profile_id.is_some() {
        return format!(" · {}", M::SingleJumpReview.text(locale));
    }
    profile.proxy.as_ref().map_or_else(String::new, |p| {
        format!(
            " · {} {}{}",
            match p.kind {
                ProxyKind::HttpConnect => "HTTP CONNECT",
                ProxyKind::Socks5 => "SOCKS5",
            },
            p.address.escape_debug(),
            if p.auth_mode == ProxyAuthMode::UserPassword {
                match locale {
                    Locale::English => format!(" ({})", M::OneTimeProxyAuth.text(locale)),
                    Locale::SimplifiedChinese => {
                        format!("（{}）", M::OneTimeProxyAuth.text(locale))
                    }
                }
            } else {
                String::new()
            }
        )
    })
}

const FIELDS: [M; 7] = [
    M::ConnectionName,
    M::AddressPort,
    M::Username,
    M::PrivateKeyPath,
    M::HostSha256Pin,
    M::InitialFilesDirectory,
    M::ProxyAddressPort,
];

impl Profiles {
    pub(crate) fn record_saved_ready(
        &mut self,
        mut receipts: Vec<(std::time::Instant, SavedProfile)>,
        cx: &mut Context<Workspace>,
    ) {
        if receipts.is_empty() {
            return;
        }
        receipts.sort_by_key(|(at, _)| *at);
        if let Some(store) = &mut self.store {
            for (_, saved) in receipts {
                if store.get_by_id(&saved.id) == Some(&saved)
                    && let Err(error) = store.mark_connected(&saved)
                {
                    self.message = Some(format!("最近连接记录未保存：{error}"));
                    break;
                }
            }
        }
        cx.notify();
    }

    pub(crate) fn new(
        store: io::Result<ProfileStore>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Self {
        match store.as_ref().ok().and_then(ProfileStore::theme) {
            Some(PreviewTheme::Light) => Theme::change(ThemeMode::Light, None, cx),
            Some(PreviewTheme::Dark) => Theme::change(ThemeMode::Dark, None, cx),
            Some(PreviewTheme::System) => {
                Theme::sync_system_appearance(Some(window), cx);
                window
                    .observe_window_appearance(|window, cx| {
                        Theme::sync_system_appearance(Some(window), cx);
                    })
                    .detach();
            }
            None => {}
        }
        let search =
            cx.new(|cx| InputState::new(window, cx).placeholder(tr(cx, M::SearchConnections)));
        let localized_search = search.clone();
        cx.observe_global_in::<LanguageRuntime>(window, move |_, window, cx| {
            let placeholder = tr(cx, M::SearchConnections);
            localized_search.update(cx, |input, cx| {
                input.set_placeholder(placeholder, window, cx)
            });
        })
        .detach();
        cx.subscribe(&search, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.profiles.pending_delete = None;
                this.profiles.invalidate_organizer_drag();
                cx.notify();
            }
        })
        .detach();
        let (store, message) = match store {
            Ok(store) => (Some(store), None),
            Err(error) => (None, Some(format!("连接库无法读取，保留原文件：{error}"))),
        };
        Self {
            store,
            search,
            form: None,
            ephemeral_proxy: None,
            promote: None,
            test: None,
            message,
            pending_delete: None,
            migration: None,
            choosing_migration: false,
            migration_page: 0,
            mobaxterm: mobaxterm_ui::ImportUi::default(),
            portable_backup: portable_backup_ui::BackupUi::default(),
            split: None,
            organizer_ui: OrganizerUi::default(),
        }
    }

    pub(crate) fn invalidate_organizer_drag(&mut self) {
        self.organizer_ui.invalidate_drag();
    }
    pub(crate) fn invalidate_active_organizer_drag(&mut self) {
        self.organizer_ui.invalidate_active_drag();
    }
    pub(crate) fn clear_split_selection(&mut self) {
        self.split = None;
    }

    pub(crate) fn available_for_grow(&self) -> bool {
        self.store.is_some() && self.selection_idle()
    }

    pub(crate) fn selection_idle(&self) -> bool {
        self.form.is_none()
            && self.ephemeral_proxy.is_none()
            && self.promote.is_none()
            && self.migration.is_none()
            && !self.choosing_migration
            && self.mobaxterm.idle()
            && self.portable_backup.idle()
            && self.split.is_none()
            && self.organizer_ui.idle()
    }

    pub(crate) fn grow_search(&self) -> &Entity<InputState> {
        &self.search
    }

    pub(crate) fn grow_profiles(&self, cx: &App) -> Vec<&SavedProfile> {
        self.store
            .as_ref()
            .map(|store| store.search_records(&self.search.read(cx).value()))
            .unwrap_or_default()
    }

    pub(crate) fn connection_search(
        &self,
        query: &str,
    ) -> Vec<session_core::profiles::SearchEntry> {
        self.store
            .as_ref()
            .map(|s| s.connection_search(query))
            .unwrap_or_default()
    }
    pub(crate) fn verify_search_entry(
        &self,
        entry: &session_core::profiles::SearchEntry,
    ) -> io::Result<()> {
        self.store
            .as_ref()
            .ok_or_else(|| io::Error::other("连接库无法读取。"))?
            .verify_search_entry(entry)
    }
    pub(crate) fn search_composing(&self, cx: &App) -> bool {
        self.search.read(cx).is_composing()
    }

    pub(crate) fn group_connect_plan(
        &self,
        root: &session_core::profiles::GroupId,
        descendants: bool,
    ) -> io::Result<session_core::profiles::GroupConnectPlan> {
        self.store
            .as_ref()
            .ok_or_else(|| io::Error::other("连接库无法读取。"))?
            .group_connect_plan(root, descendants)
    }

    pub(crate) fn verify_group_connect_plan(
        &self,
        expected: &session_core::profiles::GroupConnectPlan,
    ) -> io::Result<()> {
        self.store
            .as_ref()
            .ok_or_else(|| io::Error::other("连接库无法读取。"))?
            .verify_group_connect_plan(expected)
    }

    pub(crate) fn vault_profile_store_mut(&mut self) -> io::Result<&mut ProfileStore> {
        self.store
            .as_mut()
            .ok_or_else(|| io::Error::other("连接库无法读取。"))
    }
    pub(crate) fn snapshot_profile_store(&self) -> io::Result<&ProfileStore> {
        self.store
            .as_ref()
            .ok_or_else(|| io::Error::other("连接库无法读取。"))
    }

    pub(crate) fn current_profile(&self, id: &ProfileId) -> Option<&SavedProfile> {
        self.store.as_ref()?.get_by_id(id)
    }

    pub(crate) fn verify_profile_selection(&self, rows: &[SavedProfile]) -> io::Result<()> {
        self.store
            .as_ref()
            .ok_or_else(|| io::Error::other("连接库无法读取。"))?
            .verify_records(rows)
    }

    pub(crate) fn editing(&self) -> bool {
        self.form.is_some()
            || self.promote.is_some()
            || !self.organizer_ui.idle()
            || !self.mobaxterm.idle()
    }
}

impl Workspace {
    fn edit_profile(
        &mut self,
        expected: Option<&SavedProfile>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.profiles_visible()
            || !self.profiles.selection_idle()
            || self.profiles.store.is_none()
        {
            return;
        }
        if let Some(row) = expected
            && (self.profiles.current_profile(&row.id) != Some(row)
                || self
                    .profiles
                    .verify_profile_selection(std::slice::from_ref(row))
                    .is_err())
        {
            self.profiles.message = Some(tr(cx, M::ProfileChanged).into());
            cx.notify();
            return;
        }
        let profile = expected.map(|row| &row.profile);
        let values = profile.map(|profile| {
            [
                profile.label.clone(),
                profile.address.clone(),
                profile.user.clone(),
                profile
                    .identity
                    .as_ref()
                    .map(|path| path.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                profile.host_key.clone(),
                profile.initial_dir.clone().unwrap_or_default(),
                profile
                    .proxy
                    .as_ref()
                    .map(|r| r.address.clone())
                    .unwrap_or_default(),
            ]
        });
        let auth = profile.map(|p| p.auth).unwrap_or_default();
        self.profiles.invalidate_organizer_drag();
        let mut form = Form::new(
            values.unwrap_or_default(),
            expected.cloned(),
            auth,
            false,
            window,
            cx,
        );
        if let Some(id) = form.jump_profile_id()
            && let Some(parent) = self.profiles.current_profile(&id)
            && self
                .profiles
                .verify_profile_selection(std::slice::from_ref(parent))
                .is_ok()
        {
            form.jump = Some(JumpChoice::Selected(Box::new(parent.clone())));
        }
        self.invalidate_owner_transition(window);
        self.profiles.form = Some(form);
        self.profiles.pending_delete = None;
        self.profiles.message = None;
        cx.notify();
    }

    fn can_quick_connect(&self) -> bool {
        self.profiles_visible() && self.profiles.selection_idle() && self.allows_open_connection()
    }

    pub(crate) fn begin_temporary(
        &mut self,
        prefill: Option<QuickTarget>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_quick_connect() {
            return;
        }
        let mut values: [String; 7] = Default::default();
        if let Some(target) = prefill {
            values[0] = target.user.as_ref().map_or_else(
                || target.address.clone(),
                |user| format!("{user}@{}", target.address),
            );
            values[1] = target.address;
            values[2] = target.user.unwrap_or_default();
        }
        self.profiles.invalidate_organizer_drag();
        self.invalidate_owner_transition(window);
        self.profiles.form = Some(Form::new(
            values,
            None,
            ProfileAuth::Password,
            true,
            window,
            cx,
        ));
        self.profiles.pending_delete = None;
        self.profiles.message = None;
        cx.notify();
    }

    fn begin_temporary_candidate(
        &mut self,
        expected: &QuickTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_quick_connect() {
            return;
        }
        let query = self.profiles.search.read(cx).value();
        let count = self
            .profiles
            .store
            .as_ref()
            .map_or(0, |store| store.search_records(&query).len());
        if offer_quick(&query, count) && parse_quick(&query).as_ref() == Ok(expected) {
            self.begin_temporary(Some(expected.clone()), window, cx);
        }
    }

    fn clear_password_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.can_quick_connect()
            && parse_quick(&self.profiles.search.read(cx).value()) == Err(QuickError::Password)
        {
            self.profiles
                .search
                .update(cx, |input, cx| input.set_value("", window, cx));
            self.profiles.message = Some(tr(cx, M::PasswordInAddress).into());
            cx.notify();
        }
    }

    fn launch_temporary(&mut self, ticket: &Rc<()>, window: &mut Window, cx: &mut Context<Self>) {
        if !self.profiles_visible() || !self.allows_open_connection() {
            return;
        }
        let Some(form) = self.profiles.form.as_ref().filter(|f| {
            Rc::ptr_eq(&f.ticket, ticket)
                && f.temporary
                && f.expected.is_none()
                && f.duplicate.is_none()
                && f.group.is_none()
        }) else {
            return;
        };
        let profile = form.profile(cx);
        self.invalidate_profile_test(window, cx);
        match self.open_temporary(profile, window, cx) {
            Ok(()) => {
                self.profiles.form = None;
                self.profiles.message = Some(tr(cx, M::TemporaryNotSaved).into());
                self.profiles
                    .search
                    .update(cx, |input, cx| input.set_value("", window, cx));
            }
            Err(error) => self.profiles.message = Some(error.to_string()),
        }
        cx.notify();
    }

    fn begin_promote(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.profiles.selection_idle() || self.profiles.store.is_none() {
            return;
        }
        let Some(source) = self.temporary_ticket(cx) else {
            return;
        };
        let label =
            cx.new(|cx| InputState::new(window, cx).default_value(source.profile().label.clone()));
        self.profiles.invalidate_organizer_drag();
        self.invalidate_owner_transition(window);
        self.profiles.promote = Some(PromoteDraft {
            ticket: Rc::new(()),
            source,
            label,
        });
        self.profiles.message = None;
        cx.notify();
    }

    fn confirm_promote(&mut self, ticket: &Rc<()>, window: &Window, cx: &mut Context<Self>) {
        let Some(draft) = self
            .profiles
            .promote
            .as_ref()
            .filter(|d| Rc::ptr_eq(&d.ticket, ticket))
        else {
            return;
        };
        let source = draft.source.clone();
        let label = draft.label.read(cx).value().to_string();
        let Some(pane) = self.resolve_temporary(&source, cx) else {
            self.invalidate_owner_transition(window);
            self.profiles.promote = None;
            self.profiles.message = Some(tr(cx, M::TemporaryChanged).into());
            cx.notify();
            return;
        };
        let profile = match session_core::profiles::TemporaryOrigin::new(source.profile().clone())
            .and_then(|o| o.promoted(&label))
        {
            Ok(p) => p,
            Err(e) => {
                self.profiles.message = Some(e.to_string());
                cx.notify();
                return;
            }
        };
        let Some(store) = self.profiles.store.as_mut() else {
            return;
        };
        let saved = match store.insert_with_id(profile) {
            Ok(id) => store.get_by_id(&id).expect("just inserted").clone(),
            Err(e) => {
                self.profiles.message = Some(e.to_string());
                cx.notify();
                return;
            }
        };
        self.invalidate_owner_transition(window);
        let bound = self.attach_temporary(&source, &pane, saved, cx);
        self.profiles.promote = None;
        self.profiles.message = Some(
            if bound {
                tr(cx, M::TemporaryPromoted)
            } else {
                tr(cx, M::ProfileSavedNotBound)
            }
            .into(),
        );
        cx.notify();
    }

    fn set_profile_auth(
        &mut self,
        ticket: &Rc<()>,
        auth: ProfileAuth,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .profiles
            .form
            .as_ref()
            .is_some_and(|form| form.vault_bound() || form.advanced_edit.is_some())
        {
            return;
        }
        if self
            .profiles
            .form
            .as_ref()
            .and_then(|form| form.mobaxterm.as_ref())
            .is_some_and(|draft| !draft.matches_context(self.profile_test_context(window)))
        {
            return;
        }
        if self
            .profiles
            .form
            .as_ref()
            .is_some_and(|f| Rc::ptr_eq(&f.ticket, ticket) && f.auth != auth)
        {
            self.invalidate_profile_test(window, cx);
        }
        if let Some(form) = &mut self.profiles.form
            && Rc::ptr_eq(&form.ticket, ticket)
        {
            if form.jump.is_some() && auth != ProfileAuth::PrivateKey {
                self.profiles.message = Some(tr(cx, M::JumpBeforePassword).into());
                cx.notify();
                return;
            }
            form.auth = auth;
            if let Some(draft) = &mut form.mobaxterm {
                draft.choose_auth();
            }
            if auth != ProfileAuth::PrivateKey {
                form.jump_picker = false;
            }
            self.profiles.message = None;
            cx.notify();
        }
    }

    fn set_profile_proxy(
        &mut self,
        ticket: &Rc<()>,
        kind: Option<ProxyKind>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.profiles.form.as_ref().is_some_and(|f| {
            f.mobaxterm.is_some()
                || f.vault_bound()
                || f.advanced.is_some()
                || f.advanced_edit.is_some()
        }) {
            return;
        }
        if self
            .profiles
            .form
            .as_ref()
            .is_some_and(|f| Rc::ptr_eq(&f.ticket, ticket) && f.proxy_kind != kind)
        {
            self.invalidate_profile_test(window, cx);
        }
        if let Some(form) = &mut self.profiles.form
            && Rc::ptr_eq(&form.ticket, ticket)
        {
            if form.jump.is_some() && kind.is_some() {
                self.profiles.message = Some(tr(cx, M::JumpBeforeProxy).into());
                cx.notify();
                return;
            }
            form.proxy_kind = kind;
            if kind.is_some() {
                form.jump_picker = false;
            }
            self.profiles.message = None;
            cx.notify();
        }
    }

    fn set_profile_proxy_auth_mode(
        &mut self,
        ticket: &Rc<()>,
        mode: ProxyAuthMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.profiles.form.as_ref().is_some_and(|f| {
            f.mobaxterm.is_some()
                || f.vault_bound()
                || f.advanced.is_some()
                || f.advanced_edit.is_some()
        }) {
            return;
        }
        if self.profiles.form.as_ref().is_some_and(|f| {
            Rc::ptr_eq(&f.ticket, ticket) && f.proxy_kind.is_some() && f.proxy_auth_mode != mode
        }) {
            self.invalidate_profile_test(window, cx);
        }
        if let Some(form) = &mut self.profiles.form
            && Rc::ptr_eq(&form.ticket, ticket)
            && form.proxy_kind.is_some()
        {
            form.proxy_auth_mode = mode;
            self.profiles.message = None;
            cx.notify();
        }
    }

    fn toggle_jump_picker(&mut self, ticket: &Rc<()>, window: &mut Window, cx: &mut Context<Self>) {
        if !self.profiles_visible() {
            return;
        }
        let allowed = self
            .profiles
            .form
            .as_ref()
            .is_some_and(|f| Rc::ptr_eq(&f.ticket, ticket) && f.can_choose_jump());
        if !allowed {
            return;
        }
        self.invalidate_profile_test(window, cx);
        if let Some(form) = self.profiles.form.as_mut() {
            form.jump_picker = !form.jump_picker;
            // Opening/closing the picker invalidates handlers from the previous view.
            form.jump_picker_ticket = Rc::new(());
            cx.notify();
        }
    }

    fn choose_jump_parent(
        &mut self,
        ticket: &Rc<()>,
        picker: &Rc<()>,
        parent: &SavedProfile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.profiles_visible() {
            return;
        }
        let Some(form) = self.profiles.form.as_ref().filter(|f| {
            Rc::ptr_eq(&f.ticket, ticket)
                && Rc::ptr_eq(&f.jump_picker_ticket, picker)
                && f.jump_picker
                && f.can_choose_jump()
        }) else {
            return;
        };
        let profile = form.profile(cx);
        let target_id = form.expected.as_ref().map(|row| &row.id);
        if !eligible_jump_parent(parent, target_id, &profile)
            || self.profiles.current_profile(&parent.id) != Some(parent)
            || self
                .profiles
                .verify_profile_selection(std::slice::from_ref(parent))
                .is_err()
        {
            self.profiles.message = Some(tr(cx, M::JumpChanged).into());
            cx.notify();
            return;
        }
        self.invalidate_profile_test(window, cx);
        if let Some(form) = self.profiles.form.as_mut() {
            form.jump = Some(JumpChoice::Selected(Box::new(parent.clone())));
            form.jump_picker = false;
            form.jump_picker_ticket = Rc::new(());
            self.profiles.message = None;
            cx.notify();
        }
    }

    fn detach_jump_parent(
        &mut self,
        ticket: &Rc<()>,
        expected: &ProfileId,
        choice_ticket: &Rc<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.profiles_visible()
            || !self.profiles.form.as_ref().is_some_and(|f| {
                Rc::ptr_eq(&f.ticket, ticket)
                    && Rc::ptr_eq(&f.jump_picker_ticket, choice_ticket)
                    && f.jump.as_ref().is_some_and(|jump| jump.id() == expected)
            })
        {
            return;
        }
        self.invalidate_profile_test(window, cx);
        if let Some(form) = self.profiles.form.as_mut() {
            form.jump = None;
            form.jump_picker = false;
            form.jump_picker_ticket = Rc::new(());
            self.profiles.message = Some(tr(cx, M::JumpDetachedDraft).into());
            cx.notify();
        }
    }

    fn save_profile(
        &mut self,
        ticket: &Rc<()>,
        connect: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.profiles_visible() || (connect && !self.allows_open_connection()) {
            return;
        }
        if !self.profiles.form.as_ref().is_some_and(|form| {
            Rc::ptr_eq(&form.ticket, ticket) && !form.temporary && form.advanced_edit.is_none()
        }) {
            return;
        }
        if self
            .profiles
            .form
            .as_ref()
            .and_then(|f| f.mobaxterm.as_ref())
            .is_some_and(|draft| !draft.matches_context(self.profile_test_context(window)))
        {
            return;
        }
        self.invalidate_profile_test(window, cx);
        let (Some(store), Some(form)) = (&mut self.profiles.store, &self.profiles.form) else {
            return;
        };
        let profile = form.profile(cx);
        let result = (|| {
            if let Some(draft) = &form.mobaxterm {
                if form.expected.is_some()
                    || form.duplicate.is_some()
                    || form.group.is_some()
                    || form.jump.is_some()
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        tr(cx, M::MobaIndependentOnly),
                    ));
                }
                draft.validate_save(
                    &profile,
                    connect,
                    crate::localization::active(cx).effective,
                )?;
            }
            verify_jump_choice(
                store,
                form.jump.as_ref(),
                form.expected.as_ref().map(|r| &r.id),
                &profile,
            )?;
            let target = if connect && profile.advanced_options().is_none() {
                Some(profile.target()?)
            } else {
                profile.validate()?;
                None
            };
            let id = if let Some(expected) = &form.expected {
                if expected.profile.advanced_options() != form.advanced {
                    store.save_with_advanced_options(expected, profile.clone())?;
                } else {
                    store.save(expected, profile.clone())?;
                }
                expected.id.clone()
            } else if let Some(source) = &form.duplicate {
                store.duplicate_in_group(source, form.group.as_deref(), profile.clone())?
            } else {
                store.insert_in_group(profile.clone(), form.group.as_deref())?
            };
            Ok::<_, io::Error>((target, store.get_by_id(&id).expect("saved profile").clone()))
        })();
        match result {
            Ok((target, saved)) => {
                self.profiles.form = None;
                self.profiles.message = Some(
                    if profile.jump_profile_id.is_some() {
                        tr(cx, M::JumpSaved)
                    } else {
                        tr(cx, M::ProfileSaved)
                    }
                    .into(),
                );
                if connect && saved.profile.advanced_options().is_some() {
                    match self
                        .profiles
                        .snapshot_profile_store()
                        .and_then(|store| store.review_saved_advanced(&saved))
                    {
                        Ok(review) => self.open_saved_advanced_review(review, window, cx),
                        Err(error) => self.profiles.message = Some(error.to_string()),
                    }
                } else if let Some(target) = target {
                    let marker = self.saved_launch_marker();
                    self.open(target, profile.label, profile.initial_dir, window, cx);
                    self.bind_last_saved_launch(marker, &[saved], cx);
                }
            }
            Err(error) => self.profiles.message = Some(error.to_string()),
        }
        cx.notify();
    }

    fn can_choose_split(&self) -> bool {
        self.profiles_visible()
            && self.allows_open_connection()
            && self.profiles.form.is_none()
            && self.profiles.promote.is_none()
            && self.profiles.migration.is_none()
            && !self.profiles.choosing_migration
            && self.profiles.mobaxterm.idle()
            && self.profiles.portable_backup.idle()
            && self.profiles.organizer_ui.idle()
    }

    fn choose_split_profile(
        &mut self,
        ticket: &Rc<()>,
        selected: &SavedProfile,
        cx: &mut Context<Self>,
    ) {
        if !self.can_choose_split() {
            return;
        }
        let valid = self.profiles.current_profile(&selected.id) == Some(selected);
        let Some(draft) = self
            .profiles
            .split
            .as_mut()
            .filter(|draft| Rc::ptr_eq(&draft.ticket, ticket))
        else {
            return;
        };
        if !valid {
            draft.selected.clear();
            self.profiles.message = Some(tr(cx, M::ProfileChanged).into());
        } else if let Some(index) = draft
            .selected
            .iter()
            .position(|item| item.id == selected.id)
        {
            draft.selected.remove(index);
        } else if draft.selected.len() < draft.mode.count() {
            draft.selected.push(selected.clone());
        }
        cx.notify();
    }

    fn open_profile_split(
        &mut self,
        ticket: &Rc<()>,
        expected: &[SavedProfile],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_choose_split() {
            return;
        }
        let Some(draft) = self
            .profiles
            .split
            .as_ref()
            .filter(|draft| draft.matches(ticket, expected))
        else {
            return;
        };
        let has_advanced = draft.uses_parked_review();
        let Some(store) = &self.profiles.store else {
            return;
        };
        if has_advanced {
            // The actual mixed plan is an exact reviewed catalog snapshot,
            // not raw Targets. Its members are installed parked and remain
            // separately reviewed. Never fall back to the ordinary path.
            let mode = draft.mode;
            let result = store
                .review_mixed_saved_layout(expected)
                .and_then(|plan| match mode {
                    SplitMode::Pair => self.open_parked_mixed_pair(plan, window, cx),
                    SplitMode::Quad => self.open_parked_mixed_quad(plan, window, cx),
                });
            match result {
                Ok(()) => self.profiles.message = None,
                Err(error) => {
                    self.profiles.message =
                        Some(format!("{}: {error}", tr(cx, M::MixedPrepareFailed)));
                }
            }
            cx.notify();
            return;
        }
        if let Err(error) = store.verify_records(expected) {
            self.profiles.message = Some(error.to_string());
            cx.notify();
            return;
        }
        let marker = self.saved_launch_marker();
        let lookup = |id: &ProfileId| store.get_by_id(id);
        let result = match draft.mode {
            SplitMode::Pair => {
                split_targets(expected, lookup).map(|plan| self.open_split(plan, window, cx))
            }
            SplitMode::Quad => {
                quad_targets(expected, lookup).map(|plan| self.open_quad(plan, window, cx))
            }
        };
        match result {
            Ok(()) => {
                self.bind_last_saved_launch(marker, expected, cx);
                self.profiles.message = None;
            }
            Err(message) => {
                if let Some(draft) = &mut self.profiles.split {
                    draft.selected.clear();
                }
                self.profiles.message = Some(message);
                cx.notify();
            }
        }
    }

    pub(crate) fn open_profile(
        &mut self,
        expected: &SavedProfile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.profiles_visible()
            || !self.allows_open_connection()
            || !self.profiles.selection_idle()
        {
            return;
        }
        let valid = self.profiles.current_profile(&expected.id) == Some(expected);
        if !valid
            || self
                .profiles
                .verify_profile_selection(std::slice::from_ref(expected))
                .is_err()
        {
            self.profiles.message = Some(tr(cx, M::ProfileChanged).into());
            cx.notify();
            return;
        }
        self.profiles.pending_delete = None;
        let profile = &expected.profile;
        if profile.advanced_options().is_some() {
            match self
                .profiles
                .snapshot_profile_store()
                .and_then(|store| store.review_saved_advanced(expected))
            {
                Ok(review) => self.open_saved_advanced_review(review, window, cx),
                Err(error) => {
                    self.profiles.message = Some(error.to_string());
                    cx.notify();
                }
            }
            return;
        }
        if profile.jump_profile_id.is_some() {
            match self
                .profiles
                .snapshot_profile_store()
                .and_then(|store| store.review_saved_key_jump(expected))
            {
                Ok(review) => self.open_saved_jump_review(review, window, cx),
                Err(error) => {
                    self.profiles.message = Some(error.to_string());
                    cx.notify();
                }
            }
            return;
        }
        match profile.target() {
            Ok(target) => {
                let marker = self.saved_launch_marker();
                self.open(
                    target,
                    profile.label.clone(),
                    profile.initial_dir.clone(),
                    window,
                    cx,
                );
                self.bind_last_saved_launch(marker, std::slice::from_ref(expected), cx);
            }
            Err(error) => {
                self.profiles.message = Some(error.to_string());
                cx.notify();
            }
        }
    }

    fn delete_profile(&mut self, expected: &SavedProfile, cx: &mut Context<Self>) {
        if !self.profiles_visible() || !self.profiles.selection_idle() {
            return;
        }
        self.profiles.invalidate_organizer_drag();
        if self.profiles.current_profile(&expected.id) != Some(expected) {
            self.profiles.pending_delete = None;
            self.profiles.message = Some(tr(cx, M::ProfileChanged).into());
        } else if self.profiles.pending_delete.as_ref() == Some(expected) {
            if let Some(store) = &mut self.profiles.store {
                self.profiles.message = Some(match store.remove(expected) {
                    Ok(()) => tr(cx, M::ProfileDeleted).into(),
                    Err(error) => error.to_string(),
                });
            }
            self.profiles.pending_delete = None;
        } else {
            self.profiles.pending_delete = Some(expected.clone());
        }
        cx.notify();
    }

    fn choose_migration(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.profiles_visible()
            || !self.profiles.selection_idle()
            || self.profiles.store.is_none()
        {
            return;
        }
        self.profiles.pending_delete = None;
        self.profiles.invalidate_organizer_drag();
        self.profiles.choosing_migration = true;
        self.profiles.migration_page = 0;
        self.profiles.message = None;
        let selected = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(tr(cx, M::ChooseMigration).into()),
        });
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = match selected.await {
                Ok(Ok(Some(mut paths))) if paths.len() == 1 => {
                    let path = paths.remove(0);
                    executor
                        .spawn(async move { Migration::from_file(&path).map(Some) })
                        .await
                }
                Ok(Ok(None)) => Ok(None),
                _ => Err(io::Error::other("无法选择迁移文件。")),
            };
            let _ = this.update(cx, |this, cx| {
                this.profiles.choosing_migration = false;
                match result {
                    Ok(Some(plan)) => {
                        if let Some(store) = this.profiles.store.as_ref() {
                            this.profiles.migration = Some(plan.without_existing(store));
                        }
                    }
                    Ok(None) => {}
                    Err(_) => {
                        this.profiles.message = Some(tr(cx, M::MigrationReadFailed).into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn confirm_migration(&mut self, cx: &mut Context<Self>) {
        let Some(plan) = self.profiles.migration.take() else {
            return;
        };
        let Some(store) = self.profiles.store.as_mut() else {
            return;
        };
        let count = plan.profiles().len();
        let skipped = plan.skipped();
        let theme = plan.theme().is_some();
        self.profiles.message = Some(match store.apply_migration(plan) {
            Ok(()) => format!(
                "导入 {count} 条，跳过 {skipped} 条。{}",
                if theme {
                    "重启后应用外观。"
                } else {
                    ""
                }
            ),
            Err(error) => format!("导入未完成，原有配置保留：{error}"),
        });
        cx.notify();
    }

    fn render_migration(&self, plan: &Migration, cx: &Context<Self>) -> Div {
        let theme = match plan.theme() {
            Some(PreviewTheme::Light) => tr(cx, M::Light),
            Some(PreviewTheme::Dark) => tr(cx, M::Dark),
            Some(PreviewTheme::System) => tr(cx, M::FollowSystemTheme),
            None => tr(cx, M::KeepOriginal),
        };
        const PAGE_SIZE: usize = 20;
        let pages = plan.profiles().len().div_ceil(PAGE_SIZE).max(1);
        let page = self.profiles.migration_page;
        div()
            .flex()
            .flex_col()
            .gap_2()
            .p_1()
            .child(div().text_sm().child(connection_text(
                cx,
                ConnectionText::MigrationPreview {
                    count: plan.profiles().len(),
                    skipped: plan.skipped(),
                    theme,
                },
            )))
            .child(div().text_xs().child(tr(cx, M::ImportTrustedOnly)))
            .child(
                div()
                    .flex()
                    .gap_1()
                    .child(
                        Button::new("import-legacy-confirm")
                            .small()
                            .primary()
                            .label(tr(cx, M::ConfirmImport))
                            .disabled(plan.profiles().is_empty() && plan.theme().is_none())
                            .on_click(cx.listener(|this, _, _, cx| this.confirm_migration(cx))),
                    )
                    .child(
                        Button::new("import-legacy-cancel")
                            .small()
                            .ghost()
                            .label(tr(cx, M::Cancel))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.profiles.migration = None;
                                cx.notify();
                            })),
                    ),
            )
            .when(pages > 1, |list| {
                list.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(
                            Button::new("import-legacy-prev")
                                .small()
                                .ghost()
                                .label(tr(cx, M::PreviousPage))
                                .disabled(page == 0)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.profiles.migration_page =
                                        this.profiles.migration_page.saturating_sub(1);
                                    cx.notify();
                                })),
                        )
                        .child(div().text_xs().child(format!("{} / {pages}", page + 1)))
                        .child(
                            Button::new("import-legacy-next")
                                .small()
                                .ghost()
                                .label(tr(cx, M::NextPage))
                                .disabled(page + 1 >= pages)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.profiles.migration_page =
                                        (this.profiles.migration_page + 1).min(pages - 1);
                                    cx.notify();
                                })),
                        ),
                )
            })
            .children(
                plan.profiles()
                    .iter()
                    .skip(page * PAGE_SIZE)
                    .take(PAGE_SIZE)
                    .map(|profile| {
                        div()
                            .text_xs()
                            .child(div().child(format!(
                                "{} · {}@{}{}",
                                profile.label,
                                profile.user,
                                profile.address,
                                profile_route_suffix_localized(profile, cx)
                            )))
                            .child(div().child(profile.host_key.clone()))
                            .children(profile.identity.iter().map(|path| {
                                div().child(connection_text(
                                    cx,
                                    ConnectionText::LocalKeyPath {
                                        path: &path.display().to_string(),
                                    },
                                ))
                            }))
                    }),
            )
    }

    pub(crate) fn render_profiles(&self, cx: &Context<Self>) -> AnyElement {
        let base = div()
            .id("native-profiles")
            .p_2()
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll();
        if let Some(panel) = self.render_ephemeral_proxy_draft(cx) {
            return base.child(panel).into_any_element();
        }
        if let Some(panel) = self.render_portable_backup(cx) {
            return base.child(panel).into_any_element();
        }
        if let Some(panel) = self.render_mobaxterm_import(cx) {
            return base.child(panel).into_any_element();
        }
        if self.profiles.choosing_migration {
            return base
                .child(div().text_sm().child(tr(cx, M::ReadingMigration)))
                .into_any_element();
        }
        if let Some(plan) = &self.profiles.migration {
            return base
                .child(self.render_migration(plan, cx))
                .into_any_element();
        }
        let base = base
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(110.))
                            .child(Input::new(&self.profiles.search).small()),
                    )
                    .child(
                        Button::new("profile-create")
                            .label(tr(cx, M::New))
                            .small()
                            .disabled(
                                self.profiles.store.is_none() || !self.profiles.selection_idle(),
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.edit_profile(None, window, cx)
                            })),
                    )
                    .child(
                        Button::new("profile-quick-start")
                            .small()
                            .label(tr(cx, M::TemporaryConnection))
                            .disabled(!self.can_quick_connect())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.begin_temporary(None, window, cx)
                            })),
                    )
                    .child(
                        Button::new("profile-import")
                            .label(tr(cx, M::MigrationJson))
                            .small()
                            .disabled(
                                self.profiles.store.is_none() || !self.profiles.selection_idle(),
                            )
                            .on_click(
                                cx.listener(|this, _, window, cx| {
                                    this.choose_migration(window, cx)
                                }),
                            ),
                    )
                    .child(self.mobaxterm_import_button(cx))
                    .child(self.portable_backup_buttons(cx)),
            )
            .children(
                self.profiles
                    .message
                    .iter()
                    .cloned()
                    .map(|message| div().py_2().text_sm().child(message)),
            );
        if let Some(draft) = &self.profiles.promote {
            let confirm = draft.ticket.clone();
            let cancel = confirm.clone();
            let profile = draft.source.profile();
            return base
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .p_1()
                        .child(div().text_sm().child(tr(cx, M::SaveTemporarySsh)))
                        .child(div().text_xs().child(format!(
                            "{}@{}{}",
                            profile.user,
                            profile.address,
                            profile_route_suffix_localized(profile, cx)
                        )))
                        .child(div().text_xs().child(profile.host_key.clone()))
                        .child(div().text_xs().child(tr(cx, M::SaveTemporaryExplanation)))
                        .child(Input::new(&draft.label).small())
                        .child(
                            div()
                                .flex()
                                .gap_1()
                                .child(
                                    Button::new("temp-promote-confirm")
                                        .small()
                                        .primary()
                                        .label(tr(cx, M::SaveOnly))
                                        .disabled(
                                            self.resolve_temporary(&draft.source, cx).is_none(),
                                        )
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.confirm_promote(&confirm, window, cx)
                                        })),
                                )
                                .child(
                                    Button::new("temp-promote-cancel")
                                        .small()
                                        .ghost()
                                        .label(tr(cx, M::Back))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            if this
                                                .profiles
                                                .promote
                                                .as_ref()
                                                .is_some_and(|d| Rc::ptr_eq(&cancel, &d.ticket))
                                            {
                                                this.invalidate_owner_transition(window);
                                                this.profiles.promote = None;
                                                this.profiles.message = None;
                                                cx.notify();
                                            }
                                        })),
                                ),
                        ),
                )
                .into_any_element();
        }
        if let Some(draft) = self.render_organizer_draft(cx) {
            return base.child(draft).into_any_element();
        }
        if let Some(form) = &self.profiles.form {
            let key_ticket = form.ticket.clone();
            let password_ticket = form.ticket.clone();
            let save_ticket = form.ticket.clone();
            let connect_ticket = form.ticket.clone();
            let cancel_ticket = form.ticket.clone();
            let editing = form.expected.is_some();
            let temporary = form.temporary;
            let imported = form.mobaxterm.is_some();
            let auth_selected = form
                .mobaxterm
                .as_ref()
                .is_none_or(|draft| draft.auth_selected());
            let temp_ticket = form.ticket.clone();
            let fields = div()
                .p_1()
                .flex()
                .flex_col()
                .gap_2()
                .when(temporary, |panel| {
                    panel
                        .child(div().text_sm().child(tr(cx, M::TemporarySshUnsaved)))
                        .child(div().text_xs().child(tr(cx, M::TrustedPinAndAuth)))
                })
                .when(form.duplicate.is_some(), |panel| {
                    panel.child(div().text_sm().child(tr(cx, M::DuplicateNewProfile)))
                })
                .children(
                    form.mobaxterm
                        .as_ref()
                        .map(|draft| draft.explanation(crate::localization::active(cx).effective)),
                )
                .children(form.group.as_ref().map(|path| {
                    div().text_xs().child(format!(
                        "{}: {}",
                        tr(cx, M::Group),
                        path.iter()
                            .map(|g| g.name.as_str())
                            .collect::<Vec<_>>()
                            .join(" / ")
                    ))
                }))
                .child(div().text_xs().child(tr(cx, M::SshAuthMethod)))
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .child(
                            Button::new("profile-auth-key")
                                .small()
                                .label(tr(cx, M::PrivateKey))
                                .when(
                                    auth_selected && form.auth == ProfileAuth::PrivateKey,
                                    Button::primary,
                                )
                                .disabled(form.vault_bound() || form.advanced_edit.is_some())
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.set_profile_auth(
                                        &key_ticket,
                                        ProfileAuth::PrivateKey,
                                        window,
                                        cx,
                                    );
                                })),
                        )
                        .child(
                            Button::new("profile-auth-password")
                                .small()
                                .label(tr(cx, M::OneTimePassword))
                                .when(
                                    auth_selected && form.auth == ProfileAuth::Password,
                                    Button::primary,
                                )
                                .disabled(
                                    form.jump.is_some()
                                        || form.vault_bound()
                                        || form.advanced_edit.is_some(),
                                )
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.set_profile_auth(
                                        &password_ticket,
                                        ProfileAuth::Password,
                                        window,
                                        cx,
                                    );
                                })),
                        ),
                )
                .child(div().text_xs().child(if imported {
                    tr(cx, M::ImportedDirectRoute)
                } else {
                    tr(cx, M::SshConnectionRoute)
                }))
                .children(form.jump.as_ref().map(|choice| {
                    let id = choice.id().clone();
                    let detach = form.ticket.clone();
                    let choice_ticket = form.jump_picker_ticket.clone();
                    let description = match choice {
                        JumpChoice::Selected(parent) => connection_text(
                            cx,
                            ConnectionText::JumpSelected {
                                label: &parent.profile.label.escape_debug().to_string(),
                                user: &parent.profile.user.escape_debug().to_string(),
                                address: &parent.profile.address.escape_debug().to_string(),
                                id: id.as_str(),
                            },
                        ),
                        JumpChoice::Unresolved(_) => {
                            connection_text(cx, ConnectionText::JumpUnresolved { id: id.as_str() })
                        }
                    };
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(div().text_xs().child(description))
                        .child(
                            Button::new("profile-jump-detach")
                                .small()
                                .label(tr(cx, M::DetachJump))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.detach_jump_parent(
                                        &detach,
                                        &id,
                                        &choice_ticket,
                                        window,
                                        cx,
                                    )
                                })),
                        )
                }))
                .when(form.can_choose_jump(), |panel| {
                    let toggle = form.ticket.clone();
                    panel.child(
                        Button::new("profile-jump-picker")
                            .small()
                            .ghost()
                            .label(if form.jump_picker {
                                tr(cx, M::CloseJumpPicker)
                            } else {
                                tr(cx, M::ChooseSavedJump)
                            })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.toggle_jump_picker(&toggle, window, cx)
                            })),
                    )
                })
                .when(form.can_choose_jump() && form.jump_picker, |panel| {
                    let profile = form.profile(cx);
                    let target = form.expected.as_ref().map(|r| &r.id);
                    let rows = self
                        .profiles
                        .store
                        .as_ref()
                        .map(|store| store.search_records(""))
                        .unwrap_or_default();
                    let candidates: Vec<_> = rows
                        .into_iter()
                        .filter(|parent| eligible_jump_parent(parent, target, &profile))
                        .collect();
                    panel.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(div().text_xs().child(tr(cx, M::JumpEligibleOnly)))
                            .when(candidates.is_empty(), |row| {
                                row.child(div().text_xs().child(tr(cx, M::NoEligibleSaved)))
                            })
                            .children(candidates.into_iter().map(|row| {
                                let parent = row.clone();
                                let ticket = form.ticket.clone();
                                let picker = form.jump_picker_ticket.clone();
                                Button::new(format!("profile-jump-parent-{}", row.id.as_str()))
                                    .small()
                                    .ghost()
                                    .label(format!(
                                        "{} · {}@{}",
                                        row.profile.label.escape_debug(),
                                        row.profile.user.escape_debug(),
                                        row.profile.address.escape_debug()
                                    ))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.choose_jump_parent(
                                            &ticket, &picker, &parent, window, cx,
                                        )
                                    }))
                            })),
                    )
                })
                .when(
                    !imported && form.jump_profile_id().is_none() && !form.vault_bound(),
                    |panel| {
                        panel.child(
                            div().flex().gap_1().children(
                                [
                                    (None, tr(cx, M::Direct)),
                                    (Some(ProxyKind::HttpConnect), "HTTP CONNECT"),
                                    (Some(ProxyKind::Socks5), "SOCKS5"),
                                ]
                                .into_iter()
                                .enumerate()
                                .map(|(i, (kind, label))| {
                                    let ticket = form.ticket.clone();
                                    Button::new(("profile-route", i))
                                        .small()
                                        .label(label)
                                        .when(form.proxy_kind == kind, Button::primary)
                                        .disabled(
                                            form.advanced.is_some() || form.advanced_edit.is_some(),
                                        )
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.set_profile_proxy(&ticket, kind, window, cx)
                                        }))
                                }),
                            ),
                        )
                    },
                )
                .children(form.proxy_kind.map(|_| {
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(div().text_xs().child(tr(cx, M::ProxyAuthMethod)))
                        .child(
                            div().flex().gap_1().children(
                                [
                                    (ProxyAuthMode::NoAuth, tr(cx, M::NoAuth)),
                                    (ProxyAuthMode::UserPassword, tr(cx, M::OneTimeUserPassword)),
                                ]
                                .into_iter()
                                .enumerate()
                                .map(|(i, (mode, label))| {
                                    let ticket = form.ticket.clone();
                                    Button::new(("profile-proxy-auth", i))
                                        .small()
                                        .label(label)
                                        .when(form.proxy_auth_mode == mode, Button::primary)
                                        .disabled(
                                            form.advanced.is_some() || form.advanced_edit.is_some(),
                                        )
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.set_profile_proxy_auth_mode(
                                                &ticket, mode, window, cx,
                                            )
                                        }))
                                }),
                            ),
                        )
                        .child(div().text_xs().child(
                            if form.proxy_auth_mode == ProxyAuthMode::UserPassword {
                                tr(cx, M::ProxyCredentialPolicy)
                            } else {
                                tr(cx, M::ProxyNoAuthPolicy)
                            },
                        ))
                }))
                .children(
                    form.fields
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| {
                            (*i != 3 || (auth_selected && form.auth == ProfileAuth::PrivateKey))
                                && (*i != 6 || form.proxy_kind.is_some())
                        })
                        .map(|(i, field)| {
                            div()
                                .child(div().text_xs().child(tr(cx, FIELDS[i])))
                                .child(Input::new(field).small())
                        }),
                )
                .when(!temporary && !imported, |panel| {
                    panel.child(self.render_advanced_editor(form, cx))
                })
                .when(
                    !imported
                        && form.jump_profile_id().is_none()
                        && !form.vault_bound()
                        && form.advanced_edit.is_none(),
                    |panel| panel.child(self.render_profile_test(form, cx)),
                )
                .child(div().text_xs().child(if form.vault_bound() {
                    tr(cx, M::VaultBoundPolicy)
                } else if form.auth == ProfileAuth::Password {
                    tr(cx, M::TrustedPinPasswordPolicy)
                } else {
                    tr(cx, M::TrustedPinKeyPolicy)
                }))
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .when(!temporary, |row| {
                            row.child(
                                Button::new("profile-save")
                                    .label(tr(cx, M::SaveOnly))
                                    .small()
                                    .when(editing || imported, Button::primary)
                                    .disabled(
                                        (imported && !auth_selected)
                                            || form.advanced_edit.is_some(),
                                    )
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.save_profile(&save_ticket, false, window, cx)
                                    })),
                            )
                            .when(!imported, |row| {
                                row.child(
                                    Button::new("profile-save-open")
                                        .label(if editing {
                                            tr(cx, M::SaveAndNewConnection)
                                        } else {
                                            tr(cx, M::SaveAndConnect)
                                        })
                                        .small()
                                        .when(!editing, Button::primary)
                                        .disabled(
                                            !self.allows_open_connection()
                                                || form.jump_profile_id().is_some()
                                                || form.vault_bound()
                                                || form.advanced_edit.is_some(),
                                        )
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.save_profile(&connect_ticket, true, window, cx)
                                        })),
                                )
                            })
                        })
                        .when(temporary, |row| {
                            row.child(
                                Button::new("profile-temp-connect")
                                    .small()
                                    .primary()
                                    .label(tr(cx, M::ConnectWithoutSaving))
                                    .disabled(!self.allows_open_connection())
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.launch_temporary(&temp_ticket, window, cx)
                                    })),
                            )
                        })
                        .child(
                            Button::new("profile-form-cancel")
                                .label(tr(cx, M::Back))
                                .small()
                                .ghost()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if this.profiles.form.as_ref().is_some_and(|form| {
                                        Rc::ptr_eq(&form.ticket, &cancel_ticket)
                                    }) {
                                        this.invalidate_owner_transition(window);
                                        this.invalidate_profile_test(window, cx);
                                        this.profiles.form = None;
                                        this.profiles.message = None;
                                        cx.notify();
                                    }
                                })),
                        ),
                );
            return base.child(fields).into_any_element();
        }
        let query = self.profiles.search.read(cx).value();
        let rows = self
            .profiles
            .store
            .as_ref()
            .map(|store| store.search_records(&query))
            .unwrap_or_default();
        let mut base = base;
        if self.profiles.split.is_none() {
            if self.temporary_ticket(cx).is_some() {
                base = base.child(
                    Button::new("temp-promote-start")
                        .small()
                        .label(tr(cx, M::SaveTemporary))
                        .disabled(self.profiles.store.is_none() || !self.profiles.selection_idle())
                        .on_click(
                            cx.listener(|this, _, window, cx| this.begin_promote(window, cx)),
                        ),
                );
            }
            if offer_quick(&query, rows.len()) {
                match parse_quick(&query) {
                    Ok(target) => {
                        let display = target.user.as_ref().map_or_else(
                            || target.address.clone(),
                            |user| format!("{user}@{}", target.address),
                        );
                        base = base.child(
                            Button::new("profile-quick-candidate")
                                .small()
                                .ghost()
                                .label(format!("{}: {display}", tr(cx, M::TemporarySsh)))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.begin_temporary_candidate(&target, window, cx)
                                })),
                        );
                    }
                    Err(QuickError::Password) => {
                        base = base.child(
                            Button::new("profile-quick-password-refused")
                                .small()
                                .ghost()
                                .label(tr(cx, M::ClearPasswordAddress))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.clear_password_query(window, cx)
                                })),
                        )
                    }
                    Err(_) => {}
                }
            }
        }
        let base =
            if let Some(draft) = &self.profiles.split {
                let expected = draft.selected.clone();
                let confirm_ticket = draft.ticket.clone();
                let cancel_ticket = draft.ticket.clone();
                let count = draft.mode.count();
                base.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(match draft.mode {
                            SplitMode::Pair => tr(cx, M::ChoosePair),
                            SplitMode::Quad => tr(cx, M::ChooseQuad),
                        })
                        .children(PANE_LABELS[..count].iter().enumerate().map(|(i, label)| {
                            div().text_sm().truncate().child(format!(
                                "{label}：{}",
                                draft
                                    .selected
                                    .get(i)
                                    .map_or(tr(cx, M::Unselected), |p| p.profile.label.as_str())
                            ))
                        }))
                        .child(
                            Button::new("profile-split-confirm")
                                .small()
                                .label(match draft.mode {
                                    SplitMode::Pair if draft.uses_parked_review() => {
                                        tr(cx, M::MixedOpenPair)
                                    }
                                    SplitMode::Quad if draft.uses_parked_review() => {
                                        tr(cx, M::MixedOpenQuad)
                                    }
                                    SplitMode::Pair => tr(cx, M::ConnectPair),
                                    SplitMode::Quad => tr(cx, M::ConnectQuad),
                                })
                                .disabled(!draft.confirmation_ready(self.can_choose_split()))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_profile_split(&confirm_ticket, &expected, window, cx);
                                })),
                        )
                        .child(
                            Button::new("profile-split-cancel")
                                .small()
                                .ghost()
                                .label(tr(cx, M::Cancel))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if this.profiles.split.as_ref().is_some_and(|draft| {
                                        Rc::ptr_eq(&draft.ticket, &cancel_ticket)
                                    }) {
                                        this.invalidate_owner_transition(window);
                                        this.profiles.clear_split_selection();
                                        cx.notify();
                                    }
                                })),
                        ),
                )
            } else {
                base.child(
                    div().flex().gap_1().children(
                        [
                            (SplitMode::Pair, "profile-split-start", tr(cx, M::PairPanes)),
                            (SplitMode::Quad, "profile-quad-start", tr(cx, M::QuadPanes)),
                        ]
                        .into_iter()
                        .map(|(mode, id, label)| {
                            Button::new(id)
                                .small()
                                .ghost()
                                .label(label)
                                .disabled(!self.can_choose_split() || self.profiles.store.is_none())
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if this.can_choose_split()
                                        && this.profiles.split.is_none()
                                        && this.profiles.store.is_some()
                                    {
                                        this.invalidate_owner_transition(window);
                                        this.profiles.pending_delete = None;
                                        this.profiles.message = None;
                                        this.profiles.invalidate_organizer_drag();
                                        this.profiles.split = Some(SplitDraft {
                                            mode,
                                            ticket: Rc::new(()),
                                            selected: Vec::new(),
                                        });
                                        cx.notify();
                                    }
                                }))
                        }),
                    ),
                )
            };
        if self.profiles.split.is_none() {
            return base
                .child(self.render_organizer(&query, &rows, cx))
                .into_any_element();
        }
        let empty = if query.is_empty() {
            tr(cx, M::NoSavedConnections)
        } else {
            tr(cx, M::NoMatchingConnections)
        };
        base.child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .py_2()
                .when(rows.is_empty(), |this| {
                    this.child(div().text_sm().child(empty))
                })
                .children(rows.iter().enumerate().map(|(index, profile)| {
                    if let Some(draft) = &self.profiles.split {
                        let selected = (*profile).clone();
                        let ticket = draft.ticket.clone();
                        let flag = draft.selected.iter().position(|item| item.id == profile.id);
                        let label = match flag {
                            Some(i) => format!("{} · {}", PANE_LABELS[i], profile.profile.label),
                            None => profile.profile.label.clone(),
                        };
                        return div().child(
                            Button::new(("profile-split-choice", index))
                                .small()
                                .label(if profile.profile.advanced_options().is_some() {
                                    format!("{label} · {}", tr(cx, M::MixedAdvancedBadge))
                                } else {
                                    label
                                })
                                .disabled(
                                    (flag.is_none() && draft.selected.len() == draft.mode.count())
                                        || !self.can_choose_split(),
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.choose_split_profile(&ticket, &selected, cx)
                                })),
                        );
                    }
                    div()
                })),
        )
        .into_any_element()
    }
}

#[cfg(test)]
mod split_draft_tests {
    use super::{
        JumpChoice, Profile, ProfileAuth, ProfileStore, Rc, SplitDraft, SplitMode,
        eligible_jump_parent, preserved_jump_id, verify_jump_choice,
    };

    #[test]
    fn mixed_pair_and_quad_picker_requires_exact_ticket_order_and_direct_rows() {
        use session_core::{ssh_advanced::AdvancedOptions, terminal_encoding::TerminalEncoding};
        let temp = tempfile::tempdir().unwrap();
        let mut store = ProfileStore::at(temp.path().join("profiles.json")).unwrap();
        let rows = [0, 1, 2, 3].map(|index| {
            let advanced = index % 2 == 1;
            let id = store
                .insert_with_id(Profile {
                    label: format!("fixture-{index}"),
                    address: "fixture.invalid:22".into(),
                    user: "fixture".into(),
                    auth: ProfileAuth::Password,
                    identity: None,
                    host_key: session_core::Fingerprint::Sha256([3; 32]).to_string(),
                    proxy: None,
                    jump_profile_id: None,
                    vault_password_ref: None,
                    advanced: advanced.then(|| {
                        Box::new(
                            AdvancedOptions::new(30_000, 45_000, 20_000, TerminalEncoding::Utf8)
                                .unwrap(),
                        )
                    }),
                    initial_dir: None,
                })
                .unwrap();
            store.get_by_id(&id).unwrap().clone()
        });
        let ticket = Rc::new(());
        let draft = SplitDraft {
            mode: SplitMode::Pair,
            ticket: ticket.clone(),
            selected: rows[..2].to_vec(),
        };
        assert!(draft.uses_parked_review());
        assert!(draft.confirmation_ready(true));
        assert!(!draft.confirmation_ready(false));
        assert!(draft.matches(&ticket, &rows[..2]));
        assert!(!draft.matches(&Rc::new(()), &rows[..2]));
        assert!(!draft.matches(&ticket, &[rows[1].clone(), rows[0].clone()]));
        let plan = store.review_mixed_saved_layout(&rows[..2]).unwrap();
        assert!(plan.slots()[0].row() == &rows[0]);
        assert!(plan.slots()[1].row() == &rows[1]);
        assert_eq!(plan.slots()[0].slot(), 0);
        assert_eq!(plan.slots()[1].slot(), 1);
        assert_eq!(plan.slots()[0].layout_id(), plan.slots()[1].layout_id());
        assert!(
            store
                .review_mixed_saved_layout(&[rows[0].clone(), rows[0].clone()])
                .is_err()
        );

        let quad = SplitDraft {
            mode: SplitMode::Quad,
            ticket: ticket.clone(),
            selected: rows.to_vec(),
        };
        assert!(quad.uses_parked_review());
        assert!(quad.confirmation_ready(true));
        assert!(!quad.confirmation_ready(false));
        assert!(quad.matches(&ticket, &rows));
        assert!(!quad.matches(&ticket, &rows[..2]));
        let mut reordered = rows.clone();
        reordered.swap(2, 3);
        assert!(!quad.matches(&ticket, &reordered));
        let plan = store.review_mixed_saved_layout(&rows).unwrap();
        for (index, slot) in plan.slots().iter().enumerate() {
            assert!(slot.row() == &rows[index]);
            assert_eq!(slot.slot(), index);
            assert_eq!(slot.count(), 4);
            assert_eq!(slot.layout_id(), plan.slots()[0].layout_id());
        }
    }

    #[test]
    fn split_confirmation_rejects_stale_mode_order_and_reopened_picker() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = ProfileStore::at(temp.path().join("profiles.json")).unwrap();
        let rows = ["a", "b", "c", "d"].map(|label| {
            let profile = Profile {
                label: label.into(),
                address: "fixture.invalid:22".into(),
                user: "fixture".into(),
                auth: ProfileAuth::Password,
                identity: None,
                host_key: session_core::Fingerprint::Sha256([7; 32]).to_string(),
                proxy: None,
                jump_profile_id: None,
                vault_password_ref: None,
                advanced: None,
                initial_dir: None,
            };
            let id = store.insert_with_id(profile).unwrap();
            store.get_by_id(&id).unwrap().clone()
        });
        let ticket = Rc::new(());
        let draft = SplitDraft {
            mode: SplitMode::Quad,
            ticket: ticket.clone(),
            selected: rows.to_vec(),
        };
        assert!(draft.matches(&ticket, &rows));
        assert!(!draft.matches(&ticket, &rows[..2]));
        assert!(!draft.matches(&Rc::new(()), &rows));
        let mut swapped = rows;
        swapped.swap(2, 3);
        assert!(!draft.matches(&ticket, &swapped));
    }
    #[test]
    fn edit_and_duplicate_preserve_saved_jump_reference() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = ProfileStore::at(temp.path().join("profiles.json")).unwrap();
        let id = store
            .insert_with_id(Profile {
                label: "parent".into(),
                address: "fixture.invalid:22".into(),
                user: "fixture".into(),
                auth: ProfileAuth::PrivateKey,
                identity: Some(std::env::temp_dir().join("synthetic-key")),
                host_key: session_core::Fingerprint::Sha256([7; 32]).to_string(),
                proxy: None,
                jump_profile_id: None,
                vault_password_ref: None,
                advanced: None,
                initial_dir: None,
            })
            .unwrap();
        let parent = store.get_by_id(&id).unwrap().clone();
        let mut p = parent.profile.clone();
        p.label = "target".into();
        p.address = "target.invalid:22".into();
        p.jump_profile_id = Some(Box::new(id.clone()));
        let target_id = store.insert_with_id(p).unwrap();
        let target = store.get_by_id(&target_id).unwrap();
        assert_eq!(preserved_jump_id(Some(target), None), Some(id.clone()));
        assert_eq!(preserved_jump_id(None, Some(target)), Some(id));
        assert!(preserved_jump_id(None, None).is_none());
        assert!(preserved_jump_id(Some(&parent), None).is_none());
    }
    #[test]
    fn explicit_parent_choice_is_exact_and_unresolved_or_stale_never_saves() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("profiles.json");
        let mut store = ProfileStore::at(path.clone()).unwrap();
        let id = store
            .insert_with_id(Profile {
                label: "parent".into(),
                address: "parent.invalid:22".into(),
                user: "fixture".into(),
                auth: ProfileAuth::PrivateKey,
                identity: Some(std::env::temp_dir().join("synthetic-key")),
                host_key: session_core::Fingerprint::Sha256([7; 32]).to_string(),
                proxy: None,
                jump_profile_id: None,
                vault_password_ref: None,
                advanced: None,
                initial_dir: None,
            })
            .unwrap();
        let parent = store.get_by_id(&id).unwrap().clone();
        let mut target = parent.profile.clone();
        target.label = "target".into();
        target.address = "target.invalid:22".into();
        assert!(eligible_jump_parent(&parent, None, &target));
        assert!(!eligible_jump_parent(&parent, Some(&id), &target));
        let mut password = target.clone();
        password.auth = ProfileAuth::Password;
        password.identity = None;
        assert!(!eligible_jump_parent(&parent, None, &password));
        target.jump_profile_id = Some(Box::new(id.clone()));
        let selected = JumpChoice::Selected(Box::new(parent.clone()));
        assert!(verify_jump_choice(&store, Some(&selected), None, &target).is_ok());
        assert!(
            verify_jump_choice(
                &store,
                Some(&JumpChoice::Unresolved(id.clone())),
                None,
                &target
            )
            .is_err()
        );
        assert!(verify_jump_choice(&store, None, None, &target).is_err());
        // Edit the parent on a separate catalog owner; exact frozen choice must fail.
        let mut other = ProfileStore::at(path).unwrap();
        let mut edited = parent.profile.clone();
        edited.user = "edited".into();
        other.save(&parent, edited).unwrap();
        assert!(verify_jump_choice(&store, Some(&selected), None, &target).is_err());
        target.jump_profile_id = None;
        assert!(verify_jump_choice(&store, None, None, &target).is_ok());
    }
}
