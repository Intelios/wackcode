//! The agent's cursor on screen: a borderless panel that draws the marker, a liquid comet. Its
//! point is exactly where the agent acts; the drop behind it stretches with speed, squashes on a
//! click and shows each kind of action, and a label beside it says what the agent is doing.
//!
//! Invariants:
//! - AppKit objects live only in main-thread storage. The panel takes no input, is invisible
//!   to Accessibility, and is never captured (its sharing type is none); its window number is
//!   the one exemption hit tests make ([`window_number`]).
//! - The panel is ordered directly above its target window, on that window's layer, so other
//!   windows cover it exactly where they cover the target. An app coming forward raises its
//!   windows over the panel, so every window-list read checks the stacking and restores it. If
//!   the window server won't take the order after a few tries, the marker falls back to status
//!   level, shown only while nothing else covers its point.
//! - The timer exists only while a marker does; window-list reads are capped at 10 a second.

use std::{
    cell::RefCell,
    f64::consts::{FRAC_PI_2, PI},
    ptr::NonNull,
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
    time::{Duration, Instant},
};

use block2::RcBlock;
use objc2::{
    AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::Retained,
    runtime::{AnyObject, ProtocolObject},
};
use objc2_app_kit::{
    NSBackingStoreType, NSBezierPath, NSColor, NSColorSpace, NSFont, NSFontAttributeName, NSFontWeightRegular, NSFontWeightSemibold,
    NSForegroundColorAttributeName, NSGradient, NSGradientDrawingOptions, NSGraphicsContext, NSLineCapStyle, NSLineJoinStyle, NSPanel, NSScreen, NSShadow, NSStringDrawing, NSView,
    NSWindowCollectionBehavior, NSWindowOrderingMode, NSWindowSharingType, NSWindowStyleMask, NSWindingRule, NSWorkspace,
};
use objc2_foundation::{
    NSArray, NSDictionary, NSNotification, NSNotificationCenter, NSObjectProtocol, NSOperationQueue, NSPoint, NSRect,
    NSRunLoop, NSRunLoopCommonModes, NSSize, NSString, NSTimer,
};

use super::input;
use crate::{
    cursor::{self, Appearance, Cursor, HEIGHT, Kind, Marker, Placement, Rgb, WIDTH},
    geometry::{Rect, WindowEntry},
};

static WINDOW_NUMBER: AtomicU32 = AtomicU32::new(0);

/// The panel's window number while it exists: hit tests look through it.
pub fn window_number() -> Option<u32> {
    match WINDOW_NUMBER.load(Ordering::SeqCst) {
        0 => None,
        number => Some(number),
    }
}

/// A cursor that draws on screen. Its updates come from any thread and are drawn on the main one.
pub fn cursor() -> Cursor {
    Cursor::with_wake(|cursor| {
        let cursor = cursor.clone();
        // The callback reads the current state, not this moment's, so a stop wins even when
        // drawing was already queued.
        super::main_thread::post(move || {
            debug::render_frames_once(&cursor);
            refresh(&cursor);
        });
    })
}

/// NSStatusWindowLevel: above app windows and the menu bar, below system shields.
const STATUS_LEVEL: isize = 25;
/// Failed stacking attempts before a marker falls back to status level.
const STACK_TRIES: u32 = 3;
const APPEAR: f64 = 0.3;
/// Seconds after landing until a click's ripples are gone.
const RIPPLES: f64 = 0.78;
/// The speed, in points a second, at which the drop is stretched all the way.
const FULL_STRETCH: f64 = 1600.0;
/// The name on the label.
const NAME: &str = "WackCode";

#[derive(Clone, PartialEq)]
struct Drawing {
    appearance: Appearance,
    tip: (f64, f64),
    mirror_x: bool,
    mirror_y: bool,
    kind: Kind,
    label: String,
    resting: bool,
    /// The fade-in and grow, 0–1.
    appear: f64,
    /// The tip's speed, in points a second.
    velocity: (f64, f64),
    /// The tail's drops as offsets from the tip, nearest first.
    tail: Vec<(f64, f64)>,
    /// Seconds since the action reached its point, while that shows; `None` before and after.
    acted: Option<f64>,
    /// Seconds into the action, for what moves while it lasts; `None` holds everything still.
    clock: Option<f64>,
    /// Debug frames only: a ground to judge contrast against.
    backdrop: Option<Rgb>,
}

define_class!(
    #[unsafe(super = NSView)]
    #[thread_kind = MainThreadOnly]
    #[name = "WackCodeAgentCursorView"]
    #[ivars = RefCell<Option<Drawing>>]
    struct CursorView;

    impl CursorView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool { true }
        #[unsafe(method(isAccessibilityElement))]
        fn is_accessibility_element(&self) -> bool { false }
        #[unsafe(method(accessibilityHitTest:))]
        fn accessibility_hit_test(&self, _point: NSPoint) -> *mut AnyObject { std::ptr::null_mut() }
        #[unsafe(method_id(accessibilityChildren))]
        fn accessibility_children(&self) -> Retained<NSArray<AnyObject>> { NSArray::new() }
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _rect: NSRect) {
            if let Some(drawing) = self.ivars().borrow().as_ref() { draw(drawing); }
        }
    }
);

