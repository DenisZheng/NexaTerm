#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use gpui_kit::*;
use terminal_runtime::{FIXTURE, Frame, Run, replay};

#[cfg(any(windows, test))]
mod external_text_copy;
mod file_compare;
mod ime_state;
mod split_view;
mod ssh_history;
#[cfg(windows)]
mod ssh_ime;
mod ssh_selection;
mod ssh_view;
mod workspace;
mod workspace_editor;
mod workspace_files;
mod workspace_profiles;
use ssh_view::Launch;
use std::process::ExitCode;

// 与 src/styles/tokens.css 的 --mx-terminal、--mx-terminal-text 对齐。
const APP_ID: &str = "com.nexaterm.native.preview";
const SURFACE: u32 = 0x111827;
const TEXT: u32 = 0xf8fafc;
const TERMINAL_LINE: u32 = 0x263241;
const CELL_WIDTH: f32 = 9.0;
const LINE_HEIGHT: f32 = 24.0;
const PADDING: f32 = 24.0;

fn render_run(run: &Run) -> Div {
    let foreground = run.foreground.map(color).unwrap_or(TEXT);
    let element = div()
        .flex_none()
        .w(px(run.columns as f32 * CELL_WIDTH))
        .h(px(LINE_HEIGHT))
        .child(run.text.clone());
    if run.cursor {
        element
            .bg(rgb(foreground))
            .text_color(rgb(run.background.map(color).unwrap_or(SURFACE)))
    } else {
        let element = element.text_color(rgb(foreground));
        if let Some(background) = run.background {
            element.bg(rgb(color(background)))
        } else {
            element
        }
    }
}

fn color([r, g, b]: [u8; 3]) -> u32 {
    u32::from_be_bytes([0, r, g, b])
}

fn terminal_surface() -> Div {
    div()
        .size_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .bg(rgb(SURFACE))
        .text_color(rgb(TEXT))
        .font_family("Consolas")
        .text_size(px(16.0))
        .line_height(px(LINE_HEIGHT))
        .whitespace_nowrap()
        .p(px(PADDING))
}

fn render_rows(frame: &Frame) -> impl Iterator<Item = Div> + '_ {
    frame.rows.iter().map(|runs| {
        div()
            .flex()
            .flex_none()
            .h(px(LINE_HEIGHT))
            .children(runs.iter().map(render_run))
    })
}

enum Root {
    Replay(Frame),
    Workspace(Entity<workspace::Workspace>),
    Error(&'static str),
}

fn main() -> ExitCode {
    let launch = ssh_view::parse(std::env::args_os().skip(1));
    if matches!(launch, Launch::SelfTest) {
        let frame = replay(FIXTURE.as_bytes().chunks(7));
        assert_eq!(frame.rows[3][0].text, "OK");
        assert_eq!(frame.rows[3][0].foreground, Some([87, 216, 174]));
        assert!(frame.rows[4][1].cursor);
        return ExitCode::SUCCESS;
    }

    let failed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let startup_failed = failed.clone();
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            cx.set_app_identity(APP_ID, "NexaTerm Native Preview");
            gpui_kit::init(cx);
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();

            let workspace = matches!(
                launch,
                Launch::Workspace | Launch::Ssh(_) | Launch::Split(_)
            );
            let options = WindowOptions {
                app_id: Some(APP_ID.into()),
                window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                    None,
                    size(
                        px(if workspace { 1160.0 } else { 600.0 }),
                        px(if workspace { 580.0 } else { 280.0 }),
                    ),
                    cx,
                ))),
                window_min_size: Some(if workspace {
                    size(px(750.0), px(420.0))
                } else {
                    size(px(520.0), px(240.0))
                }),
                ..Default::default()
            };
            let opening = gpui_kit::open_window(options, cx, move |window, cx| match launch {
                launch @ (Launch::Workspace | Launch::Ssh(_) | Launch::Split(_)) => {
                    window.set_window_title("NexaTerm Native · P6 预览");
                    cx.new(|cx| {
                        Root::Workspace(cx.new(|cx| workspace::Workspace::new(launch, window, cx)))
                    })
                }
                Launch::Error(error) => {
                    window.set_window_title("NexaTerm Native · 参数错误");
                    cx.new(|_| Root::Error(error))
                }
                _ => {
                    window.set_window_title("NexaTerm Native · P0 只读回放");
                    cx.new(|_| Root::Replay(replay(FIXTURE.as_bytes().chunks(7))))
                }
            });
            cx.spawn(async move |cx| {
                if let Err(error) = opening.await {
                    startup_failed.store(true, std::sync::atomic::Ordering::Relaxed);
                    eprintln!("无法启动原生窗口：{error}");
                    cx.update(|cx| cx.quit());
                }
            })
            .detach();
        });
    if failed.load(std::sync::atomic::Ordering::Relaxed) {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

impl Render for Root {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        match self {
            Self::Workspace(view) => div().size_full().child(view.clone()),
            Self::Replay(frame) => terminal_surface().children(render_rows(frame)),
            Self::Error(error) => terminal_surface().whitespace_normal().child(*error),
        }
    }
}
