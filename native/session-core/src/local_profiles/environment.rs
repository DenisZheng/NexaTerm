//! Explicit selected-launch environment overrides, never app settings or an
//! inherited-environment inventory. Values are not credentials; the child and
//! OS may expose them. Builder/OS copies cannot be guaranteed wiped.
use super::ProfileError;
use portable_pty::CommandBuilder;
use std::collections::HashSet;
use zeroize::Zeroizing;

const MAX_ENTRIES: usize = 32;
const MAX_KEY_BYTES: usize = 128;
const MAX_VALUE_BYTES: usize = 4096;
const MAX_TOTAL_BYTES: usize = 16 * 1024;

struct Entry {
    key: String,
    value: Zeroizing<String>,
}

/// Move-only, non-Debug and non-serializable. Apply only after the user
/// reviews each name and literal value for one selected executable launch.
/// No environment expansion, inherited-value read or process-global mutation.
#[derive(Default)]
pub struct EnvironmentOverrides {
    entries: Vec<Entry>,
}
impl EnvironmentOverrides {
    pub fn new(entries: Vec<(String, String)>) -> Result<Self, ProfileError> {
        // Wrap the provided values even when validation fails, so all owned
        // input is zeroized on drop. The caller must still discard its drafts.
        let overrides = Self {
            entries: entries
                .into_iter()
                .map(|(key, value)| Entry {
                    key,
                    value: Zeroizing::new(value),
                })
                .collect(),
        };
        if !overrides.valid(cfg!(windows)) {
            return Err(ProfileError::InvalidEnvironment);
        }
        Ok(overrides)
    }

    fn valid(&self, windows: bool) -> bool {
        if self.entries.len() > MAX_ENTRIES {
            return false;
        }
        let mut keys = HashSet::new();
        let mut total = 0;
        for Entry { key, value } in &self.entries {
            let mut bytes = key.bytes();
            if key.len() > MAX_KEY_BYTES
                || !bytes
                    .next()
                    .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
                || !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
                || value.len() > MAX_VALUE_BYTES
                || value.chars().any(char::is_control)
            {
                return false;
            }
            // portable-pty maps Windows names case-insensitively. Do not let
            // a later duplicate silently replace a reviewed value.
            let normalized = if windows {
                key.to_ascii_uppercase()
            } else {
                key.clone()
            };
            // Selected .EXE lookup and Unix renderer contract remain fixed.
            if (windows && normalized == "PATHEXT") || (!windows && normalized == "TERM") {
                return false;
            }
            if !keys.insert(normalized) {
                return false;
            }
            total += key.len() + value.len();
            if total > MAX_TOTAL_BYTES {
                return false;
            }
        }
        true
    }

    /// Exact values only for the focused review surface, never to log or
    /// render in a profile list, status, receipt, or diagnostics.
    pub fn entries(&self) -> impl ExactSizeIterator<Item = (&str, &str)> {
        self.entries
            .iter()
            .map(|entry| (entry.key.as_str(), entry.value.as_str()))
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    // CommandBuilder copies values into its owned child environment. No
    // set_var/remove_var, env_clear, shell interpolation or global mutation.
    pub(super) fn apply(&self, command: &mut CommandBuilder) {
        for (key, value) in self.entries() {
            command.env(key, value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(raw: &[(&str, &str)]) -> Vec<(String, String)> {
        raw.iter()
            .map(|(k, v)| ((*k).into(), (*v).into()))
            .collect()
    }
    fn unchecked(raw: &[(&str, &str)]) -> EnvironmentOverrides {
        EnvironmentOverrides {
            entries: pairs(raw)
                .into_iter()
                .map(|(key, value)| Entry {
                    key,
                    value: Zeroizing::new(value),
                })
                .collect(),
        }
    }

    #[test]
    fn literal_empty_spaces_equals_and_unicode_values_preserved() {
        let raw = [
            ("NEXA_FIXTURE_VALUE", "  示例 = $HOME ; &  "),
            ("_NEXA_FIXTURE_EMPTY", ""),
        ];
        let values = EnvironmentOverrides::new(pairs(&raw)).unwrap();
        assert_eq!(values.len(), 2);
        assert!(!values.is_empty());
        assert_eq!(values.entries().collect::<Vec<_>>(), raw);
        assert!(EnvironmentOverrides::default().is_empty());
    }

    #[test]
    fn refuses_malformed_duplicates_controls_and_limits() {
        for raw in [
            vec![("BAD=KEY", "x")],
            vec![("1BAD", "x")],
            vec![("BAD KEY", "x")],
            vec![("变量", "x")],
            vec![("", "x")],
            vec![("A", "bad\0value")],
            vec![("A", "bad\nvalue")],
            vec![("A", "one"), ("A", "two")],
        ] {
            assert!(matches!(
                EnvironmentOverrides::new(pairs(&raw)),
                Err(ProfileError::InvalidEnvironment)
            ));
        }
        for raw in [
            vec![("A".repeat(MAX_KEY_BYTES + 1), "x".into())],
            vec![("A".into(), "x".repeat(MAX_VALUE_BYTES + 1))],
            (0..=MAX_ENTRIES)
                .map(|i| (format!("K{i}"), String::new()))
                .collect(),
            (0..5)
                .map(|i| (format!("K{i}"), "x".repeat(MAX_VALUE_BYTES)))
                .collect(),
        ] {
            assert!(matches!(
                EnvironmentOverrides::new(raw),
                Err(ProfileError::InvalidEnvironment)
            ));
        }
    }

    #[test]
    fn deterministic_windows_and_unix_key_rules() {
        let mixed = unchecked(&[("NexaFixture", "a"), ("NEXAFIXTURE", "b")]);
        assert!(!mixed.valid(true));
        assert!(mixed.valid(false));
        assert!(!unchecked(&[("PaThExT", ".BAT")]).valid(true));
        assert!(!unchecked(&[("PATHEXT", ".CMD")]).valid(true));
        assert!(!unchecked(&[("TERM", "vt100")]).valid(false));
        assert!(unchecked(&[("term", "literal")]).valid(false));
        #[cfg(windows)]
        assert!(matches!(
            EnvironmentOverrides::new(pairs(&[("pathext", ".BAT")])),
            Err(ProfileError::InvalidEnvironment)
        ));
        #[cfg(unix)]
        assert!(matches!(
            EnvironmentOverrides::new(pairs(&[("TERM", "vt100")])),
            Err(ProfileError::InvalidEnvironment)
        ));
    }
}
