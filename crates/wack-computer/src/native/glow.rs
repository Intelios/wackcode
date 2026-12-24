//! The glow that shows the screen is taken: an aurora in the accent's shimmer around the edges of
//! every display and, at the top of the main one, a label with the Stop button that gives the
//! screen back.
//!
//! Invariants:
//! - Main thread only; [`show`] and [`hide`] post there from anywhere.
//! - The panels take no input, are invisible to Accessibility, are never captured, and are left
//!   out of hit tests ([`window_numbers`]). The Stop button is only drawn here: the input watch
//!   (`native::screen`) catches the user's click on [`stop_button`], so the agent's own clicks
//!   can't press it and land on what is underneath.
//! - The aurora is Core Animation layers, so the window server moves it and the app never
//!   redraws a screenful: colour turning slowly behind a mask that fades in from the edges, a
//!   gentle breath, and a brief flare when the agent acts ([`pulse`]). Under Reduce Motion all
//!   of it holds still.
//! - Nothing that moves reaches the middle of the screen: the aurora is four strips along the
//!   edges ([`strips`]), since a moving layer costs the GPU everything under its whole frame.
//! - A panel taken down fades first; it is out of [`window_numbers`] and [`stop_button`] at once.

use std::{
    cell::RefCell,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, rc::Retained, runtime::AnyObject};
use objc2_app_kit::{
    NSBackingStoreType, NSBezierPath, NSColor, NSFont, NSFontAttributeName, NSFontWeightMedium, NSForegroundColorAttributeName, NSPanel, NSScreen,
    NSStringDrawing, NSView, NSWindowCollectionBehavior, NSWindowSharingType, NSWindowStyleMask, NSWorkspace,
};
use objc2_core_graphics::CGColor;
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSPoint, NSRect, NSSize, NSString};
use objc2_quartz_core::{
    CABasicAnimation, CAFrameRateRange, CAGradientLayer, CALayer, CAMediaTiming, CAMediaTimingFunction, kCAGradientLayerConic, kCAMediaTimingFunctionEaseInEaseOut,
    kCAMediaTimingFunctionEaseOut,
};

use super::main_thread;
use crate::{
    cursor::{Appearance, Rgb},
    geometry::Rect,
};

/// Above menus and the Dock, below the system's shields.
const LEVEL: isize = 101;
/// The aurora's fall from the edge of the screen inwards: strength at a depth in points.
const FALL: [(f64, f64); 5] = [(0.0, 1.0), (16.0, 0.46), (52.0, 0.16), (96.0, 0.045), (DEPTH, 0.0)];
const DEPTH: f64 = 152.0;
/// Seconds for the colours to go once around, for a breath in or out, and for a flare to fade.
const TURN: f64 = 26.0;
const BREATH: f64 = 2.75;
const FLARE: f64 = 0.9;
/// The aurora's strength between flares, and at the bottom of a breath.
const STRENGTH: f32 = 0.82;
const LOW: f32 = 0.72;
const FADE_IN: f64 = 0.35;
const FADE_OUT: f64 = 0.25;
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

/// The label's view: the pill with its Stop button.
#[derive(Clone)]
struct Drawing {
    appearance: Appearance,
    /// The view's origin in the display's flipped points, and the display's size.
    origin: NSPoint,
    display: NSSize,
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
            if let Some(drawing) = self.ivars().borrow().as_ref() { draw(drawing); }
        }
    }
);

/// One display's glow: its panel, and the strips whose strength a flare lifts.
struct Glow {
    panel: Retained<NSPanel>,
    strips: Vec<Retained<CALayer>>,
}

thread_local! {
    static GLOWS: RefCell<Vec<Glow>> = const { RefCell::new(Vec::new()) };
    /// Taken down and fading out, until [`FADE_OUT`] has passed.
    static LEAVING: RefCell<Vec<Glow>> = const { RefCell::new(Vec::new()) };
}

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

const PILL_HEIGHT: f64 = 36.0;
const UNDER_MENU_BAR: f64 = 44.0;
/// Room around the pill for its shadow.
const SHADOW_ROOM: f64 = 20.0;
/// Room around the Stop button inside the pill.
const STOP_INSET: f64 = 5.0;

