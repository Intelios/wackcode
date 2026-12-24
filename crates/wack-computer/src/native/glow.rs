//! The glow that shows the screen is taken: an accent edge around every display and, at the
//! top of the main one, a label with the Stop button that gives the screen back.
//!
//! Invariants:
//! - Main thread only; [`show`] and [`hide`] post there from anywhere.
//! - The panels take no input, are invisible to Accessibility, are never captured, and are left
//!   out of hit tests ([`window_numbers`]). The Stop button is only drawn here: the input watch
//!   (`native::screen`) catches the user's click on [`stop_button`], so the agent's own clicks
//!   can't press it and land on what is underneath.
//! - Still: there is nothing to animate, so Reduce Motion has nothing to change.

use std::{
    cell::RefCell,
    sync::{Mutex, atomic::AtomicBool},
};

use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, rc::Retained, runtime::AnyObject};
use objc2_app_kit::{
    NSBackingStoreType, NSBezierPath, NSColor, NSFont, NSFontAttributeName, NSFontWeightMedium, NSForegroundColorAttributeName, NSPanel, NSScreen,
    NSStringDrawing, NSView, NSWindowCollectionBehavior, NSWindowSharingType, NSWindowStyleMask,
};
use objc2_foundation::{NSArray, NSDictionary, NSPoint, NSRect, NSSize, NSString};

use super::main_thread;
use crate::{
    cursor::{Appearance, Rgb},
    geometry::Rect,
};

/// Above menus and the Dock, below the system's shields.
const LEVEL: isize = 101;
const EDGE: f64 = 3.0;
const LABEL: &str = "WackCode is using your Mac";
const STOP: &str = "Stop  ⌃⌥⌘.";

static NUMBERS: Mutex<Vec<u32>> = Mutex::new(Vec::new());
static SHOWN: AtomicBool = AtomicBool::new(false);
static STOP_BUTTON: Mutex<Option<Rect>> = Mutex::new(None);

/// Where the Stop button is while the glow shows, in global points from the main display's top
/// left, as events give theirs.
pub fn stop_button() -> Option<Rect> {
    *STOP_BUTTON.lock().unwrap_or_else(|e| e.into_inner())
}

/// The glow's window numbers while it shows: hit tests look through them.
pub fn window_numbers() -> Vec<u32> {
    NUMBERS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

#[derive(Clone)]
struct Drawing {
    appearance: Appearance,
    label: bool,
    /// Debug frames only: a ground to judge contrast against.
    backdrop: Option<Rgb>,
}

define_class!(
    #[unsafe(super = NSView)]
    #[thread_kind = MainThreadOnly]
    #[name = "WackCodeScreenGlowView"]
    #[ivars = RefCell<Option<Drawing>>]
    struct GlowView;

    impl GlowView {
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
            if let Some(drawing) = self.ivars().borrow().as_ref() { draw(drawing, self.bounds()); }
        }
    }
);

thread_local! { static PANELS: RefCell<Vec<Retained<NSPanel>>> = const { RefCell::new(Vec::new()) }; }

fn colour(rgb: Rgb, alpha: f64) -> Retained<NSColor> {
    NSColor::colorWithSRGBRed_green_blue_alpha(rgb[0], rgb[1], rgb[2], alpha)
}

fn text(words: &str, rgb: Rgb) -> (Retained<NSString>, Retained<NSDictionary<NSString, AnyObject>>, NSSize) {
    let font: Retained<AnyObject> = NSFont::systemFontOfSize_weight(12.0, unsafe { NSFontWeightMedium }).into();
    let ink: Retained<AnyObject> = colour(rgb, 1.0).into();
    let attributes = unsafe { NSDictionary::from_slices(&[NSFontAttributeName, NSForegroundColorAttributeName], &[&*font, &*ink]) };
    let words = NSString::from_str(words);
    let size = unsafe { words.sizeWithAttributes(Some(&attributes)) };
    (words, attributes, size)
}

const PILL_HEIGHT: f64 = 34.0;
/// Room around the Stop button inside the pill.
const STOP_INSET: f64 = 5.0;

