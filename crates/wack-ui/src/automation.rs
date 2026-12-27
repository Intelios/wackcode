//! The dev-only automation socket: lets a test or an agent look at the running app and drive it.
//!
//! It exists only in a build with the `automation` feature (`cargo dev`), it can never be part of a
//! release build (see the `compile_error!` below), and it listens only when `WACKCODE_AUTOMATION`
//! names a socket path. See docs/security.md and docs/testing.md.
//!
//! The protocol is one JSON object per line in, one JSON object per line out:
//!
//! ```text
//! {"cmd":"tree"}                                  the window size and every tagged element's bounds
//! {"cmd":"screenshot","path":"/abs/file.png"}     writes what the window is showing (not with --smooth)
//! {"cmd":"click","tag":"send"}                    also {"x":10,"y":20}; optional "count", "right"
//! {"cmd":"hover","tag":"context-ring"}          the pointer moved there, no button; also x and y
//! {"cmd":"drag","x":10,"y":20,"to_x":300,"to_y":20}   presses, moves in steps, releases
//! {"cmd":"scroll","x":400,"y":300,"dy":600}      a wheel turn there; positive dy scrolls toward the top.
//!     "begins":true opens a trackpad gesture there (later turns continue it); "wheel":true sends
//!     a mouse wheel's notches, dy counting lines
//! {"cmd":"frames","x":400,"y":300,"seconds":5}   scrolls there as a trackpad does (120 moves a
//!     second, "step" points each, turning every second and a half) and reports the frames the
//!     display showed and those drawn. The window must be in front: macOS draws no covered window
//! {"cmd":"frames-start"} … {"cmd":"frames-stop"}   the same report for whatever ran in between
//!     (clicks that open a menu, a slide), without scrolling
//! {"cmd":"type","text":"hello"}                   types into whatever has focus
//! {"cmd":"key","keys":"cmd-n enter"}              space-separated keystrokes
//! {"cmd":"command","down":true}                   the ⌘ key alone going down, or up
//! {"cmd":"compose","text":"hello","send":true}    into the chat's composer, focus or not
//! {"cmd":"resize","width":900,"height":600}
//! {"cmd":"appearance","theme":"light"}            or "dark"
//! {"cmd":"browser","action":"open","url":"https://example.com"}   a tab of the chat in front, as the agent
//! {"cmd":"browser","action":"eval","expression":"document.title"}   in the agent's newest tab, or "tab"
//! {"cmd":"browser","action":"screenshot","path":"/abs/page.png"}   the page itself, through DevTools
//! {"cmd":"browser","action":"state"}                     every tab's address, title, console and network
//! {"cmd":"browser","action":"dialog","accept":true,"text":"reply"}   answers the page's dialog
//! {"cmd":"browser","action":"close"}
//! {"cmd":"canvas-export","canvas":"c","artboard":"a","format":"pdf","path":"/abs/a.pdf"}   png, html or pdf
//! {"cmd":"canvas","name":"canvas","input":{…}}         one of the canvas tools, on the chat in front
//! {"cmd":"canvas","name":"canvas_look","input":{…},"path":"/abs/a.png"}   its first picture saved there
//! {"cmd":"computer","name":"computer_snapshot","input":{…}}   a computer tool, on the chat in front
//!     (Code chats; as if its agent called it). While the access card is up it answers at once with
//!     "pending" (a number) and the card's id; click the card's tag, then send
//!     {"cmd":"computer","pending":N} for the result. "path" saves the first picture there.
//! {"cmd":"quit"}
//! ```
//!
//! Every answer has `"ok"`; a failure also has `"error"`, a sentence saying what went wrong.

#[cfg(not(debug_assertions))]
compile_error!("The `automation` feature must never be enabled in a release build.");

use std::{
    io::{BufRead, BufReader, Write},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::PathBuf,
    sync::mpsc,
    time::Duration,
};

use gpui::{
    AnyWindowHandle, App, AppContext, AsyncApp, Keystroke, Modifiers, ModifiersChangedEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, PlatformInput, Point, ScrollDelta, ScrollWheelEvent, TouchPhase, Window, point, px, size,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    tags,
    theme::{Appearance, Theme},
};

/// The environment variable that names the socket path. Unset means no socket.
pub const SOCKET_ENV: &str = "WACKCODE_AUTOMATION";

/// How long to let the app redraw before reading the screen or answering.
const SETTLE: Duration = Duration::from_millis(120);

