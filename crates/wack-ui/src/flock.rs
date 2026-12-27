//! The working mark: a flock of nine dots in the accent, beside whatever the agent is doing now.
//!
//! It never stops moving and never jumps. The flock holds a figure for a beat while that figure
//! moves, then swirls into the next: each dot travels from its place in one to its place in the
//! other while the whole flock turns about its middle, most at mid-way, so the change reads as a
//! gust rather than a slide.
//!
//! The figures ([`FIGURES`]) come in families: flat figures turning (a spark breathing, a ring
//! chasing its tail, a little galaxy, a ripple, three trios spinning on their corners); solids
//! tumbling in depth, their near dots larger and brighter (a prism, a cube, a helix); snakes
//! tracing a path head first (a figure eight, a star, a clover, a knot); grids and frames keeping
//! a rhythm (a lattice, a ticking box, an equaliser, a hexagon); and orbits and small lives (an
//! atom, a clock, a coil, a swarm of fireflies).
//!
//! Every figure moves in whole turns of the cycle: speeds are written in turns per [`BEAT`] and
//! [`spin`] rounds each to a whole number of turns per [`CYCLE`], so the last swirl lands exactly
//! where the first figure starts and the loop has no seam, however many figures there are.
//!
//! Each mark flies its own tour: which figure it starts on and the order of the rest are shuffled
//! per mark ([`Tour`]), seeded afresh each launch, so the agent never opens with the same figure
//! every time. A mark keeps its tour while it lives (its key seeds it), so redrawing never jumps.
//!
//! Positions are pure ([`dots`]), so the continuity is tested here; [`mark`] paints them, and
//! [`FlockSheet`] lays every figure out for the gallery. With Reduce Motion the flock holds still
//! as the spark.

use std::f32::consts::{PI, TAU};
use std::time::Duration;

use gpui::{
    AnyElement, Bounds, Context, Hsla, IntoElement, ParentElement, Pixels, Render, SharedString,
    Styled, Window, div, point, px, size,
};

use crate::{
    motion,
    tags,
    theme::Theme,
    typography::{Type, Typography},
};

/// How many dots fly.
pub const DOTS: usize = 9;
/// How long the flock holds each figure, and how long it takes to swirl into the next.
const HOLD: f32 = 1.4;
const MORPH: f32 = 0.6;
const SHAPES: usize = FIGURES.len();
/// The whole loop, in seconds.
pub const CYCLE: f32 = SHAPES as f32 * (HOLD + MORPH);
/// The span figures' speeds are written against, in seconds: one turn per beat is a slow turn.
const BEAT: f32 = 12.;
/// The mark's square, in points, and its dots' largest radius: sized to the work log's steps
/// (`Type::Step`), which it leads.
pub const MARK: f32 = 17.;
const DOT: f32 = 1.75;

/// The angular speed of `turns` turns per [`BEAT`], rounded to a whole number of turns per
/// [`CYCLE`] so every figure is back where it started when the loop closes.
fn spin(turns: f32) -> f32 {
    (turns * CYCLE / BEAT).round() * TAU / CYCLE
}

/// A dot: where it is in the unit disc, how big against the largest, and how lit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Dot {
    pub x: f32,
    pub y: f32,
    pub size: f32,
    pub light: f32,
}

/// A figure the flock can hold: its name, and where its dot `i` is at a time in seconds.
pub struct Figure {
    pub name: &'static str,
    at: fn(usize, f32) -> Dot,
}

/// Every figure, the spark first: the still mark and the plain tour open on it.
pub const FIGURES: &[Figure] = &[
    Figure { name: "Spark", at: spark },
    Figure { name: "Ring", at: ring },
    Figure { name: "Pinwheel", at: pinwheel },
    Figure { name: "Ripple", at: ripple },
    Figure { name: "Figure eight", at: figure_eight },
    Figure { name: "Trefoil", at: trefoil },
    Figure { name: "Prism", at: prism },
    Figure { name: "Cube", at: cube },
    Figure { name: "Helix", at: helix },
    Figure { name: "Star", at: star },
    Figure { name: "Clover", at: clover },
    Figure { name: "Knot", at: knot },
    Figure { name: "Lattice", at: lattice },
    Figure { name: "Box", at: ticking_box },
    Figure { name: "Equaliser", at: equaliser },
    Figure { name: "Hexagon", at: hexagon },
    Figure { name: "Atom", at: atom },
    Figure { name: "Clock", at: clock },
    Figure { name: "Coil", at: coil },
    Figure { name: "Swarm", at: swarm },
];

