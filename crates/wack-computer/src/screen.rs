//! Full-screen control: what the agent does with the user's real pointer and keyboard, once the
//! user lets it take the screen (`ChatComputer::screen_access`).
//!
//! Invariants:
//! - One chat at a time holds the screen, for one run; the user gets it back when the run ends,
//!   or by stopping it: the Stop button on the label at the top of the screen, or ⌃⌥⌘.
//!   Taken back, it isn't asked for again before the user's next message.
//! - Nothing else the user does ends control: moving, scrolling, clicking and typing are theirs
//!   to do ([`judge`]). So the pointer may not be where the agent left it: a scroll, which lands
//!   wherever the pointer is, checks first ([`steady`]), and the user's own mouse is kept out
//!   of a click or drag while the agent holds the button.
//! - Only the user can press Stop: the agent's events carry a marker and never count.
//! - Every event is gated just before it is posted ([`Go`]): the screen is still held, no
//!   password field has the keyboard, and the point is on an allowed app's window, or the app
//!   is in front for keys. A failed gate stops the input and lets go of anything held down.
//! - Typing checks before every character, so text never lands in an app the user switched to.

use std::{collections::HashMap, sync::Arc};

use crate::{
    backend::Button,
    geometry::{self, HitOwner, Rect, WindowEntry},
    keys::{Chord, Modifiers},
};

/// Why the agent let go of the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    /// The user pressed Stop or ⌃⌥⌘.: the run stops too.
    Stopped,
    /// The run ended or was stopped.
    RunEnded,
    /// Computer use was turned off, or the app is quitting.
    TurnedOff,
}

impl Ended {
    /// What the model is told when it next reaches for the screen.
    pub fn words(self) -> &'static str {
        match self {
            Ended::Stopped => "The user took the screen back and stopped the run.",
            Ended::RunEnded => "The screen was given back when the last run ended.",
            Ended::TurnedOff => "Computer use was turned off.",
        }
    }
}

/// Asked before every event full-screen control posts: `Err` says why it must stop.
pub type Go = Arc<dyn Fn() -> Result<(), String> + Send + Sync>;

/// Input through the HID tap: the real pointer and keyboard. Points are global, in points.
#[derive(Debug, Clone, PartialEq)]
pub enum ScreenInput {
    Click { point: (f64, f64), button: Button, count: u32, modifiers: Modifiers },
    Type { text: String },
    Key { chord: Chord, times: u32 },
    Scroll { point: (f64, f64), dx: f64, dy: f64 },
    Drag { path: Vec<(f64, f64)> },
}

impl ScreenInput {
    /// Where the pointer must land on the app's window; `None` for keys and typing, which go to
    /// the app in front.
    pub fn point(&self) -> Option<(f64, f64)> {
        match self {
            ScreenInput::Click { point, .. } | ScreenInput::Scroll { point, .. } => Some(*point),
            ScreenInput::Drag { path } => path.first().copied(),
            ScreenInput::Type { .. } | ScreenInput::Key { .. } => None,
        }
    }
}

/// Whether input at `point` would land on `pid`'s own window: anything else on top (another
/// app, WackCode itself, nothing at all) refuses it, saying what is in the way.
pub fn gate_point(windows: &[WindowEntry], point: (f64, f64), pid: i32, own_pid: i32, app: &str, names: &HashMap<i32, String>) -> Result<(), String> {
    let describe = |other: i32| (names.get(&other).cloned().unwrap_or_else(|| "another app".to_string()), false);
    match geometry::topmost_owner(windows, point, pid, own_pid, &[], describe) {
        HitOwner::Target => Ok(()),
        HitOwner::Own => Err(format!("WackCode's own window is over that point, not {app}'s.")),
        HitOwner::Blocked(name) | HitOwner::Other(name) => Err(format!("{name}'s window is over that point, not {app}'s.")),
        HitOwner::Nothing => Err(format!("No window is at that point: it is outside {app}'s windows.")),
    }
}

/// Whether a key event is the user's stop chord, ⌃⌥⌘ and the key that types `.`.
pub fn is_stop_chord(key_code: u16, command: bool, control: bool, option: bool, period: u16) -> bool {
    key_code == period && command && control && option
}

/// An input event the watch sees while the agent has the screen.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Seen {
    /// The mouse moved, with or without a button down.
    Moved,
    LeftDown((f64, f64)),
    LeftUp,
    StopChord,
    /// Any other key, button or scroll.
    Other,
}

/// What the watch does with an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Let it through untouched.
    Pass,
    /// Keep it from the apps: it would bend what the agent is doing.
    Drop,
    /// The user wants the screen back. The Stop button's own click is kept from the app under it.
    Stop { swallow: bool },
}

/// What to do with an event: `ours` when the agent posted it, `stop` where the Stop button is,
/// and `holding` while the agent has a mouse button down.
pub fn judge(seen: Seen, ours: bool, stop: Option<Rect>, holding: bool) -> Verdict {
    if ours {
        return Verdict::Pass;
    }
    match seen {
        Seen::StopChord => Verdict::Stop { swallow: false },
        Seen::LeftDown(at) if stop.is_some_and(|stop| stop.contains(at.0, at.1)) => Verdict::Stop { swallow: true },
        Seen::Moved | Seen::LeftDown(_) | Seen::LeftUp if holding => Verdict::Drop,
        _ => Verdict::Pass,
    }
}

