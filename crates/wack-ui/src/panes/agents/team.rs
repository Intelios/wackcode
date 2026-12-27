//! The lead's live plan. Only explicit assignments on this request make branches.
//! A removed task, an older session or an unassigned worker still has a roster entry.
use super::*;
use wack_core::todo::{Status as TaskStatus, Task};

fn branch(info: &AgentInfo, subject: Option<&str>, now: u64, t: &Theme, still: bool) -> AnyElement {
    let running = info.status == Status::Running;
    let key = SharedString::from(format!("team-{}", info.id));
    let edge = if running { t.accent_line } else { t.border_strong };
    let mut joint = div().relative().flex_none().w(px(20.)).h(px(26.)).border_l_1().border_b_1().rounded_bl(px(10.)).border_color(edge);
    if running && !still {
        let dot_colour = t.accent_text;
        joint = joint.child(crate::motion::paced(
            std::time::Duration::from_millis(2200),
            crate::motion::AMBIENT_SLOW_MS,
            crate::motion::Inactive::Pause,
            crate::motion::step_delay_ms,
            move |t| match t {
                Some(t) => {
                    let d = t * 48.;
                    let angle = ((d - 16.) / 10.).clamp(0., std::f32::consts::FRAC_PI_2);
                    let x = 10. * (1. - angle.cos()) + (d - 16. - 5. * std::f32::consts::PI).max(0.);
                    let y = d.min(16.) + 10. * angle.sin();
                    div()
                        .absolute()
                        .size(px(5.))
                        .rounded_full()
                        .bg(dot_colour)
                        .left(px(x - 3.))
                        .top(px(y - 3.))
                        .opacity((t * 6.).min((1. - t) * 4.).clamp(0., 1.))
                        .into_any_element()
                }
                None => div().absolute().into_any_element(),
            },
        ));
    }
    let line = work::agent_line(info, now);
    let (status, colour) = transcript::agent_state_word(line.state, t);
    let id = line.id.clone();
    let details = div()
        .id(key)
        .cursor_pointer()
        .hover(|d| d.bg(t.hover))
        .rounded(px(10.))
        .p(px(3.))
        .on_click(move |_, window, cx| window.dispatch_action(Box::new(crate::actions::ShowAgent { id: id.clone() }), cx))
        .tooltip(tip(format!("{} · {} · {}", info.id, role(info), info.description)))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(rail::glyph(info).view(px(14.), colour))
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .typography(Type::UiStrong)
                        .text_color(t.text)
                        .child(format!("{} · {}", line.id, line.role)),
                )
                .child(div().typography(Type::Small).text_color(colour).child(status))
                .child(Icon::ChevronRight.view(px(11.), t.text_dim)),
        )
        .when(subject != Some(info.description.as_str()), |d| d.child(div().typography(Type::Ui).text_color(t.text_soft).child(line.task)))
        .child(div().mt(px(3.)).truncate().typography(Type::Small).text_color(t.text_soft).child(line.words))
        .child(
            div()
                .mt(px(3.))
                .flex()
                .items_center()
                .gap(px(6.))
                .children(line.tier.map(|tier| transcript::tier_chip(tier, t)))
                .when(!line.files.is_empty(), |d| {
                    d.child(div().flex_1().min_w_0().truncate().typography(Type::Mono).text_color(t.text_dim).child(line.files))
                }),
        )
        .tag("agent-row");
    div()
        .flex()
        .ml(px(9.))
        .items_start()
        .child(joint)
        .child(div().flex_1().min_w_0().px(px(10.)).py(px(6.)).rounded(px(13.)).bg(if running { t.accent_wash } else { t.hover }).child(details))
        .into_any_element()
}

fn assigned<'a>(task: &Task, this: &'a [AgentInfo]) -> Vec<&'a AgentInfo> {
    this.iter().filter(|info| info.todo_id == Some(task.id)).collect()
}

