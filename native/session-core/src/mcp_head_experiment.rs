//! Experimental pure request-head adapter. No socket, timer, body reader,
//! server, or authority to run MCP. A caller must still obtain an exact
//! Gateway permit before consuming any body and obey all transport deadlines.
//! The only supported wire framing is one CRLF HTTP/1.1 request head.
use crate::{
    mcp_managed::{MAX_HEADER_BYTES, MAX_HEADERS},
    mcp_protocol::MAX_FRAME,
};
use hyper::{
    Method, Request, Version,
    header::{HeaderName, HeaderValue},
};
use std::net::{Ipv4Addr, SocketAddrV4};
use zeroize::Zeroizing;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HeadError {
    InvalidEndpoint,
    InvalidHead,
    HeaderLimit,
    BodyLimit,
    Incomplete,
    AlreadyTerminated,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HeadProgress {
    Pending,
    Complete,
}

/// Single-use bounded collector. No Debug/Clone, no raw header accessor.
/// The caller may read a single byte only while Pending. Once Complete,
/// it must stop consuming the stream and move this collector into finish.
pub struct HeadCollector {
    endpoint: SocketAddrV4,
    bytes: Zeroizing<Vec<u8>>,
    complete: bool,
    failed: bool,
}

impl HeadCollector {
    pub fn new(endpoint: SocketAddrV4) -> Result<Self, HeadError> {
        if endpoint.ip() != &Ipv4Addr::LOCALHOST || endpoint.port() == 0 {
            return Err(HeadError::InvalidEndpoint);
        }
        Ok(Self {
            endpoint,
            bytes: Zeroizing::new(Vec::with_capacity(MAX_HEADER_BYTES)),
            complete: false,
            failed: false,
        })
    }

    /// Exactly one octet. This intentionally has no bulk/read-ahead API.
    /// A byte supplied after completion poisons the collector, rather than
    /// classifying it as a body or a second request. EOF before finish fails.
    pub fn push_byte(&mut self, byte: u8) -> Result<HeadProgress, HeadError> {
        if self.complete || self.failed {
            self.failed = true;
            return Err(HeadError::AlreadyTerminated);
        }
        let prev = self.bytes.last().copied();
        // httparse intentionally accepts bare LF and leading empty lines.
        // Our explicitly restricted wire profile requires CRLF only, visible
        // ASCII plus spaces, no leading empty line, no obs-fold.
        if (!matches!(byte, b'\r' | b'\n') && !(0x20..=0x7e).contains(&byte))
            || (byte == b'\n' && prev != Some(b'\r'))
            || (prev == Some(b'\r') && byte != b'\n')
            || (self.bytes.is_empty() && matches!(byte, b' ' | b'\r' | b'\n'))
            || (self.bytes.ends_with(b"\r\n") && byte == b' ')
        {
            self.failed = true;
            return Err(HeadError::InvalidHead);
        }
        self.bytes.push(byte);
        if self.bytes.ends_with(b"\r\n\r\n") {
            self.complete = true;
            return Ok(HeadProgress::Complete);
        }
        if self.bytes.len() == MAX_HEADER_BYTES {
            self.failed = true;
            return Err(HeadError::HeaderLimit);
        }
        Ok(HeadProgress::Pending)
    }

    /// No network, body length API, or authentication shortcut. Result is
    /// merely parsed head; it must enter Gateway::admit before body IO.
    pub fn finish(self) -> Result<ParsedHead, HeadError> {
        if self.failed {
            return Err(HeadError::AlreadyTerminated);
        }
        if !self.complete {
            return Err(HeadError::Incomplete);
        }
        parse_complete(&self.bytes, self.endpoint)
    }
}

/// No Debug/Clone. Move into Gateway::admit (the HTTP request type is the
/// already locked Hyper/http type). All header values marked sensitive.
pub struct ParsedHead(Request<()>);

impl ParsedHead {
    pub fn into_request(self) -> Request<()> {
        self.0
    }
}

fn forbidden_header(name: &str) -> bool {
    matches!(
        name,
        "origin"
            | "referer"
            | "cookie"
            | "forwarded"
            | "expect"
            | "upgrade"
            | "transfer-encoding"
            | "content-encoding"
            | "trailer"
            | "te"
            | "proxy-authorization"
            | "proxy-connection"
            | "x-nexaterm-mcp-token"
            | "x-mxterm-mcp-token"
    ) || name.starts_with("x-forwarded-")
        || name.starts_with("sec-fetch-")
}

fn parse_complete(bytes: &[u8], endpoint: SocketAddrV4) -> Result<ParsedHead, HeadError> {
    let mut slots = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut parsed = httparse::Request::new(&mut slots);
    match parsed.parse(bytes) {
        Ok(httparse::Status::Complete(used)) if used == bytes.len() => (),
        Err(httparse::Error::TooManyHeaders) => return Err(HeadError::HeaderLimit),
        _ => return Err(HeadError::InvalidHead),
    }
    if parsed.version != Some(1) {
        return Err(HeadError::InvalidHead);
    }
    let method = Method::from_bytes(parsed.method.ok_or(HeadError::InvalidHead)?.as_bytes())
        .map_err(|_| HeadError::InvalidHead)?;
    let raw_target = parsed.path.ok_or(HeadError::InvalidHead)?;
    // Exact origin-form paths; no authority, query, fragment, aliases,
    // encoded separators or accidental normalization by http::Uri.
    if !matches!(raw_target, "/health" | "/mcp") {
        return Err(HeadError::InvalidHead);
    }
    let mut request = Request::builder()
        .method(method)
        .version(Version::HTTP_11)
        .uri(raw_target)
        .body(())
        .map_err(|_| HeadError::InvalidHead)?;
    let headers = request.headers_mut();
    for raw in parsed.headers {
        let name =
            HeaderName::from_bytes(raw.name.as_bytes()).map_err(|_| HeadError::InvalidHead)?;
        // Preserve multiplicity information before constructing HeaderMap.
        // Even duplicates of otherwise ignored headers are outside this profile.
        if headers.contains_key(&name) || forbidden_header(name.as_str()) {
            return Err(HeadError::InvalidHead);
        }
        let mut value = HeaderValue::from_bytes(raw.value).map_err(|_| HeadError::InvalidHead)?;
        value.set_sensitive(true);
        headers.append(name, value);
    }
    if headers.get("host").map(HeaderValue::as_bytes) != Some(endpoint.to_string().as_bytes()) {
        return Err(HeadError::InvalidHead);
    }
    // Framing precheck only: Gateway independently enforces exact route,
    // media, session, bearer/rate/owner and body length prior to its permit.
    if let Some(length) = headers.get("content-length") {
        let text = length.to_str().map_err(|_| HeadError::InvalidHead)?;
        if text.is_empty() || text.len() > 10 || !text.bytes().all(|b| b.is_ascii_digit()) {
            return Err(HeadError::InvalidHead);
        }
        let len: u64 = text.parse().map_err(|_| HeadError::InvalidHead)?;
        if len > MAX_FRAME as u64 {
            return Err(HeadError::BodyLimit);
        }
        if request.method() != Method::POST && len != 0 {
            return Err(HeadError::InvalidHead);
        }
    }
    Ok(ParsedHead(request))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint() -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, 18765)
    }

    fn parse(bytes: &[u8]) -> Result<ParsedHead, HeadError> {
        let mut collector = HeadCollector::new(endpoint())?;
        for &byte in bytes {
            collector.push_byte(byte)?;
        }
        collector.finish()
    }

    fn err(bytes: &[u8]) -> HeadError {
        match parse(bytes) {
            Ok(_) => panic!("invalid head accepted"),
            Err(err) => err,
        }
    }

    #[test]
    fn actual_parser_byte_fragment_and_body_boundary() {
        let head = b"POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:18765\r\nAuthorization: Bearer synthetic\r\nContent-Length: 2\r\nContent-Type: application/json\r\n\r\n";
        let mut combined = head.to_vec();
        combined.extend_from_slice(b"{}");
        // Test every delivery split; the collector consumes exactly the head.
        for split in 0..=combined.len() {
            let mut collector = HeadCollector::new(endpoint()).unwrap();
            let mut consumed = 0;
            'chunks: for chunk in [&combined[..split], &combined[split..]] {
                for &byte in chunk {
                    consumed += 1;
                    if collector.push_byte(byte).unwrap() == HeadProgress::Complete {
                        break 'chunks;
                    }
                }
            }
            assert_eq!(consumed, head.len());
            assert_eq!(&combined[consumed..], b"{}");
            let request = collector.finish().unwrap().into_request();
            assert_eq!(request.method(), Method::POST);
            assert_eq!(request.uri().path(), "/mcp");
            assert_eq!(request.headers()["content-length"], "2");
            assert!(request.headers()["authorization"].is_sensitive());
        }
        assert_eq!(err(&combined), HeadError::AlreadyTerminated);
        assert_eq!(err(&head[..head.len() - 1]), HeadError::Incomplete);
    }

    #[test]
    fn strict_wire_line_and_version_rules() {
        for raw in [
            "GET /health HTTP/1.0\r\nHost: 127.0.0.1:18765\r\n\r\n",
            "GET /health HTTP/1.1 extra\r\nHost: 127.0.0.1:18765\r\n\r\n",
            "GET  /health HTTP/1.1\r\nHost: 127.0.0.1:18765\r\n\r\n",
            "\r\nGET /health HTTP/1.1\r\nHost: 127.0.0.1:18765\r\n\r\n",
            "GET /health HTTP/1.1\nHost: 127.0.0.1:18765\r\n\r\n",
            "GET /health HTTP/1.1\r\nHost: 127.0.0.1:18765\rX\r\n\r\n",
            "GET /health HTTP/1.1\r\nHost: 127.0.0.1:18765\r\n X: y\r\n\r\n",
            "GET /health HTTP/1.1\r\nHost : 127.0.0.1:18765\r\n\r\n",
            "GET /health HTTP/1.1\r\nHost: 127.0.0.1:18765\r\nInvalid\r\n\r\n",
            "GET /health HTTP/1.1\r\nHost: 127.0.0.1:18765\r\nX: \tfoo\r\n\r\n",
            "GET /health HTTP/1.1\r\nHost: 127.0.0.1:18765\r\nX: \0foo\r\n\r\n",
        ] {
            assert!(parse(raw.as_bytes()).is_err());
        }
    }

    #[test]
    fn exact_host_path_and_ambiguous_headers_rejected() {
        for host in [
            "localhost:18765",
            "127.0.0.1",
            "127.0.0.1:18766",
            "127.0.0.2:18765",
            "example.test:18765",
        ] {
            let head = format!("GET /health HTTP/1.1\r\nHost: {host}\r\n\r\n");
            assert_eq!(err(head.as_bytes()), HeadError::InvalidHead);
        }
        for target in [
            "http://127.0.0.1:18765/health",
            "/mcp?x=1",
            "/mcp#f",
            "/%6dcp",
            "//mcp",
            "*",
        ] {
            let head = format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1:18765\r\n\r\n");
            assert_eq!(err(head.as_bytes()), HeadError::InvalidHead);
        }
        assert_eq!(err(b"GET /health HTTP/1.1\r\n\r\n"), HeadError::InvalidHead);
        for field in [
            "Host: 127.0.0.1:18765",
            "Authorization: Bearer abc\r\nauthorization: Bearer def",
            "Content-Length: 2\r\nCONTENT-LENGTH: 2",
            "MCP-Session-Id: abc\r\nmcp-session-id: def",
            "X: a\r\nx: b",
            "Transfer-Encoding: chunked\r\nContent-Length: 2",
            "TE: trailers",
            "Content-Encoding: gzip",
            "Trailer: X",
            "Expect: 100-continue",
            "Origin: http://127.0.0.1:18765",
            "Referer: foo",
            "Cookie: a=b",
            "X-Forwarded-Host: 127.0.0.1:18765",
            "Forwarded: for=127.0.0.1",
            "Sec-Fetch-Site: same-origin",
            "X-NexaTerm-MCP-Token: test",
            "Proxy-Connection: keep-alive",
            "Proxy-Authorization: Basic fake",
            "Upgrade: websocket",
        ] {
            let head = format!("POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:18765\r\n{field}\r\n\r\n");
            assert_eq!(err(head.as_bytes()), HeadError::InvalidHead);
        }
    }

    #[test]
    fn fixed_header_bytes_slots_and_body_limits() {
        let lead = "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:18765\r\nX-Fill: ";
        let end = "\r\n\r\n";
        let exact = format!(
            "{lead}{}{end}",
            "a".repeat(MAX_HEADER_BYTES - lead.len() - end.len())
        );
        assert!(parse(exact.as_bytes()).is_ok());
        let too_big = format!(
            "{lead}{}{end}",
            "a".repeat(MAX_HEADER_BYTES - lead.len() - end.len() + 1)
        );
        assert_eq!(err(too_big.as_bytes()), HeadError::HeaderLimit);
        let mut slots = String::from("GET /health HTTP/1.1\r\nHost: 127.0.0.1:18765\r\n");
        for i in 0..MAX_HEADERS - 1 {
            slots.push_str(&format!("X-{i}: a\r\n"));
        }
        assert!(parse(format!("{slots}\r\n").as_bytes()).is_ok());
        assert_eq!(
            err(format!("{slots}X-Extra: a\r\n\r\n").as_bytes()),
            HeadError::HeaderLimit
        );
        for length in ["", "+2", "-1", "1, 1", "1 0", "99999999999"] {
            assert_eq!(err(format!("POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:18765\r\nContent-Length: {length}\r\n\r\n").as_bytes()), HeadError::InvalidHead);
        }
        let head = |len| {
            format!("POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:18765\r\nContent-Length: {len}\r\n\r\n")
        };
        assert!(parse(head(MAX_FRAME).as_bytes()).is_ok());
        assert_eq!(err(head(MAX_FRAME + 1).as_bytes()), HeadError::BodyLimit);
        assert_eq!(
            err(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1:18765\r\nContent-Length: 1\r\n\r\n"),
            HeadError::InvalidHead
        );
    }

    #[test]
    fn failed_or_finished_collector_cannot_resynchronize() {
        let mut collector = HeadCollector::new(endpoint()).unwrap();
        assert_eq!(collector.push_byte(b'\n'), Err(HeadError::InvalidHead));
        assert_eq!(collector.push_byte(b'G'), Err(HeadError::AlreadyTerminated));
        assert!(matches!(
            collector.finish(),
            Err(HeadError::AlreadyTerminated)
        ));
        assert!(matches!(
            HeadCollector::new(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 18765)),
            Err(HeadError::InvalidEndpoint)
        ));
        assert!(matches!(
            HeadCollector::new(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)),
            Err(HeadError::InvalidEndpoint)
        ));
    }
}