/// How far, in points, the pointer may sit from where the agent put it.
const DRIFT: f64 = 2.0;
/// How often the pointer is put back before giving up.
const STEADY_TRIES: usize = 3;

/// Makes sure the pointer is at `at`, putting it back if the user moved it, and gives up when
/// they keep moving it.
pub fn steady(at: (f64, f64), mut pointer: impl FnMut() -> (f64, f64), mut put_back: impl FnMut() -> Result<(), String>) -> Result<(), String> {
    let mut there = || {
        let now = pointer();
        (now.0 - at.0).hypot(now.1 - at.1) <= DRIFT
    };
    for _ in 0..STEADY_TRIES {
        if there() {
            return Ok(());
        }
        put_back()?;
    }
    if there() { Ok(()) } else { Err("The user is moving the mouse, so the pointer won't stay where the scroll has to land. Wait a moment and try again.".into()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_lands_only_on_the_apps_own_window() {
        let app = WindowEntry::new(10, 42, Rect::new(0.0, 0.0, 500.0, 500.0));
        let notes = WindowEntry::new(20, 7, Rect::new(300.0, 300.0, 400.0, 400.0));
        let wackcode = WindowEntry::new(30, 1, Rect::new(0.0, 0.0, 100.0, 100.0));
        // WackCode's glow covers every display, and is looked through.
        let glow = WindowEntry { layer: 101, overlay: true, ..WindowEntry::new(40, 1, Rect::new(0.0, 0.0, 2000.0, 2000.0)) };
        let windows = [glow, wackcode, notes, app];
        let names = HashMap::from([(7, "Notes".to_string())]);
        assert!(gate_point(&windows, (200.0, 200.0), 42, 1, "TextEdit", &names).is_ok());
        assert!(gate_point(&windows, (350.0, 350.0), 42, 1, "TextEdit", &names).unwrap_err().starts_with("Notes's window"));
        assert!(gate_point(&windows, (50.0, 50.0), 42, 1, "TextEdit", &names).unwrap_err().starts_with("WackCode's own window"));
        assert!(gate_point(&windows, (900.0, 50.0), 42, 1, "TextEdit", &names).unwrap_err().starts_with("No window"));
    }

    #[test]
    fn only_stop_and_the_chord_end_control() {
        let stop = Some(Rect::new(800.0, 40.0, 60.0, 22.0));
        for seen in [Seen::Moved, Seen::LeftDown((10.0, 10.0)), Seen::LeftUp, Seen::Other] {
            assert_eq!(judge(seen, false, stop, false), Verdict::Pass, "{seen:?} is the user's to do");
        }
        assert_eq!(judge(Seen::StopChord, false, stop, false), Verdict::Stop { swallow: false });
        assert_eq!(judge(Seen::LeftDown((820.0, 50.0)), false, stop, false), Verdict::Stop { swallow: true });
        assert_eq!(judge(Seen::LeftDown((820.0, 50.0)), false, None, false), Verdict::Pass, "no button showing");
    }

    #[test]
    fn the_agent_cannot_press_stop() {
        let stop = Some(Rect::new(800.0, 40.0, 60.0, 22.0));
        assert_eq!(judge(Seen::LeftDown((820.0, 50.0)), true, stop, false), Verdict::Pass);
        assert_eq!(judge(Seen::StopChord, true, stop, false), Verdict::Pass);
    }

    #[test]
    fn a_held_button_keeps_the_users_mouse_out_but_never_blocks_stopping() {
        let stop = Some(Rect::new(800.0, 40.0, 60.0, 22.0));
        for seen in [Seen::Moved, Seen::LeftDown((10.0, 10.0)), Seen::LeftUp] {
            assert_eq!(judge(seen, false, stop, true), Verdict::Drop);
            assert_eq!(judge(seen, true, stop, true), Verdict::Pass, "the agent's own drag goes on");
        }
        assert_eq!(judge(Seen::Other, false, stop, true), Verdict::Pass);
        assert_eq!(judge(Seen::StopChord, false, stop, true), Verdict::Stop { swallow: false });
        assert_eq!(judge(Seen::LeftDown((820.0, 50.0)), false, stop, true), Verdict::Stop { swallow: true });
    }

    #[test]
    fn a_nudged_pointer_is_put_back_and_a_moving_one_gives_up() {
        use std::cell::Cell;
        let at = (100.0, 100.0);
        let moves = Cell::new(0);
        let put_back = || {
            moves.set(moves.get() + 1);
            Ok(())
        };
        steady(at, || (101.0, 100.0), put_back).unwrap();
        assert_eq!(moves.get(), 0, "close enough");
        steady(at, || if moves.get() == 0 { (400.0, 100.0) } else { at }, put_back).unwrap();
        assert_eq!(moves.get(), 1, "put back once");
        moves.set(0);
        assert!(steady(at, || (400.0, 100.0), put_back).unwrap_err().contains("moving the mouse"));
        assert_eq!(moves.get(), STEADY_TRIES);
        assert!(steady(at, || (400.0, 100.0), || Err("refused".into())).is_err());
    }

    #[test]
    fn the_stop_chord_needs_all_three_modifiers() {
        assert!(is_stop_chord(47, true, true, true, 47));
        assert!(!is_stop_chord(47, true, true, false, 47));
        assert!(!is_stop_chord(46, true, true, true, 47));
    }
}
