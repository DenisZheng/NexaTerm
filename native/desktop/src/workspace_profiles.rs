use gpui_kit::prelude::FluentBuilder;
use std::{io, path::PathBuf};

use gpui_kit::{
    component::{
        Disableable, Sizable,
        button::{Button, ButtonVariants},
        input::{Input, InputEvent, InputState},
    },
    *,
};
use session_core::profiles::{Profile, ProfileStore};

use crate::workspace::Workspace;

pub(crate) struct Profiles {
    store: Option<ProfileStore>,
    search: Entity<InputState>,
    form: Option<Form>,
    message: Option<String>,
    pending_delete: Option<String>,
}

struct Form {
    fields: [Entity<InputState>; 6],
    editing: bool,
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
        }
    }

    pub(crate) fn editing(&self) -> bool {
        self.form.is_some()
    }
}

impl Workspace {
    fn edit_profile(&mut self, label: Option<&str>, window: &mut Window, cx: &mut Context<Self>) {
        let profile = label.and_then(|label| self.profiles.store.as_ref()?.get(label));
        let values = profile.map(|profile| {
            [
                profile.label.clone(),
                profile.address.clone(),
                profile.user.clone(),
                profile.identity.to_string_lossy().into_owned(),
                profile.host_key.clone(),
                profile.initial_dir.clone().unwrap_or_default(),
            ]
        });
        let editing = values.is_some();
        let fields = values
            .unwrap_or_default()
            .into_iter()
            .map(|value| cx.new(|cx| InputState::new(window, cx).default_value(value)))
            .collect::<Vec<_>>()
            .try_into()
            .expect("固定六个表单字段");
        self.profiles.form = Some(Form { fields, editing });
        self.profiles.pending_delete = None;
        self.profiles.message = None;
        cx.notify();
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
            identity: PathBuf::from(identity),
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

    fn open_profile(&mut self, label: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.allows_open_connection() {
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

    pub(crate) fn render_profiles(&self, cx: &Context<Self>) -> AnyElement {
        let base = div()
            .id("native-profiles")
            .p_2()
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll()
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
                            .disabled(self.profiles.store.is_none() || self.profiles.form.is_some())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.edit_profile(None, window, cx)
                            })),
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
                .children(form.fields.iter().enumerate().map(|(i, field)| {
                    div()
                        .child(div().text_xs().child(FIELDS[i]))
                        .child(Input::new(field).small().disabled(i == 0 && form.editing))
                }))
                .child(div().text_xs().child(
                    "从可信渠道取得主机指纹。预览仅保存私钥路径，终端仍由登录 shell 决定起始目录。",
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