define_class!(
    #[unsafe(super = NSPanel)]
    #[thread_kind = MainThreadOnly]
    #[name = "WackCodeAgentCursorPanel"]
    struct CursorPanel;

    impl CursorPanel {
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key(&self) -> bool { false }
        #[unsafe(method(canBecomeMainWindow))]
        fn can_become_main(&self) -> bool { false }
        #[unsafe(method(isAccessibilityElement))]
        fn is_accessibility_element(&self) -> bool { false }
        #[unsafe(method(accessibilityHitTest:))]
        fn accessibility_hit_test(&self, _point: NSPoint) -> *mut AnyObject { std::ptr::null_mut() }
        #[unsafe(method_id(accessibilityChildren))]
        fn accessibility_children(&self) -> Retained<NSArray<AnyObject>> { NSArray::new() }
    }
);

/// How the panel is being stacked for the current anchor window.
#[derive(Default)]
struct Stacking {
    window: Option<u32>,
    failures: u32,
    fallback: bool,
}

struct Native {
    panel: Retained<CursorPanel>,
    view: Retained<CursorView>,
    timer: Option<Retained<NSTimer>>,
    timer_interval: f64,
    // Notification blocks can't hold AppKit objects (they must be Send): they reach back
    // through main-thread storage.
    observers: Vec<Observer>,
    windows: Vec<WindowEntry>,
    last_check: Option<Instant>,
    suspended: bool,
    visibility_changed: bool,
    stacking: Stacking,
    reason: String,
}

type Observer = (Retained<NSNotificationCenter>, Retained<ProtocolObject<dyn NSObjectProtocol>>);

thread_local! { static NATIVE: RefCell<Option<Native>> = const { RefCell::new(None) }; }

fn panel(mtm: MainThreadMarker) -> Option<(Retained<CursorPanel>, Retained<CursorView>)> {
    let size = NSSize::new(WIDTH, HEIGHT);
    // Initializers may return nil. Losing the decoration must never lose an action.
    let panel: Option<Retained<CursorPanel>> = unsafe {
        msg_send![CursorPanel::alloc(mtm), initWithContentRect: NSRect::new(NSPoint::new(0.0, 0.0), size),
            styleMask: NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
            backing: NSBackingStoreType::Buffered, defer: false]
    };
    let panel = panel?;
    unsafe { panel.setReleasedWhenClosed(false) };
    panel.setOpaque(false);
    panel.setBackgroundColor(Some(&NSColor::clearColor()));
    panel.setHasShadow(false);
    panel.setTitle(&NSString::from_str(&format!("{} · cursor", super::input::OVERLAY_TITLE)));
    panel.setExcludedFromWindowsMenu(true);
    panel.setIgnoresMouseEvents(true);
    panel.setHidesOnDeactivate(false);
    panel.setCollectionBehavior(NSWindowCollectionBehavior::CanJoinAllSpaces | NSWindowCollectionBehavior::FullScreenAuxiliary | NSWindowCollectionBehavior::IgnoresCycle);
    panel.setSharingType(if debug::capturable() { NSWindowSharingType::ReadOnly } else { NSWindowSharingType::None });
    let view = CursorView::alloc(mtm).set_ivars(RefCell::new(None));
    let view: Option<Retained<CursorView>> = unsafe { msg_send![super(view), initWithFrame: NSRect::new(NSPoint::new(0.0, 0.0), size)] };
    let view = view?;
    panel.setContentView(Some(&view));
    Some((panel, view))
}

impl Native {
    fn new(mtm: MainThreadMarker, cursor: &Cursor) -> Option<Self> {
        let (panel, view) = panel(mtm)?;
        WINDOW_NUMBER.store(u32::try_from(panel.windowNumber()).unwrap_or(0), Ordering::SeqCst);
        let mut native = Self {
            panel,
            view,
            timer: None,
            timer_interval: 0.0,
            observers: Vec::new(),
            windows: Vec::new(),
            last_check: None,
            suspended: false,
            visibility_changed: false,
            stacking: Stacking::default(),
            reason: String::new(),
        };
        let workspace = NSWorkspace::sharedWorkspace().notificationCenter();
        let default = NSNotificationCenter::defaultCenter();
        for (center, name, suspend) in [
            (&workspace, "NSWorkspaceActiveSpaceDidChangeNotification", None),
            (&workspace, "NSWorkspaceSessionDidResignActiveNotification", Some(true)),
            (&workspace, "NSWorkspaceSessionDidBecomeActiveNotification", Some(false)),
            (&default, "NSApplicationDidChangeScreenParametersNotification", None),
            (&workspace, "NSWorkspaceAccessibilityDisplayOptionsDidChangeNotification", None),
        ] {
            let cursor = cursor.clone();
            let block = RcBlock::new(move |_notification: NonNull<NSNotification>| {
                NATIVE.with(|slot| {
                    if let Some(native) = slot.borrow_mut().as_mut() {
                        native.panel.orderOut(None);
                        native.visibility_changed = true;
                        if let Some(suspended) = suspend {
                            native.suspended = suspended;
                        }
                    }
                });
                refresh(&cursor);
            });
            let observer = unsafe { center.addObserverForName_object_queue_usingBlock(Some(&NSString::from_str(name)), None, Some(&NSOperationQueue::mainQueue()), &block) };
            native.observers.push((center.clone(), observer));
        }
        Some(native)
    }

