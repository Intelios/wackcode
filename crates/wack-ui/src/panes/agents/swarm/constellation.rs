//! The coordinator stays at the centre. Dotted spokes show membership. A new post
//! lights only its addressed links, once. Paint dots as quads, never a path per frame.
use super::*;
use gpui::{Animation, AnimationExt, Bounds, point, size};

type Slot = (f32, f32);
const HUB: Slot = (0.5, 0.5);
const HEIGHT: f32 = 232.;
const SLOTS: [Slot; 8] = [(0.17, 0.19), (0.83, 0.19), (0.17, 0.81), (0.83, 0.81), (0.5, 0.14), (0.5, 0.81), (0.17, 0.5), (0.83, 0.5)];

fn position(i: usize, n: usize) -> Slot {
    match (n, i) {
        (1, _) => (0.83, 0.5),
        (2, 0) => (0.17, 0.5),
        (2, _) => (0.83, 0.5),
        (3, 2) => (0.5, 0.81),
        _ => SLOTS[i],
    }
}

fn links(spokes: Vec<Slot>, routes: Vec<(Slot, Slot)>, ink: Hsla, light: Hsla, t: f32) -> impl IntoElement {
    gpui::canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            let width = f32::from(bounds.size.width);
            let xy = |(x, y): Slot| (x * width, y * HEIGHT);
            let mut dot = |x, y, r, colour| {
                let at = bounds.origin + point(px(x - r), px(y - r));
                window.paint_quad(gpui::fill(Bounds::new(at, size(px(2. * r), px(2. * r))), colour).corner_radii(px(r)));
            };
            for (a, b, hot) in spokes.iter().map(|&s| (HUB, s, false)).chain(routes.iter().map(|&(a, b)| (a, b, true))) {
                let (x, y) = xy(a);
                let (u, v) = xy(b);
                let len = (u - x).hypot(v - y);
                if len < 46. {
                    continue;
                }
                // Bend peer traffic clear of the coordinator. Keep the same curve in reverse.
                let bend = if !hot || a == HUB || b == HUB {
                    0.
                } else if (a.1 + b.1 - 1.).abs() < 0.05 && (a.0 + b.0 - 1.).abs() < 0.05 {
                    -66.
                } else if a.1 + b.1 < 1. {
                    -23.
                } else {
                    23.
                };
                let along = |p: f32| {
                    let offset = bend * (p * std::f32::consts::PI).sin();
                    if a.0 == b.0 { (x + offset, y + (v - y) * p) } else { (x + (u - x) * p, y + (v - y) * p + offset) }
                };
                let n = (len / 7.).ceil() as usize;
                for k in 1..n {
                    let (dx, dy) = along(k as f32 / n as f32);
                    if std::iter::once(&HUB).chain(&spokes).any(|&s| {
                        let (cx, cy) = xy(s);
                        (dx - cx).hypot(dy - cy) < 23. || ((dx - cx).abs() < 46. && (21. ..42.).contains(&(dy - cy)))
                    }) {
                        continue;
                    }
                    dot(dx, dy, if hot { 1.65 } else { 1.2 }, if hot { light } else { ink });
                }
                if hot && t < 1. {
                    for i in 0..4 {
                        let p = t - i as f32 * 0.035;
                        if p > 0. {
                            let (x, y) = along(p);
                            dot(x, y, 3.6 - i as f32 * 0.7, light);
                        }
                    }
                }
            }
        },
    )
    .absolute()
    .inset_0()
}

