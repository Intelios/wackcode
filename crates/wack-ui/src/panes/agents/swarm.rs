//! Reading a swarm: a Discord-style channel feed of addressed posts, the constellation, and the
//! member roster. Navigation, search and scroll belong to the chat's Agents pane.
//! No view launches a worker or edits a board directly.
//!
//! - The feed follows new posts only while the reader is at the bottom; scrolling up releases it
//!   until they return to the bottom or press Follow.
//! - Member avatars, name colours and role tags come from [`identity`] and are shared with the
//!   constellation, the roster and the worker rail. Colours read from [`Theme`] tokens only.
//! - Post bodies are selectable and highlight `@member` mentions as inline pills.

mod constellation;
use super::*;
use gpui::{StyledText, TextRun};
use wack_core::agents::swarm::{Board, Member, Phase, Post};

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

/// One member's visible identity across the board feed, constellation, roster and rail.
#[derive(Clone)]
pub(super) struct Identity {
    pub tag: Option<&'static str>,
    pub glyph: Icon,
    pub ink: Hsla,
    pub wash: Hsla,
    pub edge: Hsla,
}

/// Resolves a post author or member name to its glyph, role tag and theme colours. Workers cycle
/// through seven icons and eight readable ANSI hues, so every member stays distinct in every theme.
pub(super) fn identity(board: &Board, name: &str, t: &Theme) -> Identity {
    match name {
        "coordinator" => Identity {
            tag: Some("Lead"),
            glyph: Icon::Duck,
            ink: t.accent_text,
            wash: t.accent_wash,
            edge: t.accent_line,
        },
        "verifier" => Identity {
            tag: Some("Verifier"),
            glyph: Icon::Eye,
            ink: t.ultra,
            wash: Hsla { a: 0.14, ..t.ultra },
            edge: Hsla { a: 0.36, ..t.ultra },
        },
        "user" => Identity {
            tag: Some("You"),
            glyph: Icon::Comment,
            ink: t.text,
            wash: t.hover,
            edge: t.border_strong,
        },
        "system" => Identity {
            tag: None,
            glyph: Icon::Spark,
            ink: t.text_dim,
            wash: t.hover,
            edge: t.border,
        },
        _ => {
            let index = board
                .members
                .iter()
                .filter(|m| m.name != "coordinator" && m.name != "verifier")
                .position(|m| m.name == name)
                .unwrap_or(0);
            let glyph = [Icon::Code, Icon::Terminal, Icon::Search, Icon::Hammer, Icon::Book, Icon::Branch, Icon::File][index % 7];
            let ink = [t.ansi[3], t.ansi[4], t.ansi[5], t.ansi[6], t.ansi[11], t.ansi[12], t.ansi[13], t.ansi[14]][index % 8];
            Identity { tag: None, glyph, ink, wash: Hsla { a: 0.13, ..ink }, edge: Hsla { a: 0.36, ..ink } }
        }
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
        let detail = if live { format!("{working} working  ·  {waiting} waiting") } else { format!("{}  ·  {} members", b.phase.label(), b.members.len()) };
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

/// Whether `text` allows a mention to start at byte `at`: at the start, after whitespace, or
/// after opening punctuation or formatting. Word characters never start one, so emails stay plain.
fn mention_start(text: &str, at: usize) -> bool {
    at == 0 || text[..at].chars().next_back().is_some_and(|c| c.is_whitespace() || "([{\"'`*_~>".contains(c))
}

/// Splits `text` into plain and mention runs, marking the board's member names, `all` and `user`.
fn mentions<'a>(text: &'a str, names: &[String]) -> Vec<(&'a str, bool)> {
    let mut out = Vec::new();
    let mut plain = 0;
    let mut scan = 0;
    while let Some(rel) = text[scan..].find('@') {
        let at = scan + rel;
        let rest = &text[at + 1..];
        let len: usize = rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').map(char::len_utf8).sum();
        let name = &rest[..len];
        if !name.is_empty() && mention_start(text, at) && (name == "all" || name == "user" || names.iter().any(|known| known == name)) {
            if plain < at {
                out.push((&text[plain..at], false));
            }
            let end = at + 1 + len;
            out.push((&text[at..end], true));
            plain = end;
            scan = end;
        } else {
            scan = at + 1;
        }
    }
    if plain < text.len() {
        out.push((&text[plain..], false));
    }
    out
}

/// Whether `current` visibly continues `previous`: same sender and recipients within five
/// minutes, and neither is a system notice or verification verdict.
fn grouped(previous: &Post, current: &Post) -> bool {
    previous.from != "system"
        && current.from != "system"
        && verdict(previous).is_none()
        && verdict(current).is_none()
        && previous.from == current.from
        && previous.to == current.to
        && current.time.saturating_sub(previous.time) <= 5 * 60 * 1000
}

/// `Some(true)` for a passing verifier verdict, `Some(false)` for changes requested, else `None`.
fn verdict(post: &Post) -> Option<bool> {
    if post.from != "verifier" {
        return None;
    }
    let text = post.text.trim_start();
    if text.starts_with("Verified:") {
        Some(true)
    } else if text.starts_with("Changes requested:") {
        Some(false)
    } else {
        None
    }
}

/// Whether a post feed keeps following after a wheel of `dy` (positive scrolls up) at `offset`
/// (negative from the start) within `max` scroll distance.
fn follow_after_wheel(follow: bool, dy: f32, max: f32, offset: f32) -> bool {
    if dy == 0. {
        return follow;
    }
    if max <= 0.5 {
        return true;
    }
    if dy > 0. {
        false
    } else {
        max - (-offset) < 24.
    }
}

fn avatar(identity: &Identity, size: f32) -> AnyElement {
    div()
        .flex_none()
        .size(px(size))
        .rounded_full()
        .border_1()
        .border_color(identity.edge)
        .bg(identity.wash)
        .flex()
        .items_center()
        .justify_center()
        .child(identity.glyph.view(px(size * 0.48), identity.ink))
        .into_any_element()
}

fn role_tag(tag: &'static str, t: &Theme) -> AnyElement {
    div()
        .flex_none()
        .rounded(px(5.))
        .px(px(5.))
        .py(px(1.))
        .bg(t.hover)
        .border_1()
        .border_color(t.border)
        .typography(Type::Small)
        .text_color(t.text_dim)
        .child(tag)
        .into_any_element()
}

/// A post body with selectable text and inline `@mention` pills on a soft accent ground.
fn post_body(text: &str, names: &[String], block: crate::select::BlockId, selection: crate::select::Selection, t: &Theme) -> AnyElement {
    let segments = mentions(text, names);
    if !segments.iter().any(|(_, mention)| *mention) {
        return crate::select::SelectableText::plain(
            block,
            crate::select::Scope::Agents,
            selection,
            text.to_string(),
            crate::select::Join::Paragraph,
            t.selection,
        )
        .into_any_element();
    }
    let style = Type::Step.style();
    let strong = Type::StepStrong.style();
    let mut shown = String::with_capacity(text.len() + 16);
    let mut runs = Vec::new();
    let mut grounds = Vec::new();
    for (segment, mention) in segments {
        let start = shown.len();
        if mention {
            shown.push_str(crate::grounds::PAD);
            shown.push_str(segment);
            shown.push_str(crate::grounds::PAD);
            grounds.push(transcript::mention_ground(start..shown.len(), t));
        } else {
            shown.push_str(segment);
        }
        runs.push(TextRun {
            len: shown.len() - start,
            font: gpui::Font {
                weight: if mention { strong.weight } else { style.weight },
                ..gpui::font(if mention { strong.family } else { style.family })
            },
            color: if mention { t.accent_text } else { t.text_body },
            background_color: None,
            underline: None,
            strikethrough: None,
        });
    }
    let shown: SharedString = shown.into();
    let styled = StyledText::new(shown.clone()).with_runs(runs);
    crate::select::SelectableText::styled(block, crate::select::Scope::Agents, selection, shown, styled, crate::select::Join::Paragraph, t.selection)
        .with_grounds(grounds, style.size)
        .into_any_element()
}

fn recipient_pill(name: &str, number: usize, index: usize, t: &Theme, cx: &mut Context<AgentsPane>) -> AnyElement {
    let who = name.to_string();
    div()
        .id(SharedString::from(format!("mention-{number}-to-{index}")))
        .cursor_pointer()
        .rounded_full()
        .px(px(7.))
        .py(px(1.))
        .bg(t.accent_wash)
        .border_1()
        .border_color(t.accent_line)
        .hover(|d| d.bg(t.hover))
        .tooltip(tip("Filter posts from or to this member"))
        .on_click(cx.listener(move |pane, _, _, cx| {
            pane.board.filter = Some(who.clone());
            cx.notify();
        }))
        .child(div().typography(Type::UiStrong).text_color(t.accent_text).child(format!("@{name}")))
        .into_any_element()
}

fn message_row(
    p: &Post,
    grouped: bool,
    b: &Board,
    names: &[String],
    selection: crate::select::Selection,
    t: &Theme,
    cx: &mut Context<AgentsPane>,
) -> AnyElement {
    if p.from == "system" {
        return div()
            .w_full()
            .px(px(8.))
            .py(px(5.))
            .flex()
            .items_start()
            .gap(px(6.))
            .child(div().flex_none().mt(px(2.)).child(Icon::Spark.view(px(11.), t.text_dim)))
            .child(div().flex_1().min_w_0().child(post_body(&p.text, names, crate::select::BlockId(p.number, 0), selection, t)))
            .into_any_element();
    }
    let idn = identity(b, &p.from, t);
    let time = wack_core::clock::local(p.time);
    let stamp = format!("{:02}:{:02}", time.hour, time.minute);
    let verdict = verdict(p);
    let body_text = match verdict {
        Some(true) => p.text.strip_prefix("Verified:").unwrap_or(&p.text).trim(),
        Some(false) => p.text.strip_prefix("Changes requested:").unwrap_or(&p.text).trim(),
        None => p.text.as_str(),
    };
    let group: SharedString = format!("swarm-post-{}", p.number).into();
    let gutter = if grouped {
        div()
            .flex_none()
            .w(px(32.))
            .flex()
            .justify_end()
            .pt(px(2.))
            .child(
                div()
                    .opacity(0.)
                    .group_hover(group.clone(), |d| d.opacity(1.))
                    .typography(Type::Small)
                    .text_color(t.text_faint)
                    .child(stamp.clone()),
            )
            .into_any_element()
    } else {
        let who = p.from.clone();
        div()
            .flex_none()
            .w(px(32.))
            .flex()
            .justify_center()
            .child(
                div()
                    .id(SharedString::from(format!("avatar-{}", p.number)))
                    .cursor_pointer()
                    .tooltip(tip("Filter posts from or to this member"))
                    .on_click(cx.listener(move |pane, _, _, cx| {
                        pane.board.filter = Some(who.clone());
                        cx.notify();
                    }))
                    .child(avatar(&idn, 32.)),
            )
            .into_any_element()
    };

    let mut content = div().flex_1().min_w_0().flex().flex_col().gap(px(3.));
    if !grouped {
        let who = p.from.clone();
        let mut author = div()
            .flex()
            .items_center()
            .flex_wrap()
            .gap(px(6.))
            .child(
                div()
                    .id(SharedString::from(format!("author-{}", p.number)))
                    .cursor_pointer()
                    .tooltip(tip("Filter posts from or to this member"))
                    .on_click(cx.listener(move |pane, _, _, cx| {
                        pane.board.filter = Some(who.clone());
                        cx.notify();
                    }))
                    .child(div().typography(Type::StepStrong).text_color(idn.ink).child(format!("@{}", p.from))),
            );
        if let Some(passed) = verdict {
            let (ink, word, icon) = if passed { (t.success, "Verified", Icon::Check) } else { (t.warning, "Changes requested", Icon::Alert) };
            author = author.child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .px(px(7.))
                    .py(px(2.))
                    .rounded_full()
                    .bg(Hsla { a: 0.14, ..ink })
                    .border_1()
                    .border_color(Hsla { a: 0.36, ..ink })
                    .child(icon.view(px(10.), ink))
                    .child(div().typography(Type::Small).text_color(ink).child(word)),
            );
        } else if let Some(tag) = idn.tag {
            author = author.child(role_tag(tag, t));
        }
        author = author.child(div().typography(Type::Small).text_color(t.text_faint).child(format!("{}  ·  #{}", stamp, p.number)));
        content = content.child(author);
        let mut to_row = div().flex().items_center().flex_wrap().gap(px(4.)).child(Icon::ArrowRight.view(px(10.), t.text_faint));
        for (index, name) in p.to.iter().enumerate() {
            to_row = to_row.child(recipient_pill(name, p.number, index, t, cx));
        }
        content = content.child(to_row);
    }
    content = content.child(post_body(body_text, names, crate::select::BlockId(p.number, 0), selection, t));

    if let Some(passed) = verdict {
        let ink = if passed { t.success } else { t.warning };
        return div()
            .id(SharedString::from(format!("post-{}", p.number)))
            .group(group)
            .w_full()
            .rounded(px(10.))
            .bg(t.surface)
            .border_1()
            .border_color(t.border)
            .overflow_hidden()
            .flex()
            .child(div().w(px(3.)).flex_none().bg(ink))
            .child(div().flex_1().min_w_0().p(px(9.)).flex().gap(px(9.)).child(gutter).child(content))
            .into_any_element();
    }

    div()
        .id(SharedString::from(format!("post-{}", p.number)))
        .group(group)
        .w_full()
        .rounded(px(8.))
        .px(px(4.))
        .py(px(if grouped { 2. } else { 5. }))
        .flex()
        .gap(px(8.))
        .hover(|d| d.bg(t.hover))
        .child(gutter)
        .child(content)
        .into_any_element()
}

