//! Ultra's look, shared by Ultra Plan and the Ultra reasoning level: a fixed prism (the theme's
//! `ultra*` tokens, which never follow the accent), the pixel wildcard ([`UltraMark`]), a label
//! that decodes from glyph noise ([`UltraLabel`]) and the reasoning slider's glyph field
//! ([`UltraField`]). Ported from version 2's `ultra-fx.ts` and `UltraGlyphField`.
//!
//! The timings and shapes are pure functions ([`mark_frame`], [`scramble`], [`field_frame`]),
//! tested below; the views only clock and paint them.
//!
//! Motion budget: the mark changes in whole LED steps, so a live mark redraws only when its frame
//! changes (about nine times a second through the orbit, then not at all through the hold), never
//! every display frame; the field steps about twenty-five times a second, not sixty; the composer's
//! prism edge drifts through a slow twelve-second orbit at thirty steps a second so idle Plan chats
//! stay calm on 60/120 Hz displays. Only the mark's arrival and the label's decode, each under
//! 600 ms, draw every frame. Under Reduce Motion the mark shows its settled wildcard, the label
//! never decodes, the field paints one still frame, and the prism edge rests in its classic
//! cyan-to-peach pose.

use std::{
    cell::Cell,
    f32::consts::TAU,
    rc::Rc,
    sync::OnceLock,
    time::{Duration, Instant},
};

use gpui::{
    AnyElement, App, BoxShadow, Bounds, ContentMask, Corners, Edges, Element, ElementId, GlobalElementId,
    HighlightStyle, Hsla, InspectorElementId, IntoElement, LayoutId, Pixels, SharedString, StyledText, TextAlign,
    TextRun, Window, canvas, div, font, point, prelude::*, px, quad,
};

use crate::{
    theme::Theme,
    typography::{MONO_FONT, Type, Typography},
};

// ── The edge ──────────────────────────────────────────

/// How thick the prism's edge is, in points.
pub const PRISM_EDGE: f32 = 1.5;
/// How many horizontal slices paint each horizontal run of the prism's rounded border ring: fine
/// enough that adjacent slices read as a continuous gradient without filling the interior behind
/// a glassy card.
const PRISM_SLICES: usize = 48;
/// Vertical slices along the card's left and right walls so vertical color shifts stay smooth.
const PRISM_V_SLICES: usize = 8;
/// Vertical slices along the composer tab's left and right walls.
const PRISM_TAB_V_SLICES: usize = 4;
/// Softness of the outer prism halo, in points.
const PRISM_GLOW_BLUR: f32 = 28.;
/// Grid resolution of non-overlapping hardware-clipped tiles for the shifting multi-colour halo.
const PRISM_GLOW_COLS: usize = 24;
const PRISM_GLOW_ROWS: usize = 6;
/// How long one full 360° drift of the composer's prism spectrum takes, in milliseconds.
pub const PRISM_CYCLE_MS: u64 = 12_000;
/// Paced redraw interval for the live prism drift (~30 Hz): visually smooth for a slow 12-second
/// orbit while keeping idle redraws low on 60/120 Hz displays.
const PRISM_STEP_MS: u64 = 33;
/// Vertical weight in normalized composer coordinates so both horizontal and vertical moments of
/// the shifting prism spread richly across a wide composer.
const PRISM_ASPECT: f32 = 0.7;

/// Shared slot populated during prepaint so [`PrismFrame`] sees the card's and tab's exact layout
/// bounds on the same frame with zero one-frame lag.
pub type BoundsSlot = Rc<Cell<Option<Bounds<Pixels>>>>;

/// Creates an empty [`BoundsSlot`].
pub fn bounds_slot() -> BoundsSlot {
    Rc::new(Cell::new(None))
}

/// Wraps `child` and records its prepainted [`Bounds`] into `slot` on the same frame without
/// adding layout boxes, hitboxes, or paint work.
pub struct BoundsProbe {
    slot: BoundsSlot,
    child: AnyElement,
}

impl BoundsProbe {
    pub fn new(slot: BoundsSlot, child: impl IntoElement) -> Self {
        Self { slot, child: child.into_any_element() }
    }
}

impl Element for BoundsProbe {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.slot.set(Some(bounds));
        self.child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.paint(window, cx);
    }
}

