//! The Agents pane: the chat's sub-agents, and the work of the one picked.
//!
//! - The pane only looks and talks: the agents belong to the chat's registry, so closing the
//!   pane never stops one. Stop here stops an agent for the user, and the field at the bottom sends
//!   it a message (one working reads it before its next step; one that ended works another round,
//!   whose report reaches the chat quietly).
//! - An agent's work is its own session file, read back through the same pure pipeline as the
//!   chat (`conversation.rs`, then `work.rs`), so it reads exactly like a chat. The file is read
//!   again only when it has grown (or the agent stopped working), and off the main thread: the
//!   pane shows what it last read until the new reading lands, so a long session never stalls a
//!   frame, and a pane left open costs nothing while nothing happens.
//! - Every agent's work shows live as it saves each step: the pane redraws when the registry
//!   says one changed (`ChatPanes::refresh_agents`).
//! - An agent started from a copy of the conversation shows from its directive on, not the
//!   copied chat.
//! - In a Team chat the pane shows the lead’s plan and assignments until an agent is
//!   picked: the lead's and the crew's models, what each spent on the request, the lead's todo
//!   list and the request's workers. Its chat side ([`TeamView`]) is read from the app as the pane
//!   draws ([`TeamSource`]), so it is never stale and nothing pushes it.

mod rail;
mod swarm;
mod team;
pub use swarm::SwarmSummary;

use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    path::PathBuf,
    rc::Rc,
};

use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, Hsla, ScrollHandle, ScrollWheelEvent, SharedString, Subscription, Window, div, prelude::*, px,
    relative,
};
use gpui_tokio::Tokio;
use wack_core::{
    HistoryEntry, Message,
    agents::{AgentInfo, Agents, COPY_DIRECTIVE, Status, Tier},
};

use crate::{
    actions::StopAgent,
    conversation::Conversation,
    icon::Icon,
    tags::Tag,
    text_field::{TextField, TextFieldEvent},
    theme::Theme,
    tooltip::tip,
    transcript::{self, AgentState, Handlers, Item},
    typography::{Type, Typography},
    work::{self, ReplyCache},
};

/// The sentence that opens a copy's directive, where its own work starts.
fn copy_mark() -> &'static str {
    COPY_DIRECTIVE.split_once(". ").map_or(COPY_DIRECTIVE, |(first, _)| first)
}

/// What a Team overview shows of the chat beside its agents.
#[derive(Clone, Debug, Default)]
pub struct TeamView {
    pub title: SharedString,
    /// The lead's model, and the crew's.
    pub lead: SharedString,
    pub crew: SharedString,
    /// Every token the lead's own turns used since the user's latest message.
    pub lead_tokens: u64,
    /// The lead's todo list: the plan it works to.
    pub todos: Vec<wack_core::todo::Task>,
}

/// Reads a chat's [`TeamView`] while its Team is on; `None` while it is off.
pub type TeamSource = Rc<dyn Fn(&App) -> Option<TeamView>>;

pub struct AgentsPane {
    board: swarm::Reader,
    agents: Agents,
    cwd: PathBuf,
    /// The agent whose work shows; the newest when none was picked.
    pub selected: Option<String>,
    /// The chat's Team, when it has one to show.
    team: Option<TeamSource>,
    /// The Team overview was picked over any agent.
    pub on_team: bool,
    team_scroll: ScrollHandle,
    task_toggles: HashMap<u64, bool>,
    task_folds: Rc<HashMap<String, transcript::Fold>>,
    rail_scroll: ScrollHandle,
    bead: Rc<std::cell::RefCell<crate::motion::Bead>>,
    last_worker: Option<String>,
    drafts: HashMap<String, String>,
    pub focus: FocusHandle,
    /// Each agent's work as last read, with what its file and status were then.
    read: HashMap<String, (Reading, Conversation)>,
    /// Readings under way, so one is never started twice.
    reading: HashMap<String, Reading>,
    replies: HashMap<String, ReplyCache>,
    /// Rows the user opened, and work logs they folded.
    open: HashSet<String>,
    folded: HashSet<String>,
    field: Entity<TextField>,
    /// What the last message sent came to: a word, or why it couldn't go.
    sent: Option<(SharedString, bool)>,
    /// The work's scroll: it follows new steps while the reader is at the bottom, and starts at
    /// the bottom (the latest step, or the report) when an agent is picked.
    scroll: ScrollHandle,
    /// Whether new steps keep the work scrolled to its end; scrolling up stops it until the
    /// reader returns to the bottom.
    follow_work: Rc<Cell<bool>>,
    /// Where each opened thought is scrolled, and whether it follows its newest words.
    follows: crate::transcript::Follows,
    _field: Subscription,
}