pub(super) struct Reader {
    pub key: Option<String>,
    pub members: bool,
    filter: Option<String>,
    search: Entity<TextField>,
    follow: bool,
    collapsed: bool,
    last_posts: usize,
    posts: ScrollHandle,
    roster: ScrollHandle,
    _search: Subscription,
}

impl Reader {
    pub fn new(cx: &mut Context<AgentsPane>) -> Self {
        let search = cx.new(|cx| TextField::new(Type::Ui, "Search messages", cx));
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
            last_posts: 0,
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

    fn scroll_posts(&mut self, event: &ScrollWheelEvent, _: &mut Window, cx: &mut Context<Self>) {
        let dy = f32::from(event.delta.pixel_delta(px(18.)).y);
        if dy == 0. {
            return;
        }
        let next = follow_after_wheel(
            self.board.follow,
            dy,
            f32::from(self.board.posts.max_offset().y),
            f32::from(self.board.posts.offset().y),
        );
        if self.board.follow != next {
            self.board.follow = next;
            cx.notify();
        }
    }

    pub(super) fn board_view(&mut self, b: &Board, list: &[AgentInfo], t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let members = self.board.members;
        let live = b.phase == Phase::Live;
        let phase_ink = match b.phase {
            Phase::Live => t.accent_text,
            Phase::Verified => t.success,
            Phase::Incomplete | Phase::Interrupted => t.warning,
            Phase::Stopped => t.text_dim,
        };
        let phase_badge = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(5.))
            .px(px(8.))
            .py(px(3.))
            .rounded_full()
            .bg(t.hover)
            .child(div().size(px(6.)).rounded_full().bg(phase_ink))
            .child(div().typography(Type::Small).text_color(phase_ink).child(b.phase.label()));
        let mut head = div()
            .id("board-controls")
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(10.))
            .px(px(14.))
            .pt(px(11.))
            .pb(px(10.))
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
                            .gap(px(3.))
                            .rounded_full()
                            .px(px(3.))
                            .py(px(2.))
                            .hover(|d| d.bg(t.hover))
                            .tooltip(tip("Show or hide the constellation"))
                            .on_click(cx.listener(|pane, _, _, cx| {
                                pane.board.collapsed = !pane.board.collapsed;
                                cx.notify();
                            }))
                            .child(crate::flock::swarm_mark("swarm-header".into(), t.accent_text, !live || cx.reduce_motion()))
                            .child(if self.board.collapsed { Icon::ChevronRight } else { Icon::ChevronDown }.view(px(12.), t.text_dim)),
                    )
                    .child(div().flex_1().min_w_0().truncate().typography(Type::ChatTitle).text_color(t.text).child(b.title.clone()))
                    .child(phase_badge),
            );
        if !self.board.collapsed && !b.members.is_empty() {
            head = head.child(
                div()
                    .rounded(px(14.))
                    .border_1()
                    .border_color(t.border)
                    .bg(t.surface)
                    .overflow_hidden()
                    .child(constellation::map(b, list, t, cx)),
            );
        }
        let tab = |label: &'static str, show: bool| {
            let active = show == members;
            div()
                .id(label)
                .px(px(11.))
                .py(px(4.))
                .rounded_full()
                .cursor_pointer()
                .typography(if active { Type::UiStrong } else { Type::Ui })
                .text_color(if active { t.accent_text } else { t.text_dim })
                .when(active, |d| d.bg(t.accent_wash))
                .when(!active, |d| d.hover(|d| d.bg(t.hover)))
                .on_click(cx.listener(move |pane, _, _, cx| {
                    pane.board.members = show;
                    cx.notify();
                }))
                .child(label)
        };
        head = head.child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(2.))
                        .p(px(2.))
                        .rounded_full()
                        .bg(t.hover)
                        .child(tab("Board", false))
                        .child(tab("Members", true)),
                )
                .child(div().flex_1())
                .child(div().typography(Type::Small).text_color(t.text_dim).child(format!("{} posts", b.posts.len()))),
        );
        if !members {
            let follow = self.board.follow;
            let mut tools = div()
                .flex()
                .items_center()
                .gap(px(7.))
                .child(div().min_w_0().flex_1().rounded_full().bg(t.hover).border_1().border_color(t.border).px(px(11.)).py(px(5.)).child(self.board.search.clone()))
                .child(
                    div()
                        .id("swarm-follow")
                        .flex_none()
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .px(px(9.))
                        .py(px(5.))
                        .rounded_full()
                        .border_1()
                        .border_color(if follow { t.accent_line } else { t.border })
                        .when(follow, |d| d.bg(t.accent_wash))
                        .hover(|d| d.bg(t.hover))
                        .tooltip(tip(if follow { "Following new posts at the bottom" } else { "Jump to the newest posts and follow" }))
                        .on_click(cx.listener(|pane, _, _, cx| {
                            if pane.board.follow {
                                pane.board.follow = false;
                            } else {
                                pane.board.follow = true;
                                pane.board.posts.scroll_to_bottom();
                            }
                            cx.notify();
                        }))
                        .child(Icon::ChevronDown.view(px(11.), if follow { t.accent_text } else { t.text_dim }))
                        .child(div().typography(Type::Meta).text_color(if follow { t.accent_text } else { t.text_dim }).child(if follow { "Following" } else { "Follow" })),
                );
            if let Some(name) = self.board.filter.clone() {
                tools = tools.child(
                    div()
                        .id("clear-filter")
                        .flex_none()
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .px(px(9.))
                        .py(px(5.))
                        .rounded_full()
                        .bg(t.accent_wash)
                        .border_1()
                        .border_color(t.accent_line)
                        .hover(|d| d.bg(t.hover))
                        .tooltip(tip("Show all posts"))
                        .on_click(cx.listener(|pane, _, _, cx| {
                            pane.board.filter = None;
                            if pane.board.follow {
                                pane.board.posts.scroll_to_bottom();
                            }
                            cx.notify();
                        }))
                        .child(div().typography(Type::Meta).text_color(t.accent_text).child(format!("@{name}")))
                        .child(Icon::Close.view(px(10.), t.accent_text)),
                );
            }
            head = head.child(tools);
        }

        let id = if members { "swarm-members" } else { "swarm-posts" };
        let mut body = div().id(id).flex_1().min_h_0().w_full().overflow_y_scroll();
        if members {
            body = body.track_scroll(&self.board.roster).px(px(10.)).pt(px(4.)).pb(px(12.));
            for m in &b.members {
                let info = list.iter().find(|a| Some(&a.id) == m.id.as_ref());
                let (status, failed) = member_status(&b.phase, m, info.map(|a| &a.status));
                let idn = identity(b, &m.name, t);
                let ink = if failed { t.danger } else if live && m.working { t.accent_text } else { t.text_dim };
                let tokens = info.map_or(m.tokens, |info| work::spent(&info.spent));
                let line = format!("{}  ·  {}", b.model, work::tokens(tokens));
                let mut row = div()
                    .id(SharedString::from(format!("member-{}", m.name)))
                    .rounded(px(10.))
                    .px(px(6.))
                    .py(px(9.))
                    .flex()
                    .gap(px(9.))
                    .hover(|d| d.bg(t.hover));
                if let Some(id) = info.map(|a| a.id.clone()) {
                    row = row.cursor_pointer().on_click(cx.listener(move |pane, _, _, cx| pane.select(id.clone(), cx)));
                }
                row = row
                    .child(avatar(&idn, 30.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(3.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(div().min_w_0().truncate().typography(Type::StepStrong).text_color(idn.ink).child(format!("@{}", m.name)))
                                    .when_some(idn.tag, |d, tag| d.child(role_tag(tag, t)))
                                    .child(div().flex_1())
                                    .child(div().typography(Type::Meta).text_color(ink).child(status)),
                            )
                            .child(div().typography(Type::Ui).text_color(t.text_soft).child(m.brief.clone()))
                            .child(div().truncate().typography(Type::Small).text_color(t.text_dim).child(line))
                            .when_some(b.posts.iter().rev().find(|p| p.from == m.name), |d, p| {
                                d.child(div().truncate().typography(Type::Small).text_color(t.text_dim).child(format!("#{}  {}", p.number, p.text)))
                            }),
                    );
                body = body.child(row);
            }
        } else {
            let query = self.board.search.read(cx).text().trim().to_lowercase();
            let filter = self.board.filter.clone();
            let follow = self.board.follow;
            let new_posts = b.posts.len() > self.board.last_posts;
            self.board.last_posts = b.posts.len();
            if follow && new_posts && query.is_empty() && filter.is_none() {
                self.board.posts.scroll_to_bottom();
            }
            body = body
                .track_scroll(&self.board.posts)
                .on_scroll_wheel(cx.listener(Self::scroll_posts))
                .px(px(6.))
                .pt(px(4.))
                .pb(px(12.));
            let names: Vec<String> = b.members.iter().map(|m| m.name.clone()).collect();
            let selection = crate::select::Selection::of(cx);
            let mut feed = div().flex().flex_col().gap(px(1.));
            let mut previous: Option<Post> = None;
            let mut count = 0;
            for p in &b.posts {
                if filter.as_ref().is_some_and(|name| name != &p.from && !p.to.contains(name)) {
                    continue;
                }
                if !query.is_empty() && !format!("{} {} {}", p.from, p.to.join(" "), p.text).to_lowercase().contains(&query) {
                    continue;
                }
                count += 1;
                let continues = previous.as_ref().is_some_and(|prev| grouped(prev, p));
                feed = feed.child(message_row(p, continues, b, &names, selection.clone(), t, cx));
                previous = Some(p.clone());
            }
            if count == 0 {
                feed = feed.child(
                    div()
                        .pt(px(26.))
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(6.))
                        .child(Icon::Search.view(px(16.), t.text_faint))
                        .child(div().typography(Type::Ui).text_color(t.text_dim).child("No matching posts")),
                );
            }
            body = body.child(crate::select::SelectScope::new(crate::select::Scope::Agents, selection, feed));
        }
        div().flex_1().min_h_0().flex().flex_col().child(head).child(body).tag("swarm-board").into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wack_core::agents::StoppedBy;
    use wack_core::agents::swarm::Post;

    #[test]
    fn stopping_a_worker_is_distinct_from_failure_before_and_after_board_closure() {
        let member = Member { failed: true, ..Default::default() };
        for phase in [Phase::Live, Phase::Stopped] {
            assert_eq!(member_status(&phase, &member, Some(&Status::Stopped { by: StoppedBy::User })), ("Stopped", false));
            assert_eq!(member_status(&phase, &member, Some(&Status::Failed { message: "Error".into() })), ("Failed", true));
        }
    }

    #[test]
    fn mentions_match_known_members_on_boundaries_and_ignore_emails_and_unknowns() {
        let names: Vec<String> = ["parser", "backoff", "coordinator", "verifier"].map(String::from).to_vec();
        fn split<'a>(text: &'a str, names: &[String]) -> Vec<(&'a str, bool)> {
            mentions(text, names)
        }
        assert_eq!(
            split("Ask @parser, then @backoff. Thanks @all!", &names),
            vec![
                ("Ask ", false),
                ("@parser", true),
                (", then ", false),
                ("@backoff", true),
                (". Thanks ", false),
                ("@all", true),
                ("!", false),
            ]
        );
        assert_eq!(split("mail ada@parser.com and @unknown and @parserextra", &names), vec![("mail ada@parser.com and @unknown and @parserextra", false)]);
        assert_eq!(
            split("(@parser) **@verifier** @user", &names),
            vec![("(", false), ("@parser", true), (") **", false), ("@verifier", true), ("** ", false), ("@user", true)]
        );
    }

    #[test]
    fn scrolling_up_releases_follow_until_the_bottom_is_reached() {
        assert!(!follow_after_wheel(true, 10., 400., -400.), "up from the bottom stops following");
        assert!(!follow_after_wheel(true, 10., 400., -100.));
        assert!(!follow_after_wheel(false, -10., 400., -200.), "down but still away stays released");
        assert!(follow_after_wheel(false, -10., 400., -390.), "down near the bottom resumes");
        assert!(follow_after_wheel(false, 10., 0., 0.), "nothing to scroll stays following");
        assert!(follow_after_wheel(true, 0., 400., -200.));
    }

    #[test]
    fn consecutive_posts_by_one_sender_within_five_minutes_group() {
        let post = |from: &str, to: &[&str], time: u64, text: &str| Post {
            number: 1,
            time,
            from: from.into(),
            to: to.iter().map(|s| s.to_string()).collect(),
            text: text.into(),
        };
        assert!(grouped(&post("parser", &["backoff"], 1_000, "One"), &post("parser", &["backoff"], 61_000, "Two")));
        assert!(!grouped(&post("parser", &["backoff"], 1_000, "One"), &post("parser", &["backoff"], 302_000, "Two")), "over five minutes");
        assert!(!grouped(&post("parser", &["backoff"], 1_000, "One"), &post("backoff", &["parser"], 2_000, "Two")), "different senders");
        assert!(!grouped(&post("parser", &["backoff"], 1_000, "One"), &post("parser", &["verifier"], 2_000, "Two")), "different recipients");
        assert!(!grouped(&post("system", &["coordinator"], 1_000, "One"), &post("system", &["coordinator"], 2_000, "Two")), "system notices stay apart");
        assert!(!grouped(
            &post("verifier", &["coordinator"], 1_000, "Verified: tests pass"),
            &post("verifier", &["coordinator"], 2_000, "Verified: again")
        ));
    }
}
