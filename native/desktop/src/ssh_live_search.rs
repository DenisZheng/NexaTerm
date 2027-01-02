//! Inline active-grid search. All requests and decorations belong to one pane,
//! its current generation, exact terminal frame and explicit local query.
use super::*;
use crate::shortcut_runtime;
use gpui_kit::component::{
    Selectable, WindowExt,
    input::{Input as TextInput, InputEvent, InputState},
};
use session_core::profiles::ui_preferences::shortcuts::{ActionId, Focus, Invocation};
use session_core::terminal_local::{NavigationReceipt, NavigationTask, SearchTask};
use std::sync::Arc;
use terminal_runtime::{
    Frame,
    search::{Completeness, GridStamp, SearchPlan, SearchQuery, VisibleRange},
};

// Escape and Enter remain local panel controls, not configurable routes.
fn local_panel_key(event: &KeyDownEvent) -> Option<&str> {
    let m = event.keystroke.modifiers;
    if event.is_held
        || event.prefer_character_input
        || m.control
        || m.alt
        || m.platform
        || m.function
    {
        return None;
    }
    match event.keystroke.key.as_str() {
        "escape" if !m.shift => Some("escape"),
        "enter" => Some("enter"),
        _ => None,
    }
}
#[derive(Clone)]
struct Binding {
    generation: u64,
    stamp: GridStamp,
    text: SharedString,
    case_sensitive: bool,
}
impl Binding {
    fn current(&self, generation: u64, frame: &Frame, text: &str, case_sensitive: bool) -> bool {
        self.generation == generation
            && frame.grid_stamp() == Some(self.stamp)
            && self.text.as_ref() == text
            && self.case_sensitive == case_sensitive
    }
}

enum Pending {
    Search {
        task: SearchTask,
        deadline: Instant,
    },
    Navigate {
        task: NavigationTask,
        receipt: Option<NavigationReceipt>,
        deadline: Instant,
        index: usize,
    },
}

pub(super) struct LiveSearch {
    generation: u64,
    window: WindowId,
    token: Rc<()>,
    input: Entity<InputState>,
    _subscription: Subscription,
    case_sensitive: bool,
    binding: Option<Binding>,
    plan: Option<Arc<SearchPlan>>,
    selected: Option<usize>,
    pending: Option<Pending>,
    notice: Option<&'static str>,
}
impl LiveSearch {
    fn clear_result(&mut self, notice: Option<&'static str>) {
        self.pending = None;
        self.binding = None;
        self.plan = None;
        self.selected = None;
        self.notice = notice;
    }
    fn current(&self, generation: u64, frame: &Frame, cx: &App) -> bool {
        self.binding.as_ref().is_some_and(|binding| {
            binding.current(
                generation,
                frame,
                self.input.read(cx).value().as_ref(),
                self.case_sensitive,
            )
        })
    }
}

fn next_index(count: usize, selected: Option<usize>, previous: bool) -> Option<usize> {
    if count == 0 {
        return None;
    }
    match selected.filter(|&i| i < count) {
        None => Some(if previous { count - 1 } else { 0 }),
        Some(i) => Some(if previous {
            if i == 0 { count - 1 } else { i - 1 }
        } else {
            (i + 1) % count
        }),
    }
}

impl SshView {
    pub(crate) fn invalidate_live_search(&mut self) -> bool {
        self.live_search.take().is_some()
    }
    pub(super) fn live_search_scope(&self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !window.is_window_active()
            || !self.focus.is_rendered(window)
            || window.has_active_dialog(cx)
            || self.connected_generation().is_none()
            || !self.quick_search_allowed()
            || self.remote_drag
            || self.selection.as_ref().is_some_and(|s| s.dragging)
        {
            return false;
        }
        let Some((workspace, bound_window)) = &self.pane_modal_workspace else {
            return false;
        };
        *bound_window == window.window_handle().window_id()
            && workspace.upgrade().is_some_and(|workspace| {
                workspace
                    .read(cx)
                    .allows_live_terminal_search(cx.entity_id())
            })
    }
    fn search_matches(&self, token: &Rc<()>, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.live_search_scope(window, cx)
            && self.live_search.as_ref().is_some_and(|s| {
                Rc::ptr_eq(&s.token, token)
                    && s.generation == self.session.generation()
                    && s.window == window.window_handle().window_id()
                    && (self.search_scope.contains_focused(window, cx)
                        || s.input.read(cx).focus_handle(cx).is_focused(window))
                    && !s.input.read(cx).is_composing()
            })
    }