/// The label's pill and the Stop button in it, in the main display's flipped view: under the
/// menu bar, centred.
fn label_layout(display: NSSize, appearance: &Appearance) -> (NSRect, NSRect) {
    let (label, stop) = (text(LABEL, appearance.text).2, text(STOP, appearance.on_accent).2);
    let button = NSSize::new(stop.width + 24.0, PILL_HEIGHT - STOP_INSET * 2.0);
    let width = 28.0 + label.width + 14.0 + button.width + STOP_INSET;
    let pill = NSRect::new(NSPoint::new((display.width - width) / 2.0, UNDER_MENU_BAR), NSSize::new(width, PILL_HEIGHT));
    let button = NSRect::new(NSPoint::new(pill.origin.x + width - STOP_INSET - button.width, pill.origin.y + STOP_INSET), button);
    (pill, button)
}

fn draw(drawing: &Drawing) {
    let (mut pill, mut button) = label_layout(drawing.display, &drawing.appearance);
    for rect in [&mut pill, &mut button] {
        rect.origin.x -= drawing.origin.x;
        rect.origin.y -= drawing.origin.y;
    }
    if let Some(backdrop) = drawing.backdrop {
        colour(backdrop, 1.0).setFill();
        NSBezierPath::fillRect(NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(pill.size.width + SHADOW_ROOM * 2.0, pill.size.height + SHADOW_ROOM * 2.0)));
    }
    let accent = drawing.appearance.accent;
    super::cursor::draw_pill(&drawing.appearance, pill, PILL_HEIGHT / 2.0, 1.0, 0.4, 1.0);
    // The dot: the accent, as on the agent's cursor.
    let middle = pill.origin.y + PILL_HEIGHT / 2.0;
    colour(drawing.appearance.mark, 1.0).setFill();
    NSBezierPath::bezierPathWithOvalInRect(NSRect::new(NSPoint::new(pill.origin.x + 14.0, middle - 3.5), NSSize::new(7.0, 7.0))).fill();
    colour(accent, 1.0).setFill();
    NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(button, button.size.height / 2.0, button.size.height / 2.0).fill();
    let (label, label_attributes, label_size) = text(LABEL, drawing.appearance.text);
    let (stop, stop_attributes, stop_size) = text(STOP, drawing.appearance.on_accent);
    unsafe {
        label.drawAtPoint_withAttributes(NSPoint::new(pill.origin.x + 28.0, middle - label_size.height / 2.0), Some(&label_attributes));
        stop.drawAtPoint_withAttributes(NSPoint::new(button.origin.x + 12.0, middle - stop_size.height / 2.0), Some(&stop_attributes));
    }
}

fn at_origin(size: NSSize) -> NSRect {
    NSRect::new(NSPoint::new(0.0, 0.0), size)
}

fn gradient_layer(frame: NSRect, colours: &[Retained<CGColor>], places: Option<&[f64]>, from: (f64, f64), to: (f64, f64)) -> Retained<CAGradientLayer> {
    let layer = CAGradientLayer::layer();
    layer.setFrame(frame);
    let colours: Vec<&AnyObject> = colours.iter().map(|colour| (**colour).as_ref()).collect();
    // SAFETY: the array holds CGColors, as the property asks.
    unsafe { layer.setColors(Some(&NSArray::from_slice(&colours))) };
    if let Some(places) = places {
        let places: Vec<Retained<NSNumber>> = places.iter().map(|place| NSNumber::new_f64(*place)).collect();
        layer.setLocations(Some(&NSArray::from_retained_slice(&places)));
    }
    layer.setStartPoint(NSPoint::new(from.0, from.1));
    layer.setEndPoint(NSPoint::new(to.0, to.1));
    layer
}

