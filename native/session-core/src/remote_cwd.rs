//! Bounded passive observer for OSC 7 directory hints from an authenticated PTY.
//! No terminal replies, shell commands, filesystem operations, or host resolution.

const MAX_PATH: usize = 4096;
// Encoded path (each byte may be encoded as %XX) plus 255-byte authority.
const MAX_URI: usize = 3 * MAX_PATH + 7 + 255;

#[derive(Clone, Copy, Default)]
enum State {
    #[default]
    Ground,
    Escape,
    EscapeIntermediate,
    Csi,
    OscCode,
    OscSeparator,
    Candidate,
    CandidateEscape,
    String {
        osc: bool,
        escape: bool,
    },
}

#[derive(Default)]
pub(crate) struct Observer {
    state: State,
    uri: Vec<u8>,
    eligible_escape: bool,
}

impl Observer {
    pub(crate) fn before_shell(&mut self, data: &[u8]) {
        self.advance(data, false, |_| {});
    }

    pub(crate) fn feed(&mut self, data: &[u8], emit: impl FnMut(String)) {
        self.advance(data, true, emit);
    }

    fn advance(&mut self, data: &[u8], allow_report: bool, mut emit: impl FnMut(String)) {
        use State::*;
        for &byte in data {
            // Cancel and substitute abort any escape string without publishing it.
            if matches!(byte, 0x18 | 0x1a) {
                self.uri.clear();
                self.state = Ground;
                continue;
            }
            self.state = match (self.state, byte) {
                (Ground | Escape | EscapeIntermediate | Csi, 0x1b) => {
                    self.eligible_escape = allow_report;
                    Escape
                }
                (Ground, _) => Ground,
                (Escape, b'[') => Csi,
                (Escape, b']') if self.eligible_escape => OscCode,
                (Escape, b']') => String {
                    osc: true,
                    escape: false,
                },
                (Escape, b'P' | b'X' | b'^' | b'_') => String {
                    osc: false,
                    escape: false,
                },
                (Escape | EscapeIntermediate, 0x20..=0x2f) => EscapeIntermediate,
                (Escape | EscapeIntermediate | Csi, 0x40..=0x7e)
                | (Escape | EscapeIntermediate, 0x30..=0x3f) => Ground,
                (Escape | EscapeIntermediate | Csi, _) => self.state,
                (OscCode, b'7') => OscSeparator,
                (OscSeparator, b';') => {
                    self.uri.clear();
                    Candidate
                }
                (Candidate, b'\x07') | (CandidateEscape, b'\\') => {
                    if let Some(path) = decode(&self.uri) {
                        emit(path);
                    }
                    self.uri.clear();
                    Ground
                }
                (Candidate, 0x1b) => CandidateEscape,
                (Candidate, 0x21..=0x7e) if self.uri.len() < MAX_URI => {
                    self.uri.push(byte);
                    Candidate
                }
                (CandidateEscape, b'\x07') => {
                    self.uri.clear();
                    Ground
                }
                (Candidate | CandidateEscape, byte) => {
                    self.uri.clear();
                    String {
                        osc: true,
                        escape: byte == 0x1b,
                    }
                }
                (OscCode | OscSeparator | String { osc: true, .. }, b'\x07')
                | (String { escape: true, .. }, b'\\') => Ground,
                (OscCode | OscSeparator, byte) => String {
                    osc: true,
                    escape: byte == 0x1b,
                },
                (String { osc, .. }, byte) => String {
                    osc,
                    escape: byte == 0x1b,
                },
            };
        }
    }
}

fn decode(uri: &[u8]) -> Option<String> {
    let url = uri.strip_prefix(b"file://")?;
    let start = url.iter().position(|&b| b == b'/')?;
    // The authority is syntax-checked only. The resulting path is only ever
    // consumed by SFTP on the same connection. Hostname aliases and IPs in
    // connection profiles need not match the shell's own hostname.
    let host = std::str::from_utf8(&url[..start]).ok()?;
    if !valid_authority(host) {
        return None;
    }

    let path = &url[start..];
    // A double leading slash has implementation-defined POSIX semantics.
    if path.starts_with(b"//") {
        return None;
    }
    let mut decoded = Vec::with_capacity(path.len().min(MAX_PATH));
    let mut i = 0;
    while i < path.len() {
        let byte = path[i];
        let decoded_byte = match byte {
            b'%' => {
                let high = hex(*path.get(i + 1)?)?;
                let low = hex(*path.get(i + 2)?)?;
                let value = high * 16 + low;
                if value == b'/' {
                    return None;
                }
                i += 2;
                value
            }
            b'/' | b'-' | b'.' | b'_' | b'~' | b'!' | b'$' | b'&' | b'\'' | b'(' | b')' | b'*'
            | b'+' | b',' | b';' | b'=' | b':' | b'@' => byte,
            b if b.is_ascii_alphanumeric() => b,
            _ => return None,
        };
        if decoded.len() == MAX_PATH || decoded_byte == b'\\' {
            return None;
        }
        decoded.push(decoded_byte);
        i += 1;
    }

    let path = String::from_utf8(decoded).ok()?;
    if path.chars().any(|c| {
        c.is_control() || c == '\u{fffd}'
            || matches!(
                c,
                '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
            )
    }) {
        return None;
    }
    // Leave links and component semantics to SFTP; do not trim the path.
    Some(path)
}