    fn hide(&mut self) {
        self.panel.orderOut(None);
        if let Some(timer) = self.timer.take() {
            timer.invalidate();
        }
        *self.view.ivars().borrow_mut() = None;
        self.stacking = Stacking::default();
        self.log("hidden: no marker");
    }

    /// Hides the panel for now, keeping the marker and its timer.
    fn conceal(&mut self, cursor: &Cursor, reason: &str) {
        self.ensure_timer(cursor, 0.1);
        self.panel.orderOut(None);
        self.log(reason);
    }

    fn log(&mut self, reason: &str) {
        if self.reason != reason {
            self.reason = reason.to_string();
            debug::log(reason);
        }
    }

    fn ensure_timer(&mut self, cursor: &Cursor, interval: f64) {
        if self.timer.is_some() && self.timer_interval == interval {
            return;
        }
        if let Some(timer) = self.timer.take() {
            timer.invalidate();
        }
        self.timer_interval = interval;
        let cursor = cursor.clone();
        let block = RcBlock::new(move |_timer: NonNull<NSTimer>| refresh(&cursor));
        let timer = unsafe { NSTimer::timerWithTimeInterval_repeats_block(interval, true, &block) };
        unsafe { NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes) };
        self.timer = Some(timer);
    }

    /// Puts the panel directly above `window`. `fresh` means `self.windows` was just read, so
    /// the stacking it shows is current. False once the marker should fall back.
    fn stack(&mut self, window: u32, layer: i32, pid: i32, fresh: bool) -> bool {
        if self.stacking.window != Some(window) {
            self.stacking = Stacking { window: Some(window), ..Stacking::default() };
        }
        if self.stacking.fallback {
            return false;
        }
        let visible = self.panel.isVisible();
        let stacked = window_number().is_some_and(|panel| cursor::stacked_above(&self.windows, panel, window, pid));
        if visible && (!fresh || stacked) {
            if fresh {
                self.stacking.failures = 0;
            }
            return true;
        }
        if visible {
            self.stacking.failures += 1;
            if self.stacking.failures >= STACK_TRIES {
                self.stacking.fallback = true;
                self.log(&format!("fallback: couldn't stay above window {window}"));
                return false;
            }
        }
        self.panel.setLevel(layer as isize);
        self.panel.orderWindow_relativeTo(NSWindowOrderingMode::Above, window as isize);
        self.store_number();
        self.log(&format!("shown: above window {window} on layer {layer}"));
        true
    }

    /// Status level, for markers whose stacking failed.
    fn float(&mut self, reason: &str) {
        if self.panel.level() != STATUS_LEVEL {
            self.panel.setLevel(STATUS_LEVEL);
        }
        if !self.panel.isVisible() {
            self.panel.orderFrontRegardless();
            self.store_number();
        }
        self.log(reason);
    }

    fn store_number(&self) {
        WINDOW_NUMBER.store(u32::try_from(self.panel.windowNumber()).unwrap_or(0), Ordering::SeqCst);
    }
}

impl Drop for Native {
    fn drop(&mut self) {
        self.hide();
        for (center, observer) in &self.observers {
            unsafe { center.removeObserver((**observer).as_ref()) };
        }
        self.panel.close();
        WINDOW_NUMBER.store(0, Ordering::SeqCst);
    }
}

/// Retires the marker if it is still the one this tick read.
fn retire(cursor: &Cursor, marker: &Marker) {
    let mut state = cursor.state();
    if state.marker.as_ref().is_some_and(|current| current.sequence == marker.sequence) {
        state.marker = None;
        state.sequence += 1;
    }
}