impl AgentsPane {
    pub fn new(agents: Agents, cwd: PathBuf, cx: &mut Context<Self>) -> Self {
        let field = cx.new(|cx| TextField::new(Type::Ui, "Message this agent", cx).multiline(4));
        let subscription = cx.subscribe(&field, |pane, _, event: &TextFieldEvent, cx| {
            if matches!(event, TextFieldEvent::Enter | TextFieldEvent::SendNow) {
                pane.send(cx);
            }
        });
        Self {
            board: swarm::Reader::new(cx),
            agents,
            cwd,
            selected: None,
            team: None,
            on_team: false,
            team_scroll: ScrollHandle::new(),
            task_toggles: HashMap::new(),
            task_folds: Default::default(),
            rail_scroll: ScrollHandle::new(),
            bead: Default::default(),
            last_worker: None,
            drafts: HashMap::new(),
            focus: cx.focus_handle(),
            read: HashMap::new(),
            reading: HashMap::new(),
            replies: HashMap::new(),
            open: HashSet::new(),
            folded: HashSet::new(),
            field,
            sent: None,
            scroll: ScrollHandle::new(),
            follow_work: Rc::new(Cell::new(true)),
            follows: Default::default(),
            _field: subscription,
        }
    }

    pub fn select(&mut self, id: String, cx: &mut Context<Self>) {
        if id.starts_with(wack_core::agents::swarm::PREFIX) {
            let members = self.board.key.as_ref() == Some(&id) && self.board.members;
            self.show_board(id, members, cx);
            return;
        }
        if self.selected.as_ref() != Some(&id) || self.on_team {
            self.sent = None;
            self.follow_work.set(true);
            self.scroll.scroll_to_bottom();
        }
        self.selected = Some(id);
        self.on_team = false;
        cx.notify();
    }

    /// Shows the Team overview, while the chat has a Team.
    pub fn select_team(&mut self, cx: &mut Context<Self>) {
        self.on_team = true;
        cx.notify();
    }

    pub fn set_team_source(&mut self, source: Option<TeamSource>, cx: &mut Context<Self>) {
        self.team = source;
        cx.notify();
    }

    /// How many are working, for the tab's count.
    pub fn working(&self) -> usize {
        self.agents.active().len()
    }

    fn picked(&self, list: &[AgentInfo]) -> Option<AgentInfo> {
        self.selected
            .as_ref()
            .and_then(|id| list.iter().find(|info| &info.id == id))
            .or_else(|| list.iter().rev().find(|info| info.status.active()))
            .or_else(|| list.last())
            .cloned()
    }