impl AgentsPane {
    pub(super) fn team_overview(
        &self,
        team: &TeamView,
        workers: &[&AgentInfo],
        this: &[AgentInfo],
        now: u64,
        t: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let still = cx.reduce_motion();
        let completed = team.todos.iter().filter(|task| task.status == TaskStatus::Completed).count();
        let count = workers.iter().filter(|info| info.status == Status::Running).count();
        let mut plan =
            div().id("team-overview").flex_1().min_h_0().overflow_y_scroll().track_scroll(&self.team_scroll).px(px(16.)).py(px(15.)).child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(13.))
                    .pb(px(16.))
                    .child(
                        div()
                            .flex_none()
                            .size(px(42.))
                            .rounded_full()
                            .bg(t.accent_fill())
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(Icon::Duck.view(px(24.), t.on_accent)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .truncate()
                                    .typography(Type::Meta)
                                    .text_color(t.text_dim)
                                    .child(format!("Lead · {}  ·  {count} working", team.lead)),
                            )
                            .child(div().truncate().typography(Type::Title).text_color(t.text).child(team.title.clone())),
                    ),
            );
        let handlers = Handlers { still, folds: self.task_folds.clone(), ..Handlers::inert() };
        let mut steps = div();
        for (index, task) in team.todos.iter().enumerate() {
            let id = task.id;
            let group = assigned(task, this);
            let done = task.status == TaskStatus::Completed;
            let current = task.status == TaskStatus::InProgress;
            let open = self.task_toggles.get(&id).copied().unwrap_or_else(|| !done || group.iter().any(|a| a.status.active()));
            let key = SharedString::from(format!("delegation-{id}"));
            let ink = if done {
                t.success
            } else if current {
                t.accent_text
            } else {
                t.text_dim
            };
            let mark = if done {
                Icon::Check.view(px(14.), ink).into_any_element()
            } else if current {
                crate::flock::mark(format!("task-live-{id}").into(), ink, still)
            } else {
                div().typography(Type::Small).text_color(ink).child(id.to_string()).into_any_element()
            };
            let mut title = div().id(SharedString::from(format!("assignment-{id}"))).flex().items_center().gap(px(6.)).min_h(px(26.)).child(
                div()
                    .flex_1()
                    .min_w_0()
                    .typography(Type::UiStrong)
                    .text_color(if current { t.text } else { t.text_soft })
                    .child(task.subject.clone()),
            );
            if !group.is_empty() {
                let fold_key = key.to_string();
                title = title
                    .cursor_pointer()
                    .hover(|d| d.bg(t.hover))
                    .on_click(cx.listener(move |pane, _, _, cx| {
                        pane.task_toggles.insert(id, !open);
                        let folds = Rc::make_mut(&mut pane.task_folds);
                        let count = folds.get(&fold_key).map_or(1, |f| f.count + 1);
                        folds.insert(fold_key.clone(), transcript::Fold { at: std::time::Instant::now(), count });
                        cx.notify();
                    }))
                    .child(transcript::chevron(&key, open, t.text_dim, &handlers));
            }
            let mut meta = Vec::new();
            if done || current {
                meta.push(format!("#{id}"));
            }
            if current && let Some(active) = &task.active_form {
                meta.push(active.clone());
            }
            if !task.blocked_by.is_empty() {
                meta.push(format!("After {}", task.blocked_by.iter().map(|n| format!("#{n}")).collect::<Vec<_>>().join(", ")));
            }
            if !open {
                meta.extend(group.iter().map(|a| format!("{} · {}", a.id, transcript::agent_state_word(state(a), t).0)));
            }
            let body = div()
                .flex_1()
                .min_w_0()
                .pb(px(12.))
                .child(title)
                .child(div().typography(Type::Small).text_color(t.text_dim).child(meta.join("  ·  ")))
                .when(!group.is_empty() && (open || handlers.folding(&key).is_some()), |d| {
                    let height = group.len() as f32 * 78.;
                    let rows = div().children(group.iter().map(|a| branch(a, Some(&task.subject), now, t, still))).into_any_element();
                    d.children(transcript::unfolding(rows, &key, open, height, &handlers))
                });
            steps = steps.child(
                div()
                    .relative()
                    .flex()
                    .gap(px(12.))
                    .when(index + 1 < team.todos.len(), |d| {
                        d.child(div().absolute().top(px(26.)).bottom_0().left(px(13.)).w(px(1.)).bg(t.border_strong))
                    })
                    .child(
                        div()
                            .flex_none()
                            .size(px(26.))
                            .rounded_full()
                            .border_1()
                            .border_color(if current { t.accent_line } else { t.border })
                            .bg(if current { t.accent_wash } else { t.hover })
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(mark),
                    )
                    .child(body),
            );
        }
        if !team.todos.is_empty() {
            plan = plan
                .child(
                    div()
                        .pb(px(10.))
                        .typography(Type::Small)
                        .text_color(t.text_dim)
                        .child(format!("Plan  ·  {completed} of {} complete", team.todos.len())),
                )
                .child(steps.tag("team-plan"));
        }
        let mut roster = div();
        for (title, group) in [
            ("On this request", this.iter().filter(|a| !team.todos.iter().any(|task| Some(task.id) == a.todo_id)).collect::<Vec<_>>()),
            ("Earlier agents", workers.iter().copied().filter(|a| !this.iter().any(|other| other.id == a.id)).collect()),
        ] {
            if !group.is_empty() {
                roster = roster
                    .child(div().pt(px(10.)).pb(px(6.)).typography(Type::UiStrong).text_color(t.text_soft).child(title))
                    .children(group.into_iter().map(|a| branch(a, None, now, t, still)));
            }
        }
        if this.is_empty() {
            plan = plan.child(div().typography(Type::Ui).text_color(t.text_dim).child("No workers on this request yet."));
        }
        let (lead, crew) = team_spend(team, this);
        let total = lead + crew;
        let model = |label: &str, name: &SharedString, spent| {
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(div().flex_1().min_w_0().truncate().typography(Type::Small).text_color(t.text_soft).child(format!("{label} · {name}")))
                .child(div().typography(Type::Small).text_color(t.text_dim).child(work::tokens(spent)))
        };
        let footer = div()
            .flex_none()
            .border_t_1()
            .border_color(t.border)
            .px(px(16.))
            .py(px(12.))
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .child(div().flex_1().typography(Type::UiStrong).text_color(t.text).child("Model usage"))
                    .child(div().typography(Type::Small).text_color(t.text_dim).child(work::tokens(total))),
            )
            .when(total > 0, |d| {
                d.child(
                    div()
                        .h(px(5.))
                        .rounded_full()
                        .overflow_hidden()
                        .bg(t.text_dim)
                        .child(div().h_full().w(relative(lead as f32 / total as f32)).bg(t.accent_fill()))
                        .tag("team-spend"),
                )
            })
            .child(model("Lead", &team.lead, lead))
            .child(model("Crew", &team.crew, crew))
            .tag("team-models");
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(plan.child(roster.tag("team-roster")))
            .child(footer)
            .tag("team-overview")
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn assignments_require_an_explicit_id_and_can_share_a_step() {
        let plan = crate::fixtures::team_view();
        let mut workers = crate::fixtures::team_agents(1_000_000, false);
        let task = &plan.todos[0];
        assert_eq!(workers[0].description, task.subject);
        assert!(assigned(task, &workers).is_empty());
        workers[1].todo_id = Some(task.id);
        workers[2].todo_id = Some(task.id);
        assert_eq!(assigned(task, &workers).iter().map(|a| a.id.as_str()).collect::<Vec<_>>(), ["a2", "a3"]);
        assert!(assigned(&plan.todos[1], &workers).is_empty());
    }
}
