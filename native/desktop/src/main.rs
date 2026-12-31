#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use gpui_kit::*;
use terminal_runtime::{FIXTURE, Frame, Run, replay};

mod editor_format;
mod editor_format_css;
mod editor_format_html;
mod editor_format_js_ts;
pub mod editor_format_worker;
#[cfg(any(windows, test))]
mod external_text_copy;
mod file_compare;
mod ime_state;
mod language_ui;
mod localization;
mod shortcut_runtime;
mod shortcut_ui;
mod split_view;
mod ssh_history;
#[cfg(windows)]
mod ssh_ime;
mod ssh_selection;
mod ssh_view;
mod transfer_settings_ui;
mod workspace;
mod workspace_editor;
mod workspace_files;
mod workspace_profiles;
use ssh_view::Launch;
use std::process::ExitCode;

// 与 src/styles/tokens.css 的 --mx-terminal、--mx-terminal-text 对齐。
const APP_ID: &str = "com.nexaterm.native.preview";
const TERMINAL_LINE: u32 = 0x263241;
const PADDING: f32 = 24.0;

fn cell_width() -> f32 {
    f32::from(terminal_runtime::display::process_display().metrics().width)
}
fn line_height() -> f32 {
    f32::from(
        terminal_runtime::display::process_display()
            .metrics()
            .height,
    )
}
fn terminal_foreground() -> u32 {
    terminal_runtime::display::process_display().foreground()
}

mod cursor_blink;

fn render_run(frame: &Frame, run: &Run, cursor_visible: bool) -> Div {
    use cursor_blink::CursorPresentation;
    let cursor_presentation = cursor_blink::presentation(frame, run, cursor_visible);
    let foreground = color(run.foreground.unwrap_or(frame.default_foreground));
    let background = color(run.background.unwrap_or(frame.default_background));
    let cursor = frame.cursor_color.map(color).unwrap_or(foreground);
    let element = div()
        .flex_none()
        .relative()
        .w(px(run.columns as f32 * cell_width()))
        .h(px(line_height()))
        .child(run.text.clone());
    if cursor_presentation == CursorPresentation::Block {
        return element.bg(rgb(cursor)).text_color(rgb(background));
    }
    let element = element.text_color(rgb(foreground));
    let element = if run.background.is_some() {
        element.bg(rgb(background))
    } else {
        element
    };
    match cursor_presentation {
        CursorPresentation::Beam => element.child(
            div()
                .absolute()
                .left_0()
                .top_0()
                .w(px(2.))
                .h_full()
                .bg(rgb(cursor)),
        ),
        CursorPresentation::Underline => element.child(
            div()
                .absolute()
                .left_0()
                .bottom_0()
                .w_full()
                .h(px(2.))
                .bg(rgb(cursor)),
        ),
        CursorPresentation::HollowBlock => element.child(
            div()
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .border_1()
                .border_color(rgb(cursor)),
        ),
        CursorPresentation::Block | CursorPresentation::None => element,
    }
}
fn color([r, g, b]: [u8; 3]) -> u32 {
    u32::from_be_bytes([0, r, g, b])
}

fn terminal_surface() -> Div {
    let display = terminal_runtime::display::process_display();
    terminal_surface_colors(display, display.background(), display.foreground())
}
fn terminal_frame_surface(frame: &Frame) -> Div {
    terminal_surface_colors(
        frame.display,
        color(frame.default_background),
        color(frame.default_foreground),
    )
}
fn terminal_surface_colors(
    display: terminal_runtime::display::DisplayConfig,
    background: u32,
    foreground: u32,
) -> Div {
    div()
        .size_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .bg(rgb(background))
        .text_color(rgb(foreground))
        .font_family("Consolas")
        .text_size(px(f32::from(display.font_size())))
        .line_height(px(line_height()))
        .whitespace_nowrap()
        .p(px(PADDING))
}
fn render_rows(frame: &Frame) -> impl Iterator<Item = Div> + '_ {
    render_keyword_rows(frame, None, false, true)
}
fn render_keyword_rows<'a>(
    frame: &'a Frame,
    keywords: Option<&'a terminal_runtime::keyword::Matcher>,
    semantic: bool,
    cursor_visible: bool,
) -> impl Iterator<Item = Div> + 'a {
    frame.rows.iter().enumerate().map(move |(row, runs)| {
        let styled = if semantic {
            frame.semantic_row(row, keywords)
        } else {
            keywords.and_then(|m| frame.keyword_row(row, m))
        };
        let runs = styled.as_deref().unwrap_or(runs);
        div().flex().flex_none().h(px(line_height())).children(
            runs.iter()
                .map(|run| render_run(frame, run, cursor_visible)),
        )
    })
}

enum Root {
    Replay(Frame),
    Workspace(Entity<workspace::Workspace>),
    Error(&'static str),
}

fn main() -> ExitCode {
    if let Some(code) = editor_format_worker::maybe_worker() {
        return code;
    }
    let launch = ssh_view::parse(std::env::args_os().skip(1));
    if matches!(launch, Launch::SelfTest) {
        let frame = replay(FIXTURE.as_bytes().chunks(7));
        assert_eq!(frame.rows[3][0].text, "OK");
        assert_eq!(frame.rows[3][0].foreground, Some([87, 216, 174]));
        assert!(frame.rows[4][1].cursor);
        return ExitCode::SUCCESS;
    }

    // Set one immutable display geometry before any pane, worker, replay
    // frame or GPUI input handler exists. Missing/invalid persistence never
    // gets written here; settings panel reports errors on explicit open.
    let config = session_core::terminal_display::DisplayStore::open()
        .and_then(|s| s.settings().runtime())
        .unwrap_or_default();
    let _ = terminal_runtime::display::install_process_display(config);

    let failed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let startup_failed = failed.clone();
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            cx.set_app_identity(APP_ID, "NexaTerm Native Preview");
            gpui_kit::init(cx);
            localization::initialize(cx);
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
                    window.set_window_title(localization::tr(
                        cx,
                        localization::UiMessage::WorkspaceTitle,
                    ));
                    cx.new(|cx| {
                        Root::Workspace(cx.new(|cx| workspace::Workspace::new(launch, window, cx)))
                    })
                }
                Launch::Error(error) => {
                    window.set_window_title(localization::tr(
                        cx,
                        localization::UiMessage::ErrorTitle,
                    ));
                    cx.new(|_| Root::Error(error))
                }
                _ => {
                    window.set_window_title(localization::tr(
                        cx,
                        localization::UiMessage::ReplayTitle,
                    ));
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
            Self::Replay(frame) => terminal_frame_surface(frame).children(render_rows(frame)),
            Self::Error(error) => terminal_surface().whitespace_normal().child(*error),
        }
    }
}