    pub(super) fn open_live_search(
        &mut self,
        generation: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.connected_generation() != Some(generation)
            || !self.live_search_scope(window, cx)
            || self.session.frame().grid_stamp().is_none()
        {
            return false;
        }
        if let Some(search) = &self.live_search {
            if search.input.read(cx).is_composing() {
                return false;
            }
            search.input.read(cx).focus_handle(cx).focus(window, cx);
            return true;
        }
        window.invalidate_interaction_scope();
        self.invalidate_select_all();
        self.abandon_ime();
        self.selection = None;
        self.reset_pointer();
        let token = Rc::new(());
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("搜索当前终端"));
        let observed = token.clone();
        let subscription = cx.subscribe(
            &input,
            move |pane: &mut SshView, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change)
                    && let Some(s) = pane
                        .live_search
                        .as_mut()
                        .filter(|s| Rc::ptr_eq(&s.token, &observed))
                {
                    s.clear_result(None);
                    cx.notify();
                }
            },
        );
        let input_focus = input.read(cx).focus_handle(cx);
        self.live_search = Some(LiveSearch {
            generation,
            window: window.window_handle().window_id(),
            token,
            input,
            _subscription: subscription,
            case_sensitive: false,
            binding: None,
            plan: None,
            selected: None,
            pending: None,
            notice: None,
        });
        // A context-menu invocation explicitly selects this same active pane.
        // The input focus is installed in the next render, not a PTY handler.
        input_focus.focus(window, cx);
        cx.notify();
        true
    }

    fn close_live_search(&mut self, token: &Rc<()>, window: &mut Window, cx: &mut Context<Self>) {
        if !self.search_matches(token, window, cx) {
            return;
        }
        window.invalidate_interaction_scope();
        self.revoke_mcp_monitor();
        self.invalidate_live_search();
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn submit_live_search(&mut self, token: &Rc<()>, window: &mut Window, cx: &mut Context<Self>) {
        if !self.search_matches(token, window, cx) {
            return;
        }
        let generation = self.session.generation();
        let Some(stamp) = self.session.frame().grid_stamp() else {
            return;
        };
        let Some(s) = self.live_search.as_mut() else {
            return;
        };
        if s.pending.is_some() {
            return;
        }
        let value = s.input.read(cx).value();
        s.clear_result(None);
        match SearchQuery::new(value.as_ref(), s.case_sensitive) {
            Ok(query) => match self.session.request_search(generation, stamp, query) {
                Ok(task) => {
                    s.binding = Some(Binding {
                        generation,
                        stamp,
                        text: value,
                        case_sensitive: s.case_sensitive,
                    });
                    s.pending = Some(Pending::Search {
                        task,
                        deadline: Instant::now() + Duration::from_secs(2),
                    });
                    s.notice = Some("搜索当前保留的终端文本…");
                    self.selection = None;
                }
                Err(_) => s.notice = Some("终端本地查询繁忙或画面已变化；请重新搜索。"),
            },
            Err(_) => s.notice = Some("请输入非空单行字面文本（最多 256 字符 / 1024 字节）。"),
        }
        cx.notify();
    }

    fn navigate_live_search(
        &mut self,
        token: &Rc<()>,
        previous: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.search_matches(token, window, cx) {
            return false;
        }
        let Some(s) = self.live_search.as_mut() else {
            return false;
        };
        if !s.current(self.session.generation(), self.session.frame(), cx) || s.pending.is_some() {
            return false;
        }
        let Some(plan) = &s.plan else {
            return false;
        };
        let Some(index) = next_index(plan.count(), s.selected, previous) else {
            return false;
        };
        self.start_search_navigation(index, cx)
    }

    fn start_search_navigation(&mut self, index: usize, cx: &mut Context<Self>) -> bool {
        let Some(s) = self.live_search.as_mut() else {
            return false;
        };
        let Some(plan) = s.plan.as_ref() else {
            return false;
        };
        if !s.current(self.session.generation(), self.session.frame(), cx)
            || s.pending.is_some()
            || index >= plan.count()
        {
            return false;
        }
        match self
            .session
            .request_search_navigation(s.generation, plan.clone(), index)
        {
            Ok(task) => {
                self.selection = None;
                s.pending = Some(Pending::Navigate {
                    task,
                    receipt: None,
                    deadline: Instant::now() + Duration::from_secs(2),
                    index,
                });
                s.notice = Some("等待本窗格实际定位…");
            }
            Err(_) => s.notice = Some("画面已变化或本地查询繁忙；请重试。"),
        }
        cx.notify();
        true
    }

    pub(super) fn poll_live_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(s) = self.live_search.as_ref() else {
            return;
        };
        let token = s.token.clone();
        // During input composition retain the panel, but retire any previous
        // result. Never admit or apply a job while the platform owns input.
        let scope_ok = self.live_search_scope(window, cx)
            && s.generation == self.session.generation()
            && s.window == window.window_handle().window_id()
            && (self.search_scope.contains_focused(window, cx)
                || s.input.read(cx).focus_handle(cx).is_focused(window));
        if !scope_ok {
            self.invalidate_live_search();
            cx.notify();
            return;
        }
        let Some(s) = self.live_search.as_mut() else {
            return;
        };
        if s.binding.is_some()
            && (!s.current(self.session.generation(), self.session.frame(), cx)
                || s.input.read(cx).is_composing())
        {
            s.clear_result(Some("终端内容或查询已变化；请重新搜索。"));
            cx.notify();
            return;
        }
        let Some(pending) = s.pending.as_mut() else {
            return;
        };
        match pending {
            Pending::Search { task, deadline } => {
                if Instant::now() >= *deadline {
                    s.clear_result(Some("本地搜索超时；请重新搜索。"));
                    cx.notify();
                    return;
                }
                if task.generation() != s.generation {
                    s.clear_result(Some("原连接已结束。"));
                    cx.notify();
                    return;
                }
                let Some(result) = task.poll() else {
                    return;
                };
                s.pending = None;
                match result {
                    Ok(plan) if s.binding.as_ref().is_some_and(|b| b.stamp == plan.stamp()) => {
                        let initial = plan
                            .visible_ranges(self.session.frame())
                            .ok()
                            .and_then(|v| v.first().map(|r| r.match_index))
                            .or_else(|| plan.count().checked_sub(1));
                        s.plan = Some(plan);
                        s.notice = None;
                        // Initial positioning is part of this explicit search.
                        if let Some(index) = initial
                            && self.search_matches(&token, window, cx)
                        {
                            self.start_search_navigation(index, cx);
                        }
                    }
                    _ => s.clear_result(Some("搜索已过期或中止；请重新搜索。")),
                }
                cx.notify();
            }
            Pending::Navigate {
                task,
                receipt,
                deadline,
                index,
            } => {
                if task.generation() != s.generation {
                    s.clear_result(Some("原连接已结束。"));
                    cx.notify();
                    return;
                }
                if receipt.is_none()
                    && let Some(result) = task.poll()
                {
                    match result {
                        Ok(r)
                            if r.index == *index
                                && s.binding.as_ref().is_some_and(|b| b.stamp == r.stamp) =>
                        {
                            *receipt = Some(r)
                        }
                        _ => {
                            s.pending = None;
                            s.notice = Some("定位已过期或中止；请重新搜索。");
                            cx.notify();
                            return;
                        }
                    }
                }
                if receipt.as_ref().is_some_and(|r| {
                    self.session.frame().grid_stamp() == Some(r.stamp)
                        && self.session.frame().display_offset == r.display_offset
                }) {
                    s.selected = Some(*index);
                    s.pending = None;
                    s.notice = None;
                    cx.notify();
                } else if Instant::now() >= *deadline {
                    s.pending = None;
                    s.notice = Some("未观察到准确定位画面；请重试。");
                    cx.notify();
                }
            }
        }
    }

    pub(super) fn live_search_shortcut(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let generation = self.session.generation();
        if !self.focus.is_focused(window)
            || cx.has_active_drag()
            || !self.live_search_scope(window, cx)
            || self.connected_generation() != Some(generation)
            || self.session.frame().grid_stamp().is_none()
            || self
                .live_search
                .as_ref()
                .is_some_and(|s| s.input.read(cx).is_composing())
        {
            return false;
        }
        match shortcut_runtime::decide(cx, event, false, Focus::Terminal, &[ActionId::Find]) {
            Some(Invocation::Run(ActionId::Find)) => self.open_live_search(generation, window, cx),
            Some(Invocation::Held(ActionId::Find)) => true,
            _ => false,
        }
    }

    fn search_panel_key(
        &mut self,
        token: &Rc<()>,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if cx.has_active_drag() || !self.search_matches(token, window, cx) {
            return;
        }
        // Next/previous can only be consumed for an exact current query and
        // grid stamp with an actual navigable plan and no pending job.
        let navigable = self.live_search.as_ref().is_some_and(|s| {
            s.current(self.session.generation(), self.session.frame(), cx)
                && s.pending.is_none()
                && s.plan.as_ref().is_some_and(|p| p.count() > 0)
        });
        let available: &[ActionId] = if navigable {
            &[ActionId::Find, ActionId::FindNext, ActionId::FindPrevious]
        } else if self.session.frame().grid_stamp().is_some() {
            &[ActionId::Find]
        } else {
            &[]
        };
        let invocation =
            shortcut_runtime::decide(cx, event, false, Focus::TerminalSearch, available);
        let handled = match invocation {
            Some(Invocation::Held(_)) => true,
            Some(Invocation::Run(ActionId::Find)) => {
                self.open_live_search(self.session.generation(), window, cx)
            }
            Some(Invocation::Run(ActionId::FindNext)) => {
                self.navigate_live_search(token, false, window, cx)
            }
            Some(Invocation::Run(ActionId::FindPrevious)) => {
                self.navigate_live_search(token, true, window, cx)
            }
            _ => match local_panel_key(event) {
                Some("escape") => {
                    self.close_live_search(token, window, cx);
                    true
                }
                Some("enter") => {
                    if !self.navigate_live_search(
                        token,
                        event.keystroke.modifiers.shift,
                        window,
                        cx,
                    ) {
                        self.submit_live_search(token, window, cx);
                    }
                    true
                }
                _ => false,
            },
        };
        if handled {
            cx.stop_propagation();
        }
    }

    pub(super) fn search_overlays(
        &self,
        shown: &Frame,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<(VisibleRange, bool)> {
        let Some(s) = self.live_search.as_ref() else {
            return Vec::new();
        };
        if !self.live_search_scope(window, cx)
            || !self.search_scope.contains_focused(window, cx)
            || self.selection.is_some()
            || !s.current(self.session.generation(), self.session.frame(), cx)
            || s.input.read(cx).is_composing()
        {
            return Vec::new();
        }
        let Some(plan) = s.plan.as_ref() else {
            return Vec::new();
        };
        plan.visible_ranges(shown)
            .unwrap_or_default()
            .into_iter()
            .map(|r| {
                let selected = s.selected == Some(r.match_index);
                (r, selected)
            })
            .collect()
    }

    pub(super) fn render_live_search(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.live_search_scope(window, cx) {
            return None;
        }
        let s = self.live_search.as_ref()?;
        let token = s.token.clone();
        let current = s.current(self.session.generation(), self.session.frame(), cx);
        let plan = s.plan.as_ref().filter(|_| current);
        let can_navigate = plan.is_some_and(|p| p.count() > 0) && s.pending.is_none();
        let count = plan.map_or_else(
            || "—".to_string(),
            |p| {
                let selected = s
                    .selected
                    .map_or_else(|| "—".into(), |i| (i + 1).to_string());
                match p.completeness() {
                    Completeness::Complete => format!("{selected}/{}", p.count()),
                    Completeness::Partial(_) => format!("{selected}/{}（部分）", p.count()),
                }
            },
        );
        let open_key = token.clone();
        let search = token.clone();
        let previous = token.clone();
        let next = token.clone();
        let case = token.clone();
        let close = token.clone();
        Some(
            div()
                .id("live-terminal-find-panel")
                .absolute()
                .top_0()
                .right_0()
                .w_full()
                .max_w(px(420.))
                .flex()
                .flex_col()
                .gap_1()
                .p_2()
                .bg(rgb(0x263241))
                .text_color(rgb(0xe5e7eb))
                .border_1()
                .border_color(rgb(0x64748b))
                .text_size(px(13.))
                .occlude()
                .capture_key_down(cx.listener(move |p, event, window, cx| {
                    p.search_panel_key(&open_key, event, window, cx)
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(div().flex_1().min_w(px(0.)).child(TextInput::new(&s.input)))
                        .child(
                            Button::new("live-find-submit")
                                .xsmall()
                                .compact()
                                .label("查找")
                                .disabled(s.pending.is_some())
                                .on_click(cx.listener(move |p, _, w, cx| {
                                    p.submit_live_search(&search, w, cx)
                                })),
                        )
                        .child(
                            Button::new("live-find-close")
                                .xsmall()
                                .compact()
                                .label("×")
                                .on_click(cx.listener(move |p, _, w, cx| {
                                    p.close_live_search(&close, w, cx)
                                })),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(
                            Button::new("live-find-case")
                                .xsmall()
                                .compact()
                                .label("Aa")
                                .selected(s.case_sensitive)
                                .on_click(cx.listener(move |p, _, w, cx| {
                                    if p.search_matches(&case, w, cx)
                                        && let Some(s) = p.live_search.as_mut()
                                    {
                                        s.case_sensitive = !s.case_sensitive;
                                        s.clear_result(None);
                                        cx.notify();
                                    }
                                })),
                        )
                        .child(
                            Button::new("live-find-previous")
                                .xsmall()
                                .compact()
                                .label("上一个")
                                .disabled(!can_navigate)
                                .on_click(cx.listener(move |p, _, w, cx| {
                                    p.navigate_live_search(&previous, true, w, cx);
                                })),
                        )
                        .child(
                            Button::new("live-find-next")
                                .xsmall()
                                .compact()
                                .label("下一个")
                                .disabled(!can_navigate)
                                .on_click(cx.listener(move |p, _, w, cx| {
                                    p.navigate_live_search(&next, false, w, cx);
                                })),
                        )
                        .child(div().flex_1().truncate().child(count)),
                )
                .children(
                    s.notice
                        .map(|n| div().text_xs().whitespace_normal().child(n)),
                )
                .into_any_element(),
        )
    }
}

pub(super) fn paint_overlays(
    overlays: &[(VisibleRange, bool)],
    display: terminal_runtime::display::DisplayConfig,
    expected: (usize, usize),
    bounds: Bounds<Pixels>,
    window: &mut Window,
) {
    let geometry = display.geometry();
    let width = geometry.width();
    let height = geometry.height();
    let Some(viewport) =
        geometry.viewport_for(f32::from(bounds.size.width), f32::from(bounds.size.height))
    else {
        return;
    };
    let columns = usize::from(viewport.columns());
    let rows = usize::from(viewport.rows());
    if (columns, rows) != expected {
        return;
    }
    for (range, selected) in overlays {
        if range.row >= rows || range.columns.start >= columns {
            continue;
        }
        let end = range.columns.end;
        if end > expected.0 {
            continue;
        }
        if end <= range.columns.start {
            continue;
        }
        let rect = Bounds {
            origin: bounds.origin
                + point(
                    px(range.columns.start as f32 * width),
                    px(range.row as f32 * height),
                ),
            size: size(px((end - range.columns.start) as f32 * width), px(height)),
        };
        window.paint_quad(fill(
            rect,
            rgba(if *selected { 0xf9731666 } else { 0xfacc1540 }),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use terminal_runtime::Terminal;
    #[::core::prelude::v1::test]
    fn local_search_panel_controls_never_claim_ime_fn_or_held_keys() {
        let mut event = KeyDownEvent {
            keystroke: Keystroke {
                key: "escape".into(),
                ..Default::default()
            },
            is_held: false,
            prefer_character_input: false,
        };
        assert_eq!(local_panel_key(&event), Some("escape"));
        event.is_held = true;
        assert_eq!(local_panel_key(&event), None);
        event.is_held = false;
        event.prefer_character_input = true;
        assert_eq!(local_panel_key(&event), None);
        event.prefer_character_input = false;
        event.keystroke.modifiers.function = true;
        assert_eq!(local_panel_key(&event), None);
        event.keystroke.modifiers.function = false;
        event.keystroke.key = "enter".into();
        event.keystroke.modifiers.shift = true;
        assert_eq!(local_panel_key(&event), Some("enter"));
        event.keystroke.modifiers.alt = true;
        assert_eq!(local_panel_key(&event), None);
    }
    #[::core::prelude::v1::test]
    fn exact_binding_rejects_same_text_other_owner_generation_case_and_changed_grid() {
        let mut terminal = Terminal::new(Viewport::new(12, 2));
        terminal.feed(b"marked");
        let b = Binding {
            generation: 1,
            stamp: terminal.grid_stamp().unwrap(),
            text: "marked".into(),
            case_sensitive: false,
        };
        assert!(b.current(1, &terminal.frame(), "marked", false));
        assert!(!b.current(2, &terminal.frame(), "marked", false));
        assert!(!b.current(1, &terminal.frame(), "marked", true));
        assert!(!b.current(1, &terminal.frame(), "mark", false));
        let mut other = Terminal::new(Viewport::new(12, 2));
        other.feed(b"marked");
        assert!(!b.current(1, &other.frame(), "marked", false));
        terminal.feed(b"!");
        assert!(!b.current(1, &terminal.frame(), "marked", false));
    }
    #[::core::prelude::v1::test]
    fn next_previous_wrap_and_empty_partial_never_select_invalid_index() {
        assert_eq!(next_index(0, None, false), None);
        assert_eq!(next_index(2, None, false), Some(0));
        assert_eq!(next_index(2, None, true), Some(1));
        assert_eq!(next_index(2, Some(1), false), Some(0));
        assert_eq!(next_index(2, Some(0), true), Some(1));
        assert_eq!(next_index(2, Some(999), true), Some(1));
    }
}
