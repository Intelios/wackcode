//! Reading a swarm. Navigation, search and scroll belong to the chat's Agents pane.
//! No view launches a worker or edits a board directly.

mod constellation;
use super::*;
use wack_core::agents::swarm::{Board, Member, Phase};

// A stopped child is unavailable for further posts, just like a failed one. Its session
// distinguishes the two even when the stop report reached the board before it closed.
fn member_status(phase: &Phase, member: &Member, status: Option<&Status>) -> (&'static str, bool) {
    if matches!(status, Some(Status::Stopped { .. })) {
        ("Stopped", false)
    } else if member.failed {
        ("Failed", true)
    } else if *phase != Phase::Live {
        (phase.label(), false)
    } else if member.working {
        (if status == Some(&Status::Queued) { "Queued" } else { "Working" }, false)
    } else {
        ("Waiting", false)
    }
}

#[derive(Clone, Debug)]
pub struct SwarmSummary {
    key: SharedString,
    title: SharedString,
    detail: SharedString,
    latest: SharedString,
    live: bool,
}

impl From<&Board> for SwarmSummary {
    fn from(b: &Board) -> Self {
        let (working, waiting) = b.counts();
        let live = b.phase == Phase::Live;
        let detail = if live {
            format!("{working} working  ·  {waiting} waiting")
        } else {
            format!("{}  ·  {} members", b.phase.label(), b.members.len())
        };
        let latest = b
            .posts
            .last()
            .map(|p| format!("@{}   {}", p.from, p.text.lines().next().unwrap_or_default()))
            .unwrap_or_else(|| "Dividing the work…".into());
        Self { key: b.key.clone().into(), title: b.title.clone().into(), detail: detail.into(), latest: latest.into(), live }
    }
}

impl SwarmSummary {
    pub fn card(&self, t: &Theme, still: bool) -> AnyElement {
        let key = self.key.clone();
        div()
            .id(key.clone())
            .w_full()
            .mt(px(6.))
            .rounded(px(16.))
            .border_1()
            .border_color(t.border)
            .px(px(15.))
            .py(px(12.))
            .flex()
            .flex_col()
            .gap(px(6.))
            .cursor_pointer()
            .hover(|d| d.bg(t.hover))
            .on_click(move |_, window, cx| window.dispatch_action(Box::new(crate::actions::ShowAgent { id: key.clone() }), cx))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(crate::flock::swarm_mark(format!("mark-{}", self.key).into(), t.accent_text, still || !self.live))
                    .child(div().flex_1().min_w_0().truncate().typography(Type::ChatTitle).text_color(t.text).child(self.title.clone()))
                    .child(div().flex_none().typography(Type::UiStrong).text_color(t.accent_text).child("Open board ›")),
            )
            .child(div().typography(Type::Meta).text_color(t.text_soft).child(format!("Swarm  ·  {}", self.detail)))
            .when(self.live, |d| d.child(div().truncate().typography(Type::Ui).text_color(t.text_dim).child(self.latest.clone())))
            .tag("swarm-card")
            .into_any_element()
    }
}

pub(super) struct Reader {
    pub key: Option<String>,
    pub members: bool,
    filter: Option<String>,
    search: Entity<TextField>,
    follow: bool,
    collapsed: bool,
    posts: ScrollHandle,
    roster: ScrollHandle,
    _search: Subscription,
}

impl Reader {
    pub fn new(cx: &mut Context<AgentsPane>) -> Self {
        let search = cx.new(|cx| TextField::new(Type::Ui, "Search the board", cx));
        let subscription = cx.subscribe(&search, |_, _, event: &TextFieldEvent, cx| {
            if matches!(event, TextFieldEvent::Changed) {
                cx.notify();
            }
        });
        Self {
            key: None,
            members: false,
            filter: None,
            search,
            follow: true,
            collapsed: false,
            posts: ScrollHandle::new(),
            roster: ScrollHandle::new(),
            _search: subscription,
        }
    }
}

impl AgentsPane {
    pub fn show_board(&mut self, key: String, members: bool, cx: &mut Context<Self>) {
        if self.board.key.as_ref() != Some(&key) {
            self.board = Reader::new(cx);
        }
        self.board.key = Some(key);
        self.board.members = members;
        self.on_team = false;
        self.selected = None;
        cx.notify();
    }

