//! Full-screen control on the Mac: input through the HID tap with a gate before every event,
//! and the watch that gives the screen back when the user stops it.
//!
//! Invariants:
//! - `go` is asked before every event; a refusal stops the input, and anything held down (a
//!   mouse button mid-drag) is let go by the guard, however the input ends.
//! - The watch is an event tap that tells the user's input from ours by the marker on our
//!   events (`input::EVENT_MARKER`). ⌃⌥⌘. or a click on the glow's Stop button ends control,
//!   once; everything else the user does passes (`screen::judge`), except their mouse while the
//!   agent holds a button ([`HOLDING`]). Without the tap there is no control: `watch` fails and
//!   the screen isn't taken.

use std::{
    ffi::c_void,
    ptr::NonNull,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::sleep,
    time::Duration,
};

use objc2_core_foundation::{CFMachPort, CFRunLoop, CGPoint, kCFRunLoopCommonModes, kCFRunLoopDefaultMode};
use objc2_core_graphics::{
    CGDirectDisplayID, CGEvent, CGEventField, CGEventFlags, CGEventMask, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement,
    CGEventTapProxy, CGEventType, CGGetDisplaysWithPoint,
};

use super::input::{self, Button};
use crate::{
    keys::{Layout, Modifiers},
    screen::{self, Ended, Go, ScreenInput, Seen, Verdict},
};

const MOVE_SETTLE: Duration = Duration::from_millis(40);
const CLICK_GAP: Duration = Duration::from_millis(35);
const TYPE_GAP: Duration = Duration::from_millis(6);
const DRAG_STEP: Duration = Duration::from_millis(10);

/// Whether the agent has a mouse button down: the watch keeps the user's mouse out meanwhile.
static HOLDING: AtomicBool = AtomicBool::new(false);

/// A mouse button held down: let go of it whatever happens next.
struct Held {
    button: Button,
    point: CGPoint,
    click: i64,
    modifiers: Modifiers,
    down: bool,
}

impl Held {
    fn press(button: Button, point: CGPoint, click: i64, modifiers: Modifiers) -> Result<Self, String> {
        let mut held = Self { button, point, click, modifiers, down: false };
        HOLDING.store(true, Ordering::SeqCst);
        // A failure drops `held`, which clears the flag.
        input::post_hid_mouse(input::mouse_kinds(button).0, point, button, click, &held.modifiers)?;
        held.down = true;
        Ok(held)
    }

    fn drag_to(&mut self, point: CGPoint) -> Result<(), String> {
        input::post_hid_mouse(input::mouse_kinds(self.button).2, point, self.button, self.click, &self.modifiers)?;
        self.point = point;
        Ok(())
    }

    fn release(mut self) -> Result<(), String> {
        self.up()
    }

    fn up(&mut self) -> Result<(), String> {
        input::post_hid_mouse(input::mouse_kinds(self.button).1, self.point, self.button, self.click, &self.modifiers)?;
        self.down = false;
        Ok(())
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        if self.down {
            let _ = self.up();
        }
        HOLDING.store(false, Ordering::SeqCst);
    }
}

fn point(at: (f64, f64)) -> CGPoint {
    CGPoint::new(at.0, at.1)
}

fn move_to(at: CGPoint) -> Result<(), String> {
    input::post_hid_mouse(CGEventType::MouseMoved, at, Button::Left, 0, &Modifiers::default())?;
    sleep(MOVE_SETTLE);
    Ok(())
}

