use std::{cell::Cell, ffi::OsString, path::PathBuf, rc::Rc, sync::Arc, time::Duration};

use gpui_kit::*;
use session_core::{Connection, Fingerprint, Input, SendError, Status, Target};
use terminal_runtime::{Frame, Terminal, Viewport};

use crate::{CELL_WIDTH, LINE_HEIGHT, render_rows, terminal_surface};

pub enum Launch {
    Replay,
    SelfTest,
    Ssh(Target),
    Split([Target; 2]),
    Error(&'static str),
}

pub fn parse(mut args: impl Iterator<Item = OsString>) -> Launch {
    let Some(flag) = args.next() else {
        return Launch::Replay;
    };
    if flag == "--self-test" && args.next().is_none() {
        return Launch::SelfTest;
    }
    let launch = if flag == "--ssh" {
        parse_target(&mut args).map(Launch::Ssh)
    } else if flag == "--ssh-split" {
        parse_target(&mut args)
            .and_then(|left| parse_target(&mut args).map(|right| Launch::Split([left, right])))
    } else {
        Err(USAGE)
    };
    match launch {
        Ok(launch) if args.next().is_none() => launch,
        Ok(_) => Launch::Error(USAGE),
        Err(error) => Launch::Error(error),
    }
}

const USAGE: &str = "用法：--ssh HOST:PORT USER IDENTITY SHA256:FINGERPRINT；--ssh-split 后依次填写两组相同格式的参数。";

fn parse_target(args: &mut impl Iterator<Item = OsString>) -> Result<Target, &'static str> {
    let (Some(address), Some(user), Some(key), Some(pin)) = (
        args.next().and_then(|arg| arg.into_string().ok()),
        args.next().and_then(|arg| arg.into_string().ok()),
        args.next(),
        args.next().and_then(|arg| arg.into_string().ok()),
    ) else {
        return Err(USAGE);
    };
    let Some((host, port)) = address.rsplit_once(':') else {
        return Err("SSH 地址必须包含端口。");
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
        return Err("SSH 地址、端口、用户名或私钥路径无效。");
    }
    let Ok(host_key) = pin.parse::<Fingerprint>() else {
        return Err("请填写从可信渠道取得的 SSH 主机 SHA256 指纹。");
    };
    if !pin.starts_with("SHA256:") {
        return Err("只接受 SSH 主机 SHA256 指纹。");
    }
    Ok(Target {
        address,
        user,
        identity: PathBuf::from(key),
        host_key,
    })
}

pub struct SshView {
    label: &'static str,
    pending: Option<Target>,
    viewport: Rc<Cell<Option<Viewport>>>,
    connection: Option<Connection>,
    frame: Arc<Frame>,
    status: Status,
    focus: FocusHandle,
}

impl SshView {
    pub fn new(
        target: Target,
        label: &'static str,
        initially_focused: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        if initially_focused {
            focus.focus(window, cx);
        }
        cx.on_focus(&focus, window, |_, _, cx| cx.notify()).detach();
        cx.on_blur(&focus, window, |_, _, cx| cx.notify()).detach();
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
        Self {
            label,
            pending: Some(target),
            viewport: Rc::new(Cell::new(None)),
            connection: None,
            frame: Arc::new(Terminal::new(Viewport::new(2, 2)).frame()),
            status: Status::Connecting,
            focus,
        }
    }

    fn refresh(&mut self, cx: &mut Context<Self>) -> bool {
        if let Some(size) = self.viewport.take() {
            if let Some(target) = self.pending.take() {
                match Connection::start(target, size) {
                    Ok(connection) => self.connection = Some(connection),
                    Err(_) => {
                        self.status = Status::Failed("无法启动 SSH 后台任务。".into());
                        cx.notify();
                        return false;
                    }
                }
            } else if let Some(connection) = &self.connection {
                connection.resize(size);
            }
        }
        let Some(connection) = self.connection.as_mut() else {
            return self.pending.is_some();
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

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.focus.is_focused(window) || self.status != Status::Connected {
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
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focus_marker = if self.label.is_empty() {
            ""
        } else if self.focus.is_focused(window) {
            "● "
        } else {
            "○ "
        };
        let status = match &self.status {
            Status::Connecting => "SSH：正在连接、校验指纹并登录…".into(),
            Status::Connected => "SSH：已连接".into(),
            Status::Closed(Some(code)) => format!("SSH：已断开（退出码 {code}）"),
            Status::Closed(None) => "SSH：已断开".into(),
            Status::Failed(error) => error.clone(),
        };
        let viewport = self.viewport.clone();
        terminal_surface()
            .track_focus(&self.focus)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|view, _, window, cx| {
                    view.focus.focus(window, cx);
                }),
            )
            .on_key_down(cx.listener(Self::key_down))
            .child(
                div()
                    .flex_none()
                    .h(px(LINE_HEIGHT))
                    .child(format!("{focus_marker}{}{status}", self.label)),
            )
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h(px(0.0))
                    .overflow_hidden()
                    .children(render_rows(&self.frame))
                    // 布局已经排除状态栏和内边距。回调只记录尺寸，连接队列在下一次轮询更新。
                    .child(
                        canvas(
                            move |bounds, _, _| {
                                viewport.set(grid_size(bounds.size));
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full(),
                    ),
            )
    }
}

fn grid_size(size: Size<Pixels>) -> Option<Viewport> {
    let columns = (f32::from(size.width) / CELL_WIDTH) as u16;
    let rows = (f32::from(size.height) / LINE_HEIGHT) as u16;
    (columns >= 2 && rows >= 2).then(|| Viewport::new(columns, rows))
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
    fn split_launch_requires_two_independently_valid_targets() {
        let pin = "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let mut args = vec![
            "--ssh-split",
            "left:22",
            "a",
            "left-key",
            pin,
            "right:2200",
            "b",
            "right-key",
            pin,
        ];
        let parse = |args: &[&str]| super::parse(args.iter().copied().map(OsString::from));
        let Launch::Split([left, right]) = parse(&args) else {
            panic!("expected two targets")
        };
        assert_eq!((&*left.address, &*right.address), ("left:22", "right:2200"));
        assert_eq!((&*left.user, &*right.user), ("a", "b"));
        args[5] = "right:0";
        assert!(matches!(parse(&args), Launch::Error(_)));
        assert!(matches!(parse(&args[..5]), Launch::Error(_)));
        args[5] = "right:22";
        args.push("extra");
        assert!(matches!(parse(&args), Launch::Error(_)));
    }

    #[test]
    fn each_grid_uses_its_own_content_size() {
        use gpui_kit::{px, size};
        let cells = |w, h| super::grid_size(size(px(w), px(h))).map(|v| (v.columns(), v.rows()));
        assert_eq!(cells(310.0, 251.0), Some((34, 10)));
        assert_eq!(cells(506.0, 251.0), Some((56, 10)));
        assert_eq!(cells(0.0, 251.0), None);
        assert_eq!(cells(506.0, 0.0), None);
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
