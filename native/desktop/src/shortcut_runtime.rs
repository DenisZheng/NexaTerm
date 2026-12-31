//! Metadata-driven local shortcut decisions. Every caller supplies live
//! recipient, focus and route availability before a key may be consumed.
use gpui_kit::{App, Global, KeyDownEvent};
use session_core::profiles::ui_preferences::{
    UiPreferencesStore,
    shortcuts::{
        ActionId, Context as RouteContext, Focus, Invocation, KeyEvent, Modifiers, Overrides,
    },
};

pub(crate) const ROUTED: &[ActionId] = &[
    ActionId::QuickOpen,
    ActionId::OpenSettings,
    ActionId::NewTab,
    ActionId::CloseTab,
    ActionId::CommandSender,
    ActionId::AiLocal,
    ActionId::Find,
    ActionId::FindNext,
    ActionId::FindPrevious,
];

#[derive(Clone, Debug, Default)]
pub(crate) struct ShortcutRuntime {
    pub overrides: Overrides,
    /// False means the file could not be read. Startup falls back to native
    /// defaults without repair or persistence.
    pub readable: bool,
}
impl Global for ShortcutRuntime {}

pub(crate) fn publish(store: Option<&UiPreferencesStore>, cx: &mut App) {
    cx.set_global(ShortcutRuntime {
        overrides: store.map_or_else(Overrides::default, |s| s.settings().shortcuts),
        readable: store.is_some(),
    });
    cx.refresh_windows();
}
pub(crate) fn active(cx: &App) -> ShortcutRuntime {
    cx.try_global::<ShortcutRuntime>()
        .cloned()
        .unwrap_or_default()
}