/// A snake's dot `i`, as (size, light): the head first, largest and brightest, the tail fading.
fn snake(i: usize) -> (f32, f32) {
    let k = i as f32;
    (0.85 - 0.04 * k, 1. - 0.075 * k)
}

/// How near a dot at depth `z` (−1 farthest, 1 nearest) sits, from 0 to 1.
fn near(z: f32) -> f32 {
    (0.5 + 0.5 * z).clamp(0., 1.)
}

/// `(x, y)` turned by `angle` about the middle.
fn turned(x: f32, y: f32, angle: f32) -> (f32, f32) {
    let (sin, cos) = angle.sin_cos();
    (x * cos - y * sin, x * sin + y * cos)
}

/// The spark: one at the heart, eight round it on four axes, long and short by turns, turning
/// slowly and breathing.
fn spark(i: usize, time: f32) -> Dot {
    if i == 0 {
        return Dot { x: 0., y: 0., size: 1., light: 1. };
    }
    let angle = (i as f32 - 1.) * TAU / 8. + time * spin(1.) - PI / 2.;
    let long = i % 2 == 1;
    let radius = if long { 0.98 } else { 0.56 } + 0.06 * (time * spin(6.)).sin();
    Dot { x: radius * angle.cos(), y: radius * angle.sin(), size: if long { 0.8 } else { 0.62 }, light: if long { 1. } else { 0.7 } }
}

/// The ring: a comet chasing its own tail, brightest at its head.
fn ring(i: usize, time: f32) -> Dot {
    let along = i as f32 / (DOTS - 1) as f32;
    let angle = i as f32 * TAU / DOTS as f32 + time * spin(4.);
    Dot { x: 0.86 * angle.cos(), y: 0.86 * angle.sin(), size: 0.5 + 0.5 * along, light: 0.25 + 0.75 * along }
}

/// The pinwheel: three curved arms of three, turning.
fn pinwheel(i: usize, time: f32) -> Dot {
    let (arm, step) = ((i % 3) as f32, (i / 3) as f32);
    let radius = 0.34 + 0.31 * step;
    let angle = arm * TAU / 3. + step * 0.6 + time * spin(3.);
    Dot { x: radius * angle.cos(), y: radius * angle.sin(), size: 0.6 + 0.2 * step, light: 0.55 + 0.225 * step }
}

/// The ripple: a line, a wave running along it, the crests lit.
fn ripple(i: usize, time: f32) -> Dot {
    let x = -0.94 + 1.88 * i as f32 / (DOTS - 1) as f32;
    let phase = x * 2.6 - time * spin(8.);
    Dot { x, y: 0.42 * phase.sin(), size: 0.7, light: 0.55 + 0.45 * (0.5 + 0.5 * phase.cos()) }
}

/// The figure eight: a snake chasing round two loops, its head first and brightest.
fn figure_eight(i: usize, time: f32) -> Dot {
    let angle = time * spin(4.) - i as f32 * 0.3;
    let (size, light) = snake(i);
    Dot { x: 0.94 * angle.sin(), y: 0.94 * angle.sin() * angle.cos(), size, light }
}

/// The trefoil: three trios, each spinning on its corner while the three turn round.
fn trefoil(i: usize, time: f32) -> Dot {
    let (corner, within) = ((i % 3) as f32, (i / 3) as f32);
    let round = corner * TAU / 3. + time * spin(1.) - PI / 2.;
    let twirl = within * TAU / 3. + time * spin(5.);
    Dot { x: 0.56 * round.cos() + 0.32 * twirl.cos(), y: 0.56 * round.sin() + 0.32 * twirl.sin(), size: 0.7, light: 0.6 + 0.2 * within }
}

/// The prism: a triangle of nine, three at the corners and two along each edge, turning slowly
/// while it tumbles about its upright axis, its near side larger and brighter.
fn prism(i: usize, time: f32) -> Dot {
    let (edge, along) = ((i / 3) as f32, (i % 3) as f32 / 3.);
    let from = -PI / 2. + edge * TAU / 3. + time * spin(1.);
    let to = from + TAU / 3.;
    let x = from.cos() + (to.cos() - from.cos()) * along;
    let y = from.sin() + (to.sin() - from.sin()) * along;
    let (sin, cos) = (time * spin(2.)).sin_cos();
    let near = near(x * sin);
    let corner = i.is_multiple_of(3);
    Dot { x: 0.95 * x * cos, y: 0.95 * y, size: if corner { 0.68 } else { 0.5 } + 0.3 * near, light: 0.3 + 0.7 * near }
}