pub(super) fn map(b: &Board, list: &[AgentInfo], t: &Theme, cx: &mut Context<AgentsPane>) -> AnyElement {
    let live = b.phase == Phase::Live;
    let still = cx.reduce_motion() || !live;
    let peers: Vec<_> = b.members.iter().filter(|m| m.name != "coordinator").collect();
    let overflow = peers.len() > SLOTS.len();
    let limit = if overflow { SLOTS.len() - 1 } else { peers.len() };
    let mut nodes: Vec<_> = peers.iter().take(limit).enumerate().map(|(i, &m)| (m, position(i, peers.len()))).collect();
    let spokes: Vec<_> = nodes.iter().map(|(_, s)| *s).collect();
    if let Some(lead) = b.members.iter().find(|m| m.name == "coordinator") {
        nodes.push((lead, HUB));
    }
    let find = |name: &str| nodes.iter().find(|(m, _)| m.name == name).map(|(_, s)| *s);
    let mut routes = Vec::new();
    if let Some(post) = b.posts.last()
        && let Some(start) = find(&post.from)
    {
        for end in post.to.iter().filter_map(|a| find(a)) {
            if end != start {
                routes.push((start, end));
            }
        }
    }
    let ink = t.border_strong;
    let light = t.accent_text;
    let moving = !still && !routes.is_empty();
    let paint = move |time| links(spokes.clone(), routes.clone(), ink, light, time);
    let paths = if moving {
        paint(0.)
            .with_animation(
                SharedString::from(format!("post-{}-{}", b.key, b.posts.len())),
                Animation::new(std::time::Duration::from_millis(1250)),
                move |_, time| paint(time),
            )
            .into_any_element()
    } else {
        paint(1.).into_any_element()
    };
    let mut sky = div().relative().w_full().h(px(HEIGHT)).flex_none().child(paths);
    let slot = |(x, y): Slot| {
        div().absolute().left(relative(x - 0.16)).top(px(y * HEIGHT - 22.)).w(relative(0.32)).flex().flex_col().items_center().gap(px(4.))
    };
    for (member, pos) in nodes {
        let hub = pos == HUB;
        let name = member.name.clone();
        let info = list.iter().find(|a| Some(&a.id) == member.id.as_ref());
        let (status, failed) = member_status(&b.phase, member, info.map(|a| &a.status));
        let active = live && member.working && !failed && !matches!(info.map(|a| &a.status), Some(Status::Queued | Status::Stopped { .. }));
        let idn = identity(b, &name, t);
        let label_colour = if failed {
            t.danger
        } else if active {
            if hub { t.accent_text } else { idn.ink }
        } else {
            t.text
        };
        let label = if hub { "Coordinator".to_string() } else { format!("@{name}") };
        let id = info.map(|a| a.id.clone());
        let mut face = div().relative().size(px(40.)).rounded_full().border_1().flex().items_center().justify_center();
        let glyph_ink = if hub {
            face = face.bg(t.accent_fill()).border_color(if active { t.accent_text } else { t.accent_line });
            t.on_accent
        } else if failed {
            face = face.bg(Hsla { a: 0.12, ..t.danger }).border_color(Hsla { a: 0.44, ..t.danger });
            t.danger
        } else if active {
            face = face.bg(idn.wash).border_color(idn.edge);
            idn.ink
        } else {
            face = face.bg(t.surface).border_color(t.border_strong);
            idn.ink
        };
        let face = face.child(idn.glyph.view(px(if hub { 23. } else { 18. }), glyph_ink));
        let label_row = div()
            .flex()
            .items_center()
            .justify_center()
            .gap(px(4.))
            .max_w_full()
            .child(div().min_w_0().truncate().typography(Type::Small).text_color(label_colour).child(label))
            .when(active, |d| {
                d.child(crate::motion::breathing(
                    SharedString::from(format!("node-live-{name}")),
                    div().flex_none().size(px(6.)).rounded_full().bg(if hub { t.accent_text } else { idn.ink }),
                    still,
                ))
            });
        sky = sky.child(
            slot(pos)
                .id(SharedString::from(format!("node-{name}")))
                .cursor_pointer()
                .rounded(px(14.))
                .hover(|d| d.bg(t.hover))
                .tooltip(tip(format!("@{name} · {status} · {}", member.brief)))
                .on_click(cx.listener(move |pane, _, _, cx| {
                    if let Some(id) = &id {
                        pane.select(id.clone(), cx);
                    } else {
                        pane.board.members = false;
                        pane.board.filter = Some(name.clone());
                        cx.notify();
                    }
                }))
                .child(face)
                .child(label_row)
                .tag("swarm-node"),
        );
    }
    if overflow {
        sky = sky.child(
            slot(SLOTS[limit])
                .id("more-members")
                .cursor_pointer()
                .on_click(cx.listener(|pane, _, _, cx| {
                    pane.board.members = true;
                    cx.notify();
                }))
                .child(
                    div()
                        .rounded_full()
                        .p(px(10.))
                        .bg(t.hover)
                        .typography(Type::UiStrong)
                        .text_color(light)
                        .child(format!("+{}", peers.len() - limit)),
                ),
        );
    }
    sky.tag("constellation").into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn all_visible_seats_clear_the_hub_and_each_other_in_a_narrow_pane() {
        for n in 1..=SLOTS.len() {
            let mut placed = vec![HUB];
            for i in 0..n {
                let (x, y) = position(i, n);
                for &(u, v) in &placed {
                    assert!((x - u).abs() * 280. >= 88. || (y - v).abs() * HEIGHT >= 60.);
                }
                placed.push((x, y));
            }
        }
    }
}
