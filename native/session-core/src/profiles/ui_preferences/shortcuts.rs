//! Bounded metadata-only shortcut registry. Nothing installs a binding or
//! invokes an action; the live UI must separately supply actual route/focus proof.
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{self, MapAccess, Visitor},
};
use std::{collections::BTreeMap, fmt};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub enum ActionId {
    #[serde(rename = "connection.quickOpen")]
    QuickOpen,
    #[serde(rename = "settings.open")]
    OpenSettings,
    #[serde(rename = "terminal.newTab")]
    NewTab,
    #[serde(rename = "terminal.closeTab")]
    CloseTab,
    #[serde(rename = "terminal.search.toggle")]
    Find,
    #[serde(rename = "terminal.search.next")]
    FindNext,
    #[serde(rename = "terminal.search.previous")]
    FindPrevious,
    #[serde(rename = "ai.sendMessage")]
    AiLocal,
    #[serde(rename = "commandSender.toggle")]
    CommandSender,
}
pub const ACTIONS: [ActionId; 9] = [
    ActionId::QuickOpen,
    ActionId::OpenSettings,
    ActionId::NewTab,
    ActionId::CloseTab,
    ActionId::Find,
    ActionId::FindNext,
    ActionId::FindPrevious,
    ActionId::AiLocal,
    ActionId::CommandSender,
];
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Scope {
    Global,
    Terminal,
    TerminalSearch,
    AiInput,
    Workspace,
}
impl ActionId {
    pub const fn scope(self) -> Scope {
        match self {
            Self::QuickOpen | Self::OpenSettings => Scope::Global,
            Self::NewTab | Self::CloseTab | Self::Find => Scope::Terminal,
            Self::FindNext | Self::FindPrevious => Scope::TerminalSearch,
            Self::AiLocal => Scope::AiInput,
            Self::CommandSender => Scope::Workspace,
        }
    }
    pub fn default_binding(self) -> Chord {
        let source = match self {
            Self::QuickOpen => "Ctrl+Shift+O",
            Self::OpenSettings => "Ctrl+,",
            Self::NewTab => "Ctrl+Shift+T",
            Self::CloseTab => "Ctrl+Shift+W",
            Self::Find => "Ctrl+Shift+F",
            Self::FindNext => "F3",
            Self::FindPrevious => "Shift+F3",
            Self::AiLocal => "Enter",
            Self::CommandSender => "Ctrl+Shift+K",
        };
        Chord::parse(source).expect("static shortcut definition")
    }
}
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd)]
pub struct Modifiers {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub meta: bool,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum Key {
    Ascii(u8),
    F(u8),
    Enter,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct Chord {
    modifiers: Modifiers,
    key: Key,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BindingError {
    Invalid,
    Reserved,
    Unavailable,
    Conflict(ActionId, ActionId),
}
impl Chord {
    pub fn parse(raw: &str) -> Result<Self, BindingError> {
        if raw.len() > 48 || raw.is_empty() || !raw.is_ascii() || raw.chars().any(char::is_control)
        {
            return Err(BindingError::Invalid);
        }
        let mut modifiers = Modifiers::default();
        let mut key = None;
        for part in raw.split('+') {
            let part = part.trim().to_ascii_lowercase();
            if part.is_empty() {
                return Err(BindingError::Invalid);
            }
            let modifier = match part.as_str() {
                "ctrl" | "control" => Some(&mut modifiers.ctrl),
                "shift" => Some(&mut modifiers.shift),
                "alt" | "option" => Some(&mut modifiers.alt),
                "meta" | "cmd" | "command" | "super" | "win" => Some(&mut modifiers.meta),
                _ => None,
            };
            if let Some(flag) = modifier {
                // Modifiers must precede the one key and cannot repeat.
                if key.is_some() || *flag {
                    return Err(BindingError::Invalid);
                }
                *flag = true;
            } else {
                if key.is_some() {
                    return Err(BindingError::Invalid);
                }
                key = Some(parse_key(&part)?);
            }
        }
        Ok(Self {
            modifiers,
            key: key.ok_or(BindingError::Invalid)?,
        })
    }
    pub fn canonical(self) -> String {
        let mut parts = Vec::new();
        for (active, label) in [
            (self.modifiers.ctrl, "Ctrl"),
            (self.modifiers.shift, "Shift"),
            (self.modifiers.alt, "Alt"),
            (self.modifiers.meta, "Meta"),
        ] {
            if active {
                parts.push(label.to_owned());
            }
        }
        parts.push(match self.key {
            Key::Ascii(b'+') => "Plus".to_owned(),
            Key::Ascii(v) => (v as char).to_string(),
            Key::F(n) => format!("F{n}"),
            Key::Enter => "Enter".to_owned(),
        });
        parts.join("+")
    }
    /// Conservative actual native policy; do not intercept existing PTY Ctrl
    /// bytes, copy/paste, widget/menu/navigation, OS Meta or AltGr shortcuts.
    pub fn validate(self, action: ActionId) -> Result<(), BindingError> {
        let m = self.modifiers;
        if m.alt || m.meta {
            return Err(BindingError::Reserved);
        }
        match (action.scope(), self.key) {
            (Scope::AiInput, Key::Enter) if !m.shift => Ok(()),
            (Scope::AiInput, _) => Err(BindingError::Reserved),
            (Scope::TerminalSearch, Key::F(n)) if !m.ctrl && n >= 2 => Ok(()),
            (_, Key::Ascii(b',')) if action == ActionId::OpenSettings && m.ctrl && !m.shift => {
                Ok(())
            }
            (_, Key::Ascii(v)) if m.ctrl && m.shift && v != b'C' && v != b'V' => Ok(()),
            _ => Err(BindingError::Reserved),
        }
    }
    /// GPUI adapter maps event.key, not key_char. Composing, AltGr and Fn
    /// events are never candidates; held state stays separate for routing.
    pub fn from_event(event: KeyEvent<'_>) -> Option<Self> {
        if event.composing
            || event.prefer_character_input
            || event.function
            || event.key.len() > 16
            || !event.key.is_ascii()
            || event.key.chars().any(char::is_control)
        {
            return None;
        }
        let key = parse_key(&event.key.to_ascii_lowercase()).ok()?;
        Some(Self {
            modifiers: event.modifiers,
            key,
        })
    }
}
fn parse_key(part: &str) -> Result<Key, BindingError> {
    match part {
        "enter" => Ok(Key::Enter),
        "comma" => Ok(Key::Ascii(b',')),
        "period" => Ok(Key::Ascii(b'.')),
        "minus" => Ok(Key::Ascii(b'-')),
        "plus" | "+" => Ok(Key::Ascii(b'+')),
        _ => {
            if let [b] = part.as_bytes()
                && (b.is_ascii_alphanumeric() || matches!(b, b',' | b'.' | b'-'))
            {
                return Ok(Key::Ascii(b.to_ascii_uppercase()));
            }
            if let Some(n) = part.strip_prefix('f').and_then(|n| n.parse::<u8>().ok())
                && (1..=24).contains(&n)
                && part == format!("f{n}")
            {
                return Ok(Key::F(n));
            }
            Err(BindingError::Invalid)
        }
    }
}
impl Serialize for Chord {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.canonical())
    }
}
impl<'de> Deserialize<'de> for Chord {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(d)?;
        let chord = Self::parse(&raw).map_err(|_| de::Error::custom("invalid chord"))?;
        if chord.canonical() != raw {
            return Err(de::Error::custom("noncanonical chord"));
        }
        Ok(chord)
    }
}
/// Missing = registry default; present None explicitly disables.
/// No last-entry-wins deserialization.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub struct Overrides(BTreeMap<ActionId, Option<Chord>>);
impl<'de> Deserialize<'de> for Overrides {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Unique;
        impl<'de> Visitor<'de> for Unique {
            type Value = Overrides;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("unique known shortcut overrides")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Overrides, A::Error> {
                let mut values = BTreeMap::new();
                while let Some((action, chord)) = map.next_entry::<ActionId, Option<Chord>>()? {
                    if values.insert(action, chord).is_some() {
                        return Err(de::Error::custom("duplicate shortcut id"));
                    }
                }
                let overrides = Overrides(values);
                overrides
                    .validate()
                    .map_err(|_| de::Error::custom("invalid shortcut policy or conflict"))?;
                Ok(overrides)
            }
        }
        d.deserialize_map(Unique)
    }
}
impl Overrides {
    pub fn effective(&self, id: ActionId) -> Option<Chord> {
        self.0
            .get(&id)
            .copied()
            .unwrap_or_else(|| Some(id.default_binding()))
    }
    pub fn explicit(&self, id: ActionId) -> Option<Option<Chord>> {
        self.0.get(&id).copied()
    }
    pub fn validate(&self) -> Result<(), BindingError> {
        let mut seen = BTreeMap::new();
        // Reserve even currently unavailable defaults, so future actions
        // cannot silently displace an existing override on upgrade.
        for id in ACTIONS {
            if let Some(chord) = self.effective(id) {
                chord.validate(id)?;
                if let Some(prior) = seen.insert(chord, id) {
                    return Err(BindingError::Conflict(prior, id));
                }
            }
        }
        Ok(())
    }
    /// Caller supplies only actual, implemented routes. Unavailable actions
    /// are not configurable from the first UI and never dispatch.
    pub fn edit(
        &mut self,
        id: ActionId,
        value: Option<Chord>,
        supported: &[ActionId],
    ) -> Result<(), BindingError> {
        if !supported.contains(&id) {
            return Err(BindingError::Unavailable);
        }
        let mut next = self.clone();
        next.0.insert(id, value);
        next.validate()?;
        *self = next;
        Ok(())
    }
    pub fn reset(&mut self, id: ActionId, supported: &[ActionId]) -> Result<(), BindingError> {
        if !supported.contains(&id) {
            return Err(BindingError::Unavailable);
        }
        let mut next = self.clone();
        next.0.remove(&id);
        next.validate()?;
        *self = next;
        Ok(())
    }
    pub fn reset_supported(&mut self, supported: &[ActionId]) -> Result<(), BindingError> {
        let mut next = self.clone();
        next.0.retain(|id, _| !supported.contains(id));
        next.validate()?;
        *self = next;
        Ok(())
    }
    /// Pure decision, never consumes an event or invokes a route. Caller
    /// derives focused owner and actual action availability from live UI.
    pub fn match_event(
        &self,
        event: KeyEvent<'_>,
        context: Context,
        available: &[ActionId],
    ) -> Option<Invocation> {
        if !context.active || !context.unblocked || !context.owner_current {
            return None;
        }
        let chord = Chord::from_event(event)?;
        // Conservative global uniqueness even for disjoint contexts.
        let id = ACTIONS.into_iter().find(|&id| {
            available.contains(&id)
                && context.focus.allows(id.scope())
                && self.effective(id) == Some(chord)
        })?;
        Some(if event.held {
            Invocation::Held(id)
        } else {
            Invocation::Run(id)
        })
    }
}
#[derive(Clone, Copy)]
pub struct KeyEvent<'a> {
    pub key: &'a str,
    pub modifiers: Modifiers,
    pub composing: bool,
    pub prefer_character_input: bool,
    pub function: bool,
    pub held: bool,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Focus {
    Workspace,
    Terminal,
    TerminalSearch,
    AiInput,
    Other,
}
impl Focus {
    fn allows(self, scope: Scope) -> bool {
        match self {
            Self::Workspace => matches!(scope, Scope::Global | Scope::Workspace),
            Self::Terminal => matches!(scope, Scope::Global | Scope::Workspace | Scope::Terminal),
            Self::TerminalSearch => matches!(scope, Scope::Terminal | Scope::TerminalSearch),
            Self::AiInput => scope == Scope::AiInput,
            Self::Other => false,
        }
    }
}
#[derive(Clone, Copy)]
pub struct Context {
    pub active: bool,
    pub unblocked: bool,
    pub owner_current: bool,
    pub focus: Focus,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Invocation {
    Run(ActionId),
    Held(ActionId),
}

#[cfg(test)]
mod tests {
    use super::*;
    const QUICK: &[ActionId] = &[ActionId::QuickOpen];
    fn chord(raw: &str) -> Chord {
        Chord::parse(raw).unwrap()
    }
    #[test]
    fn canonical_grammar_rejects_malformed_or_ambiguous_chords() {
        assert_eq!(chord("control + SHIFT + o").canonical(), "Ctrl+Shift+O");
        assert_eq!(chord("Ctrl+Comma").canonical(), "Ctrl+,");
        assert_eq!(chord("Ctrl+Shift+Plus").canonical(), "Ctrl+Shift+Plus");
        for bad in [
            "",
            "Ctrl",
            "Ctrl++O",
            "Ctrl+Shift+",
            "Ctrl+Ctrl+O",
            "O+Ctrl",
            "Ctrl+Shift+O+P",
            "Ctrl+F0",
            "Ctrl+F25",
            "Ctrl+F03",
            "Ctrl+Fn+O",
            "Ctrl+\u{0000}A",
            "Ctrl+雪",
            "Ctrl+Shift+O,Ctrl+Shift+A",
        ] {
            assert_eq!(Chord::parse(bad), Err(BindingError::Invalid), "{bad:?}");
        }
        assert!(Chord::parse(&"x".repeat(49)).is_err());
        assert!(serde_json::from_str::<Chord>(r#""ctrl+shift+o""#).is_err());
    }
    #[test]
    fn native_ptys_and_toolkit_controls_are_reserved() {
        for letter in 'A'..='Z' {
            assert_eq!(
                chord(&format!("Ctrl+{letter}")).validate(ActionId::QuickOpen),
                Err(BindingError::Reserved)
            );
        }
        for raw in [
            "Ctrl+Shift+C",
            "Ctrl+Shift+V",
            "Meta+Shift+O",
            "Ctrl+Alt+O",
            "Shift+F10",
            "Enter",
            "O",
            "Shift+O",
            "F3",
        ] {
            assert_eq!(
                chord(raw).validate(ActionId::QuickOpen),
                Err(BindingError::Reserved),
                "{raw}"
            );
        }
        assert!(chord("Ctrl+,").validate(ActionId::OpenSettings).is_ok());
        assert!(chord("F3").validate(ActionId::FindNext).is_ok());
        assert!(chord("Shift+F3").validate(ActionId::FindPrevious).is_ok());
        assert!(chord("Ctrl+Enter").validate(ActionId::AiLocal).is_ok());
        assert!(Overrides::default().validate().is_ok());
    }
    #[test]
    fn effective_defaults_conflict_even_when_unwired_and_reset_is_atomic() {
        let mut bindings = Overrides::default();
        assert_eq!(
            bindings.edit(ActionId::QuickOpen, Some(chord("Ctrl+Shift+T")), QUICK),
            Err(BindingError::Conflict(
                ActionId::QuickOpen,
                ActionId::NewTab
            ))
        );
        assert_eq!(bindings.explicit(ActionId::QuickOpen), None);
        assert_eq!(
            bindings.edit(ActionId::NewTab, None, QUICK),
            Err(BindingError::Unavailable)
        );
        bindings.edit(ActionId::QuickOpen, None, QUICK).unwrap();
        assert_eq!(bindings.effective(ActionId::QuickOpen), None);
        // Another actually supported route can use the freed chord.
        bindings
            .edit(
                ActionId::CloseTab,
                Some(chord("Ctrl+Shift+O")),
                &[ActionId::CloseTab],
            )
            .unwrap();
        assert_eq!(
            bindings.reset(ActionId::QuickOpen, QUICK),
            Err(BindingError::Conflict(
                ActionId::QuickOpen,
                ActionId::CloseTab
            ))
        );
        assert_eq!(bindings.explicit(ActionId::QuickOpen), Some(None));
        bindings
            .reset_supported(&[ActionId::CloseTab, ActionId::QuickOpen])
            .unwrap();
        assert_eq!(
            bindings.effective(ActionId::QuickOpen),
            Some(chord("Ctrl+Shift+O"))
        );
    }
    #[test]
    fn wire_duplicate_unknown_invalid_never_last_wins() {
        for bad in [
            r#"{"connection.quickOpen":null,"connection.quickOpen":"Ctrl+Shift+Q"}"#,
            r#"{"future.unknown":"Ctrl+Shift+Q"}"#,
            r#"{"connection.quickOpen":"Ctrl+C"}"#,
            r#"{"connection.quickOpen":"Ctrl+Shift+T"}"#,
        ] {
            assert!(serde_json::from_str::<Overrides>(bad).is_err(), "{bad}");
        }
        let value = serde_json::from_str::<Overrides>(r#"{"connection.quickOpen":null}"#).unwrap();
        assert_eq!(value.explicit(ActionId::QuickOpen), Some(None));
        assert_eq!(
            serde_json::to_string(&value).unwrap(),
            r#"{"connection.quickOpen":null}"#
        );
    }
    #[test]
    fn unavailable_owner_modal_ime_and_held_never_create_action() {
        let map = Overrides::default();
        let event = KeyEvent {
            key: "o",
            modifiers: Modifiers {
                ctrl: true,
                shift: true,
                ..Modifiers::default()
            },
            composing: false,
            prefer_character_input: false,
            function: false,
            held: false,
        };
        let context = Context {
            active: true,
            unblocked: true,
            owner_current: true,
            focus: Focus::Terminal,
        };
        assert_eq!(
            map.match_event(event, context, QUICK),
            Some(Invocation::Run(ActionId::QuickOpen))
        );
        assert_eq!(
            map.match_event(
                KeyEvent {
                    held: true,
                    ..event
                },
                context,
                QUICK
            ),
            Some(Invocation::Held(ActionId::QuickOpen))
        );
        assert_eq!(map.match_event(event, context, &[]), None);
        for x in [
            Context {
                active: false,
                ..context
            },
            Context {
                unblocked: false,
                ..context
            },
            Context {
                owner_current: false,
                ..context
            },
            Context {
                focus: Focus::Other,
                ..context
            },
            Context {
                focus: Focus::TerminalSearch,
                ..context
            },
            Context {
                focus: Focus::AiInput,
                ..context
            },
        ] {
            assert_eq!(map.match_event(event, x, QUICK), None);
        }
        for x in [
            KeyEvent {
                composing: true,
                ..event
            },
            KeyEvent {
                prefer_character_input: true,
                ..event
            },
            KeyEvent {
                function: true,
                ..event
            },
            KeyEvent {
                modifiers: Modifiers {
                    ctrl: true,
                    ..Modifiers::default()
                },
                ..event
            },
        ] {
            assert_eq!(map.match_event(x, context, QUICK), None);
        }
        let ai = KeyEvent {
            key: "enter",
            modifiers: Modifiers::default(),
            ..event
        };
        assert_eq!(map.match_event(ai, context, &[ActionId::AiLocal]), None);
        assert_eq!(
            map.match_event(
                ai,
                Context {
                    focus: Focus::AiInput,
                    ..context
                },
                &[ActionId::AiLocal]
            ),
            Some(Invocation::Run(ActionId::AiLocal))
        );
        let f3 = KeyEvent {
            key: "f3",
            modifiers: Modifiers::default(),
            ..event
        };
        assert_eq!(map.match_event(f3, context, &[ActionId::FindNext]), None);
        assert_eq!(
            map.match_event(
                f3,
                Context {
                    focus: Focus::TerminalSearch,
                    ..context
                },
                &[ActionId::FindNext]
            ),
            Some(Invocation::Run(ActionId::FindNext))
        );
    }
}