#[derive(Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum Command {
    Tree,
    Screenshot {
        path: PathBuf,
    },
    Click {
        tag: Option<String>,
        x: Option<f32>,
        y: Option<f32>,
        #[serde(default = "one")]
        count: usize,
        #[serde(default)]
        right: bool,
    },
    #[serde(rename = "command")]
    Platform {
        down: bool,
    },
    Hover {
        tag: Option<String>,
        x: Option<f32>,
        y: Option<f32>,
    },
    Drag {
        x: f32,
        y: f32,
        to_x: f32,
        to_y: f32,
    },
    Scroll {
        x: f32,
        y: f32,
        #[serde(default)]
        dx: f32,
        #[serde(default)]
        dy: f32,
        /// The event opens a trackpad gesture, as the first of a swipe does.
        #[serde(default)]
        begins: bool,
        /// A mouse wheel's notches instead of a trackpad's points: `dx` and `dy` count lines.
        #[serde(default)]
        wheel: bool,
    },
    /// Scrolls at `x`, `y` as a trackpad does for `seconds`, and reports the frames drawn meanwhile.
    Frames {
        x: f32,
        y: f32,
        #[serde(default = "frame_seconds")]
        seconds: f32,
        #[serde(default = "frame_step")]
        step: f32,
    },
    /// Starts recording frames, for `FramesStop` to report.
    #[serde(rename = "frames-start")]
    FramesStart,
    #[serde(rename = "frames-stop")]
    FramesStop,
    Type {
        text: String,
    },
    /// Writes into the chat's composer and, with `send`, sends it, through the app's own actions:
    /// unlike `type`, it needs no focus, so it works while the window is in the background.
    Compose {
        text: String,
        #[serde(default)]
        send: bool,
    },
    Key {
        keys: String,
    },
    Resize {
        width: f32,
        height: f32,
    },
    Appearance {
        theme: String,
    },
    Browser(Box<BrowserArgs>),
    /// An artboard exported as the canvas pane's menu would, written to `path` (no save panel).
    #[serde(rename = "canvas-export")]
    CanvasExport {
        canvas: String,
        artboard: String,
        format: String,
        path: PathBuf,
    },
    Canvas {
        name: String,
        #[serde(default)]
        input: Option<Value>,
        #[serde(default)]
        path: Option<PathBuf>,
    },
    Computer {
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        input: Option<Value>,
        #[serde(default)]
        path: Option<PathBuf>,
        #[serde(default)]
        pending: Option<u64>,
        /// Ends the run the socket's calls draw under: the cursor goes and the screen comes back.
        #[serde(default)]
        end: bool,
    },
    Quit,
}

/// `{"cmd":"browser",…}`: what to do, and the fields that action reads.
#[derive(Deserialize)]
struct BrowserArgs {
    action: String,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    expression: Option<String>,
    #[serde(default)]
    path: Option<PathBuf>,
    #[serde(default)]
    tab: Option<u64>,
    #[serde(default)]
    accept: bool,
    #[serde(default)]
    text: Option<String>,
    /// For `tool`: the browser tool to call, its input, the folder it works in, and the
    /// sub-agent calling it (none for the chat's own agent).
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    input: Option<Value>,
    #[serde(default)]
    cwd: Option<PathBuf>,
    #[serde(default)]
    caller: Option<String>,
}

fn one() -> usize {
    1
}

fn frame_seconds() -> f32 {
    5.
}

fn frame_step() -> f32 {
    6.
}

type Request = (Command, mpsc::Sender<Value>);

/// Opens the socket if `WACKCODE_AUTOMATION` asks for one.
pub fn start(cx: &mut App) {
    let Some(path) = std::env::var_os(SOCKET_ENV).map(PathBuf::from) else {
        return;
    };
    let (requests, incoming) = async_channel::unbounded::<Request>();
    if let Err(message) = listen(path.clone(), requests) {
        eprintln!("{message}");
        return;
    }
    eprintln!("Automation socket: {}", path.display());

    cx.spawn(async move |cx| {
        while let Ok((command, reply)) = incoming.recv().await {
            let answer = match run(command, cx).await {
                Ok(answer) => answer,
                Err(message) => json!({ "ok": false, "error": message }),
            };
            reply.send(answer).ok();
        }
    })
    .detach();
}

fn listen(path: PathBuf, requests: async_channel::Sender<Request>) -> Result<(), String> {
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).map_err(|error| {
        format!(
            "Could not open the automation socket at {}: {error}",
            path.display()
        )
    })?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .map_err(|error| format!("Could not make the automation socket private: {error}"))?;
    std::thread::Builder::new()
        .name("automation".into())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                serve(stream, &requests);
            }
        })
        .map_err(|error| format!("Could not start the automation thread: {error}"))?;
    Ok(())
}