impl IntoElement for BoundsProbe {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

/// Process-wide epoch for the prism drift so switching between Plan chats or opening/closing tabs
/// never resets or jumps the spectrum's motion.
fn prism_epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

/// The prism's drift angle in radians (`0..TAU`) at `elapsed_ms`. Under Reduce Motion (`still`)
/// it rests at `0.0` (cyan on the left through orchid to peach on the right).
pub fn prism_phase(elapsed_ms: u64, still: bool) -> f32 {
    if still {
        return 0.;
    }
    ((elapsed_ms % PRISM_CYCLE_MS) as f32 / PRISM_CYCLE_MS as f32) * TAU
}

/// Where `(x, y)` sits along the prism (`0..=1`, cyan to peach) for a composer at `card_bounds`
/// and drift angle `phase` (radians). Smooth (`C∞`) everywhere in 2D space so the card, its
/// rounded corners, the top status tab, and the outer halo all share one continuous shifting field
/// without seams or chasing spots.
pub fn prism_along(x: f32, y: f32, card_bounds: Bounds<Pixels>, phase: f32) -> f32 {
    let hw = (f32::from(card_bounds.size.width) * 0.5).max(1.);
    let hh = (f32::from(card_bounds.size.height) * 0.5).max(1.);
    let cx = f32::from(card_bounds.left()) + hw;
    let cy = f32::from(card_bounds.top()) + hh;
    let nx = (x - cx) / hw;
    let ny = ((y - cy) / hh) * PRISM_ASPECT;
    let len = nx.hypot(ny);
    if len < 1e-4 {
        return 0.5;
    }
    let proj = (nx * phase.cos() + ny * phase.sin()) / len;
    (0.5 + 0.5 * proj).clamp(0., 1.)
}

fn snap_px(value: f32, scale: f32) -> Pixels {
    px((value * scale).round() / scale)
}

/// Splits `[start, end]` into `count` contiguous non-overlapping spans aligned to whole device
/// pixels.
fn split_span(start: Pixels, end: Pixels, count: usize, scale: f32) -> Vec<(Pixels, Pixels)> {
    let count = count.max(1);
    let a = f32::from(start);
    let len = (f32::from(end) - a).max(0.);
    let mut out = Vec::with_capacity(count);
    for index in 0..count {
        let p0 = if index == 0 { start } else { snap_px(a + len * index as f32 / count as f32, scale) };
        let p1 = if index + 1 == count { end } else { snap_px(a + len * (index + 1) as f32 / count as f32, scale) };
        if p1 > p0 {
            out.push((p0, p1));
        }
    }
    out
}

/// Splits `[x0, x1]` against an optional cutout `[c0, c1]` into up to three contiguous
/// non-overlapping spans tagged with whether each lies inside the cutout.
fn split_for_cutout(x0: Pixels, x1: Pixels, cutout: Option<(Pixels, Pixels)>) -> Vec<(Pixels, Pixels, bool)> {
    let Some((c0, c1)) = cutout else {
        return if x1 > x0 { vec![(x0, x1, false)] } else { Vec::new() };
    };
    let mut out = Vec::with_capacity(3);
    let left_end = x1.min(c0);
    if left_end > x0 {
        out.push((x0, left_end, false));
    }
    let mid_start = x0.max(c0);
    let mid_end = x1.min(c1);
    if mid_end > mid_start {
        out.push((mid_start, mid_end, true));
    }
    let right_start = x0.max(c1);
    if x1 > right_start {
        out.push((right_start, x1, false));
    }
    out
}

/// The `y` coordinate along a rounded rectangle's top (`top = true`) or bottom (`top = false`)
/// outer contour at horizontal coordinate `x`, curving smoothly onto the corner arcs so corner
/// slices match the adjacent vertical walls.
fn corner_arc_y(x: f32, left: f32, right: f32, edge_y: f32, radius: f32, top: bool) -> f32 {
    if radius <= 0. {
        return edge_y;
    }
    let dx = if x < left + radius {
        (left + radius - x).min(radius)
    } else if x > right - radius {
        (x - (right - radius)).min(radius)
    } else {
        0.
    };
    let offset = radius - (radius * radius - dx * dx).max(0.).sqrt();
    if top { edge_y + offset } else { edge_y - offset }
}

/// Splits `[start, end]` into `count` contiguous device-pixel-snapped intervals, extending the
/// outermost intervals by `margin` on each side so every tile still intersects `[start, end]`
/// (preventing GPUI's scene culler from dropping outer shadow tails) while pairing each tile with
/// its in-bounds sample coordinate.
fn split_shadow_axis(start: Pixels, end: Pixels, margin: f32, count: usize, scale: f32) -> Vec<(Pixels, Pixels, f32)> {
    let spans = split_span(start, end, count, scale);
    let len = spans.len();
    spans
        .into_iter()
        .enumerate()
        .map(|(index, (a, b))| {
            let sample = (f32::from(a) + f32::from(b)) * 0.5;
            let mask_a = if index == 0 { snap_px(f32::from(start) - margin, scale) } else { a };
            let mask_b = if index + 1 == len { snap_px(f32::from(end) + margin, scale) } else { b };
            (mask_a, mask_b, sample)
        })
        .collect()
}

/// Whether `inner` lies strictly inside `outer` (used to skip shadow tiles hidden behind an
/// opaque solid card interior).
fn rect_inside(inner: Bounds<Pixels>, outer: Bounds<Pixels>) -> bool {
    !outer.is_empty()
        && inner.left() >= outer.left()
        && inner.right() <= outer.right()
        && inner.top() >= outer.top()
        && inner.bottom() <= outer.bottom()
}

struct PrismClock {
    waiting: bool,
}

/// Wraps the Plan-mode composer card (and its optional top status tab) in one unified, slowly
/// shifting prism border and outer halo.
///
/// The card and tab report their prepainted bounds via [`BoundsProbe`] so the glow paints behind
/// both and the 1.5 pt border ring paints after both in hardware-clipped rim slices — keeping
/// glassy cards transparent in the middle, cutting the card's top border cleanly where the tab
/// joins it, and fading that seam out in lockstep with `tab_in` during first-send launch.
/// Under Reduce Motion the prism rests at `phase = 0` with zero timer wakeups.
#[derive(IntoElement)]
pub struct PrismFrame {
    id: ElementId,
    card_radius: f32,
    tab_radius: f32,
    glassiness: f32,
    tab_in: f32,
    phase_override: Option<f32>,
    card_bounds: BoundsSlot,
    tab_bounds: BoundsSlot,
    child: AnyElement,
}

impl PrismFrame {
    pub fn new(
        id: impl Into<ElementId>,
        card_radius: f32,
        glassiness: f32,
        card_bounds: BoundsSlot,
        child: impl IntoElement,
    ) -> Self {
        Self {
            id: id.into(),
            card_radius,
            tab_radius: 0.,
            glassiness,
            tab_in: 0.,
            phase_override: None,
            card_bounds,
            tab_bounds: bounds_slot(),
            child: child.into_any_element(),
        }
    }

    /// Seamlessly includes the composer's top status tab (rounded by `tab_radius`, emerging at
    /// `tab_in` `0..=1`, with prepainted bounds in `tab_bounds`).
    pub fn tab(mut self, tab_radius: f32, tab_in: f32, tab_bounds: BoundsSlot) -> Self {
        self.tab_radius = tab_radius;
        self.tab_in = tab_in;
        self.tab_bounds = tab_bounds;
        self
    }

    /// Pins the prism drift angle (radians) for deterministic gallery scenes and visual tests.
    pub fn phase(mut self, radians: Option<f32>) -> Self {
        self.phase_override = radians;
        self
    }
}

impl RenderOnce for PrismFrame {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let still = cx.reduce_motion();
        let phase = if let Some(forced) = self.phase_override {
            forced
        } else if still {
            0.
        } else {
            let elapsed = Instant::now().saturating_duration_since(prism_epoch()).as_millis() as u64;
            let clock = window.use_keyed_state(self.id, cx, |_, _| PrismClock { waiting: false });
            if !clock.read(cx).waiting {
                clock.update(cx, |clock, _| clock.waiting = true);
                let wait = Duration::from_millis(PRISM_STEP_MS - elapsed % PRISM_STEP_MS);
                let clock = clock.clone();
                window
                    .spawn(cx, async move |cx| {
                        cx.background_executor().timer(wait).await;
                        clock.update(cx, |clock, cx| {
                            clock.waiting = false;
                            cx.notify();
                        });
                    })
                    .detach();
            }
            prism_phase(elapsed, false)
        };
        PrismLayer {
            card_radius: self.card_radius,
            tab_radius: self.tab_radius,
            glassiness: self.glassiness.clamp(0., 1.),
            tab_in: self.tab_in.clamp(0., 1.),
            phase,
            card_bounds: self.card_bounds,
            tab_bounds: self.tab_bounds,
            theme,
            child: self.child,
        }
    }
}

struct PrismLayer {
    card_radius: f32,
    tab_radius: f32,
    glassiness: f32,
    tab_in: f32,
    phase: f32,
    card_bounds: BoundsSlot,
    tab_bounds: BoundsSlot,
    theme: Theme,
    child: AnyElement,
}

impl Element for PrismLayer {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.card_bounds.set(None);
        self.tab_bounds.set(None);
        self.child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let card = self.card_bounds.get().unwrap_or(bounds);
        let tab = self.tab_bounds.get().filter(|tb| self.tab_in > 0.001 && f32::from(tb.size.width) > 2. * PRISM_EDGE);
        let union = match tab {
            Some(tb) => card.union(&tb),
            None => card,
        };
        let glow_margin = px(3. * PRISM_GLOW_BLUR);
        let glow_layer_bounds = Bounds::from_corners(
            point(union.left() - glow_margin, union.top() - glow_margin),
            point(union.right() + glow_margin, union.bottom() + glow_margin),
        );

        window.paint_layer(glow_layer_bounds, |window| {
            paint_prism_glow(card, tab, self.card_radius, self.tab_radius, self.glassiness, self.tab_in, self.phase, &self.theme, window);
        });
        self.child.paint(window, cx);
        window.paint_layer(union, |window| {
            paint_prism_border(card, tab, self.card_radius, self.tab_radius, self.tab_in, self.phase, &self.theme, window);
        });
    }
}