/// The mask that keeps the aurora to the edges: one gradient falling in from left and right, one
/// from top and bottom, laid over each other. `frame` places the display within a strip.
fn edges(size: NSSize, frame: NSRect) -> Retained<CALayer> {
    let mask = CALayer::layer();
    mask.setFrame(frame);
    for (across, to) in [(size.width, (1.0, 0.0)), (size.height, (0.0, 1.0))] {
        let stops: Vec<(f64, f64)> = FALL.iter().map(|(depth, alpha)| (depth / across, *alpha)).chain(FALL.iter().rev().map(|(depth, alpha)| (1.0 - depth / across, *alpha))).collect();
        let colours: Vec<_> = stops.iter().map(|(_, alpha)| colour([0.0; 3], *alpha).CGColor()).collect();
        let places: Vec<f64> = stops.iter().map(|(place, _)| *place).collect();
        mask.addSublayer(&gradient_layer(at_origin(size), &colours, Some(&places), (0.0, 0.0), to));
    }
    mask
}

fn animation(key: &str, from: f64, to: f64, seconds: f64) -> Retained<CABasicAnimation> {
    let animation = CABasicAnimation::animationWithKeyPath(Some(&NSString::from_str(key)));
    // SAFETY: both ends are numbers, as the animated properties are.
    unsafe {
        animation.setFromValue(Some(&NSNumber::new_f64(from)));
        animation.setToValue(Some(&NSNumber::new_f64(to)));
    }
    animation.setDuration(seconds);
    animation
}

/// The four strips the aurora fills on a display of `size`: they meet without overlapping, and
/// leave the middle alone.
fn strips(size: NSSize) -> [NSRect; 4] {
    let between = (size.height - DEPTH * 2.0).max(0.0);
    let strip = |x: f64, y: f64, width: f64, height: f64| NSRect::new(NSPoint::new(x, y), NSSize::new(width, height));
    [
        strip(0.0, 0.0, size.width, DEPTH),
        strip(0.0, size.height - DEPTH, size.width, DEPTH),
        strip(0.0, DEPTH, DEPTH, between),
        strip(size.width - DEPTH, DEPTH, DEPTH, between),
    ]
}

/// Slow light needs few frames, and a flare not many more.
fn calm() -> CAFrameRateRange {
    CAFrameRateRange::new(8.0, 15.0, 12.0)
}

fn brisk() -> CAFrameRateRange {
    CAFrameRateRange::new(24.0, 30.0, 30.0)
}

/// The aurora for a display of `size`: a root layer that fades in, and in it the strips a flare
/// lifts.
fn aurora(size: NSSize, appearance: &Appearance, still: bool) -> (Retained<CALayer>, Vec<Retained<CALayer>>) {
    let root = CALayer::layer();
    root.setFrame(at_origin(size));
    // The colours: a wheel of the shimmer, large enough to cover the display however it turns.
    // Each strip shows its own part of the same wheel.
    let across = size.width.hypot(size.height);
    let (accent, [first, second, third]) = (appearance.accent, appearance.shimmer);
    let colours = [(first, 1.0), (accent, 1.0), (third, 1.0), (accent, 0.35), (second, 1.0), (third, 1.0), (accent, 0.4), (first, 1.0)].map(|(rgb, alpha)| colour(rgb, alpha).CGColor());
    let strips = strips(size).map(|part| {
        let strip = CALayer::layer();
        strip.setFrame(part);
        strip.setOpacity(STRENGTH);
        let masked = CALayer::layer();
        masked.setFrame(at_origin(part.size));
        masked.setMasksToBounds(true);
        let display = NSRect::new(NSPoint::new(-part.origin.x, -part.origin.y), size);
        // SAFETY: the mask is new and belongs to no other layer.
        unsafe { masked.setMask(Some(&edges(size, display))) };
        let corner = NSPoint::new(display.origin.x + (size.width - across) / 2.0, display.origin.y + (size.height - across) / 2.0);
        let wheel = gradient_layer(NSRect::new(corner, NSSize::new(across, across)), &colours, None, (0.5, 0.5), (0.5, 0.0));
        wheel.setType(unsafe { kCAGradientLayerConic });
        masked.addSublayer(&wheel);
        strip.addSublayer(&masked);
        root.addSublayer(&strip);
        if !still {
            let turn = animation("transform.rotation.z", 0.0, std::f64::consts::TAU, TURN);
            turn.setRepeatCount(f32::INFINITY);
            turn.setPreferredFrameRateRange(calm());
            wheel.addAnimation_forKey(&turn, Some(&NSString::from_str("turn")));
            let breath = animation("opacity", 1.0, LOW as f64, BREATH);
            breath.setAutoreverses(true);
            breath.setRepeatCount(f32::INFINITY);
            breath.setTimingFunction(Some(&CAMediaTimingFunction::functionWithName(unsafe { kCAMediaTimingFunctionEaseInEaseOut })));
            breath.setPreferredFrameRateRange(calm());
            masked.addAnimation_forKey(&breath, Some(&NSString::from_str("breath")));
        }
        strip
    });

    // A fine bright line at the very edge. It never moves.
    let rim = CALayer::layer();
    rim.setFrame(at_origin(size));
    rim.setBorderWidth(1.5);
    rim.setBorderColor(Some(&colour(accent, 0.75).CGColor()));
    root.addSublayer(&rim);
    if !still {
        root.addAnimation_forKey(&animation("opacity", 0.0, 1.0, FADE_IN), Some(&NSString::from_str("arrive")));
    }
    (root, strips.into())
}