fn serve(stream: UnixStream, requests: &async_channel::Sender<Request>) {
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    for line in BufReader::new(stream).lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let answer = match serde_json::from_str::<Command>(&line) {
            Ok(command) => {
                let (reply, answer) = mpsc::channel();
                if requests.send_blocking((command, reply)).is_err() {
                    break;
                }
                answer.recv().unwrap_or_else(
                    |_| json!({ "ok": false, "error": "The app closed before answering." }),
                )
            }
            Err(error) => json!({ "ok": false, "error": format!("Not a valid command: {error}") }),
        };
        if writeln!(writer, "{answer}").is_err() {
            break;
        }
    }
}

async fn run(command: Command, cx: &mut AsyncApp) -> Result<Value, String> {
    let window = cx
        .update(|cx| cx.windows().first().copied())
        .ok_or("WackCode has no window open.")?;
    match command {
        Command::Tree => {
            settle(window, cx).await;
            on_window(window, cx, |window, cx| {
                let viewport = window.viewport_size();
                let bounds = window.bounds();
                let tags: Vec<Value> = tags::tags(window, cx)
                    .into_iter()
                    .map(|tag| {
                        json!({
                            "name": tag.name,
                            "x": f32::from(tag.bounds.origin.x),
                            "y": f32::from(tag.bounds.origin.y),
                            "width": f32::from(tag.bounds.size.width),
                            "height": f32::from(tag.bounds.size.height),
                        })
                    })
                    .collect();
                json!({
                    "ok": true,
                    "window": {
                        "x": f32::from(bounds.origin.x),
                        "y": f32::from(bounds.origin.y),
                        "width": f32::from(viewport.width),
                        "height": f32::from(viewport.height),
                        "scale": window.scale_factor(),
                    },
                    "tags": tags,
                })
            })
        }
        Command::Screenshot { path } => {
            if !path.is_absolute() {
                return Err("The screenshot path must be absolute.".into());
            }
            settle(window, cx).await;
            #[cfg(not(feature = "screenshots"))]
            return Err("This dev app was started with `cargo dev --smooth`, which takes no screenshots: restart it with `cargo dev`.".into());
            #[cfg(feature = "screenshots")]
            {
                let image = on_window(window, cx, |window, _| window.render_to_image())?
                    .map_err(|error| format!("Could not capture the window: {error}"))?;
                image
                    .save(&path)
                    .map_err(|error| format!("Could not write {}: {error}", path.display()))?;
                Ok(json!({ "ok": true, "path": path, "width": image.width(), "height": image.height() }))
            }
        }
        Command::Click {
            tag,
            x,
            y,
            count,
            right,
        } => {
            let position = match (tag, x, y) {
                (Some(name), _, _) => on_window(window, cx, |window, cx| {
                    let tags = tags::tags(window, cx);
                    tags.iter()
                        .rev()
                        .find(|tag| tag.name == name)
                        .map(|tag| tag.bounds.center())
                        .ok_or_else(|| {
                            let names: Vec<&str> = tags.iter().map(|tag| tag.name).collect();
                            format!(
                                "Nothing on screen is tagged \"{name}\". Tags on screen: {}.",
                                names.join(", ")
                            )
                        })
                })??,
                (None, Some(x), Some(y)) => point(px(x), px(y)),
                _ => return Err("A click needs a tag, or both x and y.".into()),
            };
            let button = if right {
                MouseButton::Right
            } else {
                MouseButton::Left
            };
            on_window(window, cx, |window, cx| {
                click(position, button, count, window, cx)
            })?;
            settle(window, cx).await;
            Ok(json!({ "ok": true, "x": f32::from(position.x), "y": f32::from(position.y) }))
        }
        Command::Hover { tag, x, y } => {
            let position = match (tag, x, y) {
                (Some(name), _, _) => on_window(window, cx, |window, cx| {
                    tags::tags(window, cx)
                        .iter()
                        .rev()
                        .find(|tag| tag.name == name)
                        .map(|tag| tag.bounds.center())
                        .ok_or_else(|| format!("Nothing on screen is tagged \"{name}\"."))
                })??,
                (None, Some(x), Some(y)) => point(px(x), px(y)),
                _ => return Err("A hover needs a tag, or both x and y.".into()),
            };
            on_window(window, cx, |window, cx| {
                window.dispatch_event(PlatformInput::MouseMove(MouseMoveEvent { position, pressed_button: None, modifiers: Modifiers::default() }), cx);
            })?;
            settle(window, cx).await;
            Ok(json!({ "ok": true, "x": f32::from(position.x), "y": f32::from(position.y) }))
        }
        Command::Scroll { x, y, dx, dy, begins, wheel } => {
            on_window(window, cx, |window, cx| {
                let position = point(px(x), px(y));
                window.dispatch_event(PlatformInput::MouseMove(MouseMoveEvent { position, pressed_button: None, modifiers: Modifiers::default() }), cx);
                window.dispatch_event(
                    PlatformInput::ScrollWheel(ScrollWheelEvent {
                        position,
                        delta: if wheel { ScrollDelta::Lines(point(dx, dy)) } else { ScrollDelta::Pixels(point(px(dx), px(dy))) },
                        modifiers: Modifiers::default(),
                        touch_phase: if begins { TouchPhase::Started } else { TouchPhase::Moved },
                    }),
                    cx,
                );
            })?;
            settle(window, cx).await;
            Ok(json!({ "ok": true }))
        }
        Command::Frames { x, y, seconds, step } => {
            let position = point(px(x), px(y));
            on_window(window, cx, |window, cx| {
                window.dispatch_event(PlatformInput::MouseMove(MouseMoveEvent { position, pressed_button: None, modifiers: Modifiers::default() }), cx);
                tags::start_frames(window);
            })?;
            let started = std::time::Instant::now();
            let mut moves = 0u64;
            while started.elapsed().as_secs_f32() < seconds {
                let dy = if (moves / 180).is_multiple_of(2) { step } else { -step };
                on_window(window, cx, |window, cx| {
                    window.dispatch_event(
                        PlatformInput::ScrollWheel(ScrollWheelEvent { position, delta: ScrollDelta::Pixels(point(px(0.), px(dy))), modifiers: Modifiers::default(), touch_phase: TouchPhase::Moved }),
                        cx,
                    );
                })?;
                moves += 1;
                cx.background_executor().timer(Duration::from_micros(8_333)).await;
            }
            let (draws, ticks) = tags::stop_frames();
            let mut report = frame_report(&draws, &ticks, started.elapsed().as_secs_f32(), moves)?;
            report["drawables"] = json!(on_window(window, cx, |window, _| crate::frames::drawables(window))?);
            Ok(report)
        }
        Command::FramesStart => {
            on_window(window, cx, |window, _| tags::start_frames(window))?;
            *FRAMES_STARTED.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(std::time::Instant::now());
            Ok(json!({ "ok": true }))
        }
        Command::FramesStop => {
            let started = FRAMES_STARTED.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take().ok_or("No frames are being recorded: send frames-start first.")?;
            let (draws, ticks) = tags::stop_frames();
            let mut report = frame_report(&draws, &ticks, started.elapsed().as_secs_f32(), 0)?;
            report["drawables"] = json!(on_window(window, cx, |window, _| crate::frames::drawables(window))?);
            Ok(report)
        }
        Command::Drag { x, y, to_x, to_y } => {
            let modifiers = Modifiers::default();
            let at = |step: usize| point(px(x + (to_x - x) * step as f32 / DRAG_STEPS as f32), px(y + (to_y - y) * step as f32 / DRAG_STEPS as f32));
            on_window(window, cx, |window, cx| {
                window.dispatch_event(PlatformInput::MouseMove(MouseMoveEvent { position: at(0), pressed_button: None, modifiers }), cx);
                window.dispatch_event(
                    PlatformInput::MouseDown(MouseDownEvent {
                        button: MouseButton::Left,
                        position: at(0),
                        modifiers,
                        click_count: 1,
                        first_mouse: false,
                    }),
                    cx,
                );
            })?;
            // Each step is its own frame, as a real drag is: handlers drawn for one frame see the
            // next move.
            for step in 1..=DRAG_STEPS {
                settle_briefly(window, cx).await;
                on_window(window, cx, |window, cx| {
                    window.dispatch_event(
                        PlatformInput::MouseMove(MouseMoveEvent { position: at(step), pressed_button: Some(MouseButton::Left), modifiers }),
                        cx,
                    );
                })?;
            }
            settle_briefly(window, cx).await;
            on_window(window, cx, |window, cx| {
                window.dispatch_event(
                    PlatformInput::MouseUp(MouseUpEvent { button: MouseButton::Left, position: at(DRAG_STEPS), modifiers, click_count: 1 }),
                    cx,
                );
            })?;
            settle(window, cx).await;
            Ok(json!({ "ok": true }))
        }
        Command::Type { text } => {
            on_window(window, cx, |window, cx| {
                for character in text.chars() {
                    let key = character.to_string();
                    let keystroke = Keystroke {
                        modifiers: Modifiers::default(),
                        key: key.clone(),
                        key_char: Some(key),
                    };
                    window.dispatch_keystroke(keystroke, cx);
                }
            })?;
            settle(window, cx).await;
            Ok(json!({ "ok": true }))
        }
        Command::Compose { text, send } => {
            on_window(window, cx, |window, cx| {
                window.dispatch_action(Box::new(crate::actions::WriteInComposer { text }), cx);
                if send {
                    window.dispatch_action(Box::new(crate::actions::Send), cx);
                }
            })?;
            settle(window, cx).await;
            Ok(json!({ "ok": true }))
        }
        Command::Key { keys } => {
            let keystrokes = keys
                .split_whitespace()
                .map(|key| {
                    Keystroke::parse(key)
                        .map_err(|error| format!("\"{key}\" is not a keystroke: {error}"))
                })
                .collect::<Result<Vec<_>, _>>()?;
            on_window(window, cx, |window, cx| {
                for keystroke in keystrokes {
                    window.dispatch_keystroke(keystroke, cx);
                }
            })?;
            settle(window, cx).await;
            Ok(json!({ "ok": true }))
        }
        Command::Platform { down } => {
            on_window(window, cx, |window, cx| {
                let modifiers = Modifiers { platform: down, ..Default::default() };
                window.dispatch_event(PlatformInput::ModifiersChanged(ModifiersChangedEvent { modifiers, ..Default::default() }), cx);
            })?;
            settle(window, cx).await;
            Ok(json!({ "ok": true }))
        }
        Command::Resize { width, height } => {
            on_window(window, cx, |window, _| {
                window.resize(size(px(width), px(height)))
            })?;
            settle(window, cx).await;
            Ok(json!({ "ok": true }))
        }
        Command::Appearance { theme } => {
            let appearance = match theme.as_str() {
                "light" => Appearance::Light,
                "dark" => Appearance::Dark,
                other => return Err(format!("Unknown theme \"{other}\": use light or dark.")),
            };
            cx.update(|cx| Theme::set_appearance(appearance, cx));
            settle(window, cx).await;
            Ok(json!({ "ok": true }))
        }
        Command::Browser(args) => browser(window, cx, *args).await,
        Command::Canvas { name, input, path } => canvas_tool(window, cx, name, input, path).await,
        Command::Computer { name, input, path, pending, end } => computer_tool(window, cx, name, input, path, pending, end).await,
        Command::CanvasExport { canvas, artboard, format, path } => {
            use wack_canvas::export::Format;
            let format = match format.as_str() {
                "png" => Format::Png,
                "html" => Format::Html,
                "pdf" => Format::Pdf,
                other => return Err(format!("\"{other}\" is not png, html or pdf.")),
            };
            let canvases: wack_canvas::Canvases = on_window(window, cx, |window, cx| {
                window.root::<crate::shell::Shell>().flatten().and_then(|shell| shell.read(cx).current_canvases(cx))
            })?
            .ok_or("Open a chat first: canvases belong to a chat.")?;
            let started = std::time::Instant::now();
            let bytes = gpui_tokio::Tokio::spawn(cx, async move { canvases.export(&canvas, &artboard, format).await })
                .await
                .map_err(|_| "The export was dropped.".to_string())??;
            std::fs::write(&path, &bytes).map_err(|e| format!("Could not write {}: {e}", path.display()))?;
            Ok(json!({ "ok": true, "bytes": bytes.len(), "ms": started.elapsed().as_millis() as u64 }))
        }
        Command::Quit => {
            cx.update(|cx| cx.quit());
            Ok(json!({ "ok": true }))
        }
    }
}

