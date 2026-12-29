//! Telnet protocol compatibility core, based on the existing Tauri
//! terminal/telnet.rs. Plaintext/unauthenticated transport must have a separate
//! explicit user review. This module performs no network, credential or UI work.
use serde::{Deserialize, Serialize};
use terminal_runtime::Viewport;

const IAC: u8 = 255;
const SE: u8 = 240;
const SB: u8 = 250;
const WILL: u8 = 251;
const WONT: u8 = 252;
const DO: u8 = 253;
const DONT: u8 = 254;
const ECHO: u8 = 1;
const SGA: u8 = 3;
const NAWS: u8 = 31;
const MAX_CHUNK: usize = 64 * 1024;
const MAX_SUBNEGOTIATION: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnterMode {
    Cr,
    Lf,
    CrLf,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackspaceMode {
    Del,
    CtrlH,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProtocolError {
    Limit,
    Retired,
}
type Result<T> = std::result::Result<T, ProtocolError>;

#[derive(Clone, Copy)]
enum State {
    Data,
    Iac,
    Command(u8),
    Sub,
    SubIac,
}
/// Per-connection negotiation state. No raw server IAC commands are rendered.
/// Only ECHO/SGA/NAWS are supported; DO anything else is refused. No terminal
/// type/ENVIRON/authentication or encryption downgrade negotiation.
pub struct Parser {
    size: Viewport,
    state: State,
    remote_echo: bool,
    remote_sga: bool,
    local_sga: bool,
    local_naws: bool,
    sub_bytes: usize,
    retired: bool,
}
#[derive(Default)]
pub struct Feed {
    pub terminal: Vec<u8>,
    pub replies: Vec<u8>,
}
impl Parser {
    pub fn new(size: Viewport) -> Self {
        Self {
            size,
            state: State::Data,
            remote_echo: false,
            remote_sga: false,
            local_sga: false,
            local_naws: false,
            sub_bytes: 0,
            retired: false,
        }
    }
    pub fn remote_echo(&self) -> bool {
        self.remote_echo
    }
    pub fn naws_enabled(&self) -> bool {
        self.local_naws
    }
    pub fn resize(&mut self, size: Viewport) -> Option<Vec<u8>> {
        if self.retired || self.size == size {
            return None;
        }
        self.size = size;
        self.local_naws.then(|| naws(size))
    }
    pub fn feed(&mut self, input: &[u8]) -> Result<Feed> {
        if self.retired {
            return Err(ProtocolError::Retired);
        }
        if input.len() > MAX_CHUNK {
            self.retired = true;
            return Err(ProtocolError::Limit);
        }
        let mut feed = Feed::default();
        for &byte in input {
            match self.state {
                State::Data => {
                    if byte == IAC {
                        self.state = State::Iac;
                    } else {
                        feed.terminal.push(byte);
                    }
                }
                State::Iac => match byte {
                    IAC => {
                        feed.terminal.push(IAC);
                        self.state = State::Data;
                    }
                    WILL | WONT | DO | DONT => self.state = State::Command(byte),
                    SB => {
                        self.sub_bytes = 0;
                        self.state = State::Sub;
                    }
                    _ => self.state = State::Data,
                },
                State::Command(command) => {
                    self.command(command, byte, &mut feed.replies);
                    self.state = State::Data;
                }
                State::Sub | State::SubIac => {
                    self.sub_bytes += 1;
                    if self.sub_bytes > MAX_SUBNEGOTIATION {
                        self.retired = true;
                        return Err(ProtocolError::Limit);
                    }
                    self.state = match (self.state, byte) {
                        (State::SubIac, SE) => {
                            self.sub_bytes = 0;
                            State::Data
                        }
                        (State::Sub, IAC) => State::SubIac,
                        _ => State::Sub, // escaped IAC does not end a subnegotiation
                    };
                }
            }
        }
        Ok(feed)
    }
    fn command(&mut self, cmd: u8, opt: u8, out: &mut Vec<u8>) {
        match (cmd, opt) {
            (WILL, ECHO) => enable(&mut self.remote_echo, DO, opt, out),
            (WILL, SGA) => enable(&mut self.remote_sga, DO, opt, out),
            (WILL, _) => out.extend([IAC, DONT, opt]),
            (WONT, ECHO) => disable(&mut self.remote_echo, DONT, opt, out),
            (WONT, SGA) => disable(&mut self.remote_sga, DONT, opt, out),
            (DO, SGA) => enable(&mut self.local_sga, WILL, opt, out),
            (DO, NAWS) => {
                if !self.local_naws {
                    enable(&mut self.local_naws, WILL, opt, out);
                    out.extend(naws(self.size));
                }
            }
            (DO, _) => out.extend([IAC, WONT, opt]),
            (DONT, SGA) => disable(&mut self.local_sga, WONT, opt, out),
            (DONT, NAWS) => disable(&mut self.local_naws, WONT, opt, out),
            _ => {}
        }
    }
    pub fn retire(&mut self) {
        self.retired = true;
    }
}
fn enable(flag: &mut bool, cmd: u8, opt: u8, out: &mut Vec<u8>) {
    if !*flag {
        *flag = true;
        out.extend([IAC, cmd, opt]);
    }
}
fn disable(flag: &mut bool, cmd: u8, opt: u8, out: &mut Vec<u8>) {
    if *flag {
        *flag = false;
        out.extend([IAC, cmd, opt]);
    }
}
fn naws(size: Viewport) -> Vec<u8> {
    let mut out = vec![IAC, SB, NAWS];
    for b in size
        .columns()
        .to_be_bytes()
        .into_iter()
        .chain(size.rows().to_be_bytes())
    {
        out.push(b);
        if b == IAC {
            out.push(IAC);
        }
    }
    out.extend([IAC, SE]);
    out
}
fn push_data(out: &mut Vec<u8>, byte: u8) {
    out.push(byte);
    if byte == IAC {
        out.push(IAC);
    }
}
/// Raw terminal-protocol replies (e.g. CSI response) are escaped only, never
/// transformed by the user-enter or backspace selection.
pub fn escape_terminal_reply(input: &[u8]) -> Result<Vec<u8>> {
    if input.len() > MAX_CHUNK {
        return Err(ProtocolError::Limit);
    }
    let mut out = Vec::with_capacity(input.len());
    for &b in input {
        push_data(&mut out, b);
    }
    Ok(out)
}
/// Match Tauri enter/backspace modes, retaining native byte inputs. Telnet
/// data IAC is always escaped. A CRLF from one explicit paste/input is one
/// newline; distinct input events remain independent.
pub fn encode_user_input(
    input: &[u8],
    enter: EnterMode,
    backspace: BackspaceMode,
) -> Result<Vec<u8>> {
    if input.len() > MAX_CHUNK {
        return Err(ProtocolError::Limit);
    }
    let mut out = Vec::with_capacity(input.len());
    let mut iter = input.iter().copied().peekable();
    while let Some(b) = iter.next() {
        match b {
            b'\r' | b'\n' => {
                if b == b'\r' && iter.peek() == Some(&b'\n') {
                    iter.next();
                }
                match enter {
                    EnterMode::Cr => out.push(b'\r'),
                    EnterMode::Lf => out.push(b'\n'),
                    EnterMode::CrLf => out.extend(b"\r\n"),
                }
            }
            0x7f if backspace == BackspaceMode::CtrlH => out.push(8),
            _ => push_data(&mut out, b),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fragmented_negotiation_iac_literal_and_subnegotiation_not_rendered() {
        let mut p = Parser::new(Viewport::new(80, 24));
        let data = [
            b'a', IAC, WILL, ECHO, IAC, WILL, SGA, IAC, WILL, 39, IAC, IAC, IAC, SB, 39, b'x', IAC,
            IAC, b'y', IAC, SE, b'b',
        ];
        let mut terminal = Vec::new();
        let mut replies = Vec::new();
        for byte in data {
            let f = p.feed(&[byte]).unwrap();
            terminal.extend(f.terminal);
            replies.extend(f.replies);
        }
        assert_eq!(terminal, [b'a', IAC, b'b']);
        assert_eq!(replies, [IAC, DO, ECHO, IAC, DO, SGA, IAC, DONT, 39]);
        assert!(p.remote_echo());
        assert!(p.feed(&[IAC, WILL, ECHO]).unwrap().replies.is_empty());
        assert_eq!(
            p.feed(&[IAC, WONT, ECHO]).unwrap().replies,
            [IAC, DONT, ECHO]
        );
        assert!(!p.remote_echo());
    }
    #[test]
    fn naws_only_after_negotiated_and_escapes_dimensions() {
        let mut p = Parser::new(Viewport::new(80, 24));
        let clamped = Viewport::new(255, 511);
        assert_eq!(clamped.rows(), 150);
        assert!(p.resize(clamped).is_none());
        let first = p.feed(&[IAC, DO, NAWS]).unwrap();
        assert_eq!(
            first.replies,
            [IAC, WILL, NAWS, IAC, SB, NAWS, 0, IAC, IAC, 0, 150, IAC, SE]
        );
        assert!(p.naws_enabled());
        assert!(p.feed(&[IAC, DO, NAWS]).unwrap().replies.is_empty());
        assert_eq!(
            p.resize(Viewport::new(100, 50)).unwrap(),
            [IAC, SB, NAWS, 0, 100, 0, 50, IAC, SE]
        );
        assert_eq!(
            p.feed(&[IAC, DONT, NAWS]).unwrap().replies,
            [IAC, WONT, NAWS]
        );
        assert!(p.resize(Viewport::new(101, 50)).is_none());
    }
    #[test]
    fn explicit_user_modes_and_raw_protocol_reply_are_distinct() {
        let bytes = [b'x', b'\r', b'\n', 0x7f, IAC, b'\n'];
        assert_eq!(
            encode_user_input(&bytes, EnterMode::CrLf, BackspaceMode::CtrlH).unwrap(),
            [b'x', b'\r', b'\n', 8, IAC, IAC, b'\r', b'\n']
        );
        assert_eq!(
            encode_user_input(&bytes, EnterMode::Lf, BackspaceMode::Del).unwrap(),
            [b'x', b'\n', 0x7f, IAC, IAC, b'\n']
        );
        assert_eq!(
            escape_terminal_reply(&bytes).unwrap(),
            [b'x', b'\r', b'\n', 0x7f, IAC, IAC, b'\n']
        );
    }
    #[test]
    fn unbounded_subnegotiation_retires_parser_without_releasing_payload() {
        let mut p = Parser::new(Viewport::new(80, 24));
        p.feed(&[IAC, SB]).unwrap();
        assert!(
            p.feed(&vec![b'x'; MAX_SUBNEGOTIATION])
                .unwrap()
                .terminal
                .is_empty()
        );
        assert!(matches!(p.feed(b"x"), Err(ProtocolError::Limit)));
        assert!(matches!(
            p.feed(&[IAC, SE, b'a']),
            Err(ProtocolError::Retired)
        ));
        assert!(p.resize(Viewport::new(100, 50)).is_none());
    }
}