impl IntoElement for PrismLayer {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

/// Paints the soft multi-colour prism halo behind the card and (when present) its top tab as
/// non-overlapping hardware-clipped shadow tiles so all tiles batch into one shadow draw call
/// while shading no more pixels than a single shadow.
#[allow(clippy::too_many_arguments)]
fn paint_prism_glow(
    card: Bounds<Pixels>,
    tab: Option<Bounds<Pixels>>,
    card_radius: f32,
    tab_radius: f32,
    glassiness: f32,
    tab_in: f32,
    phase: f32,
    theme: &Theme,
    window: &mut Window,
) {
    let scale = window.scale_factor();
    let card_outer = card_radius + PRISM_EDGE;
    let tab_outer = tab_radius + PRISM_EDGE;
    let card_corners = Corners::all(px(card_outer));
    let glow_alpha = 0.22 - 0.10 * glassiness;
    let margin = 3. * PRISM_GLOW_BLUR;

    // On an opaque solid card, tiles tucked completely inside the card's fill are invisible.
    let opaque_card = if glassiness <= 0.001
        && f32::from(card.size.width) > 2. * card_outer
        && f32::from(card.size.height) > 2. * card_outer
    {
        Bounds::from_corners(
            point(card.left() + px(card_outer), card.top() + px(card_outer)),
            point(card.right() - px(card_outer), card.bottom() - px(card_outer)),
        )
    } else {
        Bounds::default()
    };

    let xs = split_shadow_axis(card.left(), card.right(), margin, PRISM_GLOW_COLS, scale);
    let ys = split_shadow_axis(card.top(), card.bottom(), margin, PRISM_GLOW_ROWS, scale);

    for &(y0, y1, ym) in &ys {
        for &(x0, x1, xm) in &xs {
            let tile = Bounds::from_corners(point(x0, y0), point(x1, y1));
            if rect_inside(tile, opaque_card) {
                continue;
            }
            let colour = Hsla { a: glow_alpha, ..theme.ultra_at(prism_along(xm, ym, card, phase)) };
            let shadow = [BoxShadow {
                color: colour,
                offset: point(px(0.), px(0.)),
                blur_radius: px(PRISM_GLOW_BLUR),
                spread_radius: px(0.),
                inset: false,
            }];
            window.with_content_mask(Some(ContentMask { bounds: tile }), |window| {
                window.paint_drop_shadows(card, card_corners, &shadow);
            });
        }
    }

    if let Some(tb) = tab {
        let tab_w = f32::from(tb.size.width);
        let tab_glow_alpha = glow_alpha * tab_in * 0.85;
        if tab_glow_alpha > 0.002 && card.top() > tb.top() {
            // Tuck the tab shadow slightly behind the solid card top edge so its glow never cuts
            // off sharply at the seam while staying well clear of the card's bottom.
            let tab_shadow_bounds = Bounds::from_corners(
                point(tb.left(), tb.top()),
                point(tb.right(), (card.top() + px(10.)).min(card.bottom())),
            );
            let tab_corners = Corners {
                top_left: px(tab_outer),
                top_right: px(tab_outer),
                bottom_right: px(0.),
                bottom_left: px(0.),
            };
            let tab_blur = 24.;
            let tab_margin = 3. * tab_blur;
            let cols = ((tab_w / 24.).ceil() as usize).clamp(10, PRISM_GLOW_COLS);
            let txs = split_shadow_axis(tab_shadow_bounds.left(), tab_shadow_bounds.right(), tab_margin, cols, scale);
            let tys = split_shadow_axis(tab_shadow_bounds.top(), tab_shadow_bounds.bottom(), tab_margin, 3, scale);
            for &(y0, y1, ym) in &tys {
                for &(x0, x1, xm) in &txs {
                    let tile = Bounds::from_corners(point(x0, y0), point(x1, y1));
                    if rect_inside(tile, opaque_card) {
                        continue;
                    }
                    let colour = Hsla { a: tab_glow_alpha, ..theme.ultra_at(prism_along(xm, ym, card, phase)) };
                    let shadow = [BoxShadow {
                        color: colour,
                        offset: point(px(0.), px(0.)),
                        blur_radius: px(tab_blur),
                        spread_radius: px(0.),
                        inset: false,
                    }];
                    window.with_content_mask(Some(ContentMask { bounds: tile }), |window| {
                        window.paint_drop_shadows(tab_shadow_bounds, tab_corners, &shadow);
                    });
                }
            }
        }
    }
}

/// Paints the unified 1.5 pt prism border ring around `card` and (when present) its top `tab`,
/// clipping tightly to the rim so the interior of glassy cards stays untouched and cutting the
/// card's top border smoothly out where the tab joins it.
#[allow(clippy::too_many_arguments)]
fn paint_prism_border(
    card: Bounds<Pixels>,
    tab: Option<Bounds<Pixels>>,
    card_radius: f32,
    tab_radius: f32,
    tab_in: f32,
    phase: f32,
    theme: &Theme,
    window: &mut Window,
) {
    let scale = window.scale_factor();
    let card_outer = card_radius + PRISM_EDGE;
    let tab_outer = tab_radius + PRISM_EDGE;
    let card_corners = Corners::all(px(card_outer));
    let card_edges = Edges::all(px(PRISM_EDGE));
    let clear = Hsla { a: 0., ..theme.ultra };
    let rim_pad = PRISM_EDGE + 1.;

    let (cx0, cy0, cx1, cy1) = (card.left(), card.top(), card.right(), card.bottom());
    let half_h = (f32::from(cy1) - f32::from(cy0)) * 0.5;
    let y_top_end = snap_px(f32::from(cy0) + card_outer.min(half_h), scale);
    let y_bot_start = snap_px(f32::from(cy1) - card_outer.min(half_h), scale);
    let y_top_flat = snap_px(f32::from(cy0) + rim_pad, scale).min(y_top_end);
    let y_bot_flat = snap_px(f32::from(cy1) - rim_pad, scale).max(y_bot_start);
    let x_left_curve = f32::from(cx0) + card_outer;
    let x_right_curve = f32::from(cx1) - card_outer;

    // Leave the card's top border intact through the two 1.5×1.5 junction miters and open the
    // span strictly between the tab's inner walls (`[tx0 + EDGE, tx1 - EDGE]`), fading it out by
    // `1 - tab_in` as the tab emerges during launch.
    let cutout = tab.and_then(|tb| {
        let c0 = (tb.left() + px(PRISM_EDGE)).max(cx0);
        let c1 = (tb.right() - px(PRISM_EDGE)).min(cx1);
        (c1 > c0).then_some((c0, c1))
    });

    // 1. Card top band (corners + straight top edge, with tab cutout).
    for (x0, x1) in split_span(cx0, cx1, PRISM_SLICES, scale) {
        for (sx0, sx1, inside_cut) in split_for_cutout(x0, x1, cutout) {
            let alpha = if inside_cut { 1. - tab_in } else { 1. };
            if alpha <= 0.001 {
                continue;
            }
            let xm = (f32::from(sx0) + f32::from(sx1)) * 0.5;
            let ym = corner_arc_y(xm, f32::from(cx0), f32::from(cx1), f32::from(cy0), card_outer, true);
            let y_end = if f32::from(sx0) < x_left_curve || f32::from(sx1) > x_right_curve { y_top_end } else { y_top_flat };
            let colour = Hsla { a: alpha, ..theme.ultra_at(prism_along(xm, ym, card, phase)) };
            let mask = Bounds::from_corners(point(sx0, cy0), point(sx1, y_end));
            window.with_content_mask(Some(ContentMask { bounds: mask }), |window| {
                window.paint_quad(quad(card, card_corners, clear, card_edges, colour, Default::default()));
            });
        }
    }

    // 2. Card vertical walls between the top and bottom corner curves.
    if y_bot_start > y_top_end {
        let left_rim_end = snap_px(f32::from(cx0) + rim_pad, scale).min(cx1);
        let right_rim_start = snap_px(f32::from(cx1) - rim_pad, scale).max(cx0);
        for (y0, y1) in split_span(y_top_end, y_bot_start, PRISM_V_SLICES, scale) {
            let ym = (f32::from(y0) + f32::from(y1)) * 0.5;
            let left_colour = theme.ultra_at(prism_along(f32::from(cx0), ym, card, phase));
            let left_mask = Bounds::from_corners(point(cx0, y0), point(left_rim_end, y1));
            window.with_content_mask(Some(ContentMask { bounds: left_mask }), |window| {
                window.paint_quad(quad(card, card_corners, clear, card_edges, left_colour, Default::default()));
            });
            let right_colour = theme.ultra_at(prism_along(f32::from(cx1), ym, card, phase));
            let right_mask = Bounds::from_corners(point(right_rim_start, y0), point(cx1, y1));
            window.with_content_mask(Some(ContentMask { bounds: right_mask }), |window| {
                window.paint_quad(quad(card, card_corners, clear, card_edges, right_colour, Default::default()));
            });
        }
    }

    // 3. Card bottom band (corners + straight bottom edge).
    for (x0, x1) in split_span(cx0, cx1, PRISM_SLICES, scale) {
        let xm = (f32::from(x0) + f32::from(x1)) * 0.5;
        let ym = corner_arc_y(xm, f32::from(cx0), f32::from(cx1), f32::from(cy1), card_outer, false);
        let y_start = if f32::from(x0) < x_left_curve || f32::from(x1) > x_right_curve { y_bot_start } else { y_bot_flat };
        let colour = theme.ultra_at(prism_along(xm, ym, card, phase));
        let mask = Bounds::from_corners(point(x0, y_start), point(x1, cy1));
        window.with_content_mask(Some(ContentMask { bounds: mask }), |window| {
            window.paint_quad(quad(card, card_corners, clear, card_edges, colour, Default::default()));
        });
    }

    // 4. Tab border: top rounded corners, top edge, and left/right vertical walls meeting the
    // card's top border cleanly at `y = cy0` with zero bottom-edge antialiasing bleed.
    if let Some(tb) = tab
        && cy0 > tb.top()
    {
        let (tx0, ty0, tx1) = (tb.left(), tb.top(), tb.right());
        let tab_w = f32::from(tx1) - f32::from(tx0);
        let tab_h = f32::from(cy0) - f32::from(ty0);
        // Extend the quad slightly past `cy0` so its bottom edge sits far away from the clip at
        // `y = cy0`, leaving the vertical stroke 100% solid right down to the card join.
        let tab_quad_bounds = Bounds::from_corners(point(tx0, ty0), point(tx1, cy0 + px(PRISM_EDGE + 4.)));
        let tab_corners = Corners {
            top_left: px(tab_outer),
            top_right: px(tab_outer),
            bottom_right: px(0.),
            bottom_left: px(0.),
        };
        let tab_edges = Edges {
            top: px(PRISM_EDGE),
            right: px(PRISM_EDGE),
            bottom: px(0.),
            left: px(PRISM_EDGE),
        };
        let tab_h_slices = ((tab_w / 14.).ceil() as usize).clamp(12, PRISM_SLICES);
        let y_tab_curve = snap_px(f32::from(ty0) + tab_outer.min(tab_h), scale).min(cy0);
        let y_tab_flat = snap_px(f32::from(ty0) + rim_pad, scale).min(y_tab_curve);
        let tx_left_curve = f32::from(tx0) + tab_outer;
        let tx_right_curve = f32::from(tx1) - tab_outer;

        for (x0, x1) in split_span(tx0, tx1, tab_h_slices, scale) {
            let xm = (f32::from(x0) + f32::from(x1)) * 0.5;
            let ym = corner_arc_y(xm, f32::from(tx0), f32::from(tx1), f32::from(ty0), tab_outer, true);
            let y_end = if f32::from(x0) < tx_left_curve || f32::from(x1) > tx_right_curve { y_tab_curve } else { y_tab_flat };
            let colour = Hsla { a: tab_in, ..theme.ultra_at(prism_along(xm, ym, card, phase)) };
            let mask = Bounds::from_corners(point(x0, ty0), point(x1, y_end));
            window.with_content_mask(Some(ContentMask { bounds: mask }), |window| {
                window.paint_quad(quad(tab_quad_bounds, tab_corners, clear, tab_edges, colour, Default::default()));
            });
        }

        if cy0 > y_tab_curve {
            let left_rim_end = snap_px(f32::from(tx0) + rim_pad, scale).min(tx1);
            let right_rim_start = snap_px(f32::from(tx1) - rim_pad, scale).max(tx0);
            for (y0, y1) in split_span(y_tab_curve, cy0, PRISM_TAB_V_SLICES, scale) {
                let ym = (f32::from(y0) + f32::from(y1)) * 0.5;
                let left_colour = Hsla { a: tab_in, ..theme.ultra_at(prism_along(f32::from(tx0), ym, card, phase)) };
                let left_mask = Bounds::from_corners(point(tx0, y0), point(left_rim_end, y1));
                window.with_content_mask(Some(ContentMask { bounds: left_mask }), |window| {
                    window.paint_quad(quad(tab_quad_bounds, tab_corners, clear, tab_edges, left_colour, Default::default()));
                });
                let right_colour = Hsla { a: tab_in, ..theme.ultra_at(prism_along(f32::from(tx1), ym, card, phase)) };
                let right_mask = Bounds::from_corners(point(right_rim_start, y0), point(tx1, y1));
                window.with_content_mask(Some(ContentMask { bounds: right_mask }), |window| {
                    window.paint_quad(quad(tab_quad_bounds, tab_corners, clear, tab_edges, right_colour, Default::default()));
                });
            }
        }
    }
}

// ── The mark ──────────────────────────────────────────

/// Cells are numbered row-major on the 3×3 grid. The ring walks the outer eight clockwise from
/// the top-left; the centre (4) is the core that stays lit through the orbit.
pub const RING: [usize; 8] = [0, 1, 2, 5, 8, 7, 6, 3];
const PLUS: [usize; 5] = [1, 3, 4, 5, 7];
const CROSS: [usize; 5] = [0, 2, 4, 6, 8];

/// One LED step, in milliseconds.
pub const STEP_MS: u64 = 110;
const ORBIT_MS: u64 = STEP_MS * RING.len() as u64 * 2;
const PLUS_MS: u64 = 360;
const CROSS_MS: u64 = 360;
const HOLD_MS: u64 = 2400;
/// Two laps of the orbit, a `+`, an `×`, then the settled `✱` held long enough to read.
pub const CYCLE_MS: u64 = ORBIT_MS + PLUS_MS + CROSS_MS + HOLD_MS;
/// How long a mark takes to pop in when it starts animating.
const ARRIVE_MS: u64 = 450;

const DIM: f32 = 0.14;
/// The still wildcard: a bright `+` over dimmer corners. Static marks and Reduce Motion show it.
pub const SETTLED: [f32; 9] = [0.55, 0.95, 0.55, 0.95, 1., 0.95, 0.55, 0.95, 0.55];
/// The orbit's head and the two beads trailing it.
const TRAIL: [f32; 3] = [1., 0.6, 0.3];

/// Cell opacities for a mark `elapsed` milliseconds after it started animating.
pub fn mark_frame(elapsed: u64) -> [f32; 9] {
    let t = elapsed % CYCLE_MS;
    if t < ORBIT_MS {
        let head = (t / STEP_MS) as usize % RING.len();
        return std::array::from_fn(|cell| {
            if cell == 4 {
                return 0.9;
            }
            let place = RING.iter().position(|&ring| ring == cell).unwrap_or(0);
            let behind = (head + RING.len() - place) % RING.len();
            TRAIL.get(behind).copied().unwrap_or(DIM)
        });
    }
    if t < ORBIT_MS + PLUS_MS {
        return std::array::from_fn(|cell| if PLUS.contains(&cell) { 1. } else { DIM });
    }
    if t < ORBIT_MS + PLUS_MS + CROSS_MS {
        return std::array::from_fn(|cell| if CROSS.contains(&cell) { 1. } else { DIM });
    }
    SETTLED
}

/// How long the frame at `elapsed` holds, so a live mark sleeps until its next change.
pub fn frame_holds(elapsed: u64) -> u64 {
    let t = elapsed % CYCLE_MS;
    let end = if t < ORBIT_MS {
        (t / STEP_MS + 1) * STEP_MS
    } else if t < ORBIT_MS + PLUS_MS {
        ORBIT_MS + PLUS_MS
    } else if t < ORBIT_MS + PLUS_MS + CROSS_MS {
        ORBIT_MS + PLUS_MS + CROSS_MS
    } else {
        CYCLE_MS
    };
    (end - t).max(1)
}

/// The arrival pop, `t` (0–1) of the way through: the mark's scale and opacity. It swells a
/// little past full size and settles back, like v2's quarter-turn pop without the turn.
fn arrival(t: f32) -> (f32, f32) {
    let t = t.clamp(0., 1.);
    let ease = |x: f32| x * x * (3. - 2. * x);
    if t < 0.6 {
        let k = ease(t / 0.6);
        (0.45 + (1.12 - 0.45) * k, k)
    } else {
        let k = ease((t - 0.6) / 0.4);
        (1.12 - 0.12 * k, 1.)
    }
}

/// Ring position → spectrum stop, bouncing back round the far side so neighbours always blend.
const STOPS: [usize; 8] = [0, 1, 2, 3, 4, 3, 2, 1];

/// A mark's clock: when it started animating, and whether its next step is already on its way.
struct Clock {
    since: Option<Instant>,
    waiting: bool,
}

/// Ultra's mark: a 3×3 grid of pixels that spells a wildcard. Animated, a lit pixel orbits the
/// ring twice with two beads trailing it, the grid flashes `+`, flips to `×`, then holds the
/// settled `✱`. Each mark starts its cycle when it starts animating, so switching into Ultra
/// boots it from the orbit. Always decorative: the label beside it carries the meaning.
#[derive(IntoElement)]
pub struct UltraMark {
    id: ElementId,
    size: Pixels,
    animated: bool,
    ink: Option<Hsla>,
}

impl UltraMark {
    /// A still mark. `id` must be unique among the marks on screen.
    pub fn new(id: impl Into<ElementId>, size: Pixels) -> Self {
        Self { id: id.into(), size, animated: false, ink: None }
    }

