//! Explicit next-launch workspace restore policy. Own modal focus, reload
//! and exact metadata CAS; never changes the currently displayed workspace.
use crate::localization::{UiMessage as M, tr};
use gpui_kit::{
    component::{
        Disableable, Selectable, Sizable, WindowExt,
        button::{Button, ButtonVariants},
        dialog::{DialogEntrance, DialogId},
    },
    *,
};
use session_core::profiles::workspace_snapshot::startup_policy::WorkspacePolicyStore;
use std::{cell::Cell, rc::Rc};

struct Draft {
    store: Option<WorkspacePolicyStore>,
    restore: bool,
    record: bool,
    reload_required: bool,
    notice: Option<M>,
}
impl Draft {
    fn new(store: Option<WorkspacePolicyStore>) -> Self {
        let restore = store
            .as_ref()
            .is_some_and(|s| s.settings().restore_parked_on_launch);
        let record = store.as_ref().is_some_and(|s| s.settings().record_layouts);
        let notice = store.is_none().then_some(M::StartupPolicyUnavailable);
        Self {
            store,
            restore,
            record,
            reload_required: false,
            notice,
        }
    }
    fn editable(&self) -> bool {
        self.store.is_some() && !self.reload_required
    }
    fn dirty(&self) -> bool {
        self.editable()
            && self.store.as_ref().is_some_and(|s| {
                s.settings().restore_parked_on_launch != self.restore
                    || s.settings().record_layouts != self.record
            })
    }
    fn choose(&mut self, restore: bool) {
        if self.editable() {
            self.restore = restore;
            self.notice = None;
        }
    }
    fn choose_record(&mut self, record: bool) {
        if self.editable() {
            self.record = record;
            self.notice = None;
        }
    }
    fn reload(&mut self) -> bool {
        let Some(store) = self.store.as_mut() else {
            return false;
        };
        if store.reload().is_err() {
            self.reload_required = true;
            self.notice = Some(M::StartupPolicyUnavailable);
            return false;
        }
        self.restore = store.settings().restore_parked_on_launch;
        self.record = store.settings().record_layouts;
        self.reload_required = false;
        self.notice = Some(M::Reloaded);
        true
    }
    fn save(&mut self) -> bool {
        if !self.dirty() {
            return false;
        }
        let Some(store) = self.store.as_mut() else {
            return false;
        };
        let mut settings = store.settings();
        settings.restore_parked_on_launch = self.restore;
        settings.record_layouts = self.record;
        if store.save(settings).is_err() {
            self.reload_required = true;
            self.notice = Some(M::StartupPolicyUnknown);
            return false;
        }
        self.notice = Some(M::StartupPolicySaved);
        true
    }
}