/// Draws the cursor's current state. Main thread only; a no-op elsewhere.
pub fn refresh(cursor: &Cursor) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let snapshot = {
        let mut state = cursor.state();
        if state.marker.as_ref().is_some_and(|marker| !state.live(marker)) {
            state.marker = None;
        }
        state.marker.clone().map(|marker| (marker, state.appearance.clone()))
    };
    NATIVE.with(|slot| {
        let mut slot = slot.borrow_mut();
        let Some((mut marker, appearance)) = snapshot else {
            if let Some(native) = slot.as_mut() {
                native.hide();
            }
            return;
        };
        if slot.is_none() {
            *slot = Native::new(mtm, cursor);
        }
        let Some(native) = slot.as_mut() else { return };
        if native.timer.is_none() {
            native.ensure_timer(cursor, 0.1);
        }
        let now = Instant::now();
        let fresh = native.last_check.is_none_or(|last| now.duration_since(last) >= Duration::from_millis(100));
        if fresh {
            native.windows = input::window_list();
            native.last_check = Some(now);
            native.visibility_changed = false;
        }
        let mut place = cursor::placement(&marker.target, &native.windows);
        if let Placement::Moved { offset, frame } = place {
            if let Some(current) = cursor.state().marker.as_mut().filter(|current| current.sequence == marker.sequence) {
                current.shift(offset, frame);
            }
            marker.shift(offset, frame);
            place = cursor::placement(&marker.target, &native.windows);
        }
        let (number, layer) = match place {
            Placement::Gone | Placement::Moved { .. } => {
                retire(cursor, &marker);
                native.hide();
                return;
            }
            Placement::Hidden => return native.conceal(cursor, &format!("hidden: window {} isn't on screen", marker.target.anchor.window)),
            Placement::Window { number, layer } => (number, layer),
        };
        if native.visibility_changed {
            return native.conceal(cursor, "hidden: a Space or display is changing");
        }
        if native.suspended || input::screen_locked() {
            return native.conceal(cursor, "hidden: the session is inactive or the screen locked");
        }

        let screens = NSScreen::screens(mtm);
        let Some(primary) = screens.firstObject() else {
            return native.conceal(cursor, "hidden: no screens");
        };
        let primary = primary.frame();
        let reduced = NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion();
        let point = cursor::appkit_point(marker.tip(now, reduced), primary.origin.y + primary.size.height);
        let Some(screen) = screens.iter().map(|screen| screen.frame()).find(|frame| {
            point.0 >= frame.origin.x && point.0 < frame.origin.x + frame.size.width && point.1 >= frame.origin.y && point.1 < frame.origin.y + frame.size.height
        }) else {
            return native.conceal(cursor, "hidden: the point is off every display");
        };
        let (frame, tip, mirror_x, mirror_y) = cursor::layout(point, Rect { x: screen.origin.x, y: screen.origin.y, width: screen.size.width, height: screen.size.height });
        let (drawing, interval) = animate(&marker, appearance, now, reduced, tip, mirror_x, mirror_y);
        native.ensure_timer(cursor, interval);

        let frame = NSRect::new(NSPoint::new(frame.x, frame.y), NSSize::new(WIDTH, HEIGHT));
        if native.panel.frame() != frame {
            native.panel.setFrame_display(frame, false);
        }
        if native.view.ivars().borrow().as_ref() != Some(&drawing) {
            *native.view.ivars().borrow_mut() = Some(drawing);
            native.view.setNeedsDisplay(true);
        }
        if !native.stack(number, layer, marker.target.pid, fresh) {
            let skip: Vec<u32> = window_number().into_iter().collect();
            if cursor::uncovered(&marker.target, &native.windows, &skip) {
                native.float("fallback: shown at status level, the point uncovered");
            } else {
                native.conceal(cursor, "fallback: hidden, the point covered");
            }
        }
    });
}

/// The drawing for this tick, and the timer interval its motion needs.
fn animate(marker: &Marker, appearance: Appearance, now: Instant, reduced: bool, tip: (f64, f64), mirror_x: bool, mirror_y: bool) -> (Drawing, f64) {
    let secs = |from: Instant| now.duration_since(from).as_secs_f64();
    let resting = marker.completed.is_some_and(|end| now.duration_since(end) >= Duration::from_millis(600));
    // Time since this action reached its point: the later of the landing and its start.
    let since = marker.since_landing(now, reduced).min(secs(marker.started));
    let shows = if reduced { 0.3 } else { RIPPLES };
    let acted = (0.0..shows).contains(&since).then_some(if reduced { 0.0 } else { since });
    let appear = if reduced { 1.0 } else { cursor::ease_out(secs(marker.shown) / APPEAR) };
    let tail = marker.tail(now, reduced);
    let velocity = marker.velocity(now, reduced);
    let clock = (!resting && !reduced).then(|| secs(marker.started));
    let busy = !reduced && (appear < 1.0 || acted.is_some() || !tail.is_empty() || since < 0.0);
    let interval = if busy {
        1.0 / 60.0
    } else if clock.is_some() {
        1.0 / 30.0
    } else {
        0.1
    };
    let drawing = Drawing { appearance, tip, mirror_x, mirror_y, kind: marker.kind, label: marker.label(resting), resting, appear, velocity, tail, acted, clock, backdrop: None };
    (drawing, interval)
}

fn colour(rgb: Rgb, alpha: f64) -> Retained<NSColor> {
    NSColor::colorWithSRGBRed_green_blue_alpha(rgb[0], rgb[1], rgb[2], alpha)
}

fn text_attributes(rgb: Rgb, alpha: f64, size: f64, semibold: bool) -> Retained<NSDictionary<NSString, AnyObject>> {
    let weight = unsafe { if semibold { NSFontWeightSemibold } else { NSFontWeightRegular } };
    let font: Retained<AnyObject> = NSFont::systemFontOfSize_weight(size, weight).into();
    let colour: Retained<AnyObject> = colour(rgb, alpha).into();
    unsafe { NSDictionary::from_slices(&[NSFontAttributeName, NSForegroundColorAttributeName], &[&*font, &*colour]) }
}

fn circle(centre: (f64, f64), radius: f64) -> Retained<NSBezierPath> {
    NSBezierPath::bezierPathWithOvalInRect(NSRect::new(NSPoint::new(centre.0 - radius, centre.1 - radius), NSSize::new(radius * 2.0, radius * 2.0)))
}

