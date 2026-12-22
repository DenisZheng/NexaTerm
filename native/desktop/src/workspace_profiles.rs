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
    profiles::{PreviewTheme, Profile, ProfileAuth, ProfileStore, quad_targets, split_targets},
};

use crate::workspace::Workspace;

pub(crate) struct Profiles {
    store: Option<ProfileStore>,
    search: Entity<InputState>,
    form: Option<Form>,
    message: Option<String>,
    pending_delete: Option<String>,
    migration: Option<Migration>,
    choosing_migration: bool,
    migration_page: usize,
    split: Option<SplitDraft>,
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
    selected: Vec<Profile>,
}

impl SplitDraft {
    fn matches(&self, ticket: &Rc<()>, expected: &[Profile]) -> bool {
        Rc::ptr_eq(&self.ticket, ticket)
            && expected.len() == self.mode.count()
            && self.selected.as_slice() == expected
    }
}

struct Form {
    fields: [Entity<InputState>; 6],
    editing: bool,
    auth: ProfileAuth,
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
    }

    pub(crate) fn grow_search(&self) -> &Entity<InputState> {
        &self.search
    }

    pub(crate) fn grow_profiles(&self, cx: &App) -> Vec<&Profile> {
        self.store
            .as_ref()
            .map(|store| store.search(&self.search.read(cx).value()))
            .unwrap_or_default()
    }

    pub(crate) fn current_profile(&self, label: &str) -> Option<&Profile> {
        self.store.as_ref()?.get(label)
    }

    pub(crate) fn editing(&self) -> bool {
        self.form.is_some()
    }
}