fn valid_authority(host: &str) -> bool {
    host.len() <= 255
        && (host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
            || host
                .strip_prefix('[')
                .and_then(|value| value.strip_suffix(']'))
                .is_some_and(|value| value.parse::<std::net::Ipv6Addr>().is_ok()))
}

fn hex(digit: u8) -> Option<u8> {
    match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        b'A'..=b'F' => Some(digit - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pre_shell_sequences_cannot_publish_or_hide_later_complete_reports() {
        let before = b"\x1b]7;file:///pre-shell\x07";
        let stream = [before.as_slice(), b"\x1b]7;file:///complete\x07"].concat();
        for split in 1..=before.len() {
            let mut observer = Observer::default();
            let mut got = Vec::new();
            observer.before_shell(&stream[..split]);
            observer.feed(&stream[split..], |path| got.push(path));
            assert_eq!(got, ["/complete"]);
        }
        let mut observer = Observer::default();
        observer.before_shell(b"\x1bPstring starts before shell ACK");
        let mut got = Vec::new();
        observer.feed(
            b"\x1b]7;file:///inside\x07\x1b\\\x1b]7;file:///complete\x07",
            |path| got.push(path),
        );
        assert_eq!(got, ["/complete"]);
    }

    #[test]
    fn whole_or_fragmented_reports_match_and_preserve_remote_bytes() {
        let stream = b"prompt\x1b]7;file://host/mnt/localhome/A%20%E4%B8%AD%25\x1b\\\x1b]7;file:///tmp/a%3Fb%23c\x07";
        for split in 0..=stream.len() {
            let mut observer = Observer::default();
            let mut got = Vec::new();
            observer.feed(&stream[..split], |path| got.push(path));
            observer.feed(&stream[split..], |path| got.push(path));
            assert_eq!(got, ["/mnt/localhome/A 中%", "/tmp/a?b#c"]);
        }
    }

    #[test]
    fn ignores_other_strings_aborts_and_invalid_terminators() {
        let mut observer = Observer::default();
        let mut got = Vec::new();
        observer.feed(
            b"\x1b]0;title\x1b]7;file:///no\x07\x1bPqdata\x1b]7;file:///no\x07\x1b\\\
              \x1b]7;file:///no\x18\x1b]7;file:///no\x1a\x1b]7;file:///no\x1b[0m\x07\
              \x1b]7;file://[::1]/yes\x07",
            |path| got.push(path),
        );
        assert_eq!(got, ["/yes"]);
    }

    #[test]
    fn rejects_ambiguous_authorities_bad_paths_and_overlong_sequences() {
        for value in [
            &b"file://u@h/a"[..],
            b"file://h:44/a",
            b"file://host",
            b"file:////a",
            b"file:///a?query",
            b"file:///a#frag",
            b"file:///a%2fsub",
            b"file:///a%5cb",
            b"file:///a%00",
            b"file:///a%1b",
            b"file:///a%E2%80%AE",
            b"file:///a%ff",
            b"file:///a%EF%BF%BD",
            b"file:///a%2",
        ] {
            assert!(decode(value).is_none(), "{value:?}");
        }
        let mut observer = Observer::default();
        observer.feed(b"\x1b]7;file:///", |_| panic!("incomplete"));
        observer.feed(&vec![b'a'; MAX_URI * 4], |_| panic!("oversized"));
        observer.feed(b"\x07", |_| panic!("oversized"));
        let mut got = Vec::new();
        observer.feed(b"\x1b]7;file:///ok\x07", |path| got.push(path));
        assert_eq!(got, ["/ok"]);
    }
}