    /// Runs the LED cycle: for a mark that says Ultra is on and waiting, not for one that only
    /// labels, and not while a run owns the control.
    pub fn animated(mut self, animated: bool) -> Self {
        self.animated = animated;
        self
    }

    /// Draws the whole mark in one colour, for a ground the prism cannot read on: the reasoning
    /// slider's glow-white thumb.
    pub fn ink(mut self, colour: Hsla) -> Self {
        self.ink = Some(colour);
        self
    }
}

impl RenderOnce for UltraMark {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let live = self.animated && !cx.reduce_motion();
        let clock = window.use_keyed_state(self.id.clone(), cx, |_, _| Clock { since: None, waiting: false });
        let now = Instant::now();
        let since = clock.update(cx, |clock, _| {
            clock.since = if live { Some(clock.since.unwrap_or(now)) } else { None };
            clock.since
        });

        let (frame, (scale, opacity)) = match since {
            Some(since) => {
                let elapsed = now.duration_since(since).as_millis() as u64;
                let pop = arrival(elapsed as f32 / ARRIVE_MS as f32);
                if elapsed < ARRIVE_MS {
                    // The pop is the one part that moves every frame.
                    window.request_animation_frame();
                } else if !clock.read(cx).waiting {
                    clock.update(cx, |clock, _| clock.waiting = true);
                    let wait = Duration::from_millis(frame_holds(elapsed));
                    let clock = clock.clone();
                    window
                        .spawn(cx, async move |cx| {
                            cx.background_executor().timer(wait).await;
                            clock.update(cx, |clock, cx| {
                                clock.waiting = false;
                                cx.notify();
                            });
                        })
                        .detach();
                }
                (mark_frame(elapsed), pop)
            }
            None => (SETTLED, (1., 1.)),
        };

