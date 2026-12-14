#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use gpui_kit::*;
use terminal_runtime::{FIXTURE, Frame, Run, replay};

// 与 src/styles/tokens.css 的 --mx-terminal、--mx-terminal-text 对齐。
const SURFACE: u32 = 0x111827;
const TEXT: u32 = 0xf8fafc;
const CELL_WIDTH: f32 = 9.0;
const LINE_HEIGHT: f32 = 24.0;

struct TerminalView(Frame);

fn render_run(run: &Run) -> Div {
    let foreground = run
        .foreground
        .map(|[r, g, b]| u32::from_be_bytes([0, r, g, b]))
        .unwrap_or(TEXT);
    let element = div()
        .flex_none()
        .w(px(run.columns as f32 * CELL_WIDTH))
        .h(px(LINE_HEIGHT))
        .child(run.text.clone());
    if run.cursor {
        element.bg(rgb(foreground)).text_color(rgb(SURFACE))
    } else {
        element.text_color(rgb(foreground))
    }
}

impl Render for TerminalView {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(SURFACE))
            .font_family("Consolas")
            .text_size(px(16.0))
            .line_height(px(LINE_HEIGHT))
            .whitespace_nowrap()
            .p(px(24.0))
            .children(self.0.rows.iter().map(|runs| {
                div()
                    .flex()
                    .flex_none()
                    .h(px(LINE_HEIGHT))
                    .children(runs.iter().map(render_run))
            }))
    }
}

fn main() {
    let frame = replay(FIXTURE.as_bytes().chunks(7));
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--self-test")) {
        // 让无桌面的 Windows runner 校验成品 EXE 的加载和离线回放。
        assert_eq!(frame.rows[3][0].text, "OK");
        assert_eq!(frame.rows[3][0].foreground, Some([87, 216, 174]));
        assert!(frame.rows[4][1].cursor);
        return;
    }

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();

            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                    None,
                    size(px(600.0), px(280.0)),
                    cx,
                ))),
                window_min_size: Some(size(px(520.0), px(240.0))),
                ..Default::default()
            };
            let opening = gpui_kit::open_window(options, cx, move |window, cx| {
                window.set_window_title("NexaTerm Native · P0 只读回放");
                cx.new(|_| TerminalView(frame))
            });
            cx.spawn(async move |cx| {
                if let Err(error) = opening.await {
                    eprintln!("无法启动原生窗口：{error}");
                    cx.update(|cx| cx.quit());
                }
            })
            .detach();
        });
}