    pub(super) fn board_view(&self, b: &Board, list: &[AgentInfo], t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let members = self.board.members;
        let live = b.phase == Phase::Live;
        let mut tabs = div().flex().items_center().gap(px(4.)).flex_wrap();
        for (label, show) in [("Board", false), ("Members", true)] {
            let active = show == members;
            tabs = tabs.child(
                div()
                    .id(label)
                    .px(px(11.))
                    .py(px(5.))
                    .rounded_full()
                    .cursor_pointer()
                    .typography(Type::UiStrong)
                    .text_color(if active { t.accent_text } else { t.text_dim })
                    .when(active, |d| d.bg(t.accent_wash))
                    .hover(|d| d.bg(t.hover))
                    .on_click(cx.listener(move |pane, _, _, cx| {
                        pane.board.members = show;
                        cx.notify();
                    }))
                    .child(label),
            );
        }
        let mut head = div()
            .id("board-controls")
            .max_h(relative(0.68))
            .overflow_y_scroll()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(10.))
            .px(px(15.))
            .py(px(12.))
            .border_b_1()
            .border_color(t.border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(7.))
                    .child(
                        div()
                            .id("toggle-map")
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .gap(px(5.))
                            .tooltip(tip("Show or hide the constellation"))
                            .on_click(cx.listener(|pane, _, _, cx| {
                                pane.board.collapsed = !pane.board.collapsed;
                                cx.notify();
                            }))
                            .child(crate::flock::swarm_mark("swarm-header".into(), t.accent_text, !live || cx.reduce_motion()))
                            .child(if self.board.collapsed { Icon::ChevronRight } else { Icon::ChevronDown }.view(px(12.), t.text_dim)),
                    )
                    .child(div().flex_1().min_w_0().truncate().typography(Type::ChatTitle).text_color(t.text).child(b.title.clone()))
                    .child(div().typography(Type::Meta).text_color(if live { t.accent_text } else { t.text_dim }).child(b.phase.label())),
            )
            .when(!self.board.collapsed && !b.members.is_empty(), |d| d.child(constellation::map(b, list, t, cx)))
            .child(
                tabs.child(div().flex_1()).child(div().typography(Type::Small).text_color(t.text_dim).child(format!("{} posts", b.posts.len()))),
            );
        let mut body = div().id("swarm-body").flex_1().min_h_0().overflow_y_scroll().px(px(16.)).pb(px(10.));
        if members {
            body = body.track_scroll(&self.board.roster);
            for m in &b.members {
                let info = list.iter().find(|a| Some(&a.id) == m.id.as_ref());
                let (status, failed) = member_status(&b.phase, m, info.map(|a| &a.status));
                let ink = if failed {
                    t.danger
                } else if live && m.working {
                    t.accent_text
                } else {
                    t.text_dim
                };
                let tokens = info.map_or(m.tokens, |info| work::spent(&info.spent));
                let line = format!("{}  ·  {}", b.model, work::tokens(tokens));
                body = body.child(
                    div()
                        .id(SharedString::from(format!("member-{}", m.name)))
                        .py(px(13.))
                        .border_b_1()
                        .border_color(t.border)
                        .flex()
                        .flex_col()
                        .gap(px(5.))
                        .when_some(info.map(|a| a.id.clone()), |d, id| {
                            d.cursor_pointer().hover(|d| d.bg(t.hover)).on_click(cx.listener(move |pane, _, _, cx| pane.select(id.clone(), cx)))
                        })
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(7.))
                                .child(div().size(px(6.)).rounded_full().bg(ink))
                                .child(
                                    div()
                                        .min_w_0()
                                        .flex_1()
                                        .truncate()
                                        .typography(Type::StepStrong)
                                        .text_color(t.text)
                                        .child(format!("@{}", m.name)),
                                )
                                .child(div().typography(Type::Meta).text_color(ink).child(status)),
                        )
                        .child(div().typography(Type::Ui).text_color(t.text_soft).child(m.brief.clone()))
                        .child(div().truncate().typography(Type::Small).text_color(t.text_dim).child(line))
                        .when_some(b.posts.iter().rev().find(|p| p.from == m.name), |d, p| {
                            d.child(div().truncate().typography(Type::Small).text_color(t.text_dim).child(format!("#{}  {}", p.number, p.text)))
                        }),
                );
            }
        } else {
            let query = self.board.search.read(cx).text().trim().to_lowercase();
            let follow = self.board.follow;
            let filter = self.board.filter.as_ref();
            head = head.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(div().min_w_0().flex_1().rounded_full().bg(t.hover).px(px(11.)).py(px(6.)).child(self.board.search.clone()))
                    .child(
                        div()
                            .id("swarm-follow")
                            .cursor_pointer()
                            .typography(Type::Meta)
                            .text_color(if follow { t.accent_text } else { t.text_dim })
                            .on_click(cx.listener(|pane, _, _, cx| {
                                pane.board.follow = !pane.board.follow;
                                cx.notify();
                            }))
                            .child(if follow { "Following ↓" } else { "Follow ↓" }),
                    ),
            );
            if let Some(name) = filter {
                head = head.child(
                    div()
                        .id("clear-filter")
                        .cursor_pointer()
                        .typography(Type::Meta)
                        .text_color(t.accent_text)
                        .on_click(cx.listener(|pane, _, _, cx| {
                            pane.board.filter = None;
                            cx.notify();
                        }))
                        .child(format!("From or to @{name}  ×")),
                );
            }
            if follow && query.is_empty() && filter.is_none() {
                self.board.posts.scroll_to_bottom();
            }
            body = body.track_scroll(&self.board.posts);
            let mut count = 0;
            for p in &b.posts {
                if filter.is_some_and(|name| name != &p.from && !p.to.contains(name)) {
                    continue;
                }
                if !query.is_empty() && !format!("{} {} {}", p.from, p.to.join(" "), p.text).to_lowercase().contains(&query) {
                    continue;
                }
                count += 1;
                let time = wack_core::clock::local(p.time);
                let mut row = div().flex().flex_wrap().gap(px(5.)).items_center();
                for (j, name) in std::iter::once(&p.from).chain(p.to.iter()).enumerate() {
                    if j == 1 {
                        row = row.child(div().typography(Type::Meta).text_color(t.text_faint).child("→"));
                    }
                    let who = name.clone();
                    row = row.child(
                        div()
                            .id(SharedString::from(format!("mention-{}-{j}", p.number)))
                            .cursor_pointer()
                            .typography(Type::UiStrong)
                            .text_color(if j == 0 { t.text } else { t.accent_text })
                            .tooltip(tip("Filter posts from or to this member"))
                            .on_click(cx.listener(move |pane, _, _, cx| {
                                pane.board.filter = Some(who.clone());
                                cx.notify();
                            }))
                            .child(format!("@{name}")),
                    );
                }
                body = body.child(
                    div()
                        .py(px(13.))
                        .border_b_1()
                        .border_color(t.border)
                        .flex()
                        .flex_col()
                        .gap(px(5.))
                        .child(
                            row.child(div().flex_1()).child(
                                div()
                                    .typography(Type::Small)
                                    .text_color(t.text_faint)
                                    .child(format!("#{}   {:02}:{:02}", p.number, time.hour, time.minute)),
                            ),
                        )
                        .child(div().typography(Type::Step).text_color(t.text_body).child(p.text.clone())),
                );
            }
            if count == 0 {
                body = body.child(div().pt(px(16.)).typography(Type::Ui).text_color(t.text_dim).child("No matching posts"));
            }
        }
        div().flex_1().min_h_0().flex().flex_col().child(head).child(body).tag("swarm-board").into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wack_core::agents::StoppedBy;

    #[test]
    fn stopping_a_worker_is_distinct_from_failure_before_and_after_board_closure() {
        let member = Member { failed: true, ..Default::default() };
        for phase in [Phase::Live, Phase::Stopped] {
            assert_eq!(member_status(&phase, &member, Some(&Status::Stopped { by: StoppedBy::User })), ("Stopped", false));
            assert_eq!(member_status(&phase, &member, Some(&Status::Failed { message: "Error".into() })), ("Failed", true));
        }
    }
}
