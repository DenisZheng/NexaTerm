//! Explicit single-target read-only network diagnostics on the exact live
//! authenticated SSH pane. Only fixed GNU/Linux utility templates, no shell
//! text supplied by the user, no scanning, only restricted HTTP HEAD URLs.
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
    Http,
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

// A deliberately restricted, uncredentialed HTTP(S) URL. The authority is
// parsed with the same hostname/IP rules as other remote probes. No query,
// fragment, userinfo, non-ASCII, percent escapes, dot segments or ambiguous
// host/port spellings. The canonical URL itself is shown before admission.
fn http_target(value: &str) -> Result<Target, RequestError> {
    if value.len() > 1024 || !value.is_ascii() {
        return Err(RequestError::Target);
    }
    let (scheme, rest) = value.split_once("://").ok_or(RequestError::Target)?;
    if !matches!(scheme, "http" | "https") {
        return Err(RequestError::Target);
    }
    let (authority, path) = rest.split_once('/').map_or((rest, ""), |(a, p)| (a, p));
    if !path
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~'))
        || path.split('/').any(|part| matches!(part, "." | ".."))
    {
        return Err(RequestError::Target);
    }
    let (host_raw, port_raw) = if let Some(bracketed) = authority.strip_prefix('[') {
        let (literal, suffix) = bracketed.split_once(']').ok_or(RequestError::Target)?;
        let port = if suffix.is_empty() {
            None
        } else {
            Some(suffix.strip_prefix(':').ok_or(RequestError::Target)?)
        };
        if !matches!(literal.parse::<IpAddr>(), Ok(IpAddr::V6(_))) {
            return Err(RequestError::Target);
        }
        (literal, port)
    } else {
        authority
            .split_once(':')
            .map_or((authority, None), |(h, p)| (h, Some(p)))
    };
    let host = Target::parse(host_raw)?;
    let host_text = if matches!(host.ip, Some(IpAddr::V6(_))) {
        if !authority.starts_with('[') {
            return Err(RequestError::Target);
        }
        format!("[{}]", host.text)
    } else {
        host.text.clone()
    };
    let port = if let Some(port) = port_raw {
        if port.is_empty() || port.starts_with('0') || !port.bytes().all(|b| b.is_ascii_digit()) {
            return Err(RequestError::Target);
        }
        let p = port
            .parse::<u16>()
            .ok()
            .and_then(NonZeroU16::new)
            .ok_or(RequestError::Target)?;
        format!(":{p}")
    } else {
        String::new()
    };
    let text = format!("{scheme}://{host_text}{port}/{path}");
    // The reviewed URL is serialized from restricted components, so no
    // parser-dependent authority, shell expansion, or URL glob is possible.
    Ok(Target { text, ip: host.ip })
}

