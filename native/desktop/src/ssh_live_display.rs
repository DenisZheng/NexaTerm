//! Transient per-pane appearance and exact measured font-family/size review.
use super::*;
use crate::{
    localization::{self as i18n, UiMessage as M, tr},
    terminal_font_geometry::{self as fonts, FamilyChoice},
    workspace::PaneModalToken,
};
use gpui_kit::component::{WindowExt, dialog::DialogId};
use gpui_kit::prelude::FluentBuilder;
use session_core::live_display::{GeometryReceipt, GeometryTask, Receipt, Task as DisplayTask};
use terminal_runtime::{
    GeometryRequest,
    display::{CursorMode, FontFamilyId, Scheme, VisualSettings, process_display},
};

pub(super) struct Pending {
    task: DisplayTask,
    receipt: Option<Receipt>,
}
/// Actual canvas proof carried by the terminal pane's paint callback. A
/// snapshot of a prior grid or a nominal font cannot authorize live geometry.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct GeometryCanvas {
    generation: u64,
    revision: u64,
    viewport: Viewport,
    font_size: u8,
    font_family: Option<FontFamilyId>,
    geometry: CellGeometry,
    bounds: Bounds<Pixels>,
    layout_epoch: u64,
}
impl GeometryCanvas {
    pub(super) fn from_frame(
        generation: u64,
        frame: &terminal_runtime::Frame,
        bounds: Bounds<Pixels>,
        layout_epoch: u64,
    ) -> Option<Self> {
        let geometry = frame.display.measured_geometry()?;
        let viewport = grid_size_for(bounds.size, geometry)?;
        if frame.grid_dimensions()
            != (
                usize::from(viewport.columns()),
                usize::from(viewport.rows()),
            )
        {
            return None;
        }
        Some(Self {
            generation,
            revision: frame.display_revision,
            viewport,
            font_size: frame.display.font_size(),
            font_family: frame.display.font_family(),
            geometry,
            bounds,
            layout_epoch,
        })
    }
    fn matches_frame(self, generation: u64, frame: &terminal_runtime::Frame) -> bool {
        Self::from_frame(generation, frame, self.bounds, self.layout_epoch) == Some(self)
    }
    fn request(self, size: u8, geometry: CellGeometry) -> Option<GeometryRequest> {
        self.request_for(size, self.font_family, geometry)
    }
    fn request_for(
        self,
        size: u8,
        family: Option<FontFamilyId>,
        geometry: CellGeometry,
    ) -> Option<GeometryRequest> {
        if size == self.font_size && family == self.font_family {
            return None;
        }
        GeometryRequest::new(
            self.revision,
            self.viewport,
            size,
            geometry,
            f32::from(self.bounds.size.width),
            f32::from(self.bounds.size.height),
        )
        .ok()
        .map(|r| r.with_family(self.font_family, family))
    }
    fn matches_receipt(
        self,
        receipt: GeometryReceipt,
        bounds: Bounds<Pixels>,
        layout_epoch: u64,
    ) -> bool {
        self.generation == receipt.generation
            && self.revision == receipt.revision
            && self.viewport == receipt.viewport
            && self.font_size == receipt.font_size
            && self.font_family == receipt.font_family
            && self.geometry == receipt.geometry
            && self.bounds == bounds
            && self.layout_epoch == layout_epoch
    }
}
pub(super) struct PendingGeometry {
    task: GeometryTask,
    canvas: GeometryCanvas,
    receipt: Option<GeometryReceipt>,
    invalidated: bool,
}
fn matches_geometry_receipt(
    generation: u64,
    frame: &terminal_runtime::Frame,
    receipt: GeometryReceipt,
) -> bool {
    generation == receipt.generation
        && frame.display_revision == receipt.revision
        && frame.display.font_size() == receipt.font_size
        && frame.display.font_family() == receipt.font_family
        && frame.display.measured_geometry() == Some(receipt.geometry)
        && frame.grid_dimensions()
            == (
                usize::from(receipt.viewport.columns()),
                usize::from(receipt.viewport.rows()),
            )
}
fn cursor_label(c: CursorMode) -> &'static str {
    match c {
        CursorMode::Block => "方块",
        CursorMode::Bar => "竖线",
        CursorMode::Underline => "下划线",
    }
}
fn scheme_label(s: Scheme) -> &'static str {
    match s {
        Scheme::Native => "原生默认",
        Scheme::NexaTerm => "NexaTerm",
    }
}
fn current_review(current: Option<&Rc<Cell<bool>>>, token: &Rc<Cell<bool>>) -> bool {
    !token.get() && current.is_some_and(|r| Rc::ptr_eq(r, token))
}
fn matches_receipt(generation: u64, frame: &terminal_runtime::Frame, receipt: Receipt) -> bool {
    generation == receipt.generation
        && frame.display_revision == receipt.revision
        && frame.display.visual() == receipt.visual
}
impl SshView {
    pub(super) fn live_display_ready(&self, generation: u64) -> bool {
        self.pending_display.is_none()
            && self.pending_geometry.is_none()
            && !self.remote_drag
            && self.selection.as_ref().is_none_or(|s| !s.dragging)
            && self.quick_search_allowed()
            && self.session.live_display_ready(generation)
    }
    pub(crate) fn invalidate_display_review(&mut self) {
        if let Some(r) = self.display_review.take() {
            r.set(true);
        }
        self.invalidate_pending_geometry();
    }
    pub(super) fn geometry_pending(&self) -> bool {
        self.pending_geometry.is_some()
    }
    pub(super) fn verified_geometry_canvas(
        &self,
        generation: u64,
        window: &Window,
    ) -> Option<GeometryCanvas> {
        if !self.live_display_ready(generation)
            || self.history_loading
            || !window.is_window_active()
            || !self.focus.is_rendered(window)
            || fonts::family_name(self.session.frame().display.font_family()).is_none()
        {
            return None;
        }
        let canvas = self.geometry_canvas.get()?;
        (self.grid_bounds.get() == Some(canvas.bounds)
            && self.geometry_layout_epoch.get() == Some(canvas.layout_epoch)
            && canvas.matches_frame(generation, self.session.frame()))
        .then_some(canvas)
    }
    fn invalidate_pending_geometry(&mut self) {
        if let Some(pending) = &mut self.pending_geometry {
            pending.invalidated = true;
            pending.task.cancel_before_admission();
        }
    }
    pub(super) fn check_pending_geometry_layout(&mut self, window: &Window) {
        if self.pending_geometry.as_ref().is_some_and(|pending| {
            self.session.generation() != pending.canvas.generation
                || self.grid_bounds.get() != Some(pending.canvas.bounds)
                || self.geometry_layout_epoch.get() != Some(pending.canvas.layout_epoch)
                || !window.is_window_active()
                || !self.focus.is_rendered(window)
        }) {
            self.invalidate_pending_geometry();
        }
    }
    pub(super) fn poll_live_geometry(&mut self, cx: &mut Context<Self>) {
        let Some(pending) = &mut self.pending_geometry else {
            return;
        };
        let generation = self.session.generation();
        let outcome = if generation != pending.canvas.generation
            || self.session.status() != &PaneStatus::Connected
        {
            Some(M::DisplayPaneFontUncertain)
        } else {
            if pending.receipt.is_none() {
                match pending.task.poll() {
                    Some(Ok(receipt)) => pending.receipt = Some(receipt),
                    Some(Err(_)) => {
                        self.pending_geometry = None;
                        self.display_notice =
                            Some(M::DisplayPaneFontUncertain.text(i18n::active(cx).effective));
                        cx.notify();
                        return;
                    }
                    None => {}
                }
            }
            pending.receipt.and_then(|receipt| {
                if matches_geometry_receipt(generation, self.session.frame(), receipt) {
                    if pending.invalidated {
                        Some(M::DisplayPaneFontUncertain)
                    } else if self.geometry_canvas.get().is_some_and(|canvas| {
                        canvas.matches_receipt(
                            receipt,
                            pending.canvas.bounds,
                            pending.canvas.layout_epoch,
                        )
                    }) {
                        // The owning frame and actual canvas have both
                        // arrived. Reverify its installed face/geometry
                        // before claiming success; no implicit font fallback.
                        Some(
                            if fonts::measure_live_family(
                                cx,
                                receipt.font_family,
                                receipt.font_size,
                            ) == Some(receipt.geometry)
                            {
                                M::DisplayPaneFontApplied
                            } else {
                                M::DisplayPaneFontUncertain
                            },
                        )
                    } else {
                        // A worker frame alone is not evidence of visible
                        // new grid geometry: wait for this pane's real paint.
                        None
                    }
                } else if self.session.frame().display_revision >= receipt.revision {
                    Some(M::DisplayPaneFontUncertain)
                } else {
                    None
                }
            })
        };
        if let Some(message) = outcome {
            self.pending_geometry = None;
            self.selection = None;
            self.invalidate_select_all();
            self.invalidate_live_search();
            self.reset_pointer();
            self.abandon_ime();
            self.display_notice = Some(message.text(i18n::active(cx).effective));
            cx.notify();
        }
    }
    fn apply_live_geometry(
        &mut self,
        token: &Rc<Cell<bool>>,
        canvas: GeometryCanvas,
        target: (u8, Option<FontFamilyId>, CellGeometry),
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !current_review(self.display_review.as_ref(), token)
            || self.verified_geometry_canvas(canvas.generation, window) != Some(canvas)
        {
            return false;
        }
        let (size, family, reviewed_geometry) = target;
        // Just-in-time exact source AND target family measurement, including
        // verified original geometry before admitting a new resize.
        let request = (fonts::measure_live_family(cx, canvas.font_family, canvas.font_size)
            == Some(canvas.geometry))
        .then(|| fonts::measure_live_family(cx, family, size))
        .flatten()
        .filter(|geometry| *geometry == reviewed_geometry)
        .and_then(|geometry| canvas.request_for(size, family, geometry));
        self.invalidate_display_review();
        let Some(request) = request else {
            self.display_notice = Some(M::DisplayPaneFontRejected.text(i18n::active(cx).effective));
            cx.notify();
            return false;
        };
        match self
            .session
            .request_live_geometry(canvas.generation, request)
        {
            Ok(task) => {
                self.selection = None;
                self.invalidate_select_all();
                self.invalidate_live_search();
                self.reset_pointer();
                self.abandon_ime();
                self.notice = None;
                self.pending_geometry = Some(PendingGeometry {
                    task,
                    canvas,
                    receipt: None,
                    invalidated: false,
                });
                self.display_notice =
                    Some(M::DisplayPaneFontPending.text(i18n::active(cx).effective));
                cx.notify();
                true
            }
            Err(_) => {
                self.display_notice =
                    Some(M::DisplayPaneFontRejected.text(i18n::active(cx).effective));
                cx.notify();
                false
            }
        }
    }
    pub(super) fn poll_live_display(&mut self, cx: &mut Context<Self>) {
        let Some(p) = self.pending_display.as_mut() else {
            return;
        };
        let generation = self.session.generation();
        if generation != p.task.generation() {
            self.pending_display = None;
            self.display_notice = Some("原连接已退役；新连接未应用旧显示审核。");
            cx.notify();
            return;
        }
        if p.receipt.is_none() {
            match p.task.poll() {
                Some(Ok(receipt)) => p.receipt = Some(receipt),
                Some(Err(_)) => {
                    self.pending_display = None;
                    self.display_notice = Some("未获得准确显示应用回执；不会重试。");
                    cx.notify();
                    return;
                }
                None => return,
            }
        }
        if let Some(receipt) = p.receipt {
            if matches_receipt(generation, self.session.frame(), receipt) {
                self.pending_display = None;
                self.selection = None;
                self.display_notice =
                    Some("已应用本窗格显示；未调整尺寸或重连，程序显式颜色/光标优先。");
                cx.notify();
            } else if self.session.status() != &PaneStatus::Connected {
                self.pending_display = None;
                self.display_notice = Some("原连接结束，未观察到准确显示画面。");
                cx.notify();
            }
        }
    }
    fn apply_live_display(
        &mut self,
        token: &Rc<Cell<bool>>,
        generation: u64,
        expected: u64,
        visual: VisualSettings,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !current_review(self.display_review.as_ref(), token)
            || !self.live_display_ready(generation)
            || self.session.frame().display_revision != expected
            || !window.is_window_active()
            || !self.focus.is_rendered(window)
        {
            return false;
        }
        self.invalidate_display_review();
        match self
            .session
            .request_live_display(generation, expected, visual)
        {
            Ok(task) => {
                self.selection = None;
                self.pending_display = Some(Pending {
                    task,
                    receipt: None,
                });
                self.display_notice = Some("等待本窗格实际显示画面…");
                cx.notify();
                true
            }
            Err(_) => {
                self.display_notice = Some("显示请求未获准。请重新打开审核。");
                cx.notify();
                false
            }
        }
    }
    pub(super) fn open_live_display(
        &mut self,
        generation: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.live_display_ready(generation)
            || !window.is_window_active()
            || !self.focus.is_rendered(window)
            || window.has_active_dialog(cx)
        {
            return;
        }
        let Some(modal) = self.begin_pane_modal(window, cx) else {
            return;
        };
        self.invalidate_display_review();
        self.abandon_ime();
        let token = Rc::new(Cell::new(false));
        self.display_review = Some(token.clone());
        let frame = self.session.frame();
        let current = frame.display.visual();
        let expected = frame.display_revision;
        let size = frame.display.font_size();
        let family = frame.display.font_family();
        let canvas = self.verified_geometry_canvas(generation, window);
        // Measure each supported size once for this review. The apply
        // callback measures again and requires the same exact geometry.
        let available_sizes = std::array::from_fn(|i| {
            let canvas = canvas?;
            let size = 12 + i as u8;
            fonts::measure_live_family(cx, family, size)
                .filter(|geometry| canvas.request(size, *geometry).is_some())
        });
        let available_families = canvas.map_or_else(Vec::new, |canvas| {
            fonts::live_family_choices(cx, family, size)
                .into_iter()
                .filter(|choice| {
                    choice.id == family
                        || canvas
                            .request_for(size, choice.id, choice.geometry)
                            .is_some()
                })
                .collect()
        });
        let owner = cx.entity();
        let weak = owner.downgrade();
        let child = cx.new(|cx| {
            let scope = cx.focus_handle();
            let blur = cx.on_focus_out(&scope, window, |d: &mut Review, _, _, cx| {
                d.token.set(true);
                cx.notify();
            });
            let inactive = cx.observe_window_activation(window, |d: &mut Review, w, cx| {
                if !w.is_window_active() {
                    d.token.set(true);
                    cx.notify();
                }
            });
            let changed = cx.observe(&owner, |_: &mut Review, _, cx| cx.notify());
            Review {
                owner: weak,
                generation,
                expected,
                current,
                draft: current,
                canvas,
                font_size: size,
                draft_size: size,
                available_sizes,
                family,
                draft_family: family,
                available_families,
                token: token.clone(),
                modal: modal.clone(),
                scope,
                dialog: None,
                _subscriptions: [blur, inactive, changed],
            }
        });
        let rendered = child.clone();
        let closed = token.clone();
        let id = window.open_dialog(cx, move |dialog, window, _| {
            let token = closed.clone();
            let modal = modal.clone();
            dialog
                .title("本次终端窗格显示")
                .width((window.viewport_size().width - px(48.)).clamp(px(340.), px(590.)))
                .child(rendered.clone())
                .on_close(move |_, _, _| {
                    token.set(true);
                    modal.close();
                })
        });
        child.update(cx, |d, cx| {
            d.dialog = Some(id);
            d.scope.focus(window, cx);
            cx.notify();
        });
        cx.notify();
    }
}
struct Review {
    owner: WeakEntity<SshView>,
    generation: u64,
    expected: u64,
    current: VisualSettings,
    draft: VisualSettings,
    canvas: Option<GeometryCanvas>,
    font_size: u8,
    draft_size: u8,
    available_sizes: [Option<CellGeometry>; 5],
    family: Option<FontFamilyId>,
    draft_family: Option<FontFamilyId>,
    available_families: Vec<FamilyChoice>,
    token: Rc<Cell<bool>>,
    modal: PaneModalToken,
    scope: FocusHandle,
    dialog: Option<DialogId>,
    _subscriptions: [Subscription; 3],
}
impl Review {
    fn live(&self, w: &Window, cx: &App) -> bool {
        !self.modal.is_closed()
            && w.is_window_active()
            && self.scope.contains_focused(w, cx)
            && self.owner.upgrade().is_some_and(|p| {
                if !self
                    .modal
                    .matches(p.entity_id(), w.window_handle().window_id())
                {
                    return false;
                }
                let p = p.read(cx);
                p.focus.is_rendered(w)
                    && p.live_display_ready(self.generation)
                    && p.session.frame().display_revision == self.expected
                    && current_review(p.display_review.as_ref(), &self.token)
            })
    }
    fn geometry_live(&self, w: &Window, cx: &App) -> bool {
        self.live(w, cx)
            && self.canvas.is_some_and(|canvas| {
                self.owner.upgrade().is_some_and(|pane| {
                    pane.read(cx).verified_geometry_canvas(self.generation, w) == Some(canvas)
                })
            })
    }
    fn size_geometry(&self, size: u8) -> Option<CellGeometry> {
        self.available_sizes
            .get(usize::from(size.checked_sub(12)?))
            .copied()
            .flatten()
    }
    fn family_changed(&self) -> bool {
        self.family != self.draft_family
    }
    fn geometry_changed(&self) -> bool {
        self.family_changed() || self.draft_size != self.font_size
    }
    fn adjacent_family(&self, increase: bool) -> Option<Option<FontFamilyId>> {
        let index = self
            .available_families
            .iter()
            .position(|choice| choice.id == self.draft_family)?;
        let next = if increase {
            index.checked_add(1)?
        } else {
            index.checked_sub(1)?
        };
        self.available_families.get(next).map(|choice| choice.id)
    }
    fn target_geometry(&self) -> Option<CellGeometry> {
        if self.family_changed() {
            // Minimal family change preserves current size. A separate
            // review can then measure the new face at a different size.
            if self.draft_size != self.font_size {
                return None;
            }
            self.available_families
                .iter()
                .find(|c| c.id == self.draft_family)
                .map(|c| c.geometry)
        } else {
            self.size_geometry(self.draft_size)
        }
    }
    fn apply_geometry(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if !self.geometry_live(w, cx) || !self.geometry_changed() || self.draft != self.current {
            return;
        }
        let Some(canvas) = self.canvas else {
            return;
        };
        let Some(geometry) = self.target_geometry() else {
            return;
        };
        let _ = self.owner.update(cx, |pane, cx| {
            pane.apply_live_geometry(
                &self.token,
                canvas,
                (self.draft_size, self.draft_family, geometry),
                w,
                cx,
            )
        });
        self.close(w, cx);
    }
    fn close(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.token.set(true);
        if let Some(id) = self.dialog.take() {
            w.close_dialog_by_id(id, cx);
        }
        self.modal.close();
        cx.notify();
    }
    fn apply(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if !self.live(w, cx) || self.current == self.draft || self.geometry_changed() {
            return;
        }
        let _ = self.owner.update(cx, |p, cx| {
            p.apply_live_display(
                &self.token,
                self.generation,
                self.expected,
                self.draft,
                w,
                cx,
            )
        });
        self.close(w, cx);
    }
}
impl Render for Review {
    fn render(&mut self, w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let live = self.live(w, cx);
        let geometry_live = self.geometry_live(w, cx);
        div()
            .track_focus(&self.scope)
            .flex()
            .flex_col()
            .gap_2()
            .child(tr(cx, M::DisplayPaneBlinkPolicy))
            .child(format!(
                "连接代次 {}，显示修订 {}",
                self.generation, self.expected
            ))
            .child(
                div().flex().gap_1().children(
                    [Scheme::Native, Scheme::NexaTerm]
                        .into_iter()
                        .enumerate()
                        .map(|(i, v)| {
                            Button::new(("pane-scheme", i))
                                .small()
                                .label(format!(
                                    "{} {}",
                                    if self.draft.scheme == v { "✓" } else { "□" },
                                    scheme_label(v)
                                ))
                                .disabled(!live || self.geometry_changed())
                                .on_click(cx.listener(move |d, _, w, cx| {
                                    if d.live(w, cx) && !d.geometry_changed() {
                                        d.draft.scheme = v;
                                        cx.notify();
                                    }
                                }))
                        }),
                ),
            )
            .child(
                div().flex().gap_1().children(
                    [CursorMode::Block, CursorMode::Bar, CursorMode::Underline]
                        .into_iter()
                        .enumerate()
                        .map(|(i, v)| {
                            Button::new(("pane-cursor", i))
                                .small()
                                .label(format!(
                                    "{} {}",
                                    if self.draft.cursor == v { "✓" } else { "□" },
                                    cursor_label(v)
                                ))
                                .disabled(!live || self.geometry_changed())
                                .on_click(cx.listener(move |d, _, w, cx| {
                                    if d.live(w, cx) && !d.geometry_changed() {
                                        d.draft.cursor = v;
                                        cx.notify();
                                    }
                                }))
                        }),
                ),
            )
            .child(
                div()
                    .flex()
                    .gap_1()
                    .children([false, true].into_iter().enumerate().map(|(i, enabled)| {
                        let label = (if enabled {
                            M::DisplayBlinkOn
                        } else {
                            M::DisplayBlinkOff
                        })
                        .text(i18n::active(cx).effective);
                        Button::new(("pane-cursor-blink", i))
                            .small()
                            .label(format!(
                                "{} {}",
                                if self.draft.cursor_blink == enabled {
                                    "✓"
                                } else {
                                    "□"
                                },
                                label
                            ))
                            .disabled(!live || self.geometry_changed())
                            .on_click(cx.listener(move |d, _, w, cx| {
                                if d.live(w, cx) && !d.geometry_changed() {
                                    d.draft.cursor_blink = enabled;
                                    cx.notify();
                                }
                            }))
                    })),
            )
            .child(
                Button::new("pane-display-default")
                    .small()
                    .label("恢复本次启动全局默认")
                    .disabled(!live || self.geometry_changed())
                    .on_click(cx.listener(|d, _, w, cx| {
                        if d.live(w, cx) && !d.geometry_changed() {
                            d.draft = process_display().visual();
                            cx.notify();
                        }
                    })),
            )
            .child(tr(cx, M::DisplayPaneFontPolicy))
            .when(!geometry_live, |d| {
                d.child(tr(cx, M::DisplayPaneFontUnavailable))
            })
            .child(div().flex().gap_1().children((12u8..=16).map(|size| {
                Button::new(("pane-font-size", usize::from(size)))
                    .small()
                    .label(format!(
                        "{} {} px",
                        if self.draft_size == size {
                            "✓"
                        } else {
                            "□"
                        },
                        size
                    ))
                    .disabled(
                        !geometry_live
                            || self.draft != self.current
                            || self.family_changed()
                            || (size != self.font_size && self.size_geometry(size).is_none()),
                    )
                    .on_click(cx.listener(move |d, _, w, cx| {
                        if d.geometry_live(w, cx)
                            && d.draft == d.current
                            && !d.family_changed()
                            && (size == d.font_size || d.size_geometry(size).is_some())
                        {
                            d.draft_size = size;
                            cx.notify();
                        }
                    }))
            })))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("pane-font-family-previous")
                            .small()
                            .label(tr(cx, M::PreviousPage))
                            .disabled(
                                !geometry_live
                                    || self.draft != self.current
                                    || self.draft_size != self.font_size
                                    || self.adjacent_family(false).is_none(),
                            )
                            .on_click(cx.listener(|d, _, w, cx| {
                                if d.geometry_live(w, cx)
                                    && d.draft == d.current
                                    && d.draft_size == d.font_size
                                    && let Some(family) = d.adjacent_family(false)
                                {
                                    d.draft_family = family;
                                    cx.notify();
                                }
                            })),
                    )
                    .child(format!(
                        "{} · {}",
                        tr(cx, M::DisplayPaneFamily),
                        fonts::family_name(self.draft_family)
                            .unwrap_or(tr(cx, M::DisplayUnverifiedFont))
                    ))
                    .child(
                        Button::new("pane-font-family-next")
                            .small()
                            .label(tr(cx, M::NextPage))
                            .disabled(
                                !geometry_live
                                    || self.draft != self.current
                                    || self.draft_size != self.font_size
                                    || self.adjacent_family(true).is_none(),
                            )
                            .on_click(cx.listener(|d, _, w, cx| {
                                if d.geometry_live(w, cx)
                                    && d.draft == d.current
                                    && d.draft_size == d.font_size
                                    && let Some(family) = d.adjacent_family(true)
                                {
                                    d.draft_family = family;
                                    cx.notify();
                                }
                            })),
                    ),
            )
            .child(tr(cx, M::DisplayPaneFamilyPolicy))
            .child(
                Button::new("pane-font-size-apply")
                    .label(tr(cx, M::DisplayPaneFontApply))
                    .disabled(
                        !geometry_live
                            || !self.geometry_changed()
                            || self.draft != self.current
                            || self.target_geometry().is_none(),
                    )
                    .on_click(cx.listener(|d, _, w, cx| d.apply_geometry(w, cx))),
            )
            .child(
                Button::new("pane-display-apply")
                    .label("应用本窗格显示")
                    .disabled(!live || self.current == self.draft || self.geometry_changed())
                    .on_click(cx.listener(|d, _, w, cx| d.apply(w, cx))),
            )
            .child(
                Button::new("pane-display-cancel")
                    .label("取消")
                    .on_click(cx.listener(|d, _, w, cx| d.close(w, cx))),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[::core::prelude::v1::test]
    fn exact_display_frame_revision_and_review_owner_are_required() {
        let first = Rc::new(Cell::new(false));
        let other = Rc::new(Cell::new(false));
        assert!(current_review(Some(&first), &first));
        assert!(!current_review(Some(&other), &first));
        first.set(true);
        assert!(!current_review(Some(&first), &first));
        let mut terminal = terminal_runtime::Terminal::new(Viewport::new(20, 4));
        let visual = VisualSettings {
            cursor: CursorMode::Bar,
            cursor_blink: true,
            scheme: Scheme::NexaTerm,
        };
        let receipt = Receipt {
            generation: 7,
            revision: 1,
            visual,
        };
        assert!(!matches_receipt(7, &terminal.frame(), receipt));
        assert_eq!(terminal.set_visual(0, visual), Some(1));
        assert!(matches_receipt(7, &terminal.frame(), receipt));
        assert!(!matches_receipt(8, &terminal.frame(), receipt));
    }
    #[::core::prelude::v1::test]
    fn live_font_review_requires_measured_exact_canvas_frame_and_paint_receipt() {
        // Synthetic model only; no actual text-system font installation or
        // worker/protocol success is manufactured by the GUI.
        let mut old_frame = terminal_runtime::Terminal::new(Viewport::new(12, 4)).frame();
        let bounds = Bounds {
            origin: point(px(10.), px(20.)),
            size: size(px(90.), px(73.)),
        };
        old_frame.display =
            terminal_runtime::display::DisplayConfig::new(12, CursorMode::Block, Scheme::Native)
                .unwrap();
        assert!(GeometryCanvas::from_frame(7, &old_frame, bounds, 1).is_none());
        let old_geometry = CellGeometry::new(7.5, 18.25).unwrap();
        old_frame.display = old_frame.display.with_measured_geometry(old_geometry);
        old_frame.display_revision = 3;
        let canvas = GeometryCanvas::from_frame(7, &old_frame, bounds, 1).unwrap();
        assert!(canvas.matches_frame(7, &old_frame));
        assert!(!canvas.matches_frame(8, &old_frame));
        let mut changed = bounds;
        changed.size.width += px(1.);
        // Same old viewport, different actual reviewed canvas.
        assert_ne!(
            GeometryCanvas::from_frame(7, &old_frame, changed, 2),
            Some(canvas)
        );
        // A -> B -> A layout cannot revive the old review even if the
        // viewport and exact pixel bounds are identical again.
        assert_ne!(
            GeometryCanvas::from_frame(7, &old_frame, bounds, 3),
            Some(canvas)
        );
        let target = CellGeometry::new(9.5, 24.25).unwrap();
        assert!(canvas.request(12, old_geometry).is_none());
        assert!(canvas.request(17, target).is_none());
        let request = canvas.request(16, target).unwrap();
        assert_eq!(request.expected_revision(), 3);
        assert_eq!(request.expected_viewport(), Viewport::new(12, 4));
        assert_eq!(request.viewport(), Viewport::new(9, 3));
        let receipt = GeometryReceipt {
            generation: 7,
            revision: 4,
            viewport: request.viewport(),
            font_size: 16,
            font_family: None,
            geometry: target,
        };
        assert!(!matches_geometry_receipt(7, &old_frame, receipt));
        assert!(!canvas.matches_receipt(receipt, bounds, 1));
        let mut next = terminal_runtime::Terminal::new(request.viewport()).frame();
        next.display =
            terminal_runtime::display::DisplayConfig::new(16, CursorMode::Block, Scheme::Native)
                .unwrap()
                .with_measured_geometry(target);
        next.display_revision = 4;
        assert!(matches_geometry_receipt(7, &next, receipt));
        assert!(!matches_geometry_receipt(8, &next, receipt));
        let painted = GeometryCanvas::from_frame(7, &next, bounds, 1).unwrap();
        assert!(painted.matches_receipt(receipt, bounds, 1));
        assert!(!painted.matches_receipt(receipt, changed, 2));
        assert!(!painted.matches_receipt(receipt, bounds, 3));
        let other_family = GeometryReceipt {
            font_family: FontFamilyId::new(1),
            ..receipt
        };
        assert!(!matches_geometry_receipt(7, &next, other_family));
        assert!(!painted.matches_receipt(other_family, bounds, 1));
        next.display_revision = 5;
        assert!(!matches_geometry_receipt(7, &next, receipt));
    }
}