/// The cube: a cube's eight corners spinning on a gently rocking tilt, a dim dot at its heart.
fn cube(i: usize, time: f32) -> Dot {
    if i == 8 {
        return Dot { x: 0., y: 0., size: 0.45, light: 0.45 };
    }
    let corner = |bit: usize| if i & bit == 0 { -1. } else { 1. };
    let (sin, cos) = (time * spin(2.)).sin_cos();
    let (x, z) = (corner(1) * cos + corner(4) * sin, corner(4) * cos - corner(1) * sin);
    let (y, z) = turned(corner(2), z, 0.62 + 0.18 * (time * spin(1.)).sin());
    let near = near(z / 3f32.sqrt());
    Dot { x: 0.56 * x, y: 0.56 * y, size: 0.45 + 0.45 * near, light: 0.3 + 0.7 * near }
}

/// The helix: two strands twisting along a line, a dot of each by turns, the front strand lit.
fn helix(i: usize, time: f32) -> Dot {
    let x = -0.88 + 1.76 * i as f32 / (DOTS - 1) as f32;
    let phase = x * 2.2 - time * spin(6.) + (i % 2) as f32 * PI;
    let near = near(phase.cos());
    Dot { x, y: 0.46 * phase.sin(), size: 0.45 + 0.45 * near, light: 0.3 + 0.7 * near }
}

/// The star: a snake tracing a five-pointed star, turning sharp at every point.
fn star(i: usize, time: f32) -> Dot {
    let point = |n: f32| {
        let angle = -PI / 2. + (n * 2.).rem_euclid(5.) * TAU / 5.;
        (0.95 * angle.cos(), 0.95 * angle.sin())
    };
    let along = time * spin(3.) / TAU * 5. - i as f32 * 0.17;
    let (edge, into) = (along.floor(), along - along.floor());
    let (from, to) = (point(edge), point(edge + 1.));
    let (size, light) = snake(i);
    Dot { x: from.0 + (to.0 - from.0) * into, y: from.1 + (to.1 - from.1) * into, size, light }
}

/// The clover: a snake tracing four petals, each out from the middle and back through it.
fn clover(i: usize, time: f32) -> Dot {
    let angle = time * spin(2.) - i as f32 * 0.15;
    let radius = 0.95 * (2. * angle).cos();
    let (size, light) = snake(i);
    Dot { x: radius * angle.cos(), y: radius * angle.sin(), size, light }
}

/// The knot: a snake tracing a trefoil knot's three crossing loops.
fn knot(i: usize, time: f32) -> Dot {
    let t = time * spin(2.) - i as f32 * 0.22;
    let (size, light) = snake(i);
    Dot { x: 0.31 * (t.sin() + 2. * (2. * t).sin()), y: 0.31 * (t.cos() - 2. * (2. * t).cos()), size, light }
}

/// The lattice: a three-by-three grid turning slowly, a swell running through it corner to
/// corner that lifts and lights each dot it passes.
fn lattice(i: usize, time: f32) -> Dot {
    let (column, row) = ((i % 3) as f32 - 1., (i / 3) as f32 - 1.);
    let swell = 0.5 + 0.5 * ((column + row) * 0.9 - time * spin(6.)).cos();
    let spacing = 0.6 * (1. + 0.1 * swell);
    let (x, y) = turned(column * spacing, row * spacing, time * spin(1.));
    Dot { x, y, size: 0.45 + 0.45 * swell, light: 0.3 + 0.7 * swell }
}

