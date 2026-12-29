//! Explicit single-target read-only network diagnostics on the exact live
//! authenticated SSH pane. Only fixed GNU/Linux utility templates, no shell
//! text supplied by the user, no scanning, arbitrary HTTP URLs or fallback.
//! Existing exec lane provides one admission, output cap and cancellation.
use crate::{
    PaneSession,
    remote_exec::{Admission, ExecTask, Outcome, ReviewedCommand},
};
use std::{
    net::IpAddr,
    num::NonZeroU16,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Ping,
    Tcp,
    Dns,
    Trace,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestError {
    Target,
    Port,
}

/// No option-like, ambiguous numeric, URI, shell, non-ASCII IDN or range syntax. Accept
/// IPv4/IPv6 literals or ASCII host labels only. IPv6 zone IDs and literal
/// brackets are not accepted. Explicit multicast/unspecified/broadcast
/// addresses are rejected; DNS names are resolved by the remote utility.
#[derive(Clone, Eq, PartialEq)]
struct Target {
    text: String,
    ip: Option<IpAddr>,
}
impl Target {
    fn parse(value: &str) -> Result<Self, RequestError> {
        if value.is_empty() || value.len() > 254 || !value.is_ascii() {
            return Err(RequestError::Target);
        }
        if let Ok(ip) = value.parse::<IpAddr>() {
            if ip.is_unspecified()
                || ip.is_multicast()
                || matches!(ip,IpAddr::V4(v) if v.is_broadcast())
                || matches!(ip,IpAddr::V6(v) if v.to_ipv4_mapped().is_some_and(|v|v.is_unspecified()||v.is_multicast()||v.is_broadcast()))
            {
                return Err(RequestError::Target);
            }
            return Ok(Self {
                text: ip.to_string(),
                ip: Some(ip),
            });
        }
        let host = value.strip_suffix('.').unwrap_or(value);
        if host.len() > 253 || host.is_empty()
            || host.bytes().all(|b| b.is_ascii_digit() || matches!(b,b'.'|b'-'))
            || !host.split('.').all(|label| {
                !label.is_empty() && label.len() <= 63
                    && label.as_bytes()[0].is_ascii_alphanumeric()
                    && label.as_bytes()[label.len()-1].is_ascii_alphanumeric()
                    && label.bytes().all(|b|b.is_ascii_alphanumeric()||b==b'-')
            })
            // Historical inet_aton accepts decimal/octal/hex abbreviations.
            // Refuse such alternate spellings rather than silently retarget.
            || host.split('.').all(|part| part.bytes().all(|b|b.is_ascii_digit())
                || part.strip_prefix("0x").or_else(||part.strip_prefix("0X")).is_some_and(|hex|!hex.is_empty()&&hex.bytes().all(|b|b.is_ascii_hexdigit())))
        {
            return Err(RequestError::Target);
        }
        Ok(Self {
            text: value.to_ascii_lowercase(),
            ip: None,
        })
    }
}

/// One immutable, already validated plan. Caller displays kind, normalized
/// target, port and exact pane/connection before consuming start(). No API
/// reads remote host credentials, opens a new SSH connection or retries.
#[derive(Clone, Eq, PartialEq)]
pub struct Request {
    kind: Kind,
    target: Target,
    port: Option<NonZeroU16>,
}

impl Request {
    pub fn new(kind: Kind, target: &str, port: Option<u16>) -> Result<Self, RequestError> {
        let target = Target::parse(target)?;
        let port = match (kind, port) {
            (Kind::Tcp, Some(port)) => Some(NonZeroU16::new(port).ok_or(RequestError::Port)?),
            (Kind::Tcp, None) | (_, Some(_)) => return Err(RequestError::Port),
            (_, None) => None,
        };
        // DNS queries deliberately accept a name only; no arbitrary record
        // type, resolver selector, reverse lookup option or IP-as-name.
        if kind == Kind::Dns && target.ip.is_some() {
            return Err(RequestError::Target);
        }
        Ok(Self { kind, target, port })
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }
    pub fn target(&self) -> &str {
        &self.target.text
    }
    pub fn port(&self) -> Option<u16> {
        self.port.map(NonZeroU16::get)
    }

    /// Exact serialized remote command for review. Target comes only from
    /// strict validated ASCII grammar, which has no quote, space, expansion,
    /// leading dash or shell metacharacter. Enclose it in one literal arg.
    /// GNU timeout kills the utility after 6s (plus 1s kill grace); remote
    /// exec's independent 10s deadline includes channel setup/transport.
    pub fn command_preview(&self) -> String {
        let target = &self.target.text;
        let family = match self.target.ip {
            Some(IpAddr::V4(_)) => " -4",
            Some(IpAddr::V6(_)) => " -6",
            None => "",
        };
        let utility = match self.kind {
            Kind::Ping => format!("ping{family} -n -c 3 -W 1 '{target}'"),
            Kind::Tcp => format!(
                "nc{family} -z -w 3 '{target}' {}",
                self.port.expect("TCP port invariant")
            ),
            Kind::Dns => format!("dig -r +time=2 +tries=1 +nosearch -q '{target}'"),
            Kind::Trace => format!("traceroute{family} -n -q 1 -m 5 -w 1 '{target}'"),
        };
        format!("LC_ALL=C timeout --kill-after=1s 6s {utility}")
    }

    /// The UI must bind the *entity* to the review, not just its generation
    /// number (two independent panes can have equal generations).
    pub fn start(self, pane: &PaneSession, expected_generation: u64) -> Result<Task, Admission> {
        let started = Instant::now();
        let command = ReviewedCommand::new(self.command_preview())
            .expect("bounded diagnostic command invariant");
        let exec = pane.exec_reviewed(expected_generation, command)?;
        Ok(Task {
            request: Some(self),
            generation: expected_generation,
            started,
            exec,
        })
    }
}

pub struct Task {
    request: Option<Request>,
    generation: u64,
    started: Instant,
    exec: ExecTask,
}
impl Task {
    pub fn cancel(&self) {
        self.exec.cancel();
    }
    /// One exact original plan receipt. Existing exec Outcome preserves real
    /// exit status or typed rejection/incomplete/uncertain completion. Never
    /// interpret utility exit zero as guaranteed reachability (esp. DNS and
    /// traceroute), and never turn partial output into a successful result.
    pub fn poll(&mut self) -> Option<Receipt> {
        let outcome = self.exec.poll()?;
        Some(Receipt {
            request: self.request.take()?,
            generation: self.generation,
            observed_elapsed: self.started.elapsed(),
            outcome,
        })
    }
}

pub struct Receipt {
    pub request: Request,
    pub generation: u64,
    /// Local duration to observation, includes poll scheduling delay, not RTT.
    pub observed_elapsed: Duration,
    pub outcome: Outcome,
}

/// Render untrusted remote bytes literally as text, never as terminal
/// keystrokes, ANSI, OSC, clickable markup or HTML. Preserve newline, turn CR,
/// tabs, controls and nonprinting Unicode into visible escapes. Invalid UTF-8
/// uses replacement characters. Bound expansion even if caller gives larger
/// data; exec itself has an independent total stdout+stderr 256 KiB cap.
pub fn display_output(data: &[u8]) -> String {
    let bytes = &data[..data.len().min(crate::remote_exec::MAX_OUTPUT)];
    let mut text = String::new();
    for ch in String::from_utf8_lossy(bytes).chars() {
        if ch == '\n' {
            text.push(ch);
        } else if ch == '\t' {
            text.push_str("\\t");
        } else if ch == '\\' {
            text.push_str("\\\\");
        } else if ch == '\'' || ch == '"' {
            text.push(ch);
        } else {
            text.extend(ch.escape_debug());
        }
    }
    if bytes.len() != data.len() {
        text.push_str("\n[output omitted]");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_shell_option_range_and_ambiguous_numeric_targets() {
        let invalid = [
            "",
            " host",
            "host ",
            "host\n",
            "host\r",
            "host\0",
            "host\t",
            "host;id",
            "host&x",
            "host|x",
            "host'",
            "host\"",
            "host`",
            "$(id)",
            "host\\x",
            "host*",
            "host?",
            "-c",
            "--help",
            "host/24",
            "127.0.0.1-127.0.0.9",
            "host:443",
            "https://host",
            "user@host",
            "[::1]",
            "fe80::1%eth0",
            "example..com",
            "-example.com",
            "example-.com",
            "example_.com",
            "。com",
            "example。com",
            "127.001.0.1",
            "127.1",
            "2130706433",
            "0x7f000001",
            "0x7f.0.0.1",
            "255.255.255.255",
            "0.0.0.0",
            "224.0.0.1",
            "ff02::1",
            "::",
            "::ffff:224.0.0.1",
            "127.0.0.1.",
        ];
        for input in invalid {
            for kind in [Kind::Ping, Kind::Tcp, Kind::Dns, Kind::Trace] {
                let port = (kind == Kind::Tcp).then_some(443);
                assert!(
                    matches!(Request::new(kind, input, port), Err(RequestError::Target)),
                    "accepted {input:?} {kind:?}"
                );
            }
        }
        assert!(matches!(
            Request::new(Kind::Ping, &"a".repeat(64), None),
            Err(RequestError::Target)
        ));
        assert!(matches!(
            Request::new(Kind::Ping, &format!("{}.", "a".repeat(63)).repeat(5), None),
            Err(RequestError::Target)
        ));
        assert!(matches!(
            Request::new(Kind::Tcp, "host", None),
            Err(RequestError::Port)
        ));
        assert!(matches!(
            Request::new(Kind::Tcp, "host", Some(0)),
            Err(RequestError::Port)
        ));
        assert!(matches!(
            Request::new(Kind::Ping, "host", Some(22)),
            Err(RequestError::Port)
        ));
        assert!(matches!(
            Request::new(Kind::Dns, "127.0.0.1", None),
            Err(RequestError::Target)
        ));
    }
    #[test]
    fn exact_fixed_preview_and_normalized_review_target() {
        let cases = [
            (
                Kind::Ping,
                "ExAMPle.com.",
                None,
                "example.com.",
                "ping -n -c 3 -W 1 'example.com.'",
            ),
            (
                Kind::Tcp,
                "127.0.0.1",
                Some(65535),
                "127.0.0.1",
                "nc -4 -z -w 3 '127.0.0.1' 65535",
            ),
            (
                Kind::Tcp,
                "0:0:0:0:0:0:0:1",
                Some(22),
                "::1",
                "nc -6 -z -w 3 '::1' 22",
            ),
            (
                Kind::Dns,
                "Example.COM",
                None,
                "example.com",
                "dig -r +time=2 +tries=1 +nosearch -q 'example.com'",
            ),
            (
                Kind::Trace,
                "::1",
                None,
                "::1",
                "traceroute -6 -n -q 1 -m 5 -w 1 '::1'",
            ),
        ];
        for (kind, raw, port, target, expected) in cases {
            let r = Request::new(kind, raw, port).unwrap();
            assert_eq!(r.target(), target);
            assert_eq!(r.kind(), kind);
            assert_eq!(r.port(), port);
            assert_eq!(
                r.command_preview(),
                format!("LC_ALL=C timeout --kill-after=1s 6s {expected}")
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn posix_shell_parses_exact_arguments_without_executing_network_utility() {
        // 'set --' parses the command as inert arguments and printf emits them.
        // No ping, nc, dig, timeout, traceroute, DNS or socket is invoked.
        for (req, expected) in [
            (
                Request::new(Kind::Ping, "host.example", None).unwrap(),
                vec![
                    "timeout",
                    "--kill-after=1s",
                    "6s",
                    "ping",
                    "-n",
                    "-c",
                    "3",
                    "-W",
                    "1",
                    "host.example",
                ],
            ),
            (
                Request::new(Kind::Tcp, "::1", Some(2222)).unwrap(),
                vec![
                    "timeout",
                    "--kill-after=1s",
                    "6s",
                    "nc",
                    "-6",
                    "-z",
                    "-w",
                    "3",
                    "::1",
                    "2222",
                ],
            ),
            (
                Request::new(Kind::Dns, "example.com.", None).unwrap(),
                vec![
                    "timeout",
                    "--kill-after=1s",
                    "6s",
                    "dig",
                    "-r",
                    "+time=2",
                    "+tries=1",
                    "+nosearch",
                    "-q",
                    "example.com.",
                ],
            ),
            (
                Request::new(Kind::Trace, "127.0.0.1", None).unwrap(),
                vec![
                    "timeout",
                    "--kill-after=1s",
                    "6s",
                    "traceroute",
                    "-4",
                    "-n",
                    "-q",
                    "1",
                    "-m",
                    "5",
                    "-w",
                    "1",
                    "127.0.0.1",
                ],
            ),
        ] {
            let preview = req.command_preview();
            let script = format!(
                "set -- {}; printf '%s\\0' \"$@\"",
                preview.strip_prefix("LC_ALL=C ").unwrap()
            );
            let output = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(script)
                .output()
                .unwrap();
            assert!(output.status.success());
            assert!(output.stderr.is_empty());
            let expected = expected
                .iter()
                .flat_map(|arg| arg.as_bytes().iter().copied().chain([0]))
                .collect::<Vec<_>>();
            assert_eq!(output.stdout, expected);
        }
    }

    #[test]
    fn local_or_stale_pane_never_admits_network_job() {
        let pane = PaneSession::new_local();
        let req = Request::new(Kind::Tcp, "127.0.0.1", Some(22)).unwrap();
        assert!(matches!(
            req.clone().start(&pane, pane.generation() + 1),
            Err(Admission::Stale)
        ));
        assert!(matches!(
            req.start(&pane, pane.generation()),
            Err(Admission::NotConnected)
        ));
    }

    #[test]
    fn receipt_preserves_exact_request_and_incomplete_once_without_socket() {
        // Close the existing exec queue before the worker can poll any
        // channel operation. This is deterministic and opens no socket.
        let (client, worker) = crate::remote_exec::pair();
        let request = Request::new(Kind::Tcp, "Example.COM.", Some(8443)).unwrap();
        let exec = client
            .request(ReviewedCommand::new(request.command_preview()).unwrap())
            .unwrap();
        let mut task = Task {
            request: Some(request.clone()),
            generation: 17,
            started: Instant::now(),
            exec,
        };
        assert!(task.poll().is_none());
        drop(worker);
        let receipt = task
            .poll()
            .expect("closed worker has an incomplete receipt");
        assert!(receipt.request == request);
        assert_eq!(receipt.generation, 17);
        assert_eq!(
            receipt.outcome,
            Outcome::Incomplete {
                reason: crate::remote_exec::IncompleteReason::Transport,
                may_have_run: false,
            }
        );
        assert!(task.poll().is_none());
    }

    #[test]
    fn remote_display_escapes_control_and_bidi_sequences_and_bounds_expansion() {
        let s = display_output("x\x1b]52;c;abc\x07\r\t\n\u{202e}y".as_bytes());
        assert_eq!(s, "x\\u{1b}]52;c;abc\\u{7}\\r\\t\n\\u{202e}y");
        assert_eq!(display_output(&[0xff]), "�");
        assert!(
            display_output(&vec![b'x'; crate::remote_exec::MAX_OUTPUT + 1])
                .ends_with("[output omitted]")
        );
    }
}