fn click(
    position: Point<Pixels>,
    button: MouseButton,
    count: usize,
    window: &mut Window,
    cx: &mut App,
) {
    let modifiers = Modifiers::default();
    window.dispatch_event(
        PlatformInput::MouseMove(MouseMoveEvent {
            position,
            pressed_button: None,
            modifiers,
        }),
        cx,
    );
    window.dispatch_event(
        PlatformInput::MouseDown(MouseDownEvent {
            button,
            position,
            modifiers,
            click_count: count,
            first_mouse: false,
        }),
        cx,
    );
    window.dispatch_event(
        PlatformInput::MouseUp(MouseUpEvent {
            button,
            position,
            modifiers,
            click_count: count,
        }),
        cx,
    );
}

/// When `frames-start` began recording, until `frames-stop`.
static FRAMES_STARTED: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

/// What `{"cmd":"frames"}` answers. `shown`: the display's ticks that put a newly drawn frame on
/// screen, and the gaps between them, which are what the eye sees (a gap past 25 ms is a frame
/// missed at 60 Hz). `drawn`: every frame drawn, some of which the screen never showed, and how
/// long the main thread spent on each.
fn frame_report(draws: &[(std::time::Instant, Duration)], ticks: &[std::time::Instant], seconds: f32, moves: u64) -> Result<Value, String> {
    if ticks.is_empty() {
        return Err("The display gave the window no frames: it is covered or hidden. Bring it to the front and try again.".into());
    }
    let ms = |duration: Duration| duration.as_secs_f64() * 1000.;
    let percentile = |values: &mut Vec<f64>, share: f64| {
        values.sort_by(f64::total_cmp);
        values.get(((values.len() as f64 - 1.) * share).round() as usize).copied().unwrap_or(0.)
    };
    let round = |value: f64| (value * 10.).round() / 10.;
    let mut drawing: Vec<f64> = draws.iter().map(|(_, took)| ms(*took)).collect();
    // A tick shows something new when a frame finished drawing since the tick before it.
    let finished: Vec<std::time::Instant> = draws.iter().map(|(start, took)| *start + *took).collect();
    let shown: Vec<std::time::Instant> = ticks
        .windows(2)
        .filter(|pair| finished.iter().any(|done| *done > pair[0] && *done <= pair[1]))
        .map(|pair| pair[1])
        .collect();
    let mut gaps: Vec<f64> = shown.windows(2).map(|pair| ms(pair[1] - pair[0])).collect();
    let late = gaps.iter().filter(|gap| **gap > 25.).count();
    let seconds = seconds.max(0.001) as f64;
    Ok(json!({
        "ok": true,
        "moves": moves,
        "shown": { "per_second": round(shown.len() as f64 / seconds), "gap_ms": { "p50": round(percentile(&mut gaps, 0.5)), "p90": round(percentile(&mut gaps, 0.9)), "p99": round(percentile(&mut gaps, 0.99)), "max": round(percentile(&mut gaps, 1.)) }, "late": late },
        "drawn": { "per_second": round(draws.len() as f64 / seconds), "ms": { "p50": round(percentile(&mut drawing, 0.5)), "p90": round(percentile(&mut drawing, 0.9)), "max": round(percentile(&mut drawing, 1.)) } },
        "ticks_per_second": round(ticks.len() as f64 / seconds),
    }))
}