/// The box: a square of eight round a heart, ticking an eighth of a turn at a time (each tick
/// eased in, then held) while a light runs round its edge the other way.
fn ticking_box(i: usize, time: f32) -> Dot {
    if i == 8 {
        return Dot { x: 0., y: 0., size: 0.45, light: 0.5 };
    }
    // Ticks of an eighth of a turn, so a whole number of them fills the cycle.
    let ticks = time * spin(2.) / (TAU / 8.);
    let into = ((ticks - ticks.floor()) / 0.6).min(1.);
    let ticked = (ticks.floor() + into * into * (3. - 2. * into)) * TAU / 8.;
    let home = i as f32 * TAU / 8. + PI / 4.;
    let corner = i.is_multiple_of(2);
    let radius = if corner { 0.96 } else { 0.68 };
    let lit = (home + time * spin(4.)).cos().max(0.).powi(3);
    let angle = home + ticked;
    Dot { x: radius * angle.cos(), y: radius * angle.sin(), size: if corner { 0.75 } else { 0.6 }, light: 0.3 + 0.7 * lit }
}

/// The equaliser: three columns of three standing on a common foot, each stretching and
/// settling out of step with the others, the top dots brightest.
fn equaliser(i: usize, time: f32) -> Dot {
    let (column, row) = (i % 3, (i / 3) as f32);
    let (speed, offset) = [(6., 0.), (9., 2.), (7., 4.)][column];
    let gap = 0.2 + 0.5 * (0.5 + 0.5 * (time * spin(speed) + offset).sin());
    Dot { x: (column as f32 - 1.) * 0.62, y: 0.75 - row * gap, size: 0.7, light: 0.45 + 0.27 * row }
}

/// The hexagon: six turning one way round three that turn the other, the three folding in
/// through the middle and out again the other way up.
fn hexagon(i: usize, time: f32) -> Dot {
    if i < 6 {
        let angle = i as f32 * TAU / 6. - time * spin(1.);
        return Dot { x: 0.92 * angle.cos(), y: 0.92 * angle.sin(), size: 0.55, light: 0.5 };
    }
    let radius = 0.45 * (time * spin(4.)).cos();
    let angle = (i - 6) as f32 * TAU / 3. + time * spin(3.) - PI / 2.;
    Dot { x: radius * angle.cos(), y: radius * angle.sin(), size: 0.85, light: 1. }
}

/// The atom: a nucleus of three, and six electrons in pairs on three tilted orbits, brighter on
/// the near side of each.
fn atom(i: usize, time: f32) -> Dot {
    if i < 3 {
        let angle = i as f32 * TAU / 3. + time * spin(4.);
        return Dot { x: 0.13 * angle.cos(), y: 0.13 * angle.sin(), size: 0.6, light: 0.9 };
    }
    let (orbit, side) = (((i - 3) % 3) as f32, ((i - 3) / 3) as f32);
    let along = time * spin(3.) + side * PI + orbit * 1.1;
    let (x, y) = turned(0.95 * along.cos(), 0.3 * along.sin(), orbit * PI / 3. + time * spin(1.));
    let near = near(along.sin());
    Dot { x, y, size: 0.55 + 0.3 * near, light: 0.4 + 0.6 * near }
}

/// The clock: a long hand of five sweeping past a short hand of three round a centre dot.
fn clock(i: usize, time: f32) -> Dot {
    if i == 0 {
        return Dot { x: 0., y: 0., size: 0.8, light: 1. };
    }
    let (radius, angle, size, light) =
        if i <= 5 { (0.19 * i as f32, time * spin(4.), 0.55, 0.9) } else { (0.18 * (i - 5) as f32, time * spin(1.), 0.7, 0.65) };
    let angle = angle - PI / 2.;
    Dot { x: radius * angle.cos(), y: radius * angle.sin(), size, light }
}

/// The coil: one spiral arm winding tighter and looser as it turns, brightest at its tip.
fn coil(i: usize, time: f32) -> Dot {
    let along = i as f32 / (DOTS - 1) as f32;
    let radius = 0.12 + 0.83 * along;
    let wound = 2.4 + 1.6 * (time * spin(2.)).sin();
    let angle = along * wound + time * spin(2.);
    Dot { x: radius * angle.cos(), y: radius * angle.sin(), size: 0.45 + 0.45 * along, light: 0.35 + 0.65 * along }
}

/// The swarm: nine fireflies, each wheeling on a little circle that rides round a larger one at
/// its own whole-number pace, twinkling as they go.
fn swarm(i: usize, time: f32) -> Dot {
    const PACES: [(f32, f32); DOTS] = [(1., 2.), (2., 1.), (3., 1.), (2., 3.), (1., 3.), (3., 2.), (2., 1.), (3., 2.), (1., 3.)];
    let (wide, small) = PACES[i];
    let k = i as f32;
    let wide = wide * time * spin(2.) + k * 1.7;
    let small = -small * time * spin(3.) + k * 2.9;
    let twinkle = 0.5 + 0.5 * (time * spin((i % 4 + 2) as f32 * 4.) + k).sin();
    Dot {
        x: 0.5 * wide.cos() + 0.38 * small.cos(),
        y: 0.5 * wide.sin() + 0.38 * small.sin(),
        size: 0.55 + 0.25 * twinkle,
        light: 0.35 + 0.65 * twinkle,
    }
}