/// Draws `body` with a soft drop shadow, restoring the graphics state afterwards.
fn shadowed(blur: f64, alpha: f64, body: impl FnOnce()) {
    NSGraphicsContext::saveGraphicsState_class();
    let shadow = NSShadow::new();
    shadow.setShadowBlurRadius(blur);
    // Shadow offsets ignore the view's flip: negative y falls downward on screen.
    shadow.setShadowOffset(NSSize::new(0.0, -1.5));
    shadow.setShadowColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(0.0, 0.0, 0.0, alpha)));
    shadow.set();
    body();
    NSGraphicsContext::restoreGraphicsState_class();
}

const WHITE: Rgb = [1.0; 3];

/// A gradient through `stops` (colour, alpha, place 0–1).
fn gradient(stops: &[(Rgb, f64, f64)]) -> Option<Retained<NSGradient>> {
    let colours: Vec<Retained<NSColor>> = stops.iter().map(|(rgb, alpha, _)| colour(*rgb, *alpha)).collect();
    let places: Vec<f64> = stops.iter().map(|(_, _, place)| *place).collect();
    // SAFETY: `places` holds one location per colour and outlives the call.
    unsafe { NSGradient::initWithColors_atLocations_colorSpace(NSGradient::alloc(), &NSArray::from_retained_slice(&colours), places.as_ptr(), &NSColorSpace::sRGBColorSpace()) }
}

/// Fills `path` with `stops` running from one point to another, carried on past both ends.
fn fill_along(path: &NSBezierPath, from: (f64, f64), to: (f64, f64), stops: &[(Rgb, f64, f64)]) {
    let Some(gradient) = gradient(stops) else { return };
    NSGraphicsContext::saveGraphicsState_class();
    path.addClip();
    let options = NSGradientDrawingOptions::DrawsBeforeStartingLocation | NSGradientDrawingOptions::DrawsAfterEndingLocation;
    gradient.drawFromPoint_toPoint_options(NSPoint::new(from.0, from.1), NSPoint::new(to.0, to.1), options);
    NSGraphicsContext::restoreGraphicsState_class();
}

/// A soft round light, strongest in the middle.
fn light(centre: (f64, f64), radius: f64, rgb: Rgb, alpha: f64) {
    if let Some(gradient) = gradient(&[(rgb, alpha, 0.0), (rgb, alpha * 0.38, 0.45), (rgb, 0.0, 1.0)]) {
        let centre = NSPoint::new(centre.0, centre.1);
        gradient.drawFromCenter_radius_toCenter_radius_options(centre, 0.0, centre, radius, NSGradientDrawingOptions::empty());
    }
}

fn ring(centre: (f64, f64), radius: f64, width: f64, rgb: Rgb, alpha: f64) {
    let ring = circle(centre, radius);
    colour(rgb, alpha).setStroke();
    ring.setLineWidth(width);
    ring.stroke();
}

/// The drop: a point at the tip, a round body behind it.
struct Droplet {
    tip: (f64, f64),
    /// The way the body lies from the tip, in radians.
    angle: f64,
    length: f64,
    radius: f64,
}

impl Droplet {
    fn new(d: &Drawing) -> Self {
        // At rest the body lies down and to the right, as the system's pointer does; at speed it
        // trails behind the way it is going.
        let rest = (if d.mirror_y { -1.0f64 } else { 1.0 }).atan2(if d.mirror_x { -1.0 } else { 1.0 });
        let speed = d.velocity.0.hypot(d.velocity.1);
        let stretch = (speed / FULL_STRETCH).min(1.0);
        let behind = (-d.velocity.1).atan2(-d.velocity.0) - rest;
        let turn = if speed > 0.0 { behind.sin().atan2(behind.cos()) } else { 0.0 };
        let mut drop = Self { tip: d.tip, angle: rest + turn * stretch * 0.9, length: 13.5 + 13.0 * stretch, radius: 7.4 - 2.0 * stretch };
        // Squash and spring back: a click by a third, a key press by less.
        let squash = match (d.kind, d.acted, d.clock) {
            (Kind::Clicking, Some(at), Some(_)) => (PI * (at / 0.3).min(1.0)).sin(),
            (Kind::Pressing | Kind::Menu, Some(at), Some(_)) => 0.5 * (PI * (at / 0.24).min(1.0)).sin(),
            _ => 0.0,
        };
        drop.length *= 1.0 - 0.34 * squash;
        drop.radius *= 1.0 + 0.2 * squash;
        if let Some(clock) = d.clock {
            if d.kind == Kind::Typing {
                let beat = (clock * 9.0).sin().abs();
                drop.length *= 1.0 - 0.1 * beat;
                drop.radius *= 1.0 + 0.1 * beat;
            } else if speed == 0.0 {
                drop.radius *= 1.0 + 0.035 * (clock * 3.0).sin();
            }
        }
        if d.kind == Kind::Dragging && !d.resting {
            drop.radius *= 0.9;
        }
        let grown = 0.5 + 0.5 * d.appear;
        drop.length *= grown;
        drop.radius *= grown;
        drop
    }

    fn centre(&self) -> (f64, f64) {
        (self.tip.0 + self.angle.cos() * self.length, self.tip.1 + self.angle.sin() * self.length)
    }