fn on_window<R>(
    window: AnyWindowHandle,
    cx: &mut AsyncApp,
    update: impl FnOnce(&mut Window, &mut App) -> R,
) -> Result<R, String> {
    cx.update(|cx| cx.update_window(window, |_, window, cx| update(window, cx)))
        .map_err(|_| "The window closed.".to_string())
}

/// How many moves a drag is made of.
const DRAG_STEPS: usize = 8;

async fn settle_briefly(window: AnyWindowHandle, cx: &mut AsyncApp) {
    on_window(window, cx, |window, _| window.refresh()).ok();
    cx.background_executor().timer(Duration::from_millis(30)).await;
}

/// Asks for a redraw, then waits for it, so what is read next reflects what was just done.
async fn settle(window: AnyWindowHandle, cx: &mut AsyncApp) {
    on_window(window, cx, |window, _| window.refresh()).ok();
    cx.background_executor().timer(SETTLE).await;
}

/// Calls one of the canvas tools on the chat in front, as its agent would, so canvases can be
/// drawn and checked without a model.
async fn canvas_tool(window: AnyWindowHandle, cx: &mut AsyncApp, name: String, input: Option<Value>, path: Option<PathBuf>) -> Result<Value, String> {
    use base64::Engine as _;
    let canvases: wack_canvas::Canvases = on_window(window, cx, |window, cx| {
        window.root::<crate::shell::Shell>().flatten().and_then(|shell| shell.read(cx).current_canvases(cx))
    })?
    .ok_or("Open a chat first: canvases belong to a chat.")?;
    let started = std::time::Instant::now();
    let call = async move { wack_canvas::tools::call(canvases, &name, input.unwrap_or_else(|| json!({}))).await };
    let result = gpui_tokio::Tokio::spawn(cx, call).await.map_err(|_| "The tool call was dropped.".to_string())?;
    let ms = started.elapsed().as_millis() as u64;
    match result {
        Ok(output) => {
            if let (Some(path), Some(image)) = (&path, output.images.first()) {
                let bytes = base64::engine::general_purpose::STANDARD.decode(&image.data).map_err(|e| format!("The image was damaged: {e}"))?;
                std::fs::write(path, bytes).map_err(|e| format!("Could not write {}: {e}", path.display()))?;
            }
            Ok(json!({ "ok": true, "text": output.text, "images": output.images.len(), "ms": ms }))
        }
        Err(error) => Ok(json!({ "ok": true, "error": error, "ms": ms })),
    }
}