/// Dot `i` of figure `shape` at `time` seconds into the cycle.
fn shape(shape: usize, i: usize, time: f32) -> Dot {
    (FIGURES[shape].at)(i, time)
}

/// The order a mark flies its figures in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tour([usize; SHAPES]);

impl Tour {
    /// The spark first, then the rest as listed: the still mark's tour.
    pub const PLAIN: Tour = Tour({
        let mut order = [0; SHAPES];
        let mut at = 0;
        while at < SHAPES {
            order[at] = at;
            at += 1;
        }
        order
    });

    /// A shuffled tour from `seed` (a Fisher–Yates shuffle driven by SplitMix64).
    pub fn shuffled(seed: u64) -> Tour {
        let mut state = seed;
        let mut next = || {
            state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        };
        let mut order = Tour::PLAIN.0;
        for last in (1..SHAPES).rev() {
            order.swap(last, (next() % (last as u64 + 1)) as usize);
        }
        Tour(order)
    }

    /// The tour for the mark called `key`: its own, for as long as the app runs.
    fn for_key(key: &str) -> Tour {
        use std::hash::{BuildHasher, Hasher};
        static LAUNCH: std::sync::OnceLock<std::collections::hash_map::RandomState> = std::sync::OnceLock::new();
        let mut hasher = LAUNCH.get_or_init(Default::default).build_hasher();
        hasher.write(key.as_bytes());
        Tour::shuffled(hasher.finish())
    }
}

/// Where every dot is at `time` seconds (any time: the cycle repeats) on the plain tour.
pub fn dots(time: f32) -> [Dot; DOTS] {
    dots_on(Tour::PLAIN, time)
}

/// Where every dot is at `time` seconds, flying the figures in `tour`'s order.
pub fn dots_on(tour: Tour, time: f32) -> [Dot; DOTS] {
    let time = time.rem_euclid(CYCLE);
    let segment = HOLD + MORPH;
    let at = ((time / segment) as usize).min(SHAPES - 1);
    let into = time - at as f32 * segment;
    std::array::from_fn(|i| {
        let here = shape(tour.0[at], i, time);
        if into < HOLD {
            return here;
        }
        let t = ((into - HOLD) / MORPH).clamp(0., 1.);
        let eased = (t * t * t * (t * (t * 6. - 15.) + 10.)).clamp(0., 1.);
        let next = shape(tour.0[(at + 1) % SHAPES], i, time);
        // Exact at both ends; sizes and lights are capped so rounding never lifts one past full.
        let mix = |a: f32, b: f32| a * (1. - eased) + b * eased;
        // The gust: the flock turns about its middle as it changes, not at all at either end.
        let (x, y) = turned(mix(here.x, next.x), mix(here.y, next.y), (PI * eased).sin() * 0.9);
        Dot { x, y, size: mix(here.size, next.size).min(1.), light: mix(here.light, next.light).min(1.) }
    })
}

/// Paints `dots` about the middle of `bounds` at `scale` times the mark's size, each dot's light
/// times `fade`.
fn paint_dots(window: &mut Window, bounds: Bounds<Pixels>, dots: &[Dot; DOTS], colour: Hsla, scale: f32, fade: f32) {
    let middle = bounds.center();
    let reach = (MARK / 2. - DOT) * scale;
    for dot in dots {
        let radius = DOT * dot.size * scale;
        let at = point(middle.x + px(dot.x * reach - radius), middle.y + px(dot.y * reach - radius));
        let circle = Bounds::new(at, size(px(radius * 2.), px(radius * 2.)));
        window.paint_quad(gpui::fill(circle, Hsla { a: colour.a * dot.light * fade, ..colour }).corner_radii(px(radius)));
    }
}

/// The flock at `time` on `tour`, painted in `colour` in a [`MARK`]-point square.
fn painted(tour: Tour, time: f32, colour: Hsla) -> gpui::Canvas<()> {
    gpui::canvas(|_, _, _| (), move |bounds, (), window, _| paint_dots(window, bounds, &dots_on(tour, time), colour, 1., 1.))
        .flex_none()
        .size(px(MARK))
}