        // The grid is drawn on an 11-unit square: 3-unit cells on a 4-unit pitch.
        let unit = f32::from(self.size) / 11.;
        let cell = 3. * unit * scale;
        let pitch = 4. * unit * scale;
        let inset = (f32::from(self.size) - (2. * pitch + cell)) / 2.;
        let ink = self.ink;
        let colour = |index: usize| -> Hsla {
            if let Some(ink) = ink {
                return ink;
            }
            match RING.iter().position(|&ring| ring == index) {
                Some(place) => theme.ultra_spectrum[STOPS[place]],
                None => theme.ultra_glow,
            }
        };
        div().flex_none().relative().size(self.size).opacity(opacity).children((0..9).map(|index| {
            div()
                .absolute()
                .left(px(inset + (index % 3) as f32 * pitch))
                .top(px(inset + (index / 3) as f32 * pitch))
                .size(px(cell))
                .rounded(px(0.9 * unit * scale))
                .bg(colour(index))
                .opacity(frame[index])
        }))
    }
}

// ── The label ─────────────────────────────────────────

/// What a scrambled letter shows.
pub const NOISE: &str = "*+x#%@&?<>/=";
/// How long a decode takes, in milliseconds.
pub const DECODE_MS: u64 = 560;

/// The label `k` (0–1) of the way through decoding: each letter resolves in turn from the left,
/// the rest show noise. Spaces never scramble, so the words keep their shape.
pub fn scramble(text: &str, k: f32, mut random: impl FnMut() -> f32) -> String {
    let noise: Vec<char> = NOISE.chars().collect();
    let count = text.chars().count().max(1) as f32;
    text.chars()
        .enumerate()
        .map(|(index, letter)| {
            if letter == ' ' || k > (index as f32 / count) * 0.7 + 0.22 {
                letter
            } else {
                noise[((random() * noise.len() as f32) as usize).min(noise.len() - 1)]
            }
        })
        .collect()
}

/// The text with each glyph in the prism.
fn prism_text(text: SharedString, theme: &Theme, alpha: f32) -> StyledText {
    let count = text.chars().count();
    let highlights: Vec<_> = text
        .char_indices()
        .enumerate()
        .map(|(index, (at, letter))| {
            let colour = theme.ultra_at(if count <= 1 { 0. } else { index as f32 / (count - 1) as f32 });
            (at..at + letter.len_utf8(), HighlightStyle { color: Some(Hsla { a: alpha, ..colour }), ..Default::default() })
        })
        .collect();
    StyledText::new(text).with_highlights(highlights)
}

struct Decode {
    started: Option<Instant>,
    seed: u32,
}

/// An Ultra label ("Ultra", "Ultra Plan") in the prism, decoding from scrambled glyphs as it
/// arrives and again when hovered; at rest it stays still, since it sits beside where you type.
/// The real text keeps its place under the noise (turned clear, never removed), so the label's
/// width never jumps.
#[derive(IntoElement)]
pub struct UltraLabel {
    id: ElementId,
    text: SharedString,
    kind: Type,
    decode_on_arrival: bool,
    enabled: bool,
}

impl UltraLabel {
    pub fn new(id: impl Into<ElementId>, text: impl Into<SharedString>, kind: Type) -> Self {
        Self { id: id.into(), text: text.into(), kind, decode_on_arrival: true, enabled: true }
    }

    /// Off for a label that is only listed (a menu), not switched into.
    pub fn decode_on_arrival(mut self, decode: bool) -> Self {
        self.decode_on_arrival = decode;
        self
    }