    fn path(&self) -> Retained<NSBezierPath> {
        let (centre, side) = (self.centre(), self.angle + FRAC_PI_2);
        let (across, down) = (side.cos() * self.radius, side.sin() * self.radius);
        let middle = ((self.tip.0 + centre.0) / 2.0, (self.tip.1 + centre.1) / 2.0);
        let tip = NSPoint::new(self.tip.0, self.tip.1);
        let path = NSBezierPath::bezierPath();
        path.moveToPoint(tip);
        path.curveToPoint_controlPoint(NSPoint::new(centre.0 + across, centre.1 + down), NSPoint::new(middle.0 + across * 0.72, middle.1 + down * 0.72));
        // Round the far side: the angle falls, which AppKit calls clockwise.
        path.appendBezierPathWithArcWithCenter_radius_startAngle_endAngle_clockwise(NSPoint::new(centre.0, centre.1), self.radius, side.to_degrees(), side.to_degrees() - 180.0, true);
        path.curveToPoint_controlPoint(tip, NSPoint::new(middle.0 - across * 0.72, middle.1 - down * 0.72));
        path.closePath();
        path.setLineJoinStyle(NSLineJoinStyle::Round);
        path
    }
}

fn draw(d: &Drawing) {
    if let Some(backdrop) = d.backdrop {
        colour(backdrop, 1.0).setFill();
        NSBezierPath::fillRect(NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(WIDTH, HEIGHT)));
    }
    let fade = d.appear * if d.resting { 0.86 } else { 1.0 };
    let shimmer = d.appearance.shimmer;
    let drop = Droplet::new(d);
    let (tip, centre) = (d.tip, drop.centre());

    light(centre, 25.0, d.appearance.accent, fade * if d.resting { 0.16 } else { 0.36 });
    // The tail, farthest first, so nearer drops lie over it.
    for (index, (dx, dy)) in d.tail.iter().enumerate().rev() {
        let along = index as f64 / cursor::TAIL as f64;
        colour(shimmer[index % 3], fade * 0.75 * (1.0 - along)).setFill();
        circle((tip.0 + dx, tip.1 + dy), 5.0 - 3.6 * along).fill();
    }
    if let (Kind::Clicking, Some(at)) = (d.kind, d.acted) {
        if d.clock.is_none() {
            ring(tip, 12.0, 1.6, d.appearance.accent, fade * 0.8);
        } else {
            // Two ripples, one after the other.
            for (late, rgb) in [(0.04, shimmer[0]), (0.19, shimmer[2])] {
                let t = (at - late) / 0.56;
                if (0.0..1.0).contains(&t) {
                    ring(tip, 3.0 + 21.0 * cursor::ease_out(t), 2.6 * (1.0 - t) + 0.3, rgb, fade * 0.9 * (1.0 - t));
                }
            }
        }
    }
    if d.kind == Kind::Dragging && !d.resting {
        ring(tip, 5.0, 2.0, shimmer[2], fade * 0.8);
    }
    if d.kind == Kind::Scrolling && !d.resting {
        // Drops running down from the body.
        for (index, rgb) in shimmer.into_iter().enumerate() {
            let third = index as f64 / 3.0;
            let t = d.clock.map_or(0.25 + third * 0.75, |clock| (clock * 1.3 + third).fract());
            colour(rgb, fade * (t * PI).sin()).setFill();
            circle((centre.0, centre.1 + drop.radius + t * 20.0), 2.6 * (1.0 - t * 0.6)).fill();
        }
    }

    let path = drop.path();
    // A contrasting edge and a soft shadow keep it readable on whatever the app paints.
    shadowed(6.0, 0.4 * fade, || {
        colour(d.appearance.outline, fade * 0.95).setStroke();
        path.setLineWidth(2.6);
        path.stroke();
    });
    let far = (tip.0 + drop.angle.cos() * (drop.length + drop.radius), tip.1 + drop.angle.sin() * (drop.length + drop.radius));
    fill_along(&path, tip, far, &[(shimmer[0], fade, 0.0), (shimmer[1], fade, 0.5), (shimmer[2], fade, 1.0)]);
    // A highlight on the upper left of the body.
    NSGraphicsContext::saveGraphicsState_class();
    path.addClip();
    light((centre.0 - drop.radius * 0.35, centre.1 - drop.radius * 0.45), drop.radius * 0.95, WHITE, fade * 0.85);
    NSGraphicsContext::restoreGraphicsState_class();

    draw_label(d, fade);
}

