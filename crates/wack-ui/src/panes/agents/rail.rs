//! Transcript navigation. The chat owns every worker, including earlier requests.
//! Only show swarm workers belonging to the board we can return to.
use super::*;
use wack_core::agents::swarm::Board;

pub(super) fn glyph(info: &AgentInfo) -> Icon {
    match info.role.as_str() {
        "explore" => Icon::Search,
        "review" => Icon::Eye,
        "general" => Icon::Code,
        "copy" => Icon::Copy,
        _ => Icon::Duck,
    }
}

impl AgentsPane {
    pub(super) fn rail(&mut self, workers: &[&AgentInfo], selected: &str, board: Option<&Board>, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let mut rail = div()
            .id("agents-list")
            .flex_none()
            .w(px(78.))
            .h_full()
            .border_r_1()
            .border_color(t.border)
            .overflow_y_scroll()
            .track_scroll(&self.rail_scroll)
            .flex()
            .flex_col()
            .p(px(5.))
            .gap(px(4.));
        let changed = self.last_worker.as_deref() != Some(selected);
        if changed {
            if let Some(previous) = self.last_worker.replace(selected.to_owned()) {
                self.drafts.insert(previous, self.field.read(cx).text().to_owned());
            }
            let draft = self.drafts.remove(selected).unwrap_or_default();
            // Reset undo and IME state as well as the visible text when changing recipients.
            self.field.update(cx, |field, cx| field.set_text(&draft, cx));
            self.sent = None;
            self.follow_work.set(true);
            self.scroll.scroll_to_bottom();
        }
        for (index, info) in workers.iter().enumerate() {
            let active = info.id == selected;
            if active && changed {
                self.rail_scroll.scroll_to_item(index);
            }
            let id = info.id.clone();
            let (word, ink) = transcript::agent_state_word(state(info), t);
            let swarm_name = info.role.strip_prefix(wack_core::agents::swarm::PREFIX);
            let idn = board.zip(swarm_name).map(|(b, name)| swarm::identity(b, name, t));
            let icon = idn.as_ref().map_or_else(|| glyph(info), |idn| idn.glyph);
            let mark = match info.status {
                Status::Running => crate::flock::mark(format!("rail-live-{id}").into(), ink, cx.reduce_motion()),
                Status::Done => Icon::Check.view(px(12.), ink).into_any_element(),
                Status::Failed { .. } | Status::Interrupted => Icon::Alert.view(px(12.), ink).into_any_element(),
                Status::Stopped { .. } => Icon::Stop.view(px(10.), ink).into_any_element(),
                Status::Queued => div().size(px(7.)).rounded_full().border_1().border_color(ink).into_any_element(),
            };
            let mut face = div()
                .relative()
                .size(px(36.))
                .rounded_full()
                .border_1()
                .border_color(idn.as_ref().map_or(t.border, |idn| if active { idn.edge } else { t.border }))
                .flex()
                .items_center()
                .justify_center();
            let icon_ink = match (&idn, active) {
                (Some(idn), _) => idn.ink,
                (None, true) => t.on_accent,
                (None, false) => t.text_soft,
            };
            face = if let Some(idn) = &idn {
                face.bg(if active { idn.wash } else { t.hover })
            } else if active {
                face.bg(t.accent_fill())
            } else {
                face.bg(t.hover)
            };
            let face = face.child(icon.view(px(17.), icon_ink)).child(
                div()
                    .absolute()
                    .bottom(px(-3.))
                    .right(px(-5.))
                    .size(px(20.))
                    .rounded_full()
                    .bg(t.surface)
                    .border_2()
                    .border_color(t.window)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(mark),
            );
            let bead = self.bead.clone();
            let still = cx.reduce_motion();
            let ink = t.accent;
            let key: SharedString = id.clone().into();
            rail = rail.child(
                div()
                    .id(SharedString::from(format!("agent-row-{id}")))
                    .relative()
                    .flex_none()
                    .w_full()
                    .py(px(8.))
                    .rounded(px(14.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(3.))
                    .cursor_pointer()
                    .when(active, |d| {
                        d.bg(t.accent_wash).child(
                            gpui::canvas(
                                |_, _, _| (),
                                move |bounds, (), window, _| {
                                    let now = std::time::Instant::now();
                                    let mut bead = bead.borrow_mut();
                                    let y = f32::from(bounds.origin.y);
                                    let (start, end) = bead.at(&key, (y, y + 31.), still, now);
                                    if bead.moving(now) {
                                        window.request_animation_frame();
                                    }
                                    let rect = gpui::Bounds::new(gpui::point(bounds.origin.x, px(start)), gpui::size(px(3.), px(end - start)));
                                    window.paint_quad(gpui::fill(rect, ink).corner_radii(px(1.5)));
                                },
                            )
                            .absolute()
                            .right(px(-5.))
                            .top(px(13.))
                            .w(px(3.))
                            .h(px(31.)),
                        )
                    })
                    .hover(|d| d.bg(t.hover))
                    .tooltip(tip(format!("{id} · {} · {word} · {}", role(info), info.description)))
                    .on_click(cx.listener(move |pane, _, _, cx| pane.select(id.clone(), cx)))
                    .child(face)
                    .child(
                        div()
                            .max_w_full()
                            .truncate()
                            .typography(Type::Small)
                            .text_color(if active { t.accent_text } else { t.text_soft })
                            .child(role(info)),
                    )
                    .child(div().typography(Type::Small).text_color(t.text_dim).child(info.id.clone()))
                    .tag("agent-pill"),
            );
        }
        rail.tag("agent-rail").into_any_element()
    }
}