    /// A disabled control's label never decodes.
    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
}

impl RenderOnce for UltraLabel {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let still = cx.reduce_motion() || !self.enabled;
        let arrive = self.decode_on_arrival && !still;
        let decode = window.use_keyed_state(self.id.clone(), cx, move |_, _| Decode {
            started: arrive.then(Instant::now),
            seed: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(7, |since| since.subsec_nanos()) | 1,
        });
        let now = Instant::now();
        let progress = decode.read(cx).started.map(|started| now.duration_since(started).as_millis() as f32 / DECODE_MS as f32);
        let noise = match progress {
            Some(k) if k < 1. && !still => {
                window.request_animation_frame();
                // A small xorshift: the noise only has to look random.
                let seed = decode.update(cx, |decode, _| {
                    decode.seed ^= decode.seed << 13;
                    decode.seed ^= decode.seed >> 17;
                    decode.seed ^= decode.seed << 5;
                    decode.seed
                });
                let mut state = seed;
                Some(scramble(&self.text, k, move || {
                    state ^= state << 13;
                    state ^= state >> 17;
                    state ^= state << 5;
                    (state % 1000) as f32 / 1000.
                }))
            }
            Some(_) => {
                decode.update(cx, |decode, _| decode.started = None);
                None
            }
            None => None,
        };

        let replay = decode.clone();
        div()
            .id(self.id)
            .flex_none()
            .relative()
            .whitespace_nowrap()
            .typography(self.kind)
            .when(!still, |label| {
                label.on_hover(move |hovered, _, cx| {
                    if *hovered {
                        replay.update(cx, |decode, cx| {
                            if decode.started.is_none() {
                                decode.started = Some(Instant::now());
                                cx.notify();
                            }
                        });
                    }
                })
            })
            .child(prism_text(self.text.clone(), &theme, if noise.is_some() { 0. } else { 1. }))
            .when_some(noise, |label, noise| {
                label.child(div().absolute().inset_0().overflow_hidden().child(prism_text(noise.into(), &theme, 1.)))
            })
    }
}

// ── The glyph field ───────────────────────────────────

/// Sparse to dense. The space lets the field thin out at the low end.
const GLYPHS: [char; 10] = [' ', '.', ':', '-', '=', '+', '*', '#', '%', '@'];
/// What floods the fill while it boots, before each column resolves.
const FLOOD: [char; 4] = ['@', '#', '%', '&'];
/// The field's left margin, and the room kept clear for the thumb at the track's end.
const FIELD_LEFT: f32 = 8.;
const THUMB_ROOM: f32 = 30.;
/// The glyphs' size: SF Mono's advance at 11 points is 6.6, version 2's pitch.
const FIELD_TEXT: f32 = 11.;
/// How often a share of the cells re-rolls, and how many of them do.
const REROLL_MS: u64 = 80;
const REROLL_SHARE: f32 = 0.35;
/// How long the fill takes to resolve from left to right when it appears.
const ENTRANCE_MS: u64 = 750;
/// How fast the spectrum slides along the field: one stop-span per 20 seconds.
const DRIFT_PER_MS: f32 = 1. / 20_000.;
/// How long the scan head takes to cross the track, and how far past its end it rests.
const SWEEP_MS: u64 = 1700;
/// How often the field steps. It is decorative, and an open slider should not cost a redraw for
/// every display frame.
const FIELD_STEP_MS: u64 = 40;

/// How dense a cell is: sparse at the track's start and packed toward the thumb (`x`, 0–1),
/// shaken by the cell's own `noise` (0–1) and lifted by the scan head passing over it (`scan`,
/// 0–1).
pub fn field_density(x: f32, noise: f32, scan: f32) -> f32 {
    (0.1 + 0.62 * x + (noise - 0.5) * 0.35 + scan * 0.6).clamp(0., 1.)
}

/// The glyph for a density, from the ramp.
pub fn glyph_for(density: f32) -> char {
    GLYPHS[(density.clamp(0., 1.) * (GLYPHS.len() - 1) as f32).round() as usize]
}

/// Where the scan head is, in columns: it sweeps past the last one, then rests off the track.
pub fn scan_head(elapsed: u64, columns: usize) -> f32 {
    ((elapsed as f32 / SWEEP_MS as f32) % 1.25) * columns as f32
}

/// How close a column is to the head (0–1): a soft bump a few columns wide.
pub fn scan_closeness(column: f32, head: f32) -> f32 {
    (-((column - head).powi(2)) / 5.).exp()
}

/// A colour's place along the prism, `t` running 0→1 across the stops and bouncing back at each
/// end, so a drifting offset never jumps from the last stop to the first.
pub fn bounced(t: f32) -> f32 {
    let wrapped = t.rem_euclid(2.);
    if wrapped <= 1. { wrapped } else { 2. - wrapped }
}

/// One column of the field: what it shows, where its colour sits along the prism, how close the
/// scan head is, and how opaque it is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FieldCell {
    pub glyph: char,
    pub along: f32,
    pub near: f32,
    pub alpha: f32,
    /// A column still waiting for the entrance to reach it: drawn in the glow, not the prism.
    pub flood: bool,
}

/// A flood glyph for a column, changing with the field's step seed.
fn flood_glyph(column: usize, seed: u32) -> char {
    let mut value = seed ^ (column as u32).wrapping_mul(0x9e37_79b9);
    value ^= value >> 15;
    value = value.wrapping_mul(0x85eb_ca6b);
    value ^= value >> 13;
    FLOOD[(value % FLOOD.len() as u32) as usize]
}

/// The field `elapsed` milliseconds after it appeared. Under Reduce Motion it is one still frame:
/// every column resolved, the head parked at seven tenths.
pub fn field_frame(elapsed: u64, columns: usize, noise: &[f32], seed: u32, still: bool) -> Vec<FieldCell> {
    let head = if still { columns as f32 * 0.7 } else { scan_head(elapsed, columns) };
    let reveal = if still { 1. } else { (elapsed as f32 / ENTRANCE_MS as f32).min(1.) };
    (0..columns)
        .map(|column| {
            let x = column as f32 / columns.max(1) as f32;
            if x > reveal {
                return FieldCell { glyph: flood_glyph(column, seed), along: 0., near: 1., alpha: 0.95, flood: true };
            }
            let near = scan_closeness(column as f32, head);
            let density = field_density(x, noise.get(column).copied().unwrap_or(0.5), near);
            FieldCell {
                glyph: glyph_for(density),
                along: bounced(x + elapsed as f32 * DRIFT_PER_MS),
                near,
                alpha: 0.5 + 0.5 * (near + x * 0.4).min(1.),
                flood: false,
            }
        })
        .collect()
}

/// `amount` of `to` over `from`.
fn mix(from: Hsla, to: Hsla, amount: f32) -> Hsla {
    from.blend(to.opacity(amount.clamp(0., 1.)))
}

/// Paints the field's cells across the track, one monospace glyph per column at the font's own
/// advance, so the grid stays even.
fn paint_field(cells: &[FieldCell], bounds: Bounds<Pixels>, theme: &Theme, window: &mut Window, cx: &mut App) {
    let font = font(MONO_FONT);
    let font_size = px(FIELD_TEXT);
    let text: String = cells.iter().map(|cell| cell.glyph).collect();
    let runs: Vec<TextRun> = cells
        .iter()
        .map(|cell| TextRun {
            len: cell.glyph.len_utf8(),
            font: font.clone(),
            color: if cell.flood {
                theme.ultra_glow
            } else {
                mix(theme.ultra_at(cell.along), theme.ultra_glow, cell.near * 0.8)
            }
            .opacity(cell.alpha),
            ..TextRun::default()
        })
        .collect();
    let shaped = window.text_system().shape_line(text.into(), font_size, &runs, None);
    let origin = bounds.origin + point(px(FIELD_LEFT), px(0.));
    let _ = shaped.paint(origin, bounds.size.height, TextAlign::Left, None, window, cx);
}