/// The board uses the fireflies figure throughout a live swarm.
pub fn swarm_mark(_key: SharedString, colour: Hsla, still: bool) -> AnyElement {
    let frame = move |t: f32| {
        gpui::canvas(|_, _, _| (), move |bounds, (), window, _| {
            let dots = std::array::from_fn(|i| swarm(i, t * CYCLE));
            paint_dots(window, bounds, &dots, colour, 1., 1.);
        })
        .flex_none()
        .size(px(MARK))
        .into_any_element()
    };
    if still {
        return frame(0.);
    }
    motion::paced(
        Duration::from_secs_f32(CYCLE),
        motion::AMBIENT_FAST_MS,
        motion::Inactive::Calm(motion::INACTIVE_WORKING_MS),
        motion::step_delay_ms,
        move |t| frame(t.unwrap_or(0.)),
    )
}

/// The working mark, flocking on its own tour (seeded by `key`); `still` (Reduce Motion) holds
/// it as the spark. Steps on the shared ambient pacemaker (~20 Hz active, ~2 Hz unfocused) rather
/// than waking the window every display refresh.
pub fn mark(key: SharedString, colour: Hsla, still: bool) -> AnyElement {
    if still {
        return painted(Tour::PLAIN, 0., colour).into_any_element();
    }
    let tour = Tour::for_key(&key);
    motion::paced(
        Duration::from_secs_f32(CYCLE),
        motion::AMBIENT_FAST_MS,
        motion::Inactive::Calm(motion::INACTIVE_WORKING_MS),
        motion::step_delay_ms,
        move |t| painted(tour, t.unwrap_or(0.) * CYCLE, colour).into_any_element(),
    )
}

/// The moment of each figure the sheet shows, how large it draws them, and its trail: how many
/// earlier moments fade out behind each, and how far apart they are in seconds.
const SHEET_MOMENT: f32 = 0.9;
const SHEET_SCALE: f32 = 5.;
const TRAIL: usize = 6;
const TRAIL_STEP: f32 = 0.05;

/// Figure `at` at `time`, painted in `colour` at `scale` times the mark's size, with `trail`
/// earlier moments fading out behind it so a still shows which way it moves.
fn figure_still(at: fn(usize, f32) -> Dot, time: f32, colour: Hsla, scale: f32, trail: usize) -> gpui::Canvas<()> {
    gpui::canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            for back in (0..=trail).rev() {
                let fade = if back == 0 { 1. } else { 0.35 * (1. - back as f32 / (trail + 1) as f32) };
                let dots = std::array::from_fn(|i| at(i, time - back as f32 * TRAIL_STEP));
                paint_dots(window, bounds, &dots, colour, scale, fade);
            }
        },
    )
    .flex_none()
    .size(px(MARK * scale))
}

/// The gallery's sheet of every figure the mark flies: each drawn large with its last moments
/// trailing behind it, and beside its name at its real size.
pub struct FlockSheet;