/// Computer calls still running (their card was up when the command answered), by number, with
/// their result once they finish.
static COMPUTER_CALLS: std::sync::Mutex<Option<std::collections::HashMap<u64, Option<Value>>>> = std::sync::Mutex::new(None);
static COMPUTER_CALL_NUMBER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Calls one of the computer tools on the chat in front, as its agent would. Commands run one at a
/// time, so a call waiting on its access card is answered at once with "pending": the card can
/// then be clicked, and the result fetched with `{"cmd":"computer","pending":N}`.
async fn computer_tool(window: AnyWindowHandle, cx: &mut AsyncApp, name: Option<String>, input: Option<Value>, path: Option<PathBuf>, pending: Option<u64>, end: bool) -> Result<Value, String> {
    use base64::Engine as _;
    let (computer, cwd) = on_window(window, cx, |window, cx| {
        window.root::<crate::shell::Shell>().flatten().and_then(|shell| shell.read(cx).current_computer(cx))
    })?
    .ok_or("Open a Code chat first: computer use belongs to a Code chat.")?;
    if end {
        computer.end_detached_run();
        return Ok(json!({ "ok": true }));
    }
    let number = match (pending, name) {
        (Some(number), _) => number,
        (None, Some(name)) => {
            let number = COMPUTER_CALL_NUMBER.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            COMPUTER_CALLS.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_default().insert(number, None);
            let chat = computer.clone();
            let call = async move {
                let started = std::time::Instant::now();
                let result = wack_computer::tools::call(chat, name, input.unwrap_or_else(|| json!({})), cwd).await;
                let ms = started.elapsed().as_millis() as u64;
                let answer = match result {
                    Ok(output) => {
                        let saved = match (&path, output.images.first()) {
                            (Some(path), Some(image)) => base64::engine::general_purpose::STANDARD
                                .decode(&image.data)
                                .map_err(|e| format!("The image was damaged: {e}"))
                                .and_then(|bytes| std::fs::write(path, bytes).map_err(|e| format!("Could not write {}: {e}", path.display()))),
                            _ => Ok(()),
                        };
                        match saved {
                            Ok(()) => json!({ "ok": true, "text": output.text, "images": output.images.len(), "ms": ms }),
                            Err(error) => json!({ "ok": false, "error": error }),
                        }
                    }
                    Err(error) => json!({ "ok": true, "error": error, "ms": ms }),
                };
                COMPUTER_CALLS.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_default().insert(number, Some(answer));
            };
            gpui_tokio::Tokio::spawn(cx, call).detach();
            number
        }
        (None, None) => return Err("\"computer\" needs a tool \"name\", or the \"pending\" call to wait for.".into()),
    };
    loop {
        let finished = {
            let mut calls = COMPUTER_CALLS.lock().unwrap_or_else(|e| e.into_inner());
            let calls = calls.get_or_insert_default();
            match calls.get(&number) {
                None => return Err(format!("There is no computer call {number}.")),
                Some(Some(_)) => calls.remove(&number).flatten(),
                Some(None) => None,
            }
        };
        if let Some(answer) = finished {
            return Ok(answer);
        }
        if let Some(card) = computer.card() {
            return Ok(json!({ "ok": true, "pending": number, "card": card.id }));
        }
        cx.background_executor().timer(Duration::from_millis(40)).await;
    }
}