/// The field's clock and its columns' noise, kept between frames while the slider is open at
/// Ultra.
struct Field {
    since: Instant,
    noise: Vec<f32>,
    seed: u32,
    rolled_at: u64,
    waiting: bool,
}

impl Field {
    fn new(columns: usize) -> Self {
        let mut seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(7, |since| since.subsec_nanos()) | 1;
        let noise = (0..columns).map(|_| random(&mut seed)).collect();
        Self { since: Instant::now(), noise, seed, rolled_at: 0, waiting: false }
    }

    /// Keeps the noise in step with a track that has been resized.
    fn fit(&mut self, columns: usize) {
        if self.noise.len() != columns {
            self.noise = (0..columns).map(|_| random(&mut self.seed)).collect();
        }
    }

    /// Re-rolls a share of the columns, as the field does every [`REROLL_MS`].
    fn roll(&mut self, elapsed: u64) {
        self.rolled_at = elapsed;
        for value in &mut self.noise {
            if random(&mut self.seed) < REROLL_SHARE {
                *value = random(&mut self.seed);
            }
        }
    }
}

/// A small xorshift: the field only has to look random.
fn random(seed: &mut u32) -> f32 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 17;
    *seed ^= *seed << 5;
    (*seed % 1000) as f32 / 1000.
}

/// The reasoning slider's fill at Ultra: a strip of monospace glyphs, sparse at the track's start
/// and packed towards the thumb, its cells re-rolling, a bright scan head sweeping through, in
/// the prism running cyan to peach. Version 2's `UltraGlyphField`, ported.
///
/// It steps rather than drawing every display frame, so an open slider costs twenty-five redraws
/// a second instead of sixty. Under Reduce Motion it paints one still frame, the head parked.
#[derive(IntoElement)]
pub struct UltraField {
    id: ElementId,
    /// The whole track's width: the field is drawn across it and the fill's edge reveals it.
    width: Pixels,
    height: Pixels,
}

impl UltraField {
    pub fn new(id: impl Into<ElementId>, width: Pixels, height: Pixels) -> Self {
        Self { id: id.into(), width, height }
    }
}

impl RenderOnce for UltraField {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let still = cx.reduce_motion();
        let font = font(MONO_FONT);
        let font_size = px(FIELD_TEXT);
        let font_id = window.text_system().resolve_font(&font);
        let advance = window.text_system().advance(font_id, font_size, 'm').map_or(6.6, |size| f32::from(size.width)).max(1.);
        let columns = (((f32::from(self.width) - FIELD_LEFT - THUMB_ROOM) / advance).floor().max(0.) as usize) + 1;
        let field = window.use_keyed_state(self.id.clone(), cx, |_, _| Field::new(columns));
        let now = Instant::now();
        let (cells, elapsed) = field.update(cx, |field, _| {
            field.fit(columns);
            let elapsed = now.saturating_duration_since(field.since).as_millis() as u64;
            if !still && elapsed.saturating_sub(field.rolled_at) >= REROLL_MS {
                field.roll(elapsed);
            }
            (field_frame(elapsed, columns, &field.noise, field.seed, still), elapsed)
        });
        if !still && !field.read(cx).waiting {
            field.update(cx, |field, _| field.waiting = true);
            let wait = Duration::from_millis(FIELD_STEP_MS - elapsed % FIELD_STEP_MS);
            let field = field.clone();
            window
                .spawn(cx, async move |cx| {
                    cx.background_executor().timer(wait).await;
                    field.update(cx, |field, cx| {
                        field.waiting = false;
                        cx.notify();
                    });
                })
                .detach();
        }
        canvas(|_, _, _| {}, move |bounds, _, window, cx| paint_field(&cells, bounds, &theme, window, cx))
            .absolute()
            .left_0()
            .top_0()
            .w(self.width)
            .h(self.height)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn brightest(frame: &[f32; 9]) -> usize {
        (0..9).fold(0, |best, cell| if frame[cell] > frame[best] { cell } else { best })
    }

    fn lit(frame: &[f32; 9]) -> Vec<usize> {
        (0..9).filter(|&cell| frame[cell] == 1.).collect()
    }

    #[test]
    fn the_orbit_walks_round_the_ring_in_order_with_the_core_lit() {
        for step in 0..RING.len() * 2 {
            let frame = mark_frame(step as u64 * STEP_MS + 1);
            assert_eq!(brightest(&frame), RING[step % RING.len()]);
            assert!(frame[4] > 0.8);
        }
    }

    #[test]
    fn two_fading_beads_trail_the_head() {
        let frame = mark_frame(3 * STEP_MS + 1);
        assert_eq!(frame[RING[3]], 1.);
        assert!(frame[RING[2]] < 1.);
        assert!(frame[RING[1]] < frame[RING[2]]);
        assert!(frame[RING[0]] < frame[RING[1]]);
    }

    #[test]
    fn it_flashes_a_plus_flips_to_a_cross_then_settles() {
        let orbit = RING.len() as u64 * 2 * STEP_MS;
        assert_eq!(lit(&mark_frame(orbit + 10)), vec![1, 3, 4, 5, 7]);
        assert_eq!(lit(&mark_frame(orbit + 370)), vec![0, 2, 4, 6, 8]);
        assert_eq!(mark_frame(orbit + 800), SETTLED);
    }

    #[test]
    fn the_cycle_repeats() {
        assert_eq!(mark_frame(CYCLE_MS + 1), mark_frame(1));
    }

    #[test]
    fn it_settles_on_a_bright_plus_over_dimmer_corners() {
        assert_eq!(SETTLED[4], 1.);
        for edge in [1, 3, 5, 7] {
            assert!(SETTLED[edge] > SETTLED[0]);
        }
    }

    #[test]
    fn a_live_mark_sleeps_until_its_frame_changes() {
        for elapsed in (0..CYCLE_MS * 2).step_by(7) {
            let holds = frame_holds(elapsed);
            assert!(holds >= 1);
            assert_eq!(mark_frame(elapsed), mark_frame(elapsed + holds - 1), "at {elapsed}");
        }
        // Through the hold it sleeps for the whole of it.
        let hold_start = ORBIT_MS + PLUS_MS + CROSS_MS;
        assert_eq!(frame_holds(hold_start), HOLD_MS);
    }

    #[test]
    fn the_pop_ends_at_rest() {
        assert_eq!(arrival(1.), (1., 1.));
        assert!(arrival(0.6).0 > 1.);
        assert_eq!(arrival(0.).1, 0.);
    }

    #[test]
    fn scramble_shows_noise_first_and_the_label_once_done_keeping_spaces() {
        let start = scramble("Ultra Plan", 0., || 0.);
        assert_eq!(start.chars().count(), "Ultra Plan".chars().count());
        assert_eq!(start.chars().nth(5), Some(' '));
        assert!(start.chars().filter(|c| *c != ' ').all(|c| NOISE.contains(c)));
        assert_eq!(scramble("Ultra Plan", 1., || 0.5), "Ultra Plan");
    }

    #[test]
    fn scramble_resolves_from_the_left() {
        let halfway = scramble("Ultra", 0.5, || 0.);
        assert!(halfway.starts_with("Ul"));
        assert!(halfway.ends_with(NOISE.chars().next().unwrap()));
    }

