use std::{ffi::OsString, path::PathBuf, sync::Arc, time::Duration};

use gpui_kit::*;
use session_core::{Connection, Fingerprint, Input, SendError, Status, Target};
use terminal_runtime::{Frame, Terminal, Viewport};

use crate::{CELL_WIDTH, LINE_HEIGHT, PADDING, render_rows, terminal_surface};

pub enum Launch {
    Replay,
    SelfTest,
    Ssh(Target),
    Error(&'static str),
}

pub fn parse(mut args: impl Iterator<Item = OsString>) -> Launch {
    let Some(flag) = args.next() else {
        return Launch::Replay;
    };
    if flag == "--self-test" && args.next().is_none() {
        return Launch::SelfTest;
    }
    if flag != "--ssh" {
        return Launch::Error("参数无效。用法：--ssh HOST:PORT USER IDENTITY SHA256:FINGERPRINT");
    }
    let (Some(address), Some(user), Some(key), Some(pin), None) = (
        args.next().and_then(|arg| arg.into_string().ok()),
        args.next().and_then(|arg| arg.into_string().ok()),
        args.next(),
        args.next().and_then(|arg| arg.into_string().ok()),
        args.next(),
    ) else {
        return Launch::Error("用法：--ssh HOST:PORT USER IDENTITY SHA256:FINGERPRINT");
    };
    let Some((host, port)) = address.rsplit_once(':') else {
        return Launch::Error("SSH 地址必须包含端口。");
    };
    let host_valid = if host.starts_with('[') && host.ends_with(']') {
        host[1..host.len() - 1]
            .parse::<std::net::Ipv6Addr>()
            .is_ok()
    } else {
        !host.is_empty()
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b))
    };
    if !host_valid
        || port.parse::<u16>().ok().is_none_or(|port| port == 0)
        || user.is_empty()
        || user.chars().any(|c| c.is_whitespace() || c.is_control())
        || key.is_empty()
    {
        return Launch::Error("SSH 地址、端口、用户名或私钥路径无效。");
    }
    let Ok(host_key) = pin.parse::<Fingerprint>() else {
        return Launch::Error("请填写从可信渠道取得的 SSH 主机 SHA256 指纹。");
    };
    if !pin.starts_with("SHA256:") {
        return Launch::Error("只接受 SSH 主机 SHA256 指纹。");
    }
    Launch::Ssh(Target {
        address,
        user,
        identity: PathBuf::from(key),
        host_key,
    })
}

pub struct SshView {
    connection: Option<Connection>,
    frame: Arc<Frame>,
    status: Status,
    focus: FocusHandle,
}

impl SshView {
    pub fn new(target: Target, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let size = viewport(window);
        let (connection, status) = match Connection::start(target, size) {
            Ok(connection) => (Some(connection), Status::Connecting),
            Err(_) => (None, Status::Failed("无法启动 SSH 后台任务。".into())),
        };
        if connection.is_some() {
            cx.observe_window_bounds(window, |view, window, _| {
                if let Some(connection) = &view.connection {
                    connection.resize(viewport(window));
                }
            })
            .detach();
            let executor = cx.background_executor().clone();
            cx.spawn_in(window, async move |view, cx| {
                loop {
                    executor.timer(Duration::from_millis(16)).await;
                    if !view.update(cx, Self::refresh).unwrap_or(false) {
                        break;
                    }
                }
            })
            .detach();
        }
        Self {
            connection,
            frame: Arc::new(Terminal::new(size).frame()),
            status,
            focus,
        }
    }

    fn refresh(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(connection) = self.connection.as_mut() else {
            return false;
        };
        let (status, frame) = connection.take_update();
        if let Some(status) = status {
            self.status = status;
            cx.notify();
        }
        if let Some(frame) = frame {
            self.frame = frame;
            cx.notify();
        }
        let running = matches!(self.status, Status::Connecting | Status::Connected);
        if !running {
            self.connection = None;
        }
        running
    }