/// The label's pill and the Stop button in it, in the main display's flipped view: under the
/// menu bar, centred.
fn label_layout(bounds: NSRect, appearance: &Appearance) -> (NSRect, NSRect) {
    let (label, stop) = (text(LABEL, appearance.text).2, text(STOP, appearance.outline).2);
    let button = NSSize::new(stop.width + 24.0, PILL_HEIGHT - STOP_INSET * 2.0);
    let width = 28.0 + label.width + 14.0 + button.width + STOP_INSET;
    let pill = NSRect::new(NSPoint::new(bounds.origin.x + (bounds.size.width - width) / 2.0, bounds.origin.y + 34.0), NSSize::new(width, PILL_HEIGHT));
    let button = NSRect::new(NSPoint::new(pill.origin.x + width - STOP_INSET - button.width, pill.origin.y + STOP_INSET), button);
    (pill, button)
}

fn draw(drawing: &Drawing, bounds: NSRect) {
    let accent = drawing.appearance.accent;
    if let Some(backdrop) = drawing.backdrop {
        colour(backdrop, 1.0).setFill();
        NSBezierPath::fillRect(bounds);
    }
    // The edge: a crisp line with a soft wash inside it.
    for (inset, width, alpha) in [(EDGE / 2.0, EDGE, 0.95), (EDGE + 3.0, 6.0, 0.22), (EDGE + 8.0, 6.0, 0.1)] {
        let rect = NSRect::new(NSPoint::new(bounds.origin.x + inset, bounds.origin.y + inset), NSSize::new(bounds.size.width - inset * 2.0, bounds.size.height - inset * 2.0));
        let path = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(rect, 10.0, 10.0);
        colour(accent, alpha).setStroke();
        path.setLineWidth(width);
        path.stroke();
    }
    if !drawing.label {
        return;
    }
    let (pill, button) = label_layout(bounds, &drawing.appearance);
    let path = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(pill, PILL_HEIGHT / 2.0, PILL_HEIGHT / 2.0);
    colour(drawing.appearance.surface, 0.97).setFill();
    path.fill();
    colour(accent, 0.9).setStroke();
    path.setLineWidth(1.5);
    path.stroke();
    // The dot: the accent, as on the agent's cursor.
    let middle = pill.origin.y + PILL_HEIGHT / 2.0;
    colour(accent, 1.0).setFill();
    NSBezierPath::bezierPathWithOvalInRect(NSRect::new(NSPoint::new(pill.origin.x + 14.0, middle - 3.5), NSSize::new(7.0, 7.0))).fill();
    NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(button, button.size.height / 2.0, button.size.height / 2.0).fill();
    let (label, label_attributes, label_size) = text(LABEL, drawing.appearance.text);
    let (stop, stop_attributes, stop_size) = text(STOP, drawing.appearance.outline);
    unsafe {
        label.drawAtPoint_withAttributes(NSPoint::new(pill.origin.x + 28.0, middle - label_size.height / 2.0), Some(&label_attributes));
        stop.drawAtPoint_withAttributes(NSPoint::new(button.origin.x + 12.0, middle - stop_size.height / 2.0), Some(&stop_attributes));
    }
}

fn panel(mtm: MainThreadMarker, frame: NSRect, drawing: Drawing) -> Option<Retained<NSPanel>> {
    let panel: Option<Retained<NSPanel>> = unsafe {
        msg_send![NSPanel::alloc(mtm), initWithContentRect: frame,
            styleMask: NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
            backing: NSBackingStoreType::Buffered, defer: false]
    };
    let panel = panel?;
    unsafe { panel.setReleasedWhenClosed(false) };
    panel.setOpaque(false);
    panel.setBackgroundColor(Some(&NSColor::clearColor()));
    panel.setHasShadow(false);
    panel.setTitle(&NSString::from_str(&format!("{} · glow", super::input::OVERLAY_TITLE)));
    panel.setExcludedFromWindowsMenu(true);
    panel.setIgnoresMouseEvents(true);
    panel.setHidesOnDeactivate(false);
    panel.setLevel(LEVEL);
    panel.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces | NSWindowCollectionBehavior::FullScreenAuxiliary | NSWindowCollectionBehavior::Stationary | NSWindowCollectionBehavior::IgnoresCycle,
    );
    // Debug builds can let screenshots include it, as the cursor does.
    let capturable = cfg!(debug_assertions) && std::env::var_os("WACKCODE_CURSOR_CAPTURABLE").is_some_and(|value| !value.is_empty());
    panel.setSharingType(if capturable { NSWindowSharingType::ReadOnly } else { NSWindowSharingType::None });
    let view = GlowView::alloc(mtm).set_ivars(RefCell::new(Some(drawing)));
    let view: Option<Retained<GlowView>> = unsafe { msg_send![super(view), initWithFrame: NSRect::new(NSPoint::new(0.0, 0.0), frame.size)] };
    panel.setContentView(Some(&*view?));
    Some(panel)
}