/// Only a complete successful HEAD command may return a three-digit HTTP
/// status. Never display response headers (cookies/location), body or stderr.
pub fn http_status(stdout: &[u8], stderr: &[u8], exit_status: u32) -> Option<u16> {
    if exit_status != 0
        || !stderr.is_empty()
        || stdout.len() != 4
        || stdout[3] != b'\n'
        || !stdout[..3].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    let code = std::str::from_utf8(&stdout[..3])
        .ok()?
        .parse::<u16>()
        .ok()?;
    (100..=599).contains(&code).then_some(code)
}
fn retain_http_status(outcome: Outcome) -> Outcome {
    match outcome {
        Outcome::Completed {
            exit_status,
            stdout,
            stderr,
        } => Outcome::Completed {
            exit_status,
            stdout: if http_status(&stdout, &stderr, exit_status).is_some() {
                stdout
            } else {
                Vec::new()
            },
            stderr: Vec::new(),
        },
        other => other,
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
        let target = if kind == Kind::Http {
            http_target(target)?
        } else {
            Target::parse(target)?
        };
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
            // -q must be curl's first option: ignore user .curlrc, no
            // proxy, netrc, auth or redirects; fixed HEAD and status only.
            Kind::Http => format!(
                "curl -q --proxy '' --noproxy '*' --no-netrc --proto '=http,https' --proto-redir '=http,https' --no-location --max-redirs 0 --retry 0 --globoff --head --connect-timeout 3 --max-time 5 --silent --show-error --output /dev/null --write-out '%{{http_code}}\\n' --url '{target}'"
            ),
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
        let request = self.request.take()?;
        let outcome = if request.kind() == Kind::Http {
            retain_http_status(outcome)
        } else {
            outcome
        };
        Some(Receipt {
            request,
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
    #[test]
    fn http_head_restricts_url_and_fixed_preview() {
        for bad in [
            "example.com",
            "HTTP://example.com",
            "ftp://example.com",
            "https://user:pass@example.com/",
            "https://user@example.com",
            "https://example.com?token=x",
            "https://example.com/#fragment",
            "https://example.com/a?secret=x",
            "https://example.com/%0a",
            "https://example.com/a/../b",
            "http://127.1/",
            "http://2130706433/",
            "https://example.com:0/",
            "https://example.com:0443/",
            "http://[::1%eth0]/",
            "http://0.0.0.0/",
            "http://[ff02::1]/",
            "http://host/a;cmd",
            "http://host/a'foo",
            "http://host/a\n",
            "http://host/a\\\\b",
            "http:///host",
        ] {
            assert!(Request::new(Kind::Http, bad, None).is_err(), "{bad}");
        }
        assert!(Request::new(Kind::Http, "https://fixture.example", Some(80)).is_err());
        let req = Request::new(Kind::Http, "https://FIXTURE.example:443/a-b/~file", None).unwrap();
        assert_eq!(req.target(), "https://fixture.example:443/a-b/~file");
        assert_eq!(
            req.command_preview(),
            "LC_ALL=C timeout --kill-after=1s 6s curl -q --proxy '' --noproxy '*' --no-netrc --proto '=http,https' --proto-redir '=http,https' --no-location --max-redirs 0 --retry 0 --globoff --head --connect-timeout 3 --max-time 5 --silent --show-error --output /dev/null --write-out '%{http_code}\\n' --url 'https://fixture.example:443/a-b/~file'"
        );
        let v6 = Request::new(Kind::Http, "http://[0:0:0:0:0:0:0:1]:8080", None).unwrap();
        assert_eq!(v6.target(), "http://[::1]:8080/");
    }
    #[test]
    fn http_receipt_never_exposes_headers_body_or_errors() {
        assert_eq!(http_status(b"302\n", b"", 0), Some(302));
        assert_eq!(http_status(b"404\n", b"", 0), Some(404));
        for bad in [
            b"000\n".as_slice(),
            b"600\n",
            b"200",
            b"200\r\n",
            b"200\nSet-Cookie: status=private\n",
            b"200\n201\n",
        ] {
            assert_eq!(http_status(bad, b"", 0), None);
        }
        for (stdout, stderr, exit_status) in [
            (b"200\n".as_slice(), b"private".as_slice(), 0),
            (b"200\n", b"", 1),
            (b"body", b"secret", 0),
        ] {
            assert_eq!(
                retain_http_status(Outcome::Completed {
                    stdout: stdout.to_vec(),
                    stderr: stderr.to_vec(),
                    exit_status
                }),
                Outcome::Completed {
                    stdout: vec![],
                    stderr: vec![],
                    exit_status
                }
            );
        }
    }
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires installed curl and GNU timeout; synthetic loopback only"]
    fn actual_head_on_loopback_ignores_proxy_and_does_not_follow_redirect() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let origin = TcpListener::bind("127.0.0.1:0").unwrap();
        let forbidden = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = origin.local_addr().unwrap();
        let other = forbidden.local_addr().unwrap();
        origin.set_nonblocking(true).unwrap();
        forbidden.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut stream = loop {
                match origin.accept() {
                    Ok((stream, _)) => break stream,
                    Err(e)
                        if e.kind() == std::io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(10))
                    }
                    Err(e) => panic!("synthetic accept failed: {e}"),
                }
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0u8];
                stream.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
                assert!(request.len() < 4096);
            }
            assert!(request.starts_with(b"HEAD /fixture HTTP/"));
            assert!(
                !String::from_utf8_lossy(&request)
                    .to_ascii_lowercase()
                    .contains("authorization:")
            );
            write!(stream,"HTTP/1.1 302 Found\r\nLocation: http://{other}/forbidden\r\nSet-Cookie: private=fixture\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
        });
        let req = Request::new(Kind::Http, &format!("http://{addr}/fixture"), None).unwrap();
        let result = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(req.command_preview())
            .env("http_proxy", format!("http://{other}"))
            .env("ALL_PROXY", format!("http://{other}"))
            .output()
            .unwrap();
        server.join().unwrap();
        assert!(result.status.success());
        assert_eq!(http_status(&result.stdout, &result.stderr, 0), Some(302));
        assert!(matches!(forbidden.accept(),Err(e) if e.kind()==std::io::ErrorKind::WouldBlock));
    }
}