fn reduced_motion() -> bool {
    NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion()
}

fn label_view(mtm: MainThreadMarker, display: NSSize, appearance: &Appearance, backdrop: Option<Rgb>) -> Option<Retained<GlowView>> {
    let pill = label_layout(display, appearance).0;
    let origin = NSPoint::new(pill.origin.x - SHADOW_ROOM, pill.origin.y - SHADOW_ROOM);
    let size = NSSize::new(pill.size.width + SHADOW_ROOM * 2.0, pill.size.height + SHADOW_ROOM * 2.0);
    let view = GlowView::alloc(mtm).set_ivars(RefCell::new(Some(Drawing { appearance: appearance.clone(), origin, display, backdrop })));
    // The panel's content view counts up from the bottom.
    let frame = NSRect::new(NSPoint::new(origin.x, display.height - origin.y - size.height), size);
    unsafe { msg_send![super(view), initWithFrame: frame] }
}

fn glow(mtm: MainThreadMarker, frame: NSRect, appearance: &Appearance, label: bool) -> Option<Glow> {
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
    let content = NSView::initWithFrame(NSView::alloc(mtm), at_origin(frame.size));
    // The aurora's view hosts our own layers: set the layer first, then ask for layers.
    let light = NSView::initWithFrame(NSView::alloc(mtm), at_origin(frame.size));
    let (root, strips) = aurora(frame.size, appearance, reduced_motion());
    light.setLayer(Some(&root));
    light.setWantsLayer(true);
    content.addSubview(&light);
    if label && let Some(view) = label_view(mtm, frame.size, appearance, None) {
        content.addSubview(&view);
    }
    panel.setContentView(Some(&content));
    Some(Glow { panel, strips })
}

/// Shows the glow on every display, in the theme's colours.
pub fn show(appearance: Appearance) {
    SHOWN.store(true, Ordering::SeqCst);
    main_thread::post(move || {
        let Some(mtm) = MainThreadMarker::new() else { return };
        // A hide posted after this show wins.
        if !SHOWN.load(Ordering::SeqCst) {
            return;
        }
        take_down();
        let mut numbers = Vec::new();
        GLOWS.with(|glows| {
            let mut glows = glows.borrow_mut();
            for (index, screen) in NSScreen::screens(mtm).iter().enumerate() {
                let frame = screen.frame();
                let Some(glow) = glow(mtm, frame, &appearance, index == 0) else { continue };
                if index == 0 {
                    // The main display's top left is the global origin, so its flipped points
                    // are global ones.
                    let button = label_layout(frame.size, &appearance).1;
                    *STOP_BUTTON.lock().unwrap_or_else(|e| e.into_inner()) = Some(Rect::new(button.origin.x, button.origin.y, button.size.width, button.size.height));
                }
                glow.panel.orderFrontRegardless();
                numbers.push(u32::try_from(glow.panel.windowNumber()).unwrap_or(0));
                glows.push(glow);
            }
        });
        *NUMBERS.lock().unwrap_or_else(|e| e.into_inner()) = numbers;
    });
}