/// A GPUI key event uses the raw logical key, never key_char. The caller
/// computes composing from actual input/terminal ownership. No mutation of the
/// toolkit keymap, platform event, focus or remote terminal.
pub(crate) fn decide_for(
    bindings: &Overrides,
    event: &KeyDownEvent,
    composing: bool,
    context: RouteContext,
    available: &[ActionId],
) -> Option<Invocation> {
    let k = &event.keystroke;
    let modifiers = k.modifiers;
    let event = KeyEvent {
        key: &k.key,
        modifiers: Modifiers {
            ctrl: modifiers.control,
            shift: modifiers.shift,
            alt: modifiers.alt,
            meta: modifiers.platform,
        },
        composing,
        prefer_character_input: event.prefer_character_input,
        function: modifiers.function,
        held: event.is_held,
    };
    // Reject even caller mistakes: unimplemented registry actions cannot be
    // admitted by this desktop runtime merely because metadata exists.
    if available.iter().any(|id| !ROUTED.contains(id)) {
        return None;
    }
    bindings.match_event(event, context, available)
}
pub(crate) fn decide(
    cx: &App,
    event: &KeyDownEvent,
    composing: bool,
    focus: Focus,
    available: &[ActionId],
) -> Option<Invocation> {
    // Only call after exact active/unblocked/current owner checks. Empty
    // availability and Other focus fail closed in the pure decision layer.
    let context = RouteContext {
        active: true,
        unblocked: true,
        owner_current: true,
        focus,
    };
    if let Some(runtime) = cx.try_global::<ShortcutRuntime>() {
        decide_for(&runtime.overrides, event, composing, context, available)
    } else {
        decide_for(&Overrides::default(), event, composing, context, available)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::Keystroke;
    use session_core::profiles::ui_preferences::shortcuts::Chord;

    fn event(key: &str, control: bool, shift: bool) -> KeyDownEvent {
        let mut keystroke = Keystroke {
            key: key.into(),
            ..Default::default()
        };
        keystroke.modifiers.control = control;
        keystroke.modifiers.shift = shift;
        KeyDownEvent {
            keystroke,
            is_held: false,
            prefer_character_input: false,
        }
    }
    fn context(focus: Focus) -> RouteContext {
        RouteContext {
            active: true,
            unblocked: true,
            owner_current: true,
            focus,
        }
    }
    #[test]
    fn configured_gpui_events_admit_only_exact_current_route() {
        let mut overrides = Overrides::default();
        overrides
            .edit(
                ActionId::Find,
                Some(Chord::parse("Ctrl+Shift+J").unwrap()),
                ROUTED,
            )
            .unwrap();
        let mut key = event("j", true, true);
        let route = [ActionId::Find];
        assert_eq!(
            decide_for(&overrides, &key, false, context(Focus::Terminal), &route),
            Some(Invocation::Run(ActionId::Find))
        );
        assert_eq!(
            decide_for(
                &overrides,
                &event("f", true, true),
                false,
                context(Focus::Terminal),
                &route
            ),
            None
        );
        key.is_held = true;
        assert_eq!(
            decide_for(&overrides, &key, false, context(Focus::Terminal), &route),
            Some(Invocation::Held(ActionId::Find))
        );
        for focus in [Focus::Other, Focus::Workspace, Focus::AiInput] {
            assert_eq!(
                decide_for(&overrides, &key, false, context(focus), &route),
                None
            );
        }
        assert_eq!(
            decide_for(&overrides, &key, true, context(Focus::Terminal), &route),
            None
        );
        assert_eq!(
            decide_for(&overrides, &key, false, context(Focus::Terminal), &[]),
            None
        );
        let mut stale = context(Focus::Terminal);
        stale.owner_current = false;
        assert_eq!(decide_for(&overrides, &key, false, stale, &route), None);
        key.keystroke.modifiers.function = true;
        assert_eq!(
            decide_for(&overrides, &key, false, context(Focus::Terminal), &route),
            None
        );
        key.keystroke.modifiers.function = false;
        key.keystroke.modifiers.alt = true;
        assert_eq!(
            decide_for(&overrides, &key, false, context(Focus::Terminal), &route),
            None
        );
        key.keystroke.modifiers.alt = false;
        key.prefer_character_input = true;
        assert_eq!(
            decide_for(&overrides, &key, false, context(Focus::Terminal), &route),
            None
        );
        overrides.edit(ActionId::Find, None, ROUTED).unwrap();
        assert_eq!(
            decide_for(
                &overrides,
                &event("j", true, true),
                false,
                context(Focus::Terminal),
                &route
            ),
            None
        );
    }
    #[test]
    fn new_close_sender_and_ai_review_are_scoped_actual_routes() {
        let bindings = Overrides::default();
        for (id, key, focus) in [
            (ActionId::NewTab, "t", Focus::Terminal),
            (ActionId::CloseTab, "w", Focus::Terminal),
            (ActionId::CommandSender, "k", Focus::Workspace),
        ] {
            assert_eq!(
                decide_for(
                    &bindings,
                    &event(key, true, true),
                    false,
                    context(focus),
                    &[id]
                ),
                Some(Invocation::Run(id))
            );
            assert_eq!(
                decide_for(
                    &bindings,
                    &event(key, true, true),
                    false,
                    context(Focus::Other),
                    &[id]
                ),
                None
            );
            assert_eq!(
                decide_for(
                    &bindings,
                    &event(key, true, true),
                    false,
                    context(focus),
                    &[]
                ),
                None
            );
        }
        let enter = event("enter", false, false);
        assert_eq!(
            decide_for(
                &bindings,
                &enter,
                false,
                context(Focus::AiInput),
                &[ActionId::AiLocal]
            ),
            Some(Invocation::Run(ActionId::AiLocal))
        );
        assert_eq!(
            decide_for(
                &bindings,
                &enter,
                false,
                context(Focus::Terminal),
                &[ActionId::AiLocal]
            ),
            None
        );
        assert_eq!(
            decide_for(
                &bindings,
                &enter,
                true,
                context(Focus::AiInput),
                &[ActionId::AiLocal]
            ),
            None
        );
        assert_eq!(
            decide_for(&bindings, &enter, false, context(Focus::AiInput), &[]),
            None
        );
    }

    #[test]
    fn preferences_binding_can_be_reassigned_disabled_and_never_uses_stale_default() {
        let mut bindings = Overrides::default();
        let available = [ActionId::OpenSettings];
        let focus = context(Focus::Workspace);
        bindings
            .edit(
                ActionId::OpenSettings,
                Some(Chord::parse("Ctrl+Shift+Y").unwrap()),
                ROUTED,
            )
            .unwrap();
        assert_eq!(
            decide_for(
                &bindings,
                &event(",", true, false),
                false,
                focus,
                &available
            ),
            None
        );
        assert_eq!(
            decide_for(&bindings, &event("y", true, true), false, focus, &available),
            Some(Invocation::Run(ActionId::OpenSettings))
        );
        bindings.edit(ActionId::OpenSettings, None, ROUTED).unwrap();
        assert_eq!(
            decide_for(&bindings, &event("y", true, true), false, focus, &available),
            None
        );
        bindings.reset(ActionId::OpenSettings, ROUTED).unwrap();
        assert_eq!(
            decide_for(
                &bindings,
                &event(",", true, false),
                false,
                focus,
                &available
            ),
            Some(Invocation::Run(ActionId::OpenSettings))
        );
    }

    #[test]
    fn physical_ctrl_letters_clipboard_and_ineligible_settings_remain_unclaimed() {
        let bindings = Overrides::default();
        for key in ["a", "c", "d", "v", "z"] {
            assert_eq!(
                decide_for(
                    &bindings,
                    &event(key, true, false),
                    false,
                    context(Focus::Terminal),
                    ROUTED
                ),
                None
            );
        }
        for key in ["c", "v"] {
            assert_eq!(
                decide_for(
                    &bindings,
                    &event(key, true, true),
                    false,
                    context(Focus::Terminal),
                    ROUTED
                ),
                None
            );
        }
        assert_eq!(
            decide_for(
                &bindings,
                &event(",", true, false),
                false,
                context(Focus::Terminal),
                &[ActionId::OpenSettings]
            ),
            Some(Invocation::Run(ActionId::OpenSettings))
        );
        assert_eq!(
            decide_for(
                &bindings,
                &event(",", true, false),
                false,
                context(Focus::Other),
                &[ActionId::OpenSettings]
            ),
            None
        );
        assert_eq!(
            decide_for(
                &bindings,
                &event(",", true, false),
                false,
                context(Focus::Workspace),
                &[]
            ),
            None
        );
        let mut held = event(",", true, false);
        held.is_held = true;
        assert_eq!(
            decide_for(
                &bindings,
                &held,
                false,
                context(Focus::Workspace),
                &[ActionId::OpenSettings]
            ),
            Some(Invocation::Held(ActionId::OpenSettings))
        );
        assert_eq!(
            decide_for(
                &bindings,
                &held,
                true,
                context(Focus::Workspace),
                &[ActionId::OpenSettings]
            ),
            None
        );
        assert_eq!(
            decide_for(
                &bindings,
                &event("f3", false, false),
                false,
                context(Focus::Terminal),
                &[ActionId::FindNext]
            ),
            None
        );
        assert_eq!(
            decide_for(
                &bindings,
                &event("f3", false, false),
                false,
                context(Focus::TerminalSearch),
                &[ActionId::FindNext]
            ),
            Some(Invocation::Run(ActionId::FindNext))
        );
    }
}