    fn key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.status != Status::Connected {
            return;
        }
        let (Some(connection), Some(input)) = (&self.connection, encode(&event.keystroke)) else {
            return;
        };
        if let Err(error) = connection.input(input) {
            // 队列满时不静默丢按键，也不重放，直接撤销这个连接。
            self.connection = None;
            self.status = Status::Failed(
                match error {
                    SendError::Full => "发送队列已满，连接已停止，本次按键未发送。",
                    SendError::Closed => "连接已关闭，本次按键未发送。",
                }
                .into(),
            );
            cx.notify();
        }
        cx.stop_propagation();
    }
}

impl Render for SshView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let status = match &self.status {
            Status::Connecting => "SSH：正在连接、校验指纹并登录…".into(),
            Status::Connected => "SSH：已连接".into(),
            Status::Closed(Some(code)) => format!("SSH：已断开（退出码 {code}）"),
            Status::Closed(None) => "SSH：已断开".into(),
            Status::Failed(error) => error.clone(),
        };
        terminal_surface()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .child(div().flex_none().h(px(LINE_HEIGHT)).child(status))
            .children(render_rows(&self.frame))
    }
}

fn viewport(window: &Window) -> Viewport {
    let size = window.viewport_size();
    Viewport::new(
        ((f32::from(size.width) - 2.0 * PADDING) / CELL_WIDTH) as u16,
        ((f32::from(size.height) - 2.0 * PADDING - LINE_HEIGHT) / LINE_HEIGHT) as u16,
    )
}

fn encode(key: &Keystroke) -> Option<Input> {
    let modifiers = key.modifiers;
    if modifiers.platform || modifiers.alt {
        return None;
    }
    if modifiers.control {
        let [letter] = key.key.as_bytes() else {
            return None;
        };
        return letter
            .is_ascii_alphabetic()
            .then(|| Input::Bytes(vec![letter.to_ascii_lowercase() - b'a' + 1]));
    }
    let text: &[u8] = match key.key.as_str() {
        "enter" => b"\r",
        "tab" if modifiers.shift => b"\x1b[Z",
        "tab" => b"\t",
        "backspace" => b"\x7f",
        "escape" => b"\x1b",
        "space" => b" ",
        "delete" => b"\x1b[3~",
        "up" => return Some(Input::Cursor(b'A')),
        "down" => return Some(Input::Cursor(b'B')),
        "right" => return Some(Input::Cursor(b'C')),
        "left" => return Some(Input::Cursor(b'D')),
        "home" => return Some(Input::Cursor(b'H')),
        "end" => return Some(Input::Cursor(b'F')),
        "pageup" => b"\x1b[5~",
        "pagedown" => b"\x1b[6~",
        _ => {
            let text = key.key_char.as_deref()?;
            if text.is_empty() || text.chars().any(char::is_control) {
                return None;
            }
            text.as_bytes()
        }
    };
    Some(Input::Bytes(text.to_vec()))
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use gpui_kit::Keystroke;
    use session_core::Input;

    use super::{Launch, encode};

    #[test]
    fn each_key_maps_to_one_expected_input() {
        let mut key = Keystroke {
            key: "c".into(),
            key_char: Some("C".into()),
            ..Default::default()
        };
        assert_eq!(encode(&key), Some(Input::Bytes(vec![b'C'])));
        key.modifiers.control = true;
        assert_eq!(encode(&key), Some(Input::Bytes(vec![3])));
        key.modifiers.control = false;
        key.key = "up".into();
        assert_eq!(encode(&key), Some(Input::Cursor(b'A')));
        key.key = "enter".into();
        assert_eq!(encode(&key), Some(Input::Bytes(vec![b'\r'])));
    }

    #[test]
    fn explicit_launch_requires_valid_address_and_pin() {
        let parse = |args: &[&str]| super::parse(args.iter().copied().map(OsString::from));
        let pin = "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        assert!(matches!(
            parse(&["--ssh", "[::1]:22", "test", "dummy", pin]),
            Launch::Ssh(_)
        ));
        for address in [
            "host:0",
            "host:65536",
            "host:22:33",
            "host",
            "https://host:22",
        ] {
            assert!(matches!(
                parse(&["--ssh", address, "test", "dummy", pin]),
                Launch::Error(_)
            ));
        }
        assert!(matches!(
            parse(&["--ssh", "host:22", "test", "dummy", "no"]),
            Launch::Error(_)
        ));
    }
}