/// A tiny sign for the kind of action, or a tick once it is done.
fn draw_sign(d: &Drawing, centre: (f64, f64), fade: f64) {
    let ink = colour(d.appearance.mark, fade);
    ink.setStroke();
    ink.setFill();
    let line = |points: &[(f64, f64)]| {
        let path = NSBezierPath::bezierPath();
        for (index, (x, y)) in points.iter().enumerate() {
            let point = NSPoint::new(centre.0 + x, centre.1 + y);
            if index == 0 { path.moveToPoint(point) } else { path.lineToPoint(point) }
        }
        path.setLineWidth(1.5);
        path.setLineCapStyle(NSLineCapStyle::Round);
        path.setLineJoinStyle(NSLineJoinStyle::Round);
        path.stroke();
    };
    if d.resting {
        return line(&[(-3.4, 0.2), (-1.0, 2.8), (3.6, -2.6)]);
    }
    match d.kind {
        Kind::Clicking => {
            circle(centre, 1.7).fill();
            let ring = circle(centre, 4.2);
            ring.setLineWidth(1.3);
            ring.stroke();
        }
        Kind::Typing => {
            line(&[(-2.0, -4.0), (2.0, -4.0)]);
            line(&[(0.0, -4.0), (0.0, 4.0)]);
            line(&[(-2.0, 4.0), (2.0, 4.0)]);
        }
        Kind::Scrolling => {
            line(&[(-2.6, -1.8), (0.0, -4.4), (2.6, -1.8)]);
            line(&[(-2.6, 1.8), (0.0, 4.4), (2.6, 1.8)]);
        }
        Kind::Dragging => {
            line(&[(-4.0, 0.0), (4.0, 0.0)]);
            line(&[(1.6, -2.4), (4.0, 0.0), (1.6, 2.4)]);
        }
        // A key cap.
        Kind::Pressing => {
            let cap = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(NSRect::new(NSPoint::new(centre.0 - 4.2, centre.1 - 4.2), NSSize::new(8.4, 8.4)), 2.2, 2.2);
            cap.setLineWidth(1.4);
            cap.stroke();
            line(&[(-1.4, 1.6), (1.4, 1.6)]);
        }
        // The rows of a menu.
        Kind::Menu => {
            for y in [-3.2, 0.0, 3.2] {
                line(&[(-3.6, y), (3.6, y)]);
            }
        }
    }
}

/// The ground both labels share (this one and the screen glow's): solid, so it reads over any
/// app, with the accent washing in from the left and a rim in the shimmer, brightest `bright` of
/// the way along (0–1) and `lit` strong there.
pub(super) fn draw_pill(appearance: &Appearance, rect: NSRect, corner: f64, fade: f64, bright: f64, lit: f64) {
    let shimmer = appearance.shimmer;
    let (x, y, width, height) = (rect.origin.x, rect.origin.y, rect.size.width, rect.size.height);
    let shape = |inset: f64| {
        let rect = NSRect::new(NSPoint::new(x + inset, y + inset), NSSize::new(width - inset * 2.0, height - inset * 2.0));
        NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(rect, corner - inset, corner - inset)
    };
    let pill = shape(0.0);
    shadowed(10.0, 0.34 * fade, || {
        colour(appearance.surface, fade).setFill();
        pill.fill();
    });
    fill_along(&pill, (x, y), (x + width * 0.6, y), &[(appearance.accent, fade * 0.2, 0.0), (appearance.accent, 0.0, 1.0)]);
    let rim = shape(0.0);
    rim.appendBezierPath(&shape(1.2));
    rim.setWindingRule(NSWindingRule::EvenOdd);
    fill_along(&rim, (x, y), (x + width, y + height), &[(shimmer[0], fade * 0.95, 0.0), (shimmer[1], fade * lit, bright), (shimmer[2], fade * 0.55, 1.0)]);
}

/// The label beside the drop: a sign for the action, the name, and what the agent is doing.
fn draw_label(d: &Drawing, fade: f64) {
    const SIZE: f64 = 11.0;
    const TALL: f64 = 25.0;
    const CORNER: f64 = 8.0;
    /// The text's inset, past the sign, and the room after it.
    const LEAD: f64 = 27.0;
    const GAP: f64 = 8.0;
    const TRAIL: f64 = 13.0;
    const ASIDE: f64 = 23.0;
    const BELOW: f64 = 20.0;
    let (x, y) = d.tip;
    let name_attrs = text_attributes(d.appearance.text, fade, SIZE, true);
    let action_attrs = text_attributes(d.appearance.muted, fade, SIZE, false);
    let name = NSString::from_str(NAME);
    let name_size = unsafe { name.sizeWithAttributes(Some(&name_attrs)) };
    // The label fits the panel beside the drop: trim the summary until it does.
    let room = WIDTH - cursor::MARGIN - ASIDE - 6.0 - (LEAD + name_size.width + GAP + TRAIL);
    let mut words = d.label.clone();
    let measure = |text: &str| unsafe { NSString::from_str(text).sizeWithAttributes(Some(&action_attrs)) }.width;
    while measure(&words) > room {
        let mut chars: Vec<char> = words.trim_end_matches('…').chars().collect();
        if chars.pop().is_none() {
            break;
        }
        words = chars.into_iter().collect::<String>().trim_end().to_string() + "…";
    }
    let label = NSString::from_str(&words);
    let action_size = unsafe { label.sizeWithAttributes(Some(&action_attrs)) };
    let width = LEAD + name_size.width + GAP + action_size.width + TRAIL;
    let px = (if d.mirror_x { x - width - ASIDE } else { x + ASIDE }).clamp(6.0, (WIDTH - width - 6.0).max(6.0));
    let py = (if d.mirror_y { y - TALL - BELOW } else { y + BELOW }).clamp(6.0, HEIGHT - TALL - 10.0);
    let bright = d.clock.map_or(0.4, |clock| 0.5 - 0.46 * (clock * 1.1).cos());
    draw_pill(&d.appearance, NSRect::new(NSPoint::new(px, py), NSSize::new(width, TALL)), CORNER, fade, bright, if d.resting { 0.5 } else { 1.0 });

    draw_sign(d, (px + 15.0, py + TALL / 2.0), fade);
    unsafe {
        let text_y = py + (TALL - name_size.height.max(action_size.height)) / 2.0;
        name.drawAtPoint_withAttributes(NSPoint::new(px + LEAD, text_y), Some(&name_attrs));
        label.drawAtPoint_withAttributes(NSPoint::new(px + LEAD + name_size.width + GAP, text_y), Some(&action_attrs));
    }
}

