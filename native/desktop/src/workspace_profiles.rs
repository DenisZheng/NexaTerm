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
        PreviewTheme, Profile, ProfileAuth, ProfileId, ProfileStore, SavedProfile, quad_targets,
        split_targets,
    },
};

use crate::workspace::Workspace;
mod organizer_ui;
use organizer_ui::OrganizerUi;

pub(crate) struct Profiles {
    store: Option<ProfileStore>,
    search: Entity<InputState>,
    form: Option<Form>,
    message: Option<String>,
    pending_delete: Option<SavedProfile>,
    migration: Option<Migration>,
    choosing_migration: bool,
    migration_page: usize,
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
    fn matches(&self, ticket: &Rc<()>, expected: &[SavedProfile]) -> bool {
        Rc::ptr_eq(&self.ticket, ticket)
            && expected.len() == self.mode.count()
            && self.selected.as_slice() == expected
    }
}

struct Form {
    fields: [Entity<InputState>; 6],
    expected: Option<SavedProfile>,
    duplicate: Option<SavedProfile>,
    ticket: Rc<()>,
    auth: ProfileAuth,
    group: Option<Vec<session_core::profiles::Group>>,
}

const FIELDS: [&str; 6] = [
    "连接名称",
    "地址:端口",
    "用户名",
    "私钥文件路径",
    "主机 SHA256 指纹",
    "远程 Files 首开目录（可选）",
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
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("搜索连接"));
        cx.subscribe(&search, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.profiles.pending_delete = None;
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
            message,
            pending_delete: None,
            migration: None,
            choosing_migration: false,
            migration_page: 0,
            split: None,
            organizer_ui: OrganizerUi::default(),
        }
    }

    pub(crate) fn clear_split_selection(&mut self) {
        self.split = None;
    }

    pub(crate) fn available_for_grow(&self) -> bool {
        self.store.is_some() && self.selection_idle()
    }

    pub(crate) fn selection_idle(&self) -> bool {
        self.form.is_none()
            && self.migration.is_none()
            && !self.choosing_migration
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
        self.form.is_some() || !self.organizer_ui.idle()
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
            self.profiles.message = Some("配置已变化，请重新选择。".into());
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
            ]
        });
        let auth = profile.map(|p| p.auth).unwrap_or_default();
        let fields = values
            .unwrap_or_default()
            .into_iter()
            .map(|value| cx.new(|cx| InputState::new(window, cx).default_value(value)))
            .collect::<Vec<_>>()
            .try_into()
            .expect("固定六个表单字段");
        self.profiles.form = Some(Form {
            fields,
            expected: expected.cloned(),
            duplicate: None,
            ticket: Rc::new(()),
            auth,
            group: None,
        });
        self.profiles.pending_delete = None;
        self.profiles.message = None;
        cx.notify();
    }

    fn set_profile_auth(&mut self, ticket: &Rc<()>, auth: ProfileAuth, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.profiles.form
            && Rc::ptr_eq(&form.ticket, ticket)
        {
            form.auth = auth;
            self.profiles.message = None;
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
        let (Some(store), Some(form)) = (&mut self.profiles.store, &self.profiles.form) else {
            return;
        };
        if !Rc::ptr_eq(&form.ticket, ticket) {
            return;
        }
        let [label, address, user, identity, host_key, initial_dir] = form
            .fields
            .each_ref()
            .map(|field| field.read(cx).value().to_string());
        let label = label.trim().to_owned();
        let profile = Profile {
            label,
            address: address.trim().into(),
            user: user.trim().into(),
            auth: form.auth,
            identity: (form.auth == ProfileAuth::PrivateKey).then(|| PathBuf::from(identity)),
            host_key: host_key.trim().into(),
            initial_dir: (!initial_dir.is_empty()).then_some(initial_dir),
        };
        let result = profile.target().and_then(|target| {
            let id = if let Some(expected) = &form.expected {
                store.save(expected, profile.clone())?;
                expected.id.clone()
            } else if let Some(source) = &form.duplicate {
                store.duplicate_in_group(source, form.group.as_deref(), profile.clone())?
            } else {
                store.insert_in_group(profile.clone(), form.group.as_deref())?
            };
            Ok((target, store.get_by_id(&id).expect("saved profile").clone()))
        });
        match result {
            Ok((target, saved)) => {
                self.profiles.form = None;
                self.profiles.message = Some("连接配置已保存。".into());
                if connect {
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
            && self.profiles.migration.is_none()
            && !self.profiles.choosing_migration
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
            self.profiles.message = Some("配置已变化，请重新选择。".into());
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
        let Some(store) = &self.profiles.store else {
            return;
        };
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

    fn open_profile(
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
            self.profiles.message = Some("配置已变化，请重新选择。".into());
            cx.notify();
            return;
        }
        self.profiles.pending_delete = None;
        let profile = &expected.profile;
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
        if self.profiles.current_profile(&expected.id) != Some(expected) {
            self.profiles.pending_delete = None;
            self.profiles.message = Some("配置已变化，请重新选择。".into());
        } else if self.profiles.pending_delete.as_ref() == Some(expected) {
            if let Some(store) = &mut self.profiles.store {
                self.profiles.message = Some(match store.remove(expected) {
                    Ok(()) => "配置已删除，已打开的终端保持连接。".into(),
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
        if !self.profiles.organizer_ui.idle()
            || self.profiles.store.is_none()
            || self.profiles.split.is_some()
            || self.profiles.form.is_some()
            || self.profiles.choosing_migration
            || self.profiles.migration.is_some()
        {
            return;
        }
        self.profiles.pending_delete = None;
        self.profiles.choosing_migration = true;
        self.profiles.migration_page = 0;
        self.profiles.message = None;
        let selected = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("选择从已备份的 NexaTerm 导出的迁移 JSON".into()),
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
                        this.profiles.message =
                            Some("无法读取迁移文件。请确认选择的是受支持的迁移 JSON。".into());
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
            Some(PreviewTheme::Light) => "浅色",
            Some(PreviewTheme::Dark) => "深色",
            Some(PreviewTheme::System) => "跟随系统",
            None => "保持原样",
        };
        const PAGE_SIZE: usize = 20;
        let pages = plan.profiles().len().div_ceil(PAGE_SIZE).max(1);
        let page = self.profiles.migration_page;
        div().flex().flex_col().gap_2().p_1()
            .child(div().text_sm().child(format!("可导入 {} 条；跳过 {} 条；外观：{theme}。", plan.profiles().len(), plan.skipped())))
            .child(div().text_xs().child("请仅导入可信备份。不会覆盖同名连接或自动登录；含跳板、代理、密码或不明确主机密钥的条目会跳过。"))
            .child(div().flex().gap_1()
                .child(Button::new("import-legacy-confirm").small().primary().label("确认导入")
                    .disabled(plan.profiles().is_empty() && plan.theme().is_none())
                    .on_click(cx.listener(|this, _, _, cx| this.confirm_migration(cx))))
                .child(Button::new("import-legacy-cancel").small().ghost().label("取消")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.profiles.migration = None;
                        cx.notify();
                    }))))
            .when(pages > 1, |list| list.child(div().flex().items_center().gap_1()
                .child(Button::new("import-legacy-prev").small().ghost().label("上一页").disabled(page == 0)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.profiles.migration_page = this.profiles.migration_page.saturating_sub(1);
                        cx.notify();
                    })))
                .child(div().text_xs().child(format!("{} / {pages}", page + 1)))
                .child(Button::new("import-legacy-next").small().ghost().label("下一页").disabled(page + 1 >= pages)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.profiles.migration_page = (this.profiles.migration_page + 1).min(pages - 1);
                        cx.notify();
                    })))))
            .children(plan.profiles().iter().skip(page * PAGE_SIZE).take(PAGE_SIZE).map(|profile| {
                div().text_xs()
                    .child(div().child(format!("{} · {}@{}", profile.label, profile.user, profile.address)))
                    .child(div().child(profile.host_key.clone()))
                    .children(profile.identity.iter().map(|path| div().child(format!("本地私钥路径：{}", path.display()))))
            }))
    }

    pub(crate) fn render_profiles(&self, cx: &Context<Self>) -> AnyElement {
        let base = div()
            .id("native-profiles")
            .p_2()
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll();
        if self.profiles.choosing_migration {
            return base
                .child(div().text_sm().child("正在读取迁移文件…"))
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
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&self.profiles.search).small()),
                    )
                    .child(
                        Button::new("profile-create")
                            .label("新建")
                            .small()
                            .disabled(
                                self.profiles.store.is_none()
                                    || self.profiles.form.is_some()
                                    || self.profiles.split.is_some()
                                    || !self.profiles.organizer_ui.idle(),
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.edit_profile(None, window, cx)
                            })),
                    )
                    .child(
                        Button::new("profile-import")
                            .label("导入…")
                            .small()
                            .disabled(
                                self.profiles.store.is_none()
                                    || self.profiles.form.is_some()
                                    || self.profiles.split.is_some()
                                    || !self.profiles.organizer_ui.idle(),
                            )
                            .on_click(
                                cx.listener(|this, _, window, cx| {
                                    this.choose_migration(window, cx)
                                }),
                            ),
                    ),
            )
            .children(
                self.profiles
                    .message
                    .iter()
                    .cloned()
                    .map(|message| div().py_2().text_sm().child(message)),
            );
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
            let fields = div()
                .p_1()
                .flex()
                .flex_col()
                .gap_2()
                .when(form.duplicate.is_some(), |panel| panel.child(div().text_sm().child("复制连接（新配置）")))
                .children(form.group.as_ref().map(|path| div().text_xs().child(format!("分组：{}", path.iter().map(|g| g.name.as_str()).collect::<Vec<_>>().join(" / ")))))
                .child(div().text_xs().child("SSH 认证方式"))
                .child(
                    div().flex().gap_1()
                        .child(Button::new("profile-auth-key").small().label("私钥")
                            .when(form.auth == ProfileAuth::PrivateKey, Button::primary)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_profile_auth(&key_ticket, ProfileAuth::PrivateKey, cx);
                            })))
                        .child(Button::new("profile-auth-password").small().label("单次密码")
                            .when(form.auth == ProfileAuth::Password, Button::primary)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_profile_auth(&password_ticket, ProfileAuth::Password, cx);
                            }))),
                )
                .children(form.fields.iter().enumerate().filter(|(i, _)| *i != 3 || form.auth == ProfileAuth::PrivateKey).map(|(i, field)| {
                    div()
                        .child(div().text_xs().child(FIELDS[i]))
                        .child(Input::new(field).small())
                }))
                .child(div().text_xs().child(
                    if form.auth == ProfileAuth::Password {
                        "从可信渠道取得主机指纹。仅保存认证方式；每次连接均需输入密码，当前不支持键盘交互或额外验证。"
                    } else {
                        "从可信渠道取得主机指纹。预览仅保存私钥路径，终端仍由登录 shell 决定起始目录。"
                    },
                ))
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .child(
                            Button::new("profile-save")
                                .label("仅保存")
                                .small()
                                .when(editing, Button::primary)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.save_profile(&save_ticket, false, window, cx)
                                })),
                        )
                        .child(
                            Button::new("profile-save-open")
                                .label(if editing {
                                    "保存并新建连接"
                                } else {
                                    "保存并连接"
                                })
                                .small()
                                .when(!editing, Button::primary)
                                .disabled(!self.allows_open_connection())
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.save_profile(&connect_ticket, true, window, cx)
                                })),
                        )
                        .child(
                            Button::new("profile-form-cancel")
                                .label("返回")
                                .small()
                                .ghost()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if this.profiles.form.as_ref().is_some_and(|form| Rc::ptr_eq(&form.ticket, &cancel_ticket)) {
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
                            SplitMode::Pair => "依次选择窗格 A、B 的连接配置。",
                            SplitMode::Quad => "依次选择左上 A、右上 B、左下 C、右下 D。",
                        })
                        .children(PANE_LABELS[..count].iter().enumerate().map(|(i, label)| {
                            div().text_sm().truncate().child(format!(
                                "{label}：{}",
                                draft
                                    .selected
                                    .get(i)
                                    .map_or("未选择", |p| p.profile.label.as_str())
                            ))
                        }))
                        .child(
                            Button::new("profile-split-confirm")
                                .small()
                                .label(match draft.mode {
                                    SplitMode::Pair => "连接双窗格",
                                    SplitMode::Quad => "连接四窗格",
                                })
                                .disabled(expected.len() != count || !self.can_choose_split())
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_profile_split(&confirm_ticket, &expected, window, cx);
                                })),
                        )
                        .child(
                            Button::new("profile-split-cancel")
                                .small()
                                .ghost()
                                .label("取消")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if this.profiles.split.as_ref().is_some_and(|draft| {
                                        Rc::ptr_eq(&draft.ticket, &cancel_ticket)
                                    }) {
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
                            (SplitMode::Pair, "profile-split-start", "双窗格…"),
                            (SplitMode::Quad, "profile-quad-start", "四窗格…"),
                        ]
                        .into_iter()
                        .map(|(mode, id, label)| {
                            Button::new(id)
                                .small()
                                .ghost()
                                .label(label)
                                .disabled(!self.can_choose_split() || self.profiles.store.is_none())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if this.can_choose_split()
                                        && this.profiles.split.is_none()
                                        && this.profiles.store.is_some()
                                    {
                                        this.profiles.pending_delete = None;
                                        this.profiles.message = None;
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
            "还没有保存的连接。"
        } else {
            "没有符合搜索的连接。"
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
                                .label(label)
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
    use super::{Profile, ProfileAuth, ProfileStore, Rc, SplitDraft, SplitMode};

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
}