    /// Sends the field's text to the agent picked.
    fn send(&mut self, cx: &mut Context<Self>) {
        let text = self.field.read(cx).text().trim().to_string();
        let Some(id) = self.last_worker.clone() else { return };
        if text.is_empty() {
            return;
        }
        let agents = self.agents.clone();
        let recipient = id.clone();
        let draft = self.field.read(cx).text().to_owned();
        let work = Tokio::spawn(cx, async move { agents.message_from_user(&id, &text).await });
        cx.spawn(async move |pane, cx| {
            let result = work.await.unwrap_or_else(|_| Err("The message could not be sent.".into()));
            let _ = pane.update(cx, |pane, cx| {
                if pane.last_worker.as_ref() != Some(&recipient) {
                    if result.is_ok() && pane.drafts.get(&recipient) == Some(&draft) {
                        pane.drafts.remove(&recipient);
                    }
                    return;
                }
                match result {
                    Ok(message) => {
                        if pane.field.read(cx).text() == draft {
                            pane.field.update(cx, |field, cx| field.set_text("", cx));
                        }
                        pane.sent = Some((message.into(), false));
                    }
                    Err(message) => pane.sent = Some((message.into(), true)),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The agent's work as transcript items: what was last read of its file, with a new reading
    /// started when the file has grown or the agent stopped working since.
    fn items(&mut self, info: &AgentInfo, cx: &mut Context<Self>) -> Vec<Item> {
        let now = Reading { size: std::fs::metadata(&info.session).map(|meta| meta.len()).unwrap_or(0), active: info.status.active() };
        let stale = self.read.get(&info.id).is_none_or(|(read, _)| *read != now);
        if stale && self.reading.get(&info.id) != Some(&now) {
            self.reading.insert(info.id.clone(), now);
            let (id, path) = (info.id.clone(), info.session.clone());
            let read = cx.background_spawn(async move { read_work(&path, now.active) });
            cx.spawn(async move |pane, cx| {
                let conversation = read.await;
                let _ = pane.update(cx, |pane, cx| {
                    if pane.reading.get(&id) == Some(&now) {
                        pane.reading.remove(&id);
                    }
                    let current = pane.selected.as_deref() == Some(id.as_str());
                    // Near the bottom (or nothing to scroll yet): keep up with what it does next.
                    if current && pane.follow_work.get() {
                        let (offset, max) = (pane.scroll.offset().y, pane.scroll.max_offset().y);
                        if max - (-offset) < px(48.) {
                            pane.scroll.scroll_to_bottom();
                        }
                    }
                    pane.read.insert(id, (now, conversation));
                    cx.notify();
                });
            })
            .detach();
        }
        let Some((_, conversation)) = self.read.get(&info.id) else { return Vec::new() };
        let cache = self.replies.entry(info.id.clone()).or_default();
        let mut items = work::items(conversation, &self.cwd, &self.open, wack_core::tasks::now_millis(), cache);
        // Sub-agent views show every work log open; omit the per-turn Changes card.
        items.retain(|item| !matches!(item, Item::Changes(_)));
        // Its work is the point here: logs show open, live or settled, unless folded.
        for item in &mut items {
            if let Item::Work(log) = item {
                log.open = !self.folded.contains(log.key.as_ref());
            }
        }
        items
    }

    fn toggle(&mut self, key: SharedString, cx: &mut Context<Self>) {
        let key = key.to_string();
        if key.starts_with("turn-") && !key[5..].contains('-') {
            if !self.folded.remove(&key) {
                self.folded.insert(key);
            }
        } else if !self.open.remove(&key) {
            self.open.insert(key);
        }
        cx.notify();
    }

    fn scroll_work(&mut self, event: &ScrollWheelEvent, _: &mut Window, cx: &mut Context<Self>) {
        let dy = f32::from(event.delta.pixel_delta(px(18.)).y);
        if dy == 0. {
            return;
        }
        let next = follow_after_work_wheel(dy, f32::from(self.scroll.max_offset().y), f32::from(self.scroll.offset().y), self.follow_work.get());
        if self.follow_work.get() != next {
            self.follow_work.set(next);
            cx.notify();
        }
    }
}

/// Whether the worker transcript keeps following new steps after a wheel of `dy` (positive
/// scrolls up) at `offset` within `max` scroll distance.
fn follow_after_work_wheel(dy: f32, max: f32, offset: f32, follow: bool) -> bool {
    if dy == 0. {
        return follow;
    }
    if max <= 0.5 {
        return true;
    }
    if dy > 0. {
        false
    } else {
        max - (-offset) < 32.
    }
}

/// What an agent's work was read at: its session file's size, and whether it was working.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Reading {
    size: u64,
    active: bool,
}

/// An agent's session file as a conversation; a turn still being written shows as working, as
/// the chat's own does. Run off the main thread.
fn read_work(session: &std::path::Path, active: bool) -> Conversation {
    let history = wack_core::history(session).unwrap_or_default();
    let mut conversation = Conversation::from_history(&own_work(history));
    conversation.keep_finished_open = true;
    if active && let Some(crate::conversation::Entry::Turn(turn)) = conversation.entries.last_mut() {
        turn.live = true;
    }
    conversation
}

/// A copy's history from its directive on, the directive standing as its first message; anyone
/// else's whole.
fn own_work(history: Vec<HistoryEntry>) -> Vec<HistoryEntry> {
    let start = history.iter().rposition(|entry| matches!(entry, HistoryEntry::Message { message, .. } if message.text().contains(copy_mark())));
    let Some(start) = start else { return history };
    let mut own: Vec<HistoryEntry> = history.into_iter().skip(start).collect();
    if let Some(HistoryEntry::Message { message, .. }) = own.first_mut() {
        let text = message.text();
        let directive = text.split_once("Your task:").map(|(_, task)| task.trim().to_string()).unwrap_or(text);
        *message = Message::user(directive);
    }
    own
}

/// How an agent stands, as the row in the work log says it.
fn state(info: &AgentInfo) -> AgentState {
    match &info.status {
        Status::Queued => AgentState::Queued,
        Status::Running if info.background => AgentState::Background,
        Status::Running => AgentState::Working,
        Status::Done => AgentState::Done,
        Status::Failed { .. } => AgentState::Failed,
        Status::Stopped { .. } => AgentState::Stopped,
        Status::Interrupted => AgentState::Interrupted,
    }
}

fn role(info: &AgentInfo) -> String {
    if let Some(name) = info.role.strip_prefix(wack_core::agents::swarm::PREFIX) {
        return format!("@{name}");
    }
    let mut chars = info.role.chars();
    chars.next().map(|first| first.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

fn took(info: &AgentInfo, now: u64) -> String {
    work::duration(info.ended_at.unwrap_or(now).saturating_sub(info.started_at))
}

impl Render for AgentsPane {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let now = wack_core::tasks::now_millis();
        let list = self.agents.list();
        let team = self.team.clone().and_then(|source| source(cx));
        // A Team shows its overview until an agent is picked.
        let board = self.agents.board(self.board.key.as_deref());
        let showing = board.as_ref().filter(|b| {
            self.selected.is_none()
                && !self.on_team
                && (self.board.key.as_ref() == Some(&b.key) || b.phase == wack_core::agents::swarm::Phase::Live)
        });
        let overview = showing.is_none() && team.is_some() && (self.on_team || self.selected.is_none());
        let picked = if overview { None } else { self.picked(&list) };
        if showing.is_none() && !overview && picked.is_none() {
            return div()
                .track_focus(&self.focus)
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(6.))
                .child(Icon::Duck.view(px(18.), theme.text_faint))
                .child(div().typography(Type::Ui).text_color(theme.text_dim).child("No agents yet"))
                .child(
                    div()
                        .px(px(24.))
                        .text_center()
                        .typography(Type::Small)
                        .text_color(theme.text_faint)
                        .child("When the agent hands work to a sub-agent, its work shows here."),
                )
                .tag("agents-pane")
                .into_any_element();
        }

        let workers: Vec<_> = list
            .iter()
            .filter(|info| {
                !info.role.starts_with(wack_core::agents::swarm::PREFIX)
                    || board.as_ref().is_some_and(|b| b.members.iter().any(|m| m.id.as_ref() == Some(&info.id)))
            })
            .collect();
        let mut shell = div().track_focus(&self.focus).size_full().flex().flex_col();
        let mut nav = div().flex_none().flex().items_center().gap(px(6.)).px(px(12.)).py(px(7.)).border_b_1().border_color(theme.border);
        let link = |label: &'static str| {
            div()
                .id(label)
                .rounded_full()
                .px(px(10.))
                .py(px(4.))
                .flex()
                .items_center()
                .gap(px(5.))
                .bg(theme.accent_wash)
                .hover(|d| d.bg(theme.hover))
                .cursor_pointer()
                .typography(Type::UiStrong)
                .text_color(theme.accent_text)
                .child(Icon::ArrowLeft.view(px(12.), theme.accent_text))
                .child(label)
        };
        let mut links = false;
        if let Some(b) = board.as_ref().filter(|_| showing.is_none()) {
            let key = b.key.clone();
            nav = nav.child(link("Swarm").on_click(cx.listener(move |pane, _, _, cx| pane.select(key.clone(), cx))).tag("swarm-pill"));
            links = true;
        }
        if team.is_some() && !overview {
            nav = nav.child(link("Team").on_click(cx.listener(|pane, _, _, cx| pane.select_team(cx))).tag("team-pill"));
            links = true;
        }
        if showing.is_some()
            && let Some(other) = workers.iter().rev().find(|a| !a.role.starts_with(wack_core::agents::swarm::PREFIX))
        {
            let id = other.id.clone();
            nav = nav.child(link("Agents").on_click(cx.listener(move |pane, _, _, cx| pane.select(id.clone(), cx))));
            links = true;
        }
        if links {
            shell = shell.child(nav);
        }
        if let Some(b) = showing {
            return shell.child(self.board_view(b, &list, &theme, cx)).tag("agents-pane").into_any_element();
        }
        let Some(selected) = picked else {
            let this = self.agents.this_message();
            return shell
                .child(self.team_overview(&team.unwrap_or_default(), &workers, &this, now, &theme, cx))
                .tag("agents-pane")
                .into_any_element();
        };
        let rail = self.rail(&workers, &selected.id, board.as_ref(), &theme, cx);
        let member = selected.role.starts_with(wack_core::agents::swarm::PREFIX);
        let writable = !member
            || board.as_ref().is_some_and(|b| {
                b.phase == wack_core::agents::swarm::Phase::Live && b.members.iter().any(|m| !m.failed && m.id.as_ref() == Some(&selected.id))
            });
        let working = selected.status.active();
        let running = selected.status == Status::Running;
        let (word, colour) = transcript::agent_state_word(state(&selected), &theme);
        let stop_id = SharedString::from(selected.id.clone());
        let header = div()
            .flex_none()
            .px(px(14.))
            .py(px(10.))
            .border_b_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_none()
                            .size(px(24.))
                            .rounded_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .bg(if running { theme.accent_wash } else { theme.hover })
                            .child(if running {
                                crate::motion::paddling(div().child(Icon::Duck.view(px(13.), theme.accent_text))).into_any_element()
                            } else {
                                Icon::Duck.view(px(13.), theme.text_dim).into_any_element()
                            }),
                    )
                    .child(div().flex_1().min_w_0().truncate().typography(Type::UiStrong).text_color(theme.text).child(role(&selected)))
                    .child(div().flex_none().typography(Type::Small).text_color(colour).child(word))
                    .when(working, |line| {
                        line.child(
                            div()
                                .id("stop-agent")
                                .flex_none()
                                .h(px(22.))
                                .px(px(8.))
                                .rounded_full()
                                .bg(Hsla { a: 0.14, ..theme.danger })
                                .cursor_pointer()
                                .hover(|button| button.bg(Hsla { a: 0.22, ..theme.danger }))
                                .flex()
                                .items_center()
                                .gap(px(5.))
                                .tooltip(tip("Stop this agent; the chat is told"))
                                .on_click(move |_, window, cx| window.dispatch_action(Box::new(StopAgent { id: stop_id.clone() }), cx))
                                .child(Icon::Stop.view(px(10.), theme.danger))
                                .child(div().typography(Type::Small).text_color(theme.danger).child("Stop"))
                                .tag("stop-agent"),
                        )
                    }),
            )
            // The task wraps rather than cut off: it is what the agent was asked.
            .child(div().typography(Type::ChatTitle).text_color(theme.text).child(selected.description.clone()))
            .child(div().truncate().typography(Type::Small).text_color(theme.text_faint).child(format!(
                "{} · {} · {} tool{} · {} · {}{}",
                selected.id,
                selected.model,
                selected.tool_calls,
                if selected.tool_calls == 1 { "" } else { "s" },
                took(&selected, now),
                if selected.edits { "edits files" } else { "no edits" },
                if selected.round > 1 { format!(" · round {}", selected.round) } else { String::new() }
            )));

        let items = self.items(&selected, cx);
        let pane = cx.entity();
        let selection = crate::select::Selection::of(cx);
        let base_handlers = Handlers {
            toggle: std::rc::Rc::new(move |key, _, cx| pane.update(cx, |pane, cx| pane.toggle(key, cx))),
            open_link: std::rc::Rc::new(|url, _, cx| {
                if url.starts_with("https://") || url.starts_with("http://") {
                    cx.open_url(&url);
                }
            }),
            still: cx.reduce_motion(),
            // A sub-agent's messages are its parent's to rewind, never the user's: Copy only.
            prompts: Default::default(),
            clock: true,
            folds: Default::default(),
            follows: self.follows.clone(),
            reveals: Default::default(),
            ..Handlers::inert()
        }
        .with_selection(selection.clone(), crate::select::Scope::Agents);
        let mut work = div().px(px(16.)).py(px(14.)).flex().flex_col();
        if items.is_empty() {
            work = work.child(div().typography(Type::Small).text_color(theme.text_faint).child(if working {
                "Starting…"
            } else {
                "Nothing was saved of its work."
            }));
        }
        for (index, item) in items.iter().enumerate() {
            let previous = index.checked_sub(1).and_then(|index| items.get(index));
            let handlers = base_handlers.for_item(index);
            work = work.child(transcript::item(item, previous, &theme, &handlers));
        }
        let work = crate::select::SelectScope::new(crate::select::Scope::Agents, selection, work);

        let note = self.sent.clone();
        let footer = div()
            .flex_none()
            .px(px(12.))
            .py(px(8.))
            .border_t_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(
                div()
                    .min_h(px(34.))
                    .px(px(12.))
                    .py(px(7.))
                    .rounded(px(17.))
                    .bg(theme.hover)
                    .border_1()
                    .border_color(theme.border)
                    .child(self.field.clone()),
            )
            .child(
                div()
                    .px(px(6.))
                    .typography(Type::Small)
                    .text_color(match &note {
                        Some((_, true)) => theme.danger,
                        _ => theme.text_faint,
                    })
                    .child(match note {
                        Some((text, _)) => text,
                        None if member => "Posted publicly as @user on the swarm board.".into(),
                        None if working => "It reads your message before its next step.".into(),
                        None => "It works another round with what it learned; the chat hears its report.".into(),
                    }),
            );

        let work_area = div()
            .id("agent-work")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .on_scroll_wheel(cx.listener(Self::scroll_work))
            .child(work);
        let detail = div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(work_area)
            .when(writable, |d| d.child(footer));

        let detail = if cx.reduce_motion() {
            detail.into_any_element()
        } else {
            crate::motion::slide_in(SharedString::from(format!("worker-{}", selected.id)), detail, 10., 0.).into_any_element()
        };
        let column = div().flex_1().min_h_0().min_w_0().h_full().overflow_hidden().child(detail);
        shell.child(div().flex_1().min_h_0().flex().overflow_hidden().child(rail).child(column)).tag("agents-pane").into_any_element()
    }
}

/// Tokens a Team spent on the request: the lead's model (its own turns and the workers it put
/// on its model) and the crew's.
fn team_spend(team: &TeamView, this: &[AgentInfo]) -> (u64, u64) {
    let on = |lead: bool| this.iter().filter(|info| (info.tier == Some(Tier::Lead)) == lead).map(|info| work::spent(&info.spent)).sum::<u64>();
    (team.lead_tokens + on(true), on(false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wack_core::Role;

    #[test]
    fn the_lead_s_model_counts_its_own_turns_and_its_workers() {
        let worker = |tier: Option<Tier>, input: u64| AgentInfo {
            tier,
            spent: wack_core::Usage { input, output: 10, cache_read: 0, cache_write: 0 },
            ..crate::fixtures::team_agents(1_000_000, false).remove(0)
        };
        let team = TeamView { lead_tokens: 1_000, ..TeamView::default() };
        let this = [worker(Some(Tier::Lead), 90), worker(Some(Tier::Crew), 490), worker(None, 190)];
        assert_eq!(team_spend(&team, &this), (1_100, 700), "a worker saved before tiers counts as crew");
    }

    #[test]
    fn scrolling_up_releases_worker_follow_until_the_bottom_is_reached() {
        assert!(!follow_after_work_wheel(10., 400., -400., true), "up from the bottom stops following");
        assert!(!follow_after_work_wheel(-10., 400., -200., false), "down but still away stays released");
        assert!(follow_after_work_wheel(-10., 400., -380., false), "down near the bottom resumes");
        assert!(follow_after_work_wheel(10., 0., 0., false), "nothing to scroll stays following");
        assert!(follow_after_work_wheel(0., 400., -200., true));
    }

    #[test]
    fn a_copy_shows_from_its_directive_on() {
        let message = |role: Role, text: &str| {
            let mut message = Message::user(text);
            message.role = role;
            HistoryEntry::Message { message, usage: None, at: None, command: None, thought_ms: None }
        };
        let history = vec![
            message(Role::User, "The parent's question"),
            message(Role::Assistant, "The parent's answer"),
            message(Role::User, &format!("{COPY_DIRECTIVE}\n\nRename it.")),
            message(Role::Assistant, "Renamed."),
        ];
        let own = own_work(history);
        let texts: Vec<String> = own
            .iter()
            .map(|entry| match entry {
                HistoryEntry::Message { message, .. } => message.text(),
                _ => String::new(),
            })
            .collect();
        assert_eq!(texts, ["Rename it.", "Renamed."]);
        let whole = own_work(vec![message(Role::User, "Brief"), message(Role::Assistant, "Report")]);
        assert_eq!(whole.len(), 2);
    }
}