/// Drives the engine as the agent would, before the Browser pane and the tools exist to.
async fn browser(window: AnyWindowHandle, cx: &mut AsyncApp, args: BrowserArgs) -> Result<Value, String> {
    let BrowserArgs { action, url, expression, path, tab, accept, text, name, input, cwd, caller } = args;
    use base64::Engine as _;
    use wack_browser::{ChatTabs, Owner};

    let tabs: ChatTabs = on_window(window, cx, |window, cx| {
        window.root::<crate::shell::Shell>().flatten().and_then(|shell| shell.read(cx).current_tabs(cx))
    })?
    .ok_or("Open a chat first: browser tabs belong to a chat.")?;
    let target = || tab.or_else(|| tabs.latest_of(&Owner::Agent).map(|tab| tab.id)).ok_or("No agent tab is open.");
    match action.as_str() {
        "open" => {
            let url = url.ok_or("\"open\" needs a \"url\".")?;
            let opened = tabs.open(Owner::Agent, &url).await?;
            opened.set_agent_driving(true);
            Ok(json!({ "ok": true, "tab": opened.id }))
        }
        "eval" => {
            let expression = expression.ok_or("\"eval\" needs an \"expression\".")?;
            let params = json!({ "expression": expression, "returnByValue": true, "awaitPromise": true, "userGesture": true });
            let result = tabs.cdp(target()?, "Runtime.evaluate", params).await?;
            Ok(json!({ "ok": true, "result": result }))
        }
        "screenshot" => {
            let path = path.ok_or("\"screenshot\" needs a \"path\".")?;
            if !path.is_absolute() {
                return Err("The screenshot path must be absolute.".into());
            }
            let started = std::time::Instant::now();
            let shot = tabs.cdp(target()?, "Page.captureScreenshot", json!({ "format": "png" })).await?;
            let data = shot["data"].as_str().ok_or("The page sent no image.")?;
            let png = base64::engine::general_purpose::STANDARD.decode(data).map_err(|e| format!("The image was damaged: {e}"))?;
            std::fs::write(&path, &png).map_err(|e| format!("Could not write {}: {e}", path.display()))?;
            Ok(json!({ "ok": true, "path": path, "bytes": png.len(), "ms": started.elapsed().as_millis() as u64 }))
        }
        "state" => {
            let list: Vec<Value> = tabs
                .tabs()
                .iter()
                .map(|tab| {
                    let state = tab.state();
                    json!({
                        "tab": tab.id,
                        "owner": format!("{:?}", tab.owner),
                        "live": tab.is_live(),
                        "url": state.url,
                        "title": state.title,
                        "loading": state.loading,
                        "page": state.page,
                        "dialog": state.dialog.as_ref().map(|d| d.message.clone()),
                        "load_error": state.load_error,
                        "refused": state.refused,
                        "console": state.console.iter().map(|(_, e)| format!("[{}] {}", e.level.name(), e.text)).collect::<Vec<_>>(),
                        "network": state.network.iter().map(|(_, e)| format!("{} {} {:?} {:?}", e.method, e.url, e.status, e.failed)).collect::<Vec<_>>(),
                    })
                })
                .collect();
            Ok(json!({ "ok": true, "tabs": list }))
        }
        "dialog" => {
            tabs.answer_dialog(target()?, accept, text).await?;
            Ok(json!({ "ok": true }))
        }
        "close" => {
            tabs.close(target()?);
            Ok(json!({ "ok": true }))
        }
        // Calls one of the agent's browser tools as a run would, so they can be tried on real
        // pages without a model. A picture it returns is saved to `path`, if given.
        "tool" => {
            let name = name.ok_or("\"tool\" needs a \"name\".")?;
            let started = std::time::Instant::now();
            // On Tokio, as a run's tools are: they wait with its timers.
            let call = wack_browser::tools::call(tabs.clone(), None, name, input.unwrap_or_else(|| json!({})), cwd.unwrap_or_else(|| PathBuf::from("/")), caller);
            let result = gpui_tokio::Tokio::spawn(cx, call).await.map_err(|_| "The tool call was dropped.".to_string())?;
            let ms = started.elapsed().as_millis() as u64;
            match result {
                Ok(output) => {
                    if let (Some(path), Some(image)) = (&path, output.images.first()) {
                        let bytes = base64::engine::general_purpose::STANDARD.decode(&image.data).map_err(|e| format!("The image was damaged: {e}"))?;
                        std::fs::write(path, bytes).map_err(|e| format!("Could not write {}: {e}", path.display()))?;
                    }
                    Ok(json!({ "ok": true, "text": output.text, "images": output.images.len(), "ms": ms }))
                }
                Err(error) => Ok(json!({ "ok": true, "error": error, "ms": ms })),
            }
        }
        other => Err(format!("Unknown browser action \"{other}\": use open, eval, screenshot, state, dialog, close or tool.")),
    }
}