impl Render for FlockSheet {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let mut grid = div().flex().flex_wrap().gap(px(12.));
        for figure in FIGURES {
            grid = grid.child(
                div()
                    .w(px(124.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(10.))
                    .py(px(14.))
                    .rounded(px(16.))
                    .bg(theme.surface)
                    .child(figure_still(figure.at, SHEET_MOMENT, theme.accent, SHEET_SCALE, TRAIL))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(figure_still(figure.at, SHEET_MOMENT, theme.accent, 1., 0))
                            .child(div().typography(Type::Meta).text_color(theme.text_soft).child(figure.name)),
                    ),
            );
        }
        tags::root(
            div()
                .size_full()
                .flex()
                .flex_col()
                .gap(px(24.))
                .p(px(40.))
                .bg(theme.window)
                .text_color(theme.text)
                .child(div().typography(Type::Title).child("The working mark"))
                .child(grid),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apart(a: &[Dot; DOTS], b: &[Dot; DOTS]) -> f32 {
        a.iter().zip(b).map(|(a, b)| ((a.x - b.x).powi(2) + (a.y - b.y).powi(2)).sqrt()).fold(0., f32::max)
    }

    fn figure_at(figure: &Figure, time: f32) -> [Dot; DOTS] {
        std::array::from_fn(|i| (figure.at)(i, time))
    }

    #[test]
    fn the_flock_never_jumps_not_even_where_the_loop_closes() {
        let step = 0.002;
        let mut before = dots(0.);
        let mut time = step;
        while time <= CYCLE + step {
            let now = dots(time);
            // The fastest dot crosses a few units a second; a jump would be a good part of one.
            assert!(apart(&before, &now) < 0.03, "a jump at {time}s");
            before = now;
            time += step;
        }
        assert!(apart(&dots(CYCLE - 1e-4), &dots(0.)) < 1e-2, "the last swirl lands on the first figure");
    }

    #[test]
    fn every_dot_stays_inside_the_mark() {
        let mut time = 0.;
        while time < CYCLE {
            for dot in dots(time) {
                assert!((dot.x * dot.x + dot.y * dot.y).sqrt() <= 1.05, "{dot:?} at {time}s");
                assert!(dot.size > 0. && dot.size <= 1. && dot.light > 0. && dot.light <= 1., "{dot:?} at {time}s");
            }
            time += 0.01;
        }
    }

    #[test]
    fn every_tour_flies_each_shape_once_and_never_jumps() {
        let tours: Vec<Tour> = (0..64).map(Tour::shuffled).collect();
        for tour in &tours {
            let mut seen = tour.0;
            seen.sort_unstable();
            assert_eq!(seen, Tour::PLAIN.0, "{tour:?}");
        }
        let firsts: std::collections::HashSet<usize> = tours.iter().map(|tour| tour.0[0]).collect();
        assert!(firsts.len() >= 4, "tours open on different figures: {firsts:?}");
        for tour in tours.iter().take(8) {
            let step = 0.004;
            let mut before = dots_on(*tour, 0.);
            let mut time = step;
            while time <= CYCLE + step {
                let now = dots_on(*tour, time);
                assert!(apart(&before, &now) < 0.06, "{tour:?} jumps at {time}s");
                before = now;
                time += step;
            }
        }
    }

    #[test]
    fn the_still_mark_is_the_spark() {
        let still = dots(0.);
        assert_eq!((still[0].x, still[0].y), (0., 0.), "a dot at the heart");
        assert!(still[1..].iter().all(|dot| (dot.x * dot.x + dot.y * dot.y).sqrt() > 0.5), "eight round it");
    }

    #[test]
    fn every_figure_closes_its_own_loop() {
        // Any figure can be the one a tour opens on, so each must end the cycle where it began.
        for figure in FIGURES {
            let (start, end) = (figure_at(figure, 0.), figure_at(figure, CYCLE));
            assert!(apart(&start, &end) < 1e-3, "{} does not close: {start:?} then {end:?}", figure.name);
            for (a, b) in start.iter().zip(&end) {
                assert!((a.size - b.size).abs() < 1e-3 && (a.light - b.light).abs() < 1e-3, "{}: {a:?} then {b:?}", figure.name);
            }
        }
    }

    #[test]
    fn every_figure_stays_inside_the_mark_and_lit() {
        for figure in FIGURES {
            let mut time = 0.;
            while time < CYCLE {
                for dot in figure_at(figure, time) {
                    assert!((dot.x * dot.x + dot.y * dot.y).sqrt() <= 1.05, "{}: {dot:?} at {time}s", figure.name);
                    assert!(dot.size > 0. && dot.size <= 1. && dot.light > 0. && dot.light <= 1., "{}: {dot:?} at {time}s", figure.name);
                }
                time += 0.01;
            }
        }
    }

    #[test]
    fn no_figure_piles_up() {
        // At seventeen points, a figure whose dots crowd together reads as a blob.
        for figure in FIGURES {
            let mut time = 0.;
            while time < CYCLE {
                let dots = figure_at(figure, time);
                let widest = dots.iter().flat_map(|a| dots.iter().map(move |b| ((a.x - b.x).powi(2) + (a.y - b.y).powi(2)).sqrt())).fold(0., f32::max);
                assert!(widest >= 0.6, "{} crowds to {widest} at {time}s", figure.name);
                time += 0.05;
            }
        }
    }

    #[test]
    fn figure_names_are_unique() {
        let names: std::collections::HashSet<&str> = FIGURES.iter().map(|figure| figure.name).collect();
        assert_eq!(names.len(), FIGURES.len());
    }
}