/// Development aids for a window screenshots can't see. All of it compiles to nothing in
/// release builds.
mod debug {
    use super::*;

    #[cfg(debug_assertions)]
    fn flag(name: &str) -> Option<String> {
        std::env::var(name).ok().filter(|value| !value.is_empty())
    }

    /// `WACKCODE_CURSOR_CAPTURABLE=1`: let screenshots include the panel.
    pub fn capturable() -> bool {
        #[cfg(debug_assertions)]
        return flag("WACKCODE_CURSOR_CAPTURABLE").is_some();
        #[cfg(not(debug_assertions))]
        false
    }

    /// `WACKCODE_CURSOR_DEBUG=1`: log each show and hide with its reason.
    pub fn log(_reason: &str) {
        #[cfg(debug_assertions)]
        if flag("WACKCODE_CURSOR_DEBUG").is_some() {
            eprintln!("[agent-cursor] {_reason}");
        }
    }

    static RENDERED: AtomicBool = AtomicBool::new(false);

    /// `WACKCODE_CURSOR_FRAMES=<dir>` (debug builds): the first time the app's theme arrives,
    /// draws every cursor state to PNGs over light and dark grounds, in that theme.
    pub fn render_frames_once(cursor: &Cursor) {
        #[cfg(debug_assertions)]
        {
            use objc2_app_kit::NSBitmapImageFileType;
            let Some(dir) = flag("WACKCODE_CURSOR_FRAMES").map(std::path::PathBuf::from) else { return };
            let appearance = cursor.appearance();
            if appearance == Appearance::default() || RENDERED.swap(true, Ordering::SeqCst) {
                return;
            }
            let Some(mtm) = MainThreadMarker::new() else { return };
            let Some((_panel, view)) = panel(mtm) else { return };
            let _ = std::fs::create_dir_all(&dir);
            let tip = (cursor::MARGIN, cursor::MARGIN);
            let base = Drawing {
                appearance,
                tip,
                mirror_x: false,
                mirror_y: false,
                kind: Kind::Clicking,
                label: "Press 7".into(),
                resting: false,
                appear: 1.0,
                velocity: (0.0, 0.0),
                tail: Vec::new(),
                acted: None,
                clock: Some(0.6),
                backdrop: None,
            };
            let tail = (1..=cursor::TAIL).map(|step| (-9.0 * step as f64, -4.0 * step as f64)).collect::<Vec<_>>();
            let states: Vec<(&str, Drawing)> = vec![
                ("active", base.clone()),
                ("appear", Drawing { appear: 0.5, ..base.clone() }),
                ("glide", Drawing { tail, velocity: (1400.0, 620.0), ..base.clone() }),
                ("click", Drawing { acted: Some(0.3), ..base.clone() }),
                ("type", Drawing { kind: Kind::Typing, label: "Name the file".into(), ..base.clone() }),
                ("scroll", Drawing { kind: Kind::Scrolling, label: "Find the total".into(), ..base.clone() }),
                ("drag", Drawing { kind: Kind::Dragging, label: "Set the budget".into(), ..base.clone() }),
                ("press", Drawing { kind: Kind::Pressing, label: "Save it".into(), acted: Some(0.12), ..base.clone() }),
                ("menu", Drawing { kind: Kind::Menu, label: "Make it bold".into(), ..base.clone() }),
                ("long", Drawing { label: "Name the new document after the quarterly report".into(), ..base.clone() }),
                ("settled", Drawing { resting: true, clock: None, ..base.clone() }),
                ("reduced-click", Drawing { acted: Some(0.0), clock: None, ..base.clone() }),
                ("mirrored", Drawing { tip: (WIDTH - cursor::MARGIN, HEIGHT - 20.0), mirror_x: true, mirror_y: true, kind: Kind::Menu, label: Kind::Menu.label(false).into(), ..base.clone() }),
            ];
            for (ground, rgb) in [("on-dark", [0.125, 0.129, 0.141]), ("on-light", [0.95, 0.95, 0.95])] {
                for (state, drawing) in &states {
                    *view.ivars().borrow_mut() = Some(Drawing { backdrop: Some(rgb), ..drawing.clone() });
                    let bounds = view.bounds();
                    let Some(bitmap) = view.bitmapImageRepForCachingDisplayInRect(bounds) else { continue };
                    view.cacheDisplayInRect_toBitmapImageRep(bounds, &bitmap);
                    if let Some(png) = unsafe { bitmap.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new()) } {
                        let _ = std::fs::write(dir.join(format!("{ground}-{state}.png")), png.to_vec());
                    }
                }
            }
            super::super::glow::render_frames(&dir, &cursor.appearance());
            log(&format!("rendered frames to {}", dir.display()));
        }
        #[cfg(not(debug_assertions))]
        let _ = (cursor, &RENDERED);
    }
}