/// Shows the glow on every display, in the theme's colours.
pub fn show(appearance: Appearance) {
    SHOWN.store(true, std::sync::atomic::Ordering::SeqCst);
    main_thread::post(move || {
        let Some(mtm) = MainThreadMarker::new() else { return };
        // A hide posted after this show wins.
        if !SHOWN.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        close_all();
        let mut numbers = Vec::new();
        PANELS.with(|panels| {
            let mut panels = panels.borrow_mut();
            for (index, screen) in NSScreen::screens(mtm).iter().enumerate() {
                let drawing = Drawing { appearance: appearance.clone(), label: index == 0, backdrop: None };
                if let Some(panel) = panel(mtm, screen.frame(), drawing) {
                    if index == 0 {
                        // The main display's top left is the global origin, so its flipped
                        // view's points are global ones.
                        let button = label_layout(NSRect::new(NSPoint::new(0.0, 0.0), screen.frame().size), &appearance).1;
                        *STOP_BUTTON.lock().unwrap_or_else(|e| e.into_inner()) = Some(Rect::new(button.origin.x, button.origin.y, button.size.width, button.size.height));
                    }
                    panel.orderFrontRegardless();
                    numbers.push(u32::try_from(panel.windowNumber()).unwrap_or(0));
                    panels.push(panel);
                }
            }
        });
        *NUMBERS.lock().unwrap_or_else(|e| e.into_inner()) = numbers;
    });
}

/// Takes the glow down.
pub fn hide() {
    SHOWN.store(false, std::sync::atomic::Ordering::SeqCst);
    main_thread::post(close_all);
}

fn close_all() {
    *STOP_BUTTON.lock().unwrap_or_else(|e| e.into_inner()) = None;
    PANELS.with(|panels| {
        for panel in panels.borrow_mut().drain(..) {
            panel.orderOut(None);
            panel.close();
        }
    });
    NUMBERS.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

/// Debug builds: draws the top of the main display's glow, over a dark and a light ground, to
/// PNGs in `dir` (`WACKCODE_CURSOR_FRAMES`, with the cursor's frames).
#[cfg(debug_assertions)]
pub(super) fn render_frames(dir: &std::path::Path, appearance: &Appearance) {
    use objc2_app_kit::NSBitmapImageFileType;
    let Some(mtm) = MainThreadMarker::new() else { return };
    let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(900.0, 120.0));
    for (ground, rgb) in [("on-dark", [0.125, 0.129, 0.141]), ("on-light", [0.95, 0.95, 0.95])] {
        let drawing = Drawing { appearance: appearance.clone(), label: true, backdrop: Some(rgb) };
        let view = GlowView::alloc(mtm).set_ivars(RefCell::new(Some(drawing)));
        let view: Option<Retained<GlowView>> = unsafe { msg_send![super(view), initWithFrame: frame] };
        let Some(view) = view else { return };
        let bounds = view.bounds();
        let Some(bitmap) = view.bitmapImageRepForCachingDisplayInRect(bounds) else { continue };
        view.cacheDisplayInRect_toBitmapImageRep(bounds, &bitmap);
        if let Some(png) = unsafe { bitmap.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new()) } {
            let _ = std::fs::write(dir.join(format!("glow-{ground}.png")), png.to_vec());
        }
    }
}