/// Posts `input`, asking `go` before every event. Blocking: run it off the async threads.
pub fn perform(input: ScreenInput, go: &Go, layout: &Layout) -> Result<(), String> {
    match input {
        ScreenInput::Click { point: at, button, count, modifiers } => {
            let at = point(at);
            let button = if button == crate::backend::Button::Right { Button::Right } else { Button::Left };
            go()?;
            move_to(at)?;
            for click in 1..=count.clamp(1, 3) as i64 {
                go()?;
                let held = Held::press(button, at, click, modifiers)?;
                sleep(Duration::from_millis(20));
                held.release()?;
                sleep(CLICK_GAP);
            }
            Ok(())
        }
        ScreenInput::Drag { path } => {
            let points: Vec<CGPoint> = path.iter().copied().map(point).collect();
            let (Some(first), Some(last)) = (points.first().copied(), points.last().copied()) else { return Err("A drag needs at least two points.".into()) };
            go()?;
            move_to(first)?;
            let mut held = Held::press(Button::Left, first, 1, Modifiers::default())?;
            for pair in points.windows(2) {
                let steps = ((pair[1].x - pair[0].x).hypot(pair[1].y - pair[0].y) / 12.0).ceil().clamp(4.0, 60.0) as usize;
                for step in 1..=steps {
                    go()?;
                    let t = step as f64 / steps as f64;
                    let at = CGPoint::new(pair[0].x + (pair[1].x - pair[0].x) * t, pair[0].y + (pair[1].y - pair[0].y) * t);
                    held.drag_to(at)?;
                    sleep(DRAG_STEP);
                }
            }
            held.point = last;
            held.release()
        }
        ScreenInput::Scroll { point: at, dx, dy } => {
            go()?;
            move_to(point(at))?;
            let pointer = || {
                let now = input::pointer();
                (now.x, now.y)
            };
            screen::steady(at, pointer, || {
                go()?;
                move_to(point(at))
            })?;
            go()?;
            input::post_hid_scroll(dx, dy)
        }
        ScreenInput::Key { chord, times } => {
            for _ in 0..times.clamp(1, 50) {
                go()?;
                input::post_hid_key(&chord)?;
                sleep(Duration::from_millis(20));
            }
            Ok(())
        }
        ScreenInput::Type { text } => {
            let total = text.chars().count();
            for (done, ch) in text.chars().enumerate() {
                if let Err(why) = go() {
                    return Err(format!("{why} Typing stopped after {done} of {total} characters."));
                }
                input::post_hid_char(ch, layout)?;
                sleep(TYPE_GAP);
            }
            Ok(())
        }
    }
}

/// The display holding `near`, or the main display (0).
pub fn display_near(near: Option<(f64, f64)>) -> u32 {
    let Some(near) = near else { return 0 };
    let mut display: CGDirectDisplayID = 0;
    let mut count = 0u32;
    let error = unsafe { CGGetDisplaysWithPoint(point(near), 1, &mut display, &mut count) };
    if error.0 == 0 && count > 0 { display } else { 0 }
}

/// What the tap callback reaches: told once, from a thread of its own.
struct TapContext {
    ended: Arc<dyn Fn(Ended) + Send + Sync>,
    fired: AtomicBool,
    /// The key that types `.`, for the stop chord.
    period: u16,
    tap: Mutex<Option<objc2_core_foundation::CFRetained<CFMachPort>>>,
}

impl TapContext {
    fn fire(&self, ended: Ended) {
        if !self.fired.swap(true, Ordering::SeqCst) {
            let tell = self.ended.clone();
            // Never from the tap's own thread: ending control stops this watch.
            std::thread::spawn(move || tell(ended));
        }
    }
}

unsafe extern "C-unwind" fn tap_callback(_proxy: CGEventTapProxy, kind: CGEventType, event: NonNull<CGEvent>, user_info: *mut c_void) -> *mut CGEvent {
    // SAFETY: `user_info` is the `TapContext` the watch thread owns for as long as the tap runs.
    let context = unsafe { &*(user_info as *const TapContext) };
    if kind == CGEventType::TapDisabledByTimeout || kind == CGEventType::TapDisabledByUserInput {
        if let Some(tap) = context.tap.lock().ok().and_then(|tap| tap.clone()) {
            CGEvent::tap_enable(&tap, true);
        }
        return event.as_ptr();
    }
    let event_ref = unsafe { event.as_ref() };
    let ours = CGEvent::integer_value_field(Some(event_ref), CGEventField::EventSourceUserData) == input::EVENT_MARKER;
    match screen::judge(seen(kind, event_ref, context.period), ours, super::glow::stop_button(), HOLDING.load(Ordering::SeqCst)) {
        Verdict::Pass => event.as_ptr(),
        Verdict::Drop => std::ptr::null_mut(),
        Verdict::Stop { swallow } => {
            context.fire(Ended::Stopped);
            if swallow { std::ptr::null_mut() } else { event.as_ptr() }
        }
    }
}