pub(super) struct WorkspaceStartupDialog {
    owner: WindowId,
    id: DialogId,
    retired: Rc<Cell<bool>>,
    externally_closed: Rc<Cell<bool>>,
}
impl WorkspaceStartupDialog {
    pub(super) fn open(
        store: Option<WorkspacePolicyStore>,
        record_retirement: Option<Rc<Cell<bool>>>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Self> {
        if !window.is_window_active() || window.has_active_dialog(cx) || cx.has_active_drag() {
            return None;
        }
        let owner = window.window_handle().window_id();
        let retired = Rc::new(Cell::new(false));
        let externally_closed = Rc::new(Cell::new(false));
        let draft = Draft::new(store);
        let child = cx.new(|cx| {
            let scope = cx.focus_handle();
            let focus = cx.on_focus_out(&scope, window, |this: &mut Panel, _, _, cx| {
                this.retired.set(true);
                cx.notify();
            });
            let activation =
                cx.observe_window_activation(window, |this: &mut Panel, window, cx| {
                    if !window.is_window_active() {
                        this.retired.set(true);
                        cx.notify();
                    }
                });
            Panel {
                owner,
                scope,
                retired: retired.clone(),
                draft,
                record_retirement,
                _lifecycle: [focus, activation],
            }
        });
        let initial = Cell::new(true);
        let closed = externally_closed.clone();
        let on_retired = retired.clone();
        let id = window.open_dialog(cx, move |dialog, window, cx| {
            if initial.replace(false) {
                let scope = child.read(cx).scope.clone();
                scope.focus(window, cx);
            }
            let closed = closed.clone();
            let on_retired = on_retired.clone();
            dialog
                .title(tr(cx, M::StartupPolicyTitle))
                .width(px(590.))
                .entrance(DialogEntrance::None)
                .overlay_closable(false)
                .close_button(false)
                .keyboard(false)
                .child(child.clone())
                .on_close(move |_, _, _| {
                    closed.set(true);
                    on_retired.set(true);
                })
        });
        Some(Self {
            owner,
            id,
            retired,
            externally_closed,
        })
    }

    pub(super) fn should_close(&self, window: &Window) -> bool {
        self.retired.get()
            || self.externally_closed.get()
            || !window.is_window_active()
            || window.window_handle().window_id() != self.owner
    }

    pub(super) fn close(self, window: &mut Window, cx: &mut App) {
        self.retired.set(true);
        if window.window_handle().window_id() == self.owner && !self.externally_closed.get() {
            window.close_dialog_by_id(self.id, cx);
        }
    }
}

struct Panel {
    owner: WindowId,
    scope: FocusHandle,
    retired: Rc<Cell<bool>>,
    draft: Draft,
    record_retirement: Option<Rc<Cell<bool>>>,
    _lifecycle: [Subscription; 2],
}
impl Panel {
    fn live(&self, window: &mut Window, cx: &mut App) -> bool {
        !self.retired.get()
            && window.window_handle().window_id() == self.owner
            && window.is_window_active()
            && window.has_active_dialog(cx)
            && !cx.has_active_drag()
            && self.scope.contains_focused(window, cx)
    }
}
impl Render for Panel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let editable = self.draft.editable();
        let dirty = self.draft.dirty();
        let stored = if self.draft.reload_required {
            M::StartupPolicyReloadRequired
        } else {
            self.draft
                .store
                .as_ref()
                .map_or(M::StartupPolicyUnavailable, |store| {
                    if store.settings().restore_parked_on_launch {
                        M::StartupPolicyRestoreOn
                    } else {
                        M::StartupPolicyRestoreOff
                    }
                })
        };
        div()
            .flex()
            .flex_col()
            .gap_3()
            .p_2()
            .track_focus(&self.scope)
            .child(div().text_sm().child(tr(cx, M::StartupPolicyRestore)))
            .child(div().text_xs().child(tr(cx, M::StartupPolicyRisk)))
            .child(div().text_xs().child(format!(
                "{}: {}",
                tr(cx, M::StartupPolicyDisk),
                tr(cx, stored)
            )))
            .child(div().text_xs().child(tr(cx, M::StartupPolicyDraft)))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .children(
                        [false, true]
                            .into_iter()
                            .enumerate()
                            .map(|(index, restore)| {
                                Button::new(("workspace-startup-toggle", index))
                                    .small()
                                    .selected(self.draft.restore == restore)
                                    .disabled(!editable)
                                    .label(tr(
                                        cx,
                                        if restore {
                                            M::StartupPolicyRestoreOn
                                        } else {
                                            M::StartupPolicyRestoreOff
                                        },
                                    ))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if this.live(window, cx) {
                                            this.draft.choose(restore);
                                            cx.notify();
                                        }
                                    }))
                            }),
                    ),
            )
            .child(div().text_sm().child(tr(cx, M::StartupPolicyRecord)))
            .child(div().text_xs().child(tr(cx, M::StartupPolicyRecordRisk)))
            .child(div().text_xs().child(format!(
                "{}: {}",
                tr(cx, M::StartupPolicyDisk),
                tr(
                    cx,
                    if self.draft.reload_required {
                        M::StartupPolicyReloadRequired
                    } else {
                        self.draft
                            .store
                            .as_ref()
                            .map_or(M::StartupPolicyUnavailable, |store| {
                                if store.settings().record_layouts {
                                    M::StartupPolicyRecordOn
                                } else {
                                    M::StartupPolicyRecordOff
                                }
                            })
                    }
                )
            )))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .children(
                        [false, true]
                            .into_iter()
                            .enumerate()
                            .map(|(index, record)| {
                                Button::new(("workspace-record-toggle", index))
                                    .small()
                                    .selected(self.draft.record == record)
                                    .disabled(!editable)
                                    .label(tr(
                                        cx,
                                        if record {
                                            M::StartupPolicyRecordOn
                                        } else {
                                            M::StartupPolicyRecordOff
                                        },
                                    ))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if this.live(window, cx) {
                                            this.draft.choose_record(record);
                                            cx.notify();
                                        }
                                    }))
                            }),
                    ),
            )
            .children(
                self.draft
                    .notice
                    .map(|notice| div().text_xs().child(tr(cx, notice))),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        Button::new("workspace-startup-apply")
                            .small()
                            .primary()
                            .label(tr(cx, M::StartupPolicySave))
                            .disabled(!dirty)
                            .on_click(cx.listener(|this, _, window, cx| {
                                if this.live(window, cx) {
                                    if this.draft.dirty() {
                                        // Retire previous policy authority before the exact
                                        // CAS attempt, including an uncertain save receipt.
                                        if let Some(retired) = &this.record_retirement {
                                            retired.set(true);
                                        }
                                        this.draft.save();
                                    }
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        Button::new("workspace-startup-reload")
                            .small()
                            .label(tr(cx, M::Reload))
                            .disabled(self.draft.store.is_none())
                            .on_click(cx.listener(|this, _, window, cx| {
                                if this.live(window, cx) {
                                    let prior = this
                                        .draft
                                        .store
                                        .as_ref()
                                        .and_then(|s| s.revision())
                                        .map(str::to_owned);
                                    let reloaded = this.draft.reload();
                                    if (!reloaded
                                        || prior.as_deref()
                                            != this.draft.store.as_ref().and_then(|s| s.revision()))
                                        && let Some(retired) = &this.record_retirement
                                    {
                                        retired.set(true);
                                    }
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        Button::new("workspace-startup-close")
                            .small()
                            .ghost()
                            .label(tr(cx, M::StartupPolicyClose))
                            .on_click(cx.listener(|this, _, window, cx| {
                                if this.live(window, cx) {
                                    this.retired.set(true);
                                    cx.notify();
                                }
                            })),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use session_core::profiles::workspace_snapshot::startup_policy::WorkspacePolicy;

    #[::core::prelude::v1::test]
    fn next_launch_selection_is_explicit_stale_rejects_and_record_pref_is_preserved() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp
            .path()
            .canonicalize()
            .unwrap()
            .join("workspace-policy.json");
        let store = WorkspacePolicyStore::at(path.clone()).unwrap();
        let mut draft = Draft::new(Some(store));
        assert!(!draft.dirty());
        assert!(!draft.save());
        assert!(!path.exists());
        draft.choose(true);
        assert!(draft.dirty());
        assert!(!path.exists(), "draft selection is not persistence");
        assert!(draft.save());
        assert!(
            WorkspacePolicyStore::at(path.clone())
                .unwrap()
                .settings()
                .restore_parked_on_launch
        );
        let mut other = WorkspacePolicyStore::at(path.clone()).unwrap();
        other
            .save(WorkspacePolicy {
                restore_parked_on_launch: true,
                record_layouts: true,
            })
            .unwrap();
        draft.choose(false);
        assert!(!draft.save());
        assert!(!draft.editable());
        assert_eq!(draft.notice, Some(M::StartupPolicyUnknown));
        assert!(draft.reload());
        draft.choose(false);
        assert!(draft.save());
        let result = WorkspacePolicyStore::at(path).unwrap().settings();
        assert_eq!(
            result,
            WorkspacePolicy {
                restore_parked_on_launch: false,
                record_layouts: true
            }
        );
    }
    #[::core::prelude::v1::test]
    fn record_toggle_is_explicit_and_restore_is_independent() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp
            .path()
            .canonicalize()
            .unwrap()
            .join("workspace-policy.json");
        let mut draft = Draft::new(Some(WorkspacePolicyStore::at(path.clone()).unwrap()));
        draft.choose_record(true);
        assert!(!path.exists());
        assert!(draft.dirty());
        assert!(draft.save());
        let actual = WorkspacePolicyStore::at(path.clone()).unwrap().settings();
        assert!(actual.record_layouts);
        assert!(!actual.restore_parked_on_launch);
        draft.choose_record(false);
        assert!(draft.dirty());
        assert!(draft.save());
        assert_eq!(
            WorkspacePolicyStore::at(path).unwrap().settings(),
            WorkspacePolicy::default()
        );
    }
}