impl Workspace {
    fn edit_profile(&mut self, label: Option<&str>, window: &mut Window, cx: &mut Context<Self>) {
        if self.profiles.split.is_some() {
            return;
        }
        let profile = label.and_then(|label| self.profiles.store.as_ref()?.get(label));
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
        let editing = values.is_some();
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
            editing,
            auth,
        });
        self.profiles.pending_delete = None;
        self.profiles.message = None;
        cx.notify();
    }

    fn set_profile_auth(&mut self, auth: ProfileAuth, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.profiles.form {
            form.auth = auth;
            self.profiles.message = None;
            cx.notify();
        }
    }

    fn save_profile(&mut self, connect: bool, window: &mut Window, cx: &mut Context<Self>) {
        if connect && !self.allows_open_connection() {
            return;
        }
        let (Some(store), Some(form)) = (&mut self.profiles.store, &self.profiles.form) else {
            return;
        };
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
            if form.editing {
                store.save(profile.clone())?;
            } else {
                store.insert(profile.clone())?;
            }
            Ok(target)
        });
        match result {
            Ok(target) => {
                self.profiles.form = None;
                self.profiles.message = Some("连接配置已保存。".into());
                if connect {
                    self.open(target, profile.label, profile.initial_dir, window, cx);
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
    }

    fn choose_split_profile(
        &mut self,
        ticket: &Rc<()>,
        selected: &Profile,
        cx: &mut Context<Self>,
    ) {
        if !self.can_choose_split() {
            return;
        }
        let valid = self.profiles.current_profile(&selected.label) == Some(selected);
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
            .position(|item| item.label == selected.label)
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
        expected: &[Profile],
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
        let lookup = |label: &str| store.get(label);
        let result = match draft.mode {
            SplitMode::Pair => {
                split_targets(expected, lookup).map(|plan| self.open_split(plan, window, cx))
            }
            SplitMode::Quad => {
                quad_targets(expected, lookup).map(|plan| self.open_quad(plan, window, cx))
            }
        };
        match result {
            Ok(()) => self.profiles.message = None,
            Err(message) => {
                if let Some(draft) = &mut self.profiles.split {
                    draft.selected.clear();
                }
                self.profiles.message = Some(message);
                cx.notify();
            }
        }
    }

    fn open_profile(&mut self, label: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.allows_open_connection() || self.profiles.split.is_some() {
            return;
        }
        let Some(profile) = self
            .profiles
            .store
            .as_ref()
            .and_then(|store| store.get(label))
        else {
            return;
        };
        self.profiles.pending_delete = None;
        match profile.target() {
            Ok(target) => self.open(
                target,
                profile.label.clone(),
                profile.initial_dir.clone(),
                window,
                cx,
            ),
            Err(error) => {
                self.profiles.message = Some(error.to_string());
                cx.notify();
            }
        }
    }

    fn delete_profile(&mut self, label: &str, cx: &mut Context<Self>) {
        if self.profiles.split.is_some() {
            return;
        }
        if self.profiles.pending_delete.as_deref() == Some(label) {
            if let Some(store) = &mut self.profiles.store {
                self.profiles.message = Some(match store.remove(label) {
                    Ok(()) => "配置已删除，已打开的终端保持连接。".into(),
                    Err(error) => error.to_string(),
                });
            }
            self.profiles.pending_delete = None;
        } else {
            self.profiles.pending_delete = Some(label.to_owned());
        }
        cx.notify();
    }

    fn choose_migration(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.profiles.store.is_none()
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
                                    || self.profiles.split.is_some(),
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
                                    || self.profiles.split.is_some(),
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
        if let Some(form) = &self.profiles.form {
            let fields = div()
                .p_1()
                .flex()
                .flex_col()
                .gap_2()
                .child(div().text_xs().child("SSH 认证方式"))
                .child(
                    div().flex().gap_1()
                        .child(Button::new("profile-auth-key").small().label("私钥")
                            .when(form.auth == ProfileAuth::PrivateKey, Button::primary)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.set_profile_auth(ProfileAuth::PrivateKey, cx);
                            })))
                        .child(Button::new("profile-auth-password").small().label("单次密码")
                            .when(form.auth == ProfileAuth::Password, Button::primary)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.set_profile_auth(ProfileAuth::Password, cx);
                            }))),
                )
                .children(form.fields.iter().enumerate().filter(|(i, _)| *i != 3 || form.auth == ProfileAuth::PrivateKey).map(|(i, field)| {
                    div()
                        .child(div().text_xs().child(FIELDS[i]))
                        .child(Input::new(field).small().disabled(i == 0 && form.editing))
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
                                .when(form.editing, Button::primary)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.save_profile(false, window, cx)
                                })),
                        )
                        .child(
                            Button::new("profile-save-open")
                                .label(if form.editing {
                                    "保存并新建连接"
                                } else {
                                    "保存并连接"
                                })
                                .small()
                                .when(!form.editing, Button::primary)
                                .disabled(!self.allows_open_connection())
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.save_profile(true, window, cx)
                                })),
                        )
                        .child(
                            Button::new("profile-form-cancel")
                                .label("返回")
                                .small()
                                .ghost()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.profiles.form = None;
                                    this.profiles.message = None;
                                    cx.notify();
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
            .map(|store| store.search(&query))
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
                                draft.selected.get(i).map_or("未选择", |p| p.label.as_str())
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
                        let flag = draft
                            .selected
                            .iter()
                            .position(|item| item.label == profile.label);
                        let label = match flag {
                            Some(i) => format!("{} · {}", PANE_LABELS[i], profile.label),
                            None => profile.label.clone(),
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
                    let name = profile.label.clone();
                    let edit = name.clone();
                    let delete = name.clone();
                    let pending = self.profiles.pending_delete.as_deref() == Some(&profile.label);
                    div()
                        .flex()
                        .flex_col()
                        .p_1()
                        .child(div().text_sm().truncate().child(profile.label.clone()))
                        .child(
                            div()
                                .text_xs()
                                .truncate()
                                .child(format!("{}@{}", profile.user, profile.address)),
                        )
                        .when(profile.auth == ProfileAuth::Password, |row| {
                            row.child(div().text_xs().child("单次密码"))
                        })
                        .child(
                            div()
                                .flex()
                                .gap_1()
                                .child(
                                    Button::new(("profile-open", index))
                                        .label("连接")
                                        .xsmall()
                                        .disabled(!self.allows_open_connection())
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.open_profile(&name, window, cx)
                                        })),
                                )
                                .child(
                                    Button::new(("profile-edit", index))
                                        .label("编辑")
                                        .xsmall()
                                        .ghost()
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.edit_profile(Some(&edit), window, cx)
                                        })),
                                )
                                .child(
                                    Button::new(("profile-delete", index))
                                        .label(if pending { "确认删除" } else { "删除" })
                                        .xsmall()
                                        .ghost()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.delete_profile(&delete, cx)
                                        })),
                                ),
                        )
                })),
        )
        .into_any_element()
    }
}

#[cfg(test)]
mod split_draft_tests {
    use super::{Profile, ProfileAuth, Rc, SplitDraft, SplitMode};

    #[test]
    fn split_confirmation_rejects_stale_mode_order_and_reopened_picker() {
        let rows = ["a", "b", "c", "d"].map(|label| Profile {
            label: label.into(),
            address: "fixture.invalid:22".into(),
            user: "fixture".into(),
            auth: ProfileAuth::Password,
            identity: None,
            host_key: String::new(),
            initial_dir: None,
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