/// The agent acted: the aurora flares and settles.
pub fn pulse() {
    if !SHOWN.load(Ordering::SeqCst) {
        return;
    }
    main_thread::post(|| {
        if MainThreadMarker::new().is_none() || reduced_motion() {
            return;
        }
        GLOWS.with(|glows| {
            for strip in glows.borrow().iter().flat_map(|glow| &glow.strips) {
                let flare = animation("opacity", 1.0, STRENGTH as f64, FLARE);
                flare.setPreferredFrameRateRange(brisk());
                flare.setTimingFunction(Some(&CAMediaTimingFunction::functionWithName(unsafe { kCAMediaTimingFunctionEaseOut })));
                strip.addAnimation_forKey(&flare, Some(&NSString::from_str("flare")));
            }
        });
    });
}

/// Takes the glow down.
pub fn hide() {
    SHOWN.store(false, Ordering::SeqCst);
    main_thread::post(take_down);
}

/// Forgets the glow at once and fades its panels out, closing them once they have gone.
fn take_down() {
    *STOP_BUTTON.lock().unwrap_or_else(|e| e.into_inner()) = None;
    NUMBERS.lock().unwrap_or_else(|e| e.into_inner()).clear();
    let glows: Vec<Glow> = GLOWS.with(|glows| glows.borrow_mut().drain(..).collect());
    if glows.is_empty() {
        return;
    }
    let count = glows.len();
    let still = reduced_motion();
    for glow in &glows {
        if still {
            glow.panel.orderOut(None);
        } else if let Some(layer) = glow.panel.contentView().and_then(|content| {
            content.setWantsLayer(true);
            content.layer()
        }) {
            layer.addAnimation_forKey(&animation("opacity", 1.0, 0.0, FADE_OUT), Some(&NSString::from_str("leave")));
            layer.setOpacity(0.0);
        }
    }
    LEAVING.with(|leaving| leaving.borrow_mut().extend(glows));
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs_f64(FADE_OUT));
        // The oldest are first, so these are the ones this call added.
        main_thread::post(move || {
            let gone: Vec<Glow> = LEAVING.with(|leaving| leaving.borrow_mut().drain(..count).collect());
            for glow in gone {
                glow.panel.orderOut(None);
                glow.panel.close();
            }
        });
    });
}

/// Debug builds: draws the label, over a dark and a light ground, to PNGs in `dir`
/// (`WACKCODE_CURSOR_FRAMES`, with the cursor's frames). The aurora is only on screen.
#[cfg(debug_assertions)]
pub(super) fn render_frames(dir: &std::path::Path, appearance: &Appearance) {
    use objc2_app_kit::NSBitmapImageFileType;
    let Some(mtm) = MainThreadMarker::new() else { return };
    for (ground, rgb) in [("on-dark", [0.125, 0.129, 0.141]), ("on-light", [0.95, 0.95, 0.95])] {
        let Some(view) = label_view(mtm, NSSize::new(900.0, 600.0), appearance, Some(rgb)) else { return };
        let bounds = view.bounds();
        let Some(bitmap) = view.bitmapImageRepForCachingDisplayInRect(bounds) else { continue };
        view.cacheDisplayInRect_toBitmapImageRep(bounds, &bitmap);
        if let Some(png) = unsafe { bitmap.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new()) } {
            let _ = std::fs::write(dir.join(format!("glow-{ground}.png")), png.to_vec());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_strips_cover_the_fall_and_leave_the_middle_alone() {
        let size = NSSize::new(1680.0, 1050.0);
        let parts = strips(size).map(|part| Rect::new(part.origin.x, part.origin.y, part.size.width, part.size.height));
        for x in 0..168 {
            for y in 0..105 {
                let (x, y) = (x as f64 * 10.0 + 5.0, y as f64 * 10.0 + 5.0);
                let depth = x.min(y).min(size.width - x).min(size.height - y);
                assert_eq!(parts.iter().filter(|part| part.contains(x, y)).count(), usize::from(depth < DEPTH), "at {x}, {y}");
            }
        }
    }
}