    #[test]
    fn the_field_maps_density_onto_the_ramp_and_clamps_it() {
        assert_eq!(glyph_for(-1.), GLYPHS[0]);
        assert_eq!(glyph_for(0.), ' ');
        assert_eq!(glyph_for(1.), '@');
        assert_eq!(glyph_for(4.), '@');
    }

    #[test]
    fn the_field_thickens_toward_the_thumb_and_under_the_scan_head() {
        assert!(field_density(0.9, 0.5, 0.) > field_density(0.1, 0.5, 0.));
        assert!(field_density(0.4, 0.5, 1.) > field_density(0.4, 0.5, 0.));
    }

    #[test]
    fn the_scan_head_sweeps_across_the_track_and_rests_past_its_end() {
        assert_eq!(scan_head(0, 40), 0.);
        assert!((scan_head(SWEEP_MS / 2, 40) - 20.).abs() < 0.001);
        assert!(scan_head(SWEEP_MS * 11 / 10, 40) > 40.);
        assert_eq!(scan_closeness(10., 10.), 1.);
        assert!(scan_closeness(20., 10.) < 0.01);
    }

    #[test]
    fn the_spectrum_bounces_back_instead_of_jumping() {
        assert_eq!(bounced(0.), 0.);
        assert_eq!(bounced(0.5), 0.5);
        assert_eq!(bounced(1.), 1.);
        assert_eq!(bounced(1.5), 0.5);
        assert_eq!(bounced(2.), 0.);
        assert_eq!(bounced(-0.5), 0.5);
    }

    #[test]
    fn the_entrance_floods_from_the_left_then_resolves() {
        let noise = [0.5; 20];
        let start = field_frame(0, 20, &noise, 1, false);
        assert!(!start[0].flood, "the first column resolves at once");
        assert!(start.iter().skip(1).all(|cell| cell.flood));
        let halfway = field_frame(ENTRANCE_MS / 2, 20, &noise, 1, false);
        assert!(!halfway[9].flood);
        assert!(halfway[11].flood);
        let done = field_frame(ENTRANCE_MS, 20, &noise, 1, false);
        assert!(done.iter().all(|cell| !cell.flood));
    }

    #[test]
    fn the_still_field_is_resolved_with_the_head_parked() {
        let noise = [0.5; 20];
        let still = field_frame(0, 20, &noise, 1, true);
        assert!(still.iter().all(|cell| !cell.flood));
        assert!(still[14].near > 0.9, "the head rests at seven tenths");
        assert!(still[0].near < 0.01);
    }

    #[test]
    fn the_field_is_sparse_at_the_start_and_packed_at_the_end() {
        let noise = [0.5; 20];
        let cells = field_frame(ENTRANCE_MS, 20, &noise, 1, false);
        let rank = |glyph: char| GLYPHS.iter().position(|candidate| *candidate == glyph).unwrap_or(0);
        assert!(rank(cells[19].glyph) > rank(cells[0].glyph));
    }

    #[test]
    fn split_span_tiles_the_width_on_device_pixels() {
        let spans = split_span(px(12.5), px(695.5), PRISM_SLICES, 2.);
        assert_eq!(spans.len(), PRISM_SLICES);
        assert_eq!(spans.first().unwrap().0, px(12.5));
        assert_eq!(spans.last().unwrap().1, px(695.5));
        for pair in spans.windows(2) {
            assert_eq!(pair[0].1, pair[1].0, "contiguous with no gap or overlap");
        }
        for &(a, b) in &spans[1..spans.len() - 1] {
            for edge in [a, b] {
                assert_eq!(f32::from(edge) * 2., (f32::from(edge) * 2.).round(), "aligned to 2x pixel grid");
            }
        }
    }

    #[test]
    fn split_for_cutout_partitions_spans_without_gaps_or_overlap() {
        let cut = Some((px(100.), px(260.)));
        assert_eq!(split_for_cutout(px(20.), px(80.), cut), vec![(px(20.), px(80.), false)]);
        assert_eq!(split_for_cutout(px(120.), px(200.), cut), vec![(px(120.), px(200.), true)]);
        assert_eq!(
            split_for_cutout(px(80.), px(140.), cut),
            vec![(px(80.), px(100.), false), (px(100.), px(140.), true)]
        );
        assert_eq!(
            split_for_cutout(px(60.), px(300.), cut),
            vec![(px(60.), px(100.), false), (px(100.), px(260.), true), (px(260.), px(300.), false)]
        );
    }

    #[test]
    fn prism_phase_rests_under_reduce_motion_and_cycles_smoothly() {
        assert_eq!(prism_phase(0, true), 0.);
        assert_eq!(prism_phase(5_432, true), 0.);
        assert_eq!(prism_phase(0, false), 0.);
        assert!((prism_phase(PRISM_CYCLE_MS / 2, false) - std::f32::consts::PI).abs() < 1e-5);
        assert_eq!(prism_phase(PRISM_CYCLE_MS, false), 0.);
    }

    #[test]
    fn prism_along_starts_cyan_to_peach_and_rotates_continuously() {
        let card = Bounds::new(point(px(0.), px(0.)), gpui::size(px(680.), px(100.)));
        // At rest (phase 0): left is cyan (0), top/bottom center is orchid (0.5), right is peach (1).
        assert!(prism_along(0., 50., card, 0.) < 1e-5);
        assert!((prism_along(340., 0., card, 0.) - 0.5).abs() < 1e-5);
        assert!((prism_along(680., 50., card, 0.) - 1.).abs() < 1e-5);
        // Quarter turn clockwise: top shifts to cyan (0), bottom shifts to peach (1), sides orchid (0.5).
        let quarter = std::f32::consts::FRAC_PI_2;
        assert!(prism_along(340., 0., card, quarter) < 1e-5);
        assert!((prism_along(340., 100., card, quarter) - 1.).abs() < 1e-5);
        assert!((prism_along(0., 50., card, quarter) - 0.5).abs() < 1e-5);
        // Half turn swaps left and right seamlessly.
        assert!((prism_along(0., 50., card, std::f32::consts::PI) - 1.).abs() < 1e-5);
        assert!(prism_along(680., 50., card, std::f32::consts::PI) < 1e-5);
        // Tab above the card evaluates smoothly in the same 2D field.
        let junction = prism_along(20., 0., card, 0.4);
        let tab_wall = prism_along(20., -1., card, 0.4);
        assert!((junction - tab_wall).abs() < 0.02, "continuous across the card-to-tab join");
    }

    #[test]
    fn split_shadow_axis_always_intersects_the_shadow_bounds_and_covers_the_margin() {
        let tiles = split_shadow_axis(px(100.), px(400.), 84., 12, 2.);
        assert_eq!(tiles.len(), 12);
        assert_eq!(tiles.first().unwrap().0, px(16.));
        assert_eq!(tiles.last().unwrap().1, px(484.));
        for &(a, b, sample) in &tiles {
            assert!(b > px(100.) && a < px(400.), "tile {a:?}..{b:?} must intersect [100..400]");
            assert!((100. ..=400.).contains(&sample), "sample {sample} stays on the border");
        }
        for pair in tiles.windows(2) {
            assert_eq!(pair[0].1, pair[1].0, "contiguous with no gap or overlap");
        }
    }

    #[test]
    fn corner_arc_y_curves_onto_corners_and_stays_flat_between() {
        assert_eq!(corner_arc_y(300., 0., 680., 10., 19.5, true), 10.);
        assert!((corner_arc_y(0., 0., 680., 10., 19.5, true) - 29.5).abs() < 1e-4);
        assert!((corner_arc_y(680., 0., 680., 110., 19.5, false) - 90.5).abs() < 1e-4);
    }
}
