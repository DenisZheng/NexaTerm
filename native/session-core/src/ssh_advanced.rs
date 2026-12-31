//! Explicit advanced direct SSH settings. Legacy callers keep their original
//! grouped startup deadline and keepalive; no implicit migration/default.
use crate::terminal_encoding::TerminalEncoding;
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    ConnectTimeout,
    AuthTimeout,
    KeepaliveInterval,
    UnsupportedEncoding,
}

/// Explicit, validated non-secret options. No Default: the old policy
/// differs from Tauri defaults and remains the existing separate route.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "AdvancedWire", into = "AdvancedWire")]
pub struct AdvancedOptions {
    connect_ms: u32,
    auth_ms: u32,
    keepalive_ms: u32,
    encoding: TerminalEncoding,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AdvancedWire {
    connect_timeout_ms: u32,
    auth_timeout_ms: u32,
    keepalive_interval_ms: u32,
    terminal_encoding: String,
}
impl From<AdvancedOptions> for AdvancedWire {
    fn from(options: AdvancedOptions) -> Self {
        Self {
            connect_timeout_ms: options.connect_ms,
            auth_timeout_ms: options.auth_ms,
            keepalive_interval_ms: options.keepalive_ms,
            terminal_encoding: options.encoding.label().into(),
        }
    }
}
impl TryFrom<AdvancedWire> for AdvancedOptions {
    type Error = &'static str;
    fn try_from(wire: AdvancedWire) -> Result<Self, Self::Error> {
        let encoding = TerminalEncoding::ALL
            .into_iter()
            .find(|encoding| encoding.label() == wire.terminal_encoding)
            .ok_or("Noncanonical terminal encoding")?;
        Self::new(
            wire.connect_timeout_ms,
            wire.auth_timeout_ms,
            wire.keepalive_interval_ms,
            encoding,
        )
        .map_err(|_| "Invalid or unsupported advanced SSH settings")
    }
}
impl AdvancedOptions {
    pub fn new(
        connect_ms: u32,
        auth_ms: u32,
        keepalive_ms: u32,
        encoding: TerminalEncoding,
    ) -> Result<Self, Error> {
        if !(1_000..=300_000).contains(&connect_ms) {
            return Err(Error::ConnectTimeout);
        }
        if !(1_000..=300_000).contains(&auth_ms) {
            return Err(Error::AuthTimeout);
        }
        if !(5_000..=600_000).contains(&keepalive_ms) {
            return Err(Error::KeepaliveInterval);
        }
        if !encoding.supported() {
            return Err(Error::UnsupportedEncoding);
        }
        Ok(Self {
            connect_ms,
            auth_ms,
            keepalive_ms,
            encoding,
        })
    }
    pub fn connect_timeout(self) -> Duration {
        Duration::from_millis(u64::from(self.connect_ms))
    }
    pub fn auth_timeout(self) -> Duration {
        Duration::from_millis(u64::from(self.auth_ms))
    }
    pub fn keepalive_interval(self) -> Duration {
        Duration::from_millis(u64::from(self.keepalive_ms))
    }
    pub const fn encoding(self) -> TerminalEncoding {
        self.encoding
    }
    /// Reviewed command/macro/control receipts remain UTF-8-only. Legacy
    /// transport supports only explicitly typed text, safe paste and raw
    /// ASCII controls until those reviewed lanes gain strict coding.
    pub(crate) fn require_direct_utf8(self) -> Result<(), Error> {
        if self.encoding == TerminalEncoding::Utf8 {
            Ok(())
        } else {
            Err(Error::UnsupportedEncoding)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_tauri_ranges_and_explicit_encoding_route_guard() {
        let min = AdvancedOptions::new(1000, 1000, 5000, TerminalEncoding::Utf8).unwrap();
        assert_eq!(min.connect_timeout(), Duration::from_secs(1));
        assert_eq!(min.auth_timeout(), Duration::from_secs(1));
        assert_eq!(min.keepalive_interval(), Duration::from_secs(5));
        assert!(min.require_direct_utf8().is_ok());
        let max = AdvancedOptions::new(300000, 300000, 600000, TerminalEncoding::Utf8).unwrap();
        assert_eq!(max.connect_timeout(), Duration::from_secs(300));
        assert_eq!(max.auth_timeout(), Duration::from_secs(300));
        assert_eq!(max.keepalive_interval(), Duration::from_secs(600));
        for ms in [0, 999, 300001, u32::MAX] {
            assert_eq!(
                AdvancedOptions::new(ms, 1000, 5000, TerminalEncoding::Utf8),
                Err(Error::ConnectTimeout)
            );
            assert_eq!(
                AdvancedOptions::new(1000, ms, 5000, TerminalEncoding::Utf8),
                Err(Error::AuthTimeout)
            );
        }
        for ms in [0, 4999, 600001, u32::MAX] {
            assert_eq!(
                AdvancedOptions::new(1000, 1000, ms, TerminalEncoding::Utf8),
                Err(Error::KeepaliveInterval)
            );
        }
        let legacy = AdvancedOptions::new(30000, 45000, 20000, TerminalEncoding::Gbk).unwrap();
        assert_eq!(
            legacy.require_direct_utf8(),
            Err(Error::UnsupportedEncoding)
        );
        assert_eq!(
            AdvancedOptions::new(30000, 45000, 20000, TerminalEncoding::Iso2022Jp),
            Err(Error::UnsupportedEncoding)
        );
    }
}