fn seen(kind: CGEventType, event: &CGEvent, period: u16) -> Seen {
    match kind {
        CGEventType::MouseMoved | CGEventType::LeftMouseDragged | CGEventType::RightMouseDragged => Seen::Moved,
        CGEventType::LeftMouseDown => {
            let at = CGEvent::location(Some(event));
            Seen::LeftDown((at.x, at.y))
        }
        CGEventType::LeftMouseUp => Seen::LeftUp,
        CGEventType::KeyDown => {
            let code = CGEvent::integer_value_field(Some(event), CGEventField::KeyboardEventKeycode) as u16;
            let flags = CGEvent::flags(Some(event));
            let held = |mask: CGEventFlags| flags.contains(mask);
            if screen::is_stop_chord(code, held(CGEventFlags::MaskCommand), held(CGEventFlags::MaskControl), held(CGEventFlags::MaskAlternate), period) { Seen::StopChord } else { Seen::Other }
        }
        _ => Seen::Other,
    }
}

/// The running watch: set to stop it.
static WATCH: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);

fn mask(kinds: &[CGEventType]) -> CGEventMask {
    kinds.iter().fold(0, |mask, kind| mask | (1u64 << kind.0))
}

/// Starts watching for the user's Stop and ⌃⌥⌘., replacing any earlier watch. Fails when
/// macOS won't give WackCode an event tap.
pub fn watch(ended: Arc<dyn Fn(Ended) + Send + Sync>, period: u16) -> Result<(), String> {
    unwatch();
    let stop = Arc::new(AtomicBool::new(false));
    let (ready, started) = std::sync::mpsc::channel::<Result<(), String>>();
    let stopping = stop.clone();
    std::thread::Builder::new()
        .name("wackcode-screen-watch".into())
        .spawn(move || {
            let context = Box::new(TapContext { ended, fired: AtomicBool::new(false), period, tap: Mutex::new(None) });
            let interest = mask(&[
                CGEventType::MouseMoved,
                CGEventType::LeftMouseDown,
                CGEventType::LeftMouseUp,
                CGEventType::LeftMouseDragged,
                CGEventType::RightMouseDragged,
                CGEventType::KeyDown,
            ]);
            let user_info = &*context as *const TapContext as *mut c_void;
            // An active tap: it keeps some events back, and needs only Accessibility (a
            // listen-only one would need Input Monitoring too).
            let tap = unsafe { CGEvent::tap_create(CGEventTapLocation::SessionEventTap, CGEventTapPlacement::HeadInsertEventTap, CGEventTapOptions::Default, interest, Some(tap_callback), user_info) };
            let Some(tap) = tap else {
                let _ = ready.send(Err("macOS wouldn't let WackCode watch for you pressing Stop, so it won't take the screen. Check Settings › Computer use › Accessibility.".into()));
                return;
            };
            let Some(source) = CFMachPort::new_run_loop_source(None, Some(&tap), 0) else {
                let _ = ready.send(Err("The input watch couldn't start.".into()));
                return;
            };
            let Some(run_loop) = CFRunLoop::current() else {
                let _ = ready.send(Err("The input watch couldn't start.".into()));
                return;
            };
            run_loop.add_source(Some(&source), unsafe { kCFRunLoopCommonModes });
            CGEvent::tap_enable(&tap, true);
            *context.tap.lock().unwrap_or_else(|e| e.into_inner()) = Some(tap.clone());
            let _ = ready.send(Ok(()));
            while !stopping.load(Ordering::SeqCst) && !context.fired.load(Ordering::SeqCst) {
                CFRunLoop::run_in_mode(unsafe { kCFRunLoopDefaultMode }, 0.2, true);
            }
            CGEvent::tap_enable(&tap, false);
            tap.invalidate();
            *context.tap.lock().unwrap_or_else(|e| e.into_inner()) = None;
            drop(context);
        })
        .map_err(|_| "The input watch couldn't start.".to_string())?;
    started.recv_timeout(Duration::from_secs(3)).map_err(|_| "The input watch didn't start in time.".to_string())??;
    *WATCH.lock().unwrap_or_else(|e| e.into_inner()) = Some(stop);
    Ok(())
}

/// Stops the watch, if one runs. It ends within a fifth of a second.
pub fn unwatch() {
    if let Some(stop) = WATCH.lock().unwrap_or_else(|e| e.into_inner()).take() {
        stop.store(true, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs Accessibility for the process running it, so it is run by hand:
    /// `cargo test -p wack-computer -- --ignored the_input_watch`.
    #[test]
    #[ignore = "needs the Accessibility permission"]
    fn the_input_watch_starts_and_stops() {
        watch(Arc::new(|_| {}), 47).unwrap();
        assert!(WATCH.lock().unwrap().is_some());
        unwatch();
        assert!(WATCH.lock().unwrap().is_none());
    }
}
