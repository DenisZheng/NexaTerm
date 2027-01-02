//! Explicit Linux saved-profile X11 review. Selection and metadata preparation
//! are inert; only the parked pane's measured-layout confirmation starts SSH.
use super::*;

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use gpui_kit::component::{WindowExt, input::Input};
    use session_core::{
        profiles::{
            ProfileAuth, SavedProfile,
            x11_review::{SavedX11Attempt, X11MetadataReview},
        },
        x11::LocalDisplay,
    };
    use std::{
        rc::Rc,
        sync::atomic::{AtomicBool, Ordering},
    };

    static METADATA_BUSY: AtomicBool = AtomicBool::new(false);
    struct Permit;
    impl Permit {
        fn acquire() -> Option<Self> {
            METADATA_BUSY
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .ok()
                .map(|_| Self)
        }
    }
    impl Drop for Permit {
        fn drop(&mut self) {
            METADATA_BUSY.store(false, Ordering::Release);
        }
    }

    #[derive(Clone, Copy, Eq, PartialEq)]
    struct Owner {
        tab: Option<TabId>,
        pane: Option<(EntityId, u64)>,
        context: u64,
        close_epoch: u64,
        window: WindowId,
    }
    enum Stage {
        Setup,
        Choosing,
        Inspecting,
        Ready(Box<X11MetadataReview>),
        Confirming,
        Failed(&'static str),
    }
    pub(crate) struct X11Setup {
        ticket: Rc<()>,
        owner: Owner,
        scope: FocusHandle,
        profile: SavedProfile,
        display: Entity<InputState>,
        stage: Stage,
        _subscriptions: Vec<Subscription>,
    }
    impl X11Setup {
        fn choosing(&self) -> bool {
            matches!(self.stage, Stage::Choosing)
        }
    }
    fn eligible(s: &SavedProfile) -> bool {
        let p = &s.profile;
        p.auth == ProfileAuth::PrivateKey
            && p.proxy.is_none()
            && p.jump_profile_id.is_none()
            && p.vault_password_ref.is_none()
    }
    impl Workspace {
        fn x11_owner(&self, w: &Window, cx: &App) -> Owner {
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
        pub(in crate::workspace) fn x11_setup_open(&self) -> bool {
            self.x11_setup.is_some()
        }
        pub(crate) fn can_open_x11_setup(&self, profile: &SavedProfile) -> bool {
            eligible(profile)
                && self.profiles_visible()
                && self.profiles.selection_idle()
                && self.allows_open_connection()
                && self.profiles.current_profile(&profile.id) == Some(profile)
        }
        pub(crate) fn open_x11_setup(
            &mut self,
            profile: &SavedProfile,
            w: &mut Window,
            cx: &mut Context<Self>,
        ) {
            if !self.can_open_x11_setup(profile)
                || !self.launcher_surface_clear(cx)
                || !w.is_window_active()
                || w.has_active_dialog(cx)
                || cx.has_active_drag()
            {
                return;
            }
            self.invalidate_owner_transition(w);
            self.cancel_pending_jump_reviews(cx);
            self.cancel_pending_telnet_reviews(cx);
            self.cancel_pending_x11_reviews(cx);
            self.profiles.invalidate_organizer_drag();
            let owner = self.x11_owner(w, cx);
            let ticket = Rc::new(());
            let scope = cx.focus_handle();
            let display = cx.new(|cx| {
                InputState::new(w, cx).placeholder("本机显示，例如 :0.0（不会自动读取）")
            });
            let focus_ticket = ticket.clone();
            let subscriptions = vec![cx.on_focus_out(&scope, w, move |this, _, w, cx| {
                if this
                    .x11_setup
                    .as_ref()
                    .is_some_and(|p| Rc::ptr_eq(&p.ticket, &focus_ticket) && !p.choosing())
                {
                    this.retire_x11_setup(w, cx);
                }
            })];
            self.x11_setup = Some(X11Setup {
                ticket: ticket.clone(),
                owner,
                scope: scope.clone(),
                profile: profile.clone(),
                display,
                stage: Stage::Setup,
                _subscriptions: subscriptions,
            });
            let weak = cx.weak_entity();
            w.defer(cx, move |w, cx| {
                if w.is_window_active()
                    && weak.upgrade().is_some_and(|v| {
                        v.read(cx)
                            .x11_setup
                            .as_ref()
                            .is_some_and(|p| Rc::ptr_eq(&p.ticket, &ticket))
                    })
                {
                    scope.focus(w, cx);
                }
            });
            cx.notify();
        }
        fn x11_current(&self, ticket: &Rc<()>, w: &Window, cx: &App) -> bool {
            self.x11_setup.as_ref().is_some_and(|p| {
                Rc::ptr_eq(&p.ticket, ticket)
                    && p.owner == self.x11_owner(w, cx)
                    && self.telnet_setup.is_none()
                    && self.external_desktop.is_none()
                    && self.launcher_surface_clear(cx)
                    && self.profiles.current_profile(&p.profile.id) == Some(&p.profile)
                    && !cx.has_active_drag()
            })
        }
        fn x11_live(&self, ticket: &Rc<()>, w: &mut Window, cx: &mut App) -> bool {
            self.x11_current(ticket, w, cx)
                && w.is_window_active()
                && !w.has_active_dialog(cx)
                && self.x11_setup.as_ref().is_some_and(|p| {
                    p.scope.contains_focused(w, cx) && !p.display.read(cx).is_composing()
                })
        }
        pub(in crate::workspace) fn retire_x11_setup(
            &mut self,
            w: &Window,
            cx: &mut Context<Self>,
        ) {
            if self.x11_setup.is_some() {
                self.invalidate_owner_transition(w);
            }
            if self.x11_setup.take().is_some() {
                cx.notify();
            }
        }
        pub(in crate::workspace) fn retire_x11_on_deactivate(
            &mut self,
            w: &Window,
            cx: &mut Context<Self>,
        ) {
            // System file chooser may deactivate its owning window. Only its
            // pending selection survives; callback must regain exact owner.
            if self.x11_setup.as_ref().is_some_and(|p| !p.choosing()) {
                self.retire_x11_setup(w, cx);
            }
        }
        pub(in crate::workspace) fn poll_x11_setup(
            &mut self,
            w: &mut Window,
            cx: &mut Context<Self>,
        ) {
            // Hidden panes may not render; retire the parked review
            // even when its own canvas is no longer present.
            let window_clear =
                w.is_window_active() && !w.has_active_dialog(cx) && !cx.has_active_drag();
            for pane in self.panes() {
                if pane.read(cx).pending_saved_x11()
                    && (!window_clear || self.jump_scope(pane.entity_id()).is_none())
                {
                    pane.update(cx, |pane, cx| pane.cancel_pending_x11(cx));
                }
            }
            let Some(p) = self.x11_setup.as_ref() else {
                return;
            };
            let ticket = p.ticket.clone();
            if !self.x11_current(&ticket, w, cx)
                || (!p.choosing() && !self.x11_live(&ticket, w, cx))
            {
                self.retire_x11_setup(w, cx);
            }
        }
        fn choose_x11_authority(
            &mut self,
            ticket: &Rc<()>,
            w: &mut Window,
            cx: &mut Context<Self>,
        ) {
            if !self.x11_live(ticket, w, cx) {
                return;
            }
            let Some(p) = self
                .x11_setup
                .as_ref()
                .filter(|p| matches!(p.stage, Stage::Setup))
            else {
                return;
            };
            let display = match LocalDisplay::parse(&p.display.read(cx).value()) {
                Ok(d) => d,
                Err(_) => {
                    self.x11_setup.as_mut().unwrap().stage =
                        Stage::Failed("本机 display 无效；请重新选择。");
                    cx.notify();
                    return;
                }
            };
            let review = match self
                .profiles
                .snapshot_profile_store()
                .and_then(|store| store.review_x11_profile(&p.profile))
            {
                Ok(x) => x,
                Err(_) => {
                    self.x11_setup.as_mut().unwrap().stage =
                        Stage::Failed("保存连接已变化或不支持 X11；未连接。");
                    cx.notify();
                    return;
                }
            };
            let Some(permit) = Permit::acquire() else {
                self.x11_setup.as_mut().unwrap().stage =
                    Stage::Failed("仍有上一项 metadata 检查，请稍后重新选择。");
                cx.notify();
                return;
            };
            self.x11_setup.as_mut().unwrap().stage = Stage::Choosing;
            let selected = cx.prompt_for_paths(PathPromptOptions {
                files: true,
                directories: false,
                multiple: false,
                prompt: Some("选择本人信任的本机 Xauthority 普通文件".into()),
            });
            let executor = cx.background_executor().clone();
            let ticket = ticket.clone();
            cx.spawn_in(w, async move |this, cx| {
                let path = match selected.await {
                    Ok(Ok(Some(mut paths))) if paths.len() == 1 => paths.remove(0),
                    _ => {
                        let _ = this.update_in(cx, |this, w, cx| {
                            if this
                                .x11_setup
                                .as_ref()
                                .is_some_and(|p| Rc::ptr_eq(&p.ticket, &ticket))
                            {
                                this.retire_x11_setup(w, cx);
                            }
                        });
                        return;
                    }
                };
                let live = this
                    .update_in(cx, |this, w, cx| {
                        if !this
                            .x11_setup
                            .as_ref()
                            .is_some_and(|p| Rc::ptr_eq(&p.ticket, &ticket) && p.choosing())
                        {
                            return false;
                        }
                        if !this.x11_current(&ticket, w, cx)
                            || !w.is_window_active()
                            || w.has_active_dialog(cx)
                        {
                            this.retire_x11_setup(w, cx);
                            return false;
                        }
                        let p = this.x11_setup.as_mut().unwrap();
                        p.scope.focus(w, cx);
                        p.stage = Stage::Inspecting;
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !live {
                    return;
                }
                let result = executor
                    .spawn(async move {
                        let _permit = permit;
                        review.inspect(display, path)
                    })
                    .await;
                let _ = this.update_in(cx, |this, w, cx| {
                    if !this.x11_setup.as_ref().is_some_and(|p| {
                        Rc::ptr_eq(&p.ticket, &ticket) && matches!(p.stage, Stage::Inspecting)
                    }) {
                        return;
                    }
                    if !this.x11_live(&ticket, w, cx) {
                        this.retire_x11_setup(w, cx);
                        return;
                    }
                    this.x11_setup.as_mut().unwrap().stage = match result {
                        Ok(review) => Stage::Ready(Box::new(review)),
                        Err(_) => Stage::Failed(
                            "本机 authority 或 Unix X display metadata 未通过；未连接。",
                        ),
                    };
                    cx.notify();
                });
            })
            .detach();
            cx.notify();
        }
        fn confirm_x11_metadata(
            &mut self,
            ticket: &Rc<()>,
            w: &mut Window,
            cx: &mut Context<Self>,
        ) {
            if !self.x11_live(ticket, w, cx) {
                return;
            }
            let Some(permit) = Permit::acquire() else {
                return;
            };
            let p = self.x11_setup.as_mut().unwrap();
            if !matches!(p.stage, Stage::Ready(_)) {
                return;
            }
            let Stage::Ready(review) = std::mem::replace(&mut p.stage, Stage::Confirming) else {
                unreachable!()
            };
            let executor = cx.background_executor().clone();
            let ticket = ticket.clone();
            cx.spawn_in(w, async move |this, cx| {
                let result = executor
                    .spawn(async move {
                        let _permit = permit;
                        review.confirm()
                    })
                    .await;
                let _ = this.update_in(cx, |this, w, cx| {
                    if !this.x11_setup.as_ref().is_some_and(|p| {
                        Rc::ptr_eq(&p.ticket, &ticket) && matches!(p.stage, Stage::Confirming)
                    }) {
                        return;
                    }
                    if !this.x11_live(&ticket, w, cx) {
                        this.retire_x11_setup(w, cx);
                        return;
                    }
                    match result {
                        Ok(attempt) => this.park_x11(attempt, w, cx),
                        Err(_) => {
                            this.x11_setup.as_mut().unwrap().stage =
                                Stage::Failed("本机 metadata 已变化；未连接。");
                            cx.notify();
                        }
                    }
                });
            })
            .detach();
            cx.notify();
        }
        fn park_x11(&mut self, attempt: SavedX11Attempt, w: &mut Window, cx: &mut Context<Self>) {
            self.invalidate_owner_transition(w);
            self.x11_setup = None;
            let title = format!("{} · SSH X11（实验）", attempt.profile().profile.label);
            let initial = attempt.profile().profile.initial_dir.clone();
            let workspace = cx.weak_entity();
            let pane = cx.new(|cx| SshView::new_parked_saved_x11(attempt, workspace, w, cx));
            self.add(title, TerminalTab::One(pane.clone()), initial, w, cx);
            let scope = self.jump_scope(pane.entity_id());
            pane.update(cx, |pane, cx| pane.bind_x11_scope(scope, cx));
        }
        pub(in crate::workspace) fn cancel_pending_x11_reviews(&self, cx: &mut Context<Self>) {
            for pane in self.panes() {
                pane.update(cx, |pane, cx| pane.cancel_pending_x11(cx));
            }
        }
        pub(in crate::workspace) fn render_x11_setup(
            &self,
            cx: &Context<Self>,
        ) -> Option<AnyElement> {
            let p = self.x11_setup.as_ref()?;
            let t = p.ticket.clone();
            let close = t.clone();
            let profile = &p.profile.profile;
            let mut body=div().id("native-x11-setup").flex_1().min_h(px(0.)).overflow_y_scroll().flex().flex_col().gap_2().p_2().track_focus(&p.scope)
                .child(div().text_sm().child("实验性 Linux X11 · 单次授权"))
                .child(div().text_xs().child(format!("{} · {}@{}",profile.label.escape_debug(),profile.user.escape_debug(),profile.address.escape_debug())))
                .child(div().text_xs().child(format!("可信 SSH 指纹：{} · ID {}",profile.host_key,p.profile.id.as_str())))
                .child(div().text_xs().child(crate::ssh_view::X11_TRUST_WARNING))
                .child(div().text_xs().child("仅直连无口令私钥；不会自动读 DISPLAY/XAUTHORITY，不会启动 xauth/X server，不支持 Windows/macOS。"));
            body = match &p.stage {
                Stage::Setup => body.child(Input::new(&p.display)).child(
                    Button::new("x11-authority")
                        .small()
                        .label("选择 authority 并核对 metadata…")
                        .on_click(
                            cx.listener(move |this, _, w, cx| this.choose_x11_authority(&t, w, cx)),
                        ),
                ),
                Stage::Choosing => body.child("等待系统文件选择器…"),
                Stage::Inspecting => body.child("后台核对本机 metadata（不读 cookie、不连接）…"),
                Stage::Ready(review) => body
                    .child(crate::ssh_view::x11_metadata_view(review.metadata()))
                    .child(
                        Button::new("x11-confirm-metadata")
                            .small()
                            .primary()
                            .label("知悉桌面信任风险，准备单次连接")
                            .on_click(cx.listener(move |this, _, w, cx| {
                                this.confirm_x11_metadata(&t, w, cx)
                            })),
                    ),
                Stage::Confirming => body.child("后台重新核对 metadata；未连接…"),
                Stage::Failed(msg) => body.child(*msg),
            };
            Some(
                body.child(
                    Button::new("x11-setup-close")
                        .small()
                        .label("取消/关闭")
                        .on_click(cx.listener(move |this, _, w, cx| {
                            if this
                                .x11_setup
                                .as_ref()
                                .is_some_and(|p| Rc::ptr_eq(&p.ticket, &close))
                            {
                                this.retire_x11_setup(w, cx);
                            }
                        })),
                )
                .into_any_element(),
            )
        }
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        #[::core::prelude::v1::test]
        fn x11_metadata_slots_are_held_until_actual_owner_drops() {
            let p = Permit::acquire().unwrap();
            assert!(Permit::acquire().is_none());
            drop(p);
            assert!(Permit::acquire().is_some());
        }
    }
}
#[cfg(target_os = "linux")]
pub(super) use linux::X11Setup;

#[cfg(not(target_os = "linux"))]
impl Workspace {
    pub(in crate::workspace) fn x11_setup_open(&self) -> bool {
        false
    }
    pub(in crate::workspace) fn retire_x11_setup(&mut self, _w: &Window, _cx: &mut Context<Self>) {}
    pub(in crate::workspace) fn retire_x11_on_deactivate(
        &mut self,
        _w: &Window,
        _cx: &mut Context<Self>,
    ) {
    }
    pub(in crate::workspace) fn poll_x11_setup(
        &mut self,
        _w: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }
    pub(in crate::workspace) fn cancel_pending_x11_reviews(&self, _cx: &mut Context<Self>) {}
    pub(in crate::workspace) fn render_x11_setup(&self, _cx: &Context<Self>) -> Option<AnyElement> {
        None
    }
}
