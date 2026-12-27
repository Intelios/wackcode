//! Turns a [`Conversation`] into the rows the transcript draws: what each tool call says in the
//! work log, the diff an edit opens into, what a live group's line says it is doing
//! ([`now_doing`], held long enough to read: [`hold_line`]), how long a turn took, and which groups of steps have settled, or which live
//! group's burst of calls has landed, for the step-summary model to name ([`settled_groups`],
//! [`live_burst`]; a group is known by its first call's id). Pure, so it is tested here.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, Instant},
};

use gpui::SharedString;
use serde_json::Value;
use wack_core::agents::{AGENT, AGENT_MESSAGE, AgentInfo, Status, StoppedBy};

use crate::{
    conversation::{Compaction, Conversation, Entry, News, Step, ToolStep, Turn, TurnEnd},
    markdown,
    suggestions,
    transcript::{AgentLine, AgentState, AttachedFileShown, CommandShown, Detail, Diff, DiffLine, Doing, Item, LineKind, Meta, Target, Work, WorkRow},
};

/// Diff and output details show at most this many lines.
pub(crate) const DETAIL_LINES: usize = 60;
/// Unchanged lines kept around an edit's change.
const CONTEXT_LINES: usize = 2;

/// A reply's text with its parse, so the same text is never parsed twice.
type Parsed = (String, Rc<Vec<markdown::Block>>);

/// Incrementally parses growing Markdown text across safe top-level block boundaries so finished
/// paragraphs and code blocks are never re-parsed while a reply or thought streams.
pub(crate) struct IncrementalMarkdown {
    text: String,
    settled_len: usize,
    settled: Vec<markdown::Block>,
    blocks: Rc<Vec<markdown::Block>>,
}

impl IncrementalMarkdown {
    pub(crate) fn new(text: &str) -> Self {
        let settled_len = safe_markdown_split(text);
        let settled = if settled_len > 0 { markdown::parse(&text[..settled_len]) } else { Vec::new() };
        let mut all = settled.clone();
        all.extend(markdown::parse(&text[settled_len..]));
        Self { text: text.to_string(), settled_len, settled, blocks: Rc::new(all) }
    }

    pub(crate) fn update(&mut self, text: &str) -> Rc<Vec<markdown::Block>> {
        if self.text == text {
            return self.blocks.clone();
        }
        if text.starts_with(&self.text) {
            let tail = &text[self.settled_len..];
            let advance = safe_markdown_split(tail);
            if advance > 0 {
                self.settled.extend(markdown::parse(&tail[..advance]));
                self.settled_len += advance;
            }
            let mut all = self.settled.clone();
            all.extend(markdown::parse(&text[self.settled_len..]));
            let old_len = self.text.len();
            self.text.push_str(&text[old_len..]);
            self.blocks = Rc::new(all);
            return self.blocks.clone();
        }
        *self = Self::new(text);
        self.blocks.clone()
    }

    pub(crate) fn blocks(&self) -> Rc<Vec<markdown::Block>> {
        self.blocks.clone()
    }
}

/// Parsed replies, so a chat is not parsed again every time it is rebuilt. Keyed by entry index
/// and checked against the whole text: a reply can be moved into the work log and replaced by
/// one of the same length.
#[derive(Default)]
pub struct ReplyCache {
    parsed: Vec<Option<IncrementalMarkdown>>,
    /// A Chat reply's bubbles, by entry and by the bubble's place in it, so one streaming never
    /// pushes out another.
    pieces: HashMap<(usize, usize), Parsed>,
    /// Expanded compaction summaries, keyed by card toggle key.
    compactions: HashMap<String, Parsed>,
    /// Opened thoughts (live or settled), parsed incrementally across top-level paragraph
    /// boundaries so a fast-streaming thought shows its full reasoning from the beginning without
    /// reparsing the whole buffer on every token.
    thoughts: HashMap<String, CachedThought>,
    /// What each live group's line is showing, by group key, so its words stay up long enough
    /// to read across rebuilds ([`hold_line`]). A group drops out as it settles.
    lines: HashMap<String, LineHold>,
}

struct CachedThought {
    /// Trimmed source text that produced `blocks`.
    text: String,
    /// Shared copy of `text` for `Detail::Thought`, reused across redraws when unchanged.
    shared: SharedString,
    /// Byte offset into `text` up to which `settled` blocks were parsed at a safe boundary.
    settled_len: usize,
    /// Blocks parsed from `&text[..settled_len]`.
    settled: Vec<markdown::Block>,
    /// All blocks for `text` (`settled` + blocks parsed from `&text[settled_len..]`).
    blocks: Rc<Vec<markdown::Block>>,
}

impl ReplyCache {
    /// Bubble `piece` of entry `index`, parsed once for each text it has held.
    pub fn piece(&mut self, index: usize, piece: usize, text: &str) -> Rc<Vec<markdown::Block>> {
        match self.pieces.get(&(index, piece)) {
            Some((parsed, blocks)) if parsed == text => blocks.clone(),
            _ => {
                let blocks = Rc::new(markdown::parse(text));
                self.pieces.insert((index, piece), (text.to_string(), blocks.clone()));
                blocks
            }
        }
    }

    /// Expanded compaction summary for `key`, parsed once for each text it has held.
    pub fn compaction(&mut self, key: &str, text: &str) -> Rc<Vec<markdown::Block>> {
        match self.compactions.get(key) {
            Some((parsed, blocks)) if parsed == text => blocks.clone(),
            _ => {
                let blocks = Rc::new(markdown::parse(text));
                self.compactions.insert(key.to_string(), (text.to_string(), blocks.clone()));
                blocks
            }
        }
    }

    /// An opened thought's full text and Markdown blocks, parsed incrementally as it streams so
    /// already-finished paragraphs are never reparsed and the beginning is never truncated.
    pub fn thought(&mut self, key: &str, text: &str) -> (SharedString, Rc<Vec<markdown::Block>>) {
        if let Some(entry) = self.thoughts.get_mut(key) {
            if entry.text == text {
                return (entry.shared.clone(), entry.blocks.clone());
            }
            if text.starts_with(&entry.text) {
                let tail = &text[entry.settled_len..];
                let advance = safe_markdown_split(tail);
                if advance > 0 {
                    entry.settled.extend(markdown::parse(&tail[..advance]));
                    entry.settled_len += advance;
                }
                let mut all = entry.settled.clone();
                all.extend(markdown::parse(&text[entry.settled_len..]));
                let old_len = entry.text.len();
                entry.text.push_str(&text[old_len..]);
                entry.shared = entry.text.clone().into();
                entry.blocks = Rc::new(all);
                return (entry.shared.clone(), entry.blocks.clone());
            }
        }
        let settled_len = safe_markdown_split(text);
        let settled = if settled_len > 0 { markdown::parse(&text[..settled_len]) } else { Vec::new() };
        let mut all = settled.clone();
        all.extend(markdown::parse(&text[settled_len..]));
        let shared: SharedString = text.to_string().into();
        let blocks = Rc::new(all);
        self.thoughts.insert(
            key.to_string(),
            CachedThought { text: text.to_string(), shared: shared.clone(), settled_len, settled, blocks: blocks.clone() },
        );
        (shared, blocks)
    }

    /// The last parsed version of a thought, if it was opened before — reused while the row folds
    /// shut so closing it never flashes blank and never reparses new deltas.
    fn cached_thought(&self, key: &str) -> Option<(SharedString, Rc<Vec<markdown::Block>>)> {
        self.thoughts.get(key).map(|entry| (entry.shared.clone(), entry.blocks.clone()))
    }

    /// A live line is showing words held past their time, with newer ones waiting: the live turn
    /// should be rebuilt now, so the newer ones come in on time.
    pub fn line_due(&self) -> bool {
        let now = Instant::now();
        self.lines.values().any(|line| line.due(now))
    }

    /// Time until the earliest held live line is due to reveal newer words, if any is waiting.
    pub fn next_line_due(&self) -> Option<Duration> {
        let now = Instant::now();
        self.lines
            .values()
            .filter(|line| line.waiting)
            .map(|line| LINE_HOLD.saturating_sub(now.saturating_duration_since(line.since)))
            .min()
    }

    fn get(&mut self, index: usize, text: &str) -> Rc<Vec<markdown::Block>> {
        if self.parsed.len() <= index {
            self.parsed.resize_with(index + 1, || None);
        }
        match &mut self.parsed[index] {
            Some(parsed) => parsed.update(text),
            slot => {
                let parsed = IncrementalMarkdown::new(text);
                let blocks = parsed.blocks();
                *slot = Some(parsed);
                blocks
            }
        }
    }
}

/// Every transcript item for a conversation. `open` holds the keys of expanded rows, work logs
/// and folded turns, and the marks of work logs the reader folded ([`toggle_group`]).
pub fn items(conversation: &Conversation, cwd: &Path, open: &HashSet<String>, now: u64, cache: &mut ReplyCache) -> Vec<Item> {
    let mut items = Vec::new();
    for index in 0..conversation.entries.len() {
        entry_items(conversation, index, cwd, open, now, cache, &mut items);
    }
    items
}

/// The items for one entry, appended to `items`. A chat rebuilds only the entries that changed.
pub fn entry_items(
    conversation: &Conversation,
    index: usize,
    cwd: &Path,
    open: &HashSet<String>,
    now: u64,
    cache: &mut ReplyCache,
    items: &mut Vec<Item>,
) {
    let Some(entry) = conversation.entries.get(index) else {
        return;
    };
    {
        match entry {
            Entry::Prompt { text, steered, command, suggestion, pictures, files, .. } => {
                let key = format!("prompt-{index}");
                items.push(Item::Prompt {
                    number: conversation.prompt_number(index),
                    text: text.clone().into(),
                    steered: *steered,
                    command: command.as_ref().map(|command| CommandShown {
                        swarm: conversation.boards.get(&index).map(crate::panes::agents::SwarmSummary::from),
                        name: format!("/{}", command.name).into(),
                        args: command.args.clone().into(),
                        open: open.contains(&key),
                        key: key.into(),
                    }),
                    suggestion: suggestion.as_ref().map(|started| suggestions::sent_label(started.origin.as_ref())),
                    pictures: pictures.clone(),
                    files: files
                        .iter()
                        .enumerate()
                        .map(|(file_index, file)| {
                            let file_key = format!("prompt-{index}-file-{file_index}");
                            AttachedFileShown {
                                open: open.contains(&file_key),
                                key: file_key.into(),
                                name: file.name.clone(),
                                text: file.text.to_string().into(),
                                lines: file.lines(),
                            }
                        })
                        .collect(),
                })
            }
            Entry::Compacted(compaction) => {
                let key = format!("compact-{index}");
                items.push(Item::Compacted(crate::compaction_card::from_compaction(
                    compaction,
                    &key,
                    open.contains(&key),
                    cache,
                )));
            }
            Entry::Notice { text, failed } => items.push(Item::Notice { text: text.clone().into(), failed: *failed }),
            Entry::Rewound { files, canvas, plan } => items.push(Item::Rewound { files: *files, canvas: *canvas, plan: *plan }),
            Entry::News(news) => {
                let mut row = news_row(news, &format!("news-{index}"));
                row.open = row.detail.is_some() && open.contains(row.key.as_ref());
                items.push(Item::News(row));
            }
            Entry::Turn(turn) => {
                let key = format!("turn-{index}");
                for notice in &turn.leading_notices {
                    items.push(Item::Notice { text: notice.clone().into(), failed: false });
                }
                // A turn folds its work behind one line over its answer once the user has answered
                // it, or once its run finished with an answer to show ([`finished`]).
                let rescued = rescued_answer(conversation, index, turn);
                let earlier = !turn.steps.is_empty() && (answered(conversation, index) || finished(conversation, index, turn, rescued.is_some()));
                let shown = !earlier || {
                    let fold = format!("{key}-fold");
                    let unfolded = open.contains(&fold);
                    items.push(Item::Earlier { label: earlier_label(turn).into(), open: unfolded, key: fold.into() });
                    unfolded
                };
                if shown {
                    turn_work_items(conversation, index, cwd, open, now, cache, items);
                }
                let outcomes: Vec<wack_canvas::tools::Outcome> = turn
                    .steps
                    .iter()
                    .filter_map(|step| match step {
                        Step::Tool(tool) if tool.name == wack_canvas::tools::CANVAS => tool.result.as_ref(),
                        _ => None,
                    })
                    .filter(|result| !result.is_error)
                    .filter_map(|result| wack_canvas::tools::outcome(&result.text))
                    .collect();
                for card in crate::canvas_card::cards(&key, &outcomes, turn.live) {
                    items.push(Item::Canvas(card));
                }
                // A plan proposed in prose shows as the card, not twice.
                let reply = match &turn.proposal {
                    Some(_) => without_proposed_plan(&turn.reply),
                    None => turn.reply.clone(),
                };
                if !reply.trim().is_empty() {
                    let blocks = cache.get(index, &reply);
                    let images: Vec<_> = crate::pictures::referenced(&blocks).iter().map(|reference| crate::pictures::ReplyImage::resolved(reference, &conversation.pictures)).collect();
                    items.push(Item::Reply { key: format!("reply-{index}").into(), blocks, images, live: turn.live, source: turn.live.then(|| reply.trim_end().to_string().into()) });
                } else if !shown && let Some((step_index, text)) = rescued {
                    // Unfolded, the work shows these words where they were written.
                    let blocks = cache.piece(index, step_index, text.trim());
                    let images: Vec<_> = crate::pictures::referenced(&blocks).iter().map(|reference| crate::pictures::ReplyImage::resolved(reference, &conversation.pictures)).collect();
                    items.push(Item::Reply { key: format!("reply-{index}-{step_index}").into(), blocks, images, live: false, source: None });
                }
                if let Some(proposal) = &turn.proposal {
                    let current = conversation.awaiting == Some(index);
                    let total_versions = conversation
                        .entries
                        .iter()
                        .filter(|entry| matches!(entry, Entry::Turn(turn) if turn.proposal.is_some()))
                        .count();
                    let version = conversation.entries[..=index]
                        .iter()
                        .filter(|entry| matches!(entry, Entry::Turn(turn) if turn.proposal.is_some()))
                        .count();
                    let summary = crate::plan_card::summarize(&proposal.text);
                    items.push(Item::Plan(crate::plan_card::PlanCard {
                        key: format!("plan-{index}").into(),
                        id: crate::conversation::PlanDocId::Turn(index),
                        version,
                        total_versions,
                        title: summary.title,
                        excerpt: summary.excerpt,
                        sections: summary.sections,
                        doc_count: 1,
                        status: proposal.status,
                        current,
                        confirming_discard: current && conversation.plan_view.confirming_discard,
                        notice: current.then(|| conversation.plan_view.notice.clone().map(Into::into)).flatten(),
                    }));
                }
                // The files a settled turn edited or created, and the follow-ups it filed: cards
                // wait for the run, so they never appear above a reply still being written.
                if !turn.live {
                    if let Some(card) = crate::changes_card::from_turn(turn, &key, cwd, open) {
                        items.push(Item::Changes(card));
                    }
                    let view = &conversation.suggestion_view;
                    let cards: Vec<crate::suggestion::Item> = turn
                        .steps
                        .iter()
                        .filter_map(|step| match step {
                            Step::Tool(tool) => suggestions::card_from_step(tool),
                            _ => None,
                        })
                        .map(|card| {
                            let state = if view.dismissed.contains(&card.id) {
                                crate::suggestion::State::Dismissed
                            } else if let Some((chat, name)) = view.links.get(&card.id) {
                                crate::suggestion::State::OpenedIn { chat: chat.clone(), name: name.clone().into() }
                            } else if conversation.started.contains(&card.id) {
                                crate::suggestion::State::StartedHere
                            } else if view.queued.contains(&card.id) {
                                crate::suggestion::State::Queued
                            } else {
                                crate::suggestion::State::Open
                            };
                            crate::suggestion::Item::new(card, state, open, view.model_missing)
                        })
                        .collect();
                    if !cards.is_empty() {
                        items.push(Item::Suggestions(crate::suggestion::Tray { cards }));
                    }
                }
                if turn.live
                    && let Some(retry) = &turn.retrying
                {
                    items.push(Item::Retrying(crate::transcript::RetryBanner::from_state(retry, &key, now, false)));
                }
                for notice in &turn.notices {
                    items.push(Item::Notice { text: notice.clone().into(), failed: false });
                }
                let is_last = index + 1 == conversation.entries.len();
                match &turn.end {
                    Some(TurnEnd::Stopped) => items.push(Item::Notice { text: "Stopped.".into(), failed: false }),
                    Some(TurnEnd::CutOff) => items.push(Item::Notice {
                        text: "The reply reached its length limit before it was finished.".into(),
                        failed: true,
                    }),
                    Some(TurnEnd::Refused) => {
                        items.push(Item::Notice { text: "The model declined to continue.".into(), failed: true })
                    }
                    Some(TurnEnd::Failed(message)) => items.push(Item::Failed {
                        key: format!("{key}-failed").into(),
                        message: message.clone().into(),
                        can_retry: is_last && !turn.live,
                        indented: false,
                    }),
                    Some(TurnEnd::Done) | None => {}
                }

            }
        }
    }
}

/// Whether a later message of the user's answered turn `index`. A steered message is part of
/// the run it steered, so not an answer.
fn answered(conversation: &Conversation, index: usize) -> bool {
    conversation.entries[index + 1..].iter().any(|entry| matches!(entry, Entry::Prompt { steered: false, .. }))
}

/// Whether turn `index`'s run is over, done, with something to show under the fold: an answer,
/// a plan, or (for a turn a message steered) the turns after it. The reader then sees the answer
/// as soon as it lands, its work behind "Worked for". A run stopped, failed or cut off stays open
/// to show where it ended, and so does a turn whose agents are still out (their rows are where
/// they are opened). A sub-agent's own view keeps its work open ([`Conversation::keep_finished_open`]).
fn finished(conversation: &Conversation, index: usize, turn: &Turn, rescued: bool) -> bool {
    let entries = &conversation.entries;
    let Some(last) = chain_last(entries, index) else {
        return false;
    };
    let steered_on = matches!(entries.get(index + 1), Some(Entry::Prompt { steered: true, .. }));
    let shows = !turn.reply.trim().is_empty() || rescued || turn.proposal.is_some() || steered_on;
    !conversation.keep_finished_open && !last.live && last.end == Some(TurnEnd::Done) && shows && !agents_out(turn, &conversation.agents)
}

/// The last turn of the run turn `index` is in: steered messages carry a run on into a new turn.
fn chain_last(entries: &[Entry], index: usize) -> Option<&Turn> {
    let Some(Entry::Turn(first)) = entries.get(index) else {
        return None;
    };
    let mut last = first;
    let mut at = index;
    while let (Some(Entry::Prompt { steered: true, .. }), Some(Entry::Turn(next))) = (entries.get(at + 1), entries.get(at + 2)) {
        last = next;
        at += 2;
    }
    Some(last)
}

/// The entry the run ending at the last entry began with: back over steered messages to the turn
/// they steered, so a finished run refolds every turn of it.
pub fn run_start(entries: &[Entry]) -> usize {
    let mut at = entries.len().saturating_sub(1);
    while at >= 2
        && matches!(entries[at], Entry::Turn(_))
        && matches!(entries[at - 1], Entry::Prompt { steered: true, .. })
        && matches!(entries[at - 2], Entry::Turn(_))
    {
        at -= 2;
    }
    at
}

/// Whether any agent `turn` started is still out.
fn agents_out(turn: &Turn, agents: &HashMap<String, AgentInfo>) -> bool {
    turn.steps.iter().any(|step| match step {
        Step::Tool(tool) => is_agent_row(tool, agents) && agents.get(&tool.id).is_some_and(|info| agent_state(info).working()),
        _ => false,
    })
}

/// A settled turn's answer when a bookkeeping call or a thought after it moved it into the work
/// (`Turn::settle_reply`): its last words, when all that came after was a todo update, a
/// suggested task or thinking. Never words a steered message cut into.
fn rescued_answer<'a>(conversation: &Conversation, index: usize, turn: &'a Turn) -> Option<(usize, &'a str)> {
    let steered_on = matches!(conversation.entries.get(index + 1), Some(Entry::Prompt { steered: true, .. }));
    if turn.live || steered_on || !turn.reply.trim().is_empty() {
        return None;
    }
    let (at, text) = turn.steps.iter().enumerate().rev().find_map(|(at, step)| match step {
        Step::Note(text) if !text.trim().is_empty() => Some((at, text.as_str())),
        _ => None,
    })?;
    let bookkeeping = turn.steps[at + 1..].iter().all(|step| match step {
        Step::Thought(_) => true,
        Step::Tool(tool) => tool.name == wack_core::todo::TODO || tool.name == wack_core::suggest::SUGGEST_TASK,
        _ => false,
    });
    bookkeeping.then_some((at, text))
}

/// The entry a transcript key belongs to (`turn-3`, `turn-3.1-shut`, `turn-3-12`, `prompt-4`),
/// or `None` for keys named by a call's id, which never repeat.
pub fn key_entry(key: &str) -> Option<usize> {
    let rest = ["turn-", "prompt-", "news-", "compact-", "plan-", "reply-"].iter().find_map(|prefix| key.strip_prefix(prefix))?;
    let digits = rest.find(|character: char| !character.is_ascii_digit()).unwrap_or(rest.len());
    rest[..digits].parse().ok()
}

/// The lines a group's edits added and removed between them, for its folded line: `None` when
/// none changed. Failed and unfinished edits count nothing.
fn edited_lines(rows: &[WorkRow]) -> Option<(u32, u32)> {
    let (added, removed) = rows.iter().fold((0u32, 0u32), |(added, removed), row| match row.meta {
        Meta::Lines { added: more, removed: fewer } => (added.saturating_add(more), removed.saturating_add(fewer)),
        _ => (added, removed),
    });
    (added > 0 || removed > 0).then_some((added, removed))
}

/// The mark a reader's fold leaves on a work group, so agents still out no longer hold it open.
fn shut_key(key: &str) -> String {
    format!("{key}-shut")
}

/// Opens or folds work group `key`, which is `shown` now. A fold is remembered as well as an
/// opening, since a group whose agents are out shows open without being in `open`.
pub fn toggle_group(open: &mut HashSet<String>, key: &str, shown: bool) {
    let shut = shut_key(key);
    if shown {
        open.remove(key);
        open.insert(shut);
    } else {
        open.remove(&shut);
        open.insert(key.to_string());
    }
}

/// Emits the work logs, standalone commit milestone rows, and mid-turn compaction cards for
/// `turn`, splitting work groups wherever a `git commit` or compaction lands so each stands
/// visible in chronological order outside folded work.
fn turn_work_items(
    conversation: &Conversation,
    index: usize,
    cwd: &Path,
    open: &HashSet<String>,
    now: u64,
    cache: &mut ReplyCache,
    items: &mut Vec<Item>,
) {
    let Some(Entry::Turn(turn)) = conversation.entries.get(index) else {
        return;
    };
    let key = format!("turn-{index}");
    let agents = &conversation.agents;
    if turn.steps.is_empty() {
        if turn.live && turn.retrying.is_none() {
            items.push(Item::Work(Work {
                open: true,
                summary: summary(turn, now).into(),
                tally: "".into(),
                label: "".into(),
                live: true,
                doing: Some(if turn.waiting_for_answer { waiting_for_answer() } else { Doing::Starting }),
                thinking: false,
                rows: Vec::new(),
                key: key.to_string().into(),
                named: None,
                lines: None,
            }));
        }
        return;
    }

    let mut chunks = chunks(turn);

    // While a turn is live, its latest step is a finished commit or compaction, and no reply has
    // arrived yet, keep a live trailing work chip below it so the paddling duck shows the model is
    // still working on what comes next.
    let trailing_milestone = matches!(chunks.last(), Some(Chunk::Commit(tool)) if tool.result.is_some())
        || matches!(chunks.last(), Some(Chunk::Compacted(..)));
    if turn.live && turn.reply.trim().is_empty() && (trailing_milestone || (turn.waiting_for_answer && !matches!(chunks.last(), Some(Chunk::Work(_))))) {
        chunks.push(Chunk::Work(Vec::new()));
    }

    let work_count = chunks.iter().filter(|chunk| matches!(chunk, Chunk::Work(_))).count();
    let last_chunk = chunks.len().saturating_sub(1);
    let mut work_index = 0usize;

    for (chunk_index, chunk) in chunks.into_iter().enumerate() {
        let is_last = chunk_index == last_chunk;
        match chunk {
            Chunk::Commit(tool) => {
                items.push(Item::Commit(crate::commit::from_tool(tool, turn.live, open.contains(&tool.id))));
            }
            Chunk::Compacted(step_index, compaction) => {
                let card_key = format!("{key}-compact-{step_index}");
                items.push(Item::Compacted(crate::compaction_card::from_compaction(
                    compaction,
                    &card_key,
                    open.contains(&card_key),
                    cache,
                )));
            }
            Chunk::Prose(step_index, text) => {
                let blocks = cache.piece(index, step_index, text.trim());
                let images: Vec<_> = crate::pictures::referenced(&blocks).iter().map(|reference| crate::pictures::ReplyImage::resolved(reference, &conversation.pictures)).collect();
                items.push(Item::Reply { key: format!("reply-{index}-{step_index}").into(), blocks, images, live: false, source: None });
            }
            Chunk::Work(steps) => {
                // First work group keeps `turn-{index}`; later ones use `turn-{index}.{n}` (no
                // extra `-`, so `AgentsPane::toggle` still recognises them as work-log keys).
                let group_key = if work_index == 0 { key.to_string() } else { format!("{key}.{work_index}") };
                work_index += 1;
                let group_live = turn.live && is_last;
                let last_step = steps.last().map(|(step_index, _)| *step_index);
                let mut rows: Vec<WorkRow> = steps
                    .iter()
                    // The todo list has its own place by the composer; its calls are bookkeeping.
                    .filter(|(_, step)| !matches!(step, Step::Tool(tool) if tool.name == wack_core::todo::TODO))
                    .map(|(step_index, step)| {
                        // The thought the model is having now: the last step of a live group, with
                        // its thinking stream still open and no words after it yet.
                        let thinking_now = group_live && turn.is_thinking() && Some(*step_index) == last_step && turn.reply.trim().is_empty();
                        step_row(step, &format!("{key}-{step_index}"), cwd, group_live, thinking_now, open, agents, now, cache)
                    })
                    .collect();
                // In-project files read by name alone, except where a collision or a generic
                // name would make the row ambiguous: those get their folder back, faint.
                disambiguate_paths(&mut rows);
                if rows.is_empty() && !group_live {
                    continue;
                }
                // Counted as the steps they were; drawn with pictures read one after another as
                // one row.
                // The step-summary model's words once it has them, else the app's own sentence.
                let summarised = group_id(&steps).and_then(|id| conversation.summaries.get(id));
                let named = group_id(&steps).and_then(|id| conversation.named.get(id)).copied();
                let (group_tally, group_label) = (tally(&rows), summarised.cloned().unwrap_or_else(|| sentence(&rows)));
                let lines = edited_lines(&rows);
                let rows = gather_pictures(rows, open);
                // Agents still out keep their work group open, live or settled.
                let agents_out = rows.iter().any(|row| row.agent.as_ref().is_some_and(|agent| agent.state.working()));
                // Only a single work group in a settled turn carries the turn's total duration;
                // when commits split a turn into several groups, each settled group reads "Worked".
                let group_summary = if group_live || (work_count == 1 && !turn.live) {
                    summary(turn, now)
                } else {
                    "Worked".to_string()
                };
                let thinking = group_live
                    && turn.is_thinking()
                    && turn.reply.trim().is_empty()
                    && matches!(steps.last().map(|(_, step)| *step), Some(Step::Thought(_)));
                // While live, the line says what it is doing, the step-summary model's live words
                // standing in once they cover its newest call; they come in as a settled one's do.
                let live_summary = group_live
                    .then(|| group_id(&steps).and_then(|id| conversation.live_summaries.get(id)))
                    .flatten()
                    .filter(|live| counted_calls(&steps).last().is_some_and(|call| call.id == live.through));
                // Held long enough to read: newer words wait for the line's current ones to have
                // been up [`LINE_HOLD`], and a summary rises in when the line first shows it.
                let (doing, named) = if group_live {
                    let (wanted, step) = if turn.waiting_for_answer {
                        (waiting_for_answer(), None)
                    } else {
                        line_now(&rows, live_summary.map(|live| live.text.as_str()))
                    };
                    let line = hold_line(cache.lines.get(&group_key), wanted, step, Instant::now(), now);
                    let named = matches!(line.doing, Doing::Summary(_)).then_some(line.since);
                    let doing = line.doing.clone();
                    cache.lines.insert(group_key.clone(), line);
                    (Some(doing), named)
                } else {
                    cache.lines.remove(&group_key);
                    (None, named)
                };
                // Folded to its line until the reader opens it, live or settled, Claude Desktop's
                // way; but open while agents it started are out, their rows being where they are
                // opened, unless the reader folded it ([`toggle_group`]). Opened live, it stays
                // open as it settles: it is the same key.
                let shown = !open.contains(&shut_key(&group_key)) && (open.contains(&group_key) || agents_out);
                items.push(Item::Work(Work {
                    open: shown,
                    summary: group_summary.into(),
                    tally: group_tally.into(),
                    label: group_label.into(),
                    live: group_live,
                    doing,
                    thinking,
                    rows,
                    key: group_key.into(),
                    named,
                    lines,
                }));
            }
        }
    }
}

/// A turn's steps as the transcript lays them out: groups of work, split by what the model said
/// between them, commits and compactions.
enum Chunk<'a> {
    Work(Vec<(usize, &'a Step)>),
    Commit(&'a ToolStep),
    Compacted(usize, &'a Compaction),
    /// What the model said between steps: its own words, never folded into a group.
    Prose(usize, &'a str),
}

fn chunks(turn: &Turn) -> Vec<Chunk<'_>> {
    let mut chunks: Vec<Chunk<'_>> = Vec::new();
    for (step_index, step) in turn.steps.iter().enumerate() {
        if let Step::Note(text) = step {
            if !text.trim().is_empty() {
                chunks.push(Chunk::Prose(step_index, text));
            }
        } else if let Step::Compacted(compaction) = step {
            chunks.push(Chunk::Compacted(step_index, compaction));
        } else if let Step::Tool(tool) = step
            && crate::commit::is_commit_tool(tool)
        {
            chunks.push(Chunk::Commit(tool));
        } else if let Some(Chunk::Work(group)) = chunks.last_mut() {
            group.push((step_index, step));
        } else {
            chunks.push(Chunk::Work(vec![(step_index, step)]));
        }
    }
    chunks
}

/// The calls of a group that count as its steps: the todo list's are bookkeeping.
fn counted_calls<'a>(steps: &'a [(usize, &'a Step)]) -> impl Iterator<Item = &'a ToolStep> {
    steps.iter().filter_map(|(_, step)| match step {
        Step::Tool(tool) if tool.name != wack_core::todo::TODO => Some(tool),
        _ => None,
    })
}

/// A group's lasting name: the id of its first call, which stays as the group grows. A group
/// with no call has none.
fn group_id<'a>(steps: &'a [(usize, &'a Step)]) -> Option<&'a str> {
    steps.iter().find_map(|(_, step)| match step {
        Step::Tool(tool) => Some(tool.id.as_str()),
        _ => None,
    })
}

/// Steps worth a summary from the step-summary model: a group that has settled, or the newest
/// burst of calls in a live one ([`live_burst`]).
#[derive(Clone, Debug, PartialEq)]
pub struct SummaryJob {
    /// The group's id ([`group_id`]), which the summary is kept under.
    pub id: String,
    /// The newest call the steps hold.
    pub through: String,
    /// The steps start at the group's first call.
    pub whole: bool,
    /// What the agent meant: its words just before the group, or else the user's message.
    pub intent: String,
    pub steps: Vec<wack_core::step_summary::Step>,
}

/// The calls of a group as the step-summary model is told them.
fn summary_steps(calls: &[&ToolStep]) -> Vec<wack_core::step_summary::Step> {
    calls
        .iter()
        .map(|tool| {
            let result = tool.result.as_ref();
            wack_core::step_summary::Step {
                tool: tool.name.clone(),
                input: tool.input.as_ref().map(Value::to_string).unwrap_or_default(),
                output: result.map(|result| result.text.chars().take(JOB_OUTPUT_CHARS).collect()).unwrap_or_default(),
                failed: result.is_some_and(|result| result.is_error),
            }
        })
        .collect()
}

/// The newest burst of calls in `turn`'s live group, once every call in it is answered (the
/// model is about to be asked again): the calls after `covered[group]`, the newest call an
/// earlier burst was asked about, when there are at least
/// [`wack_core::step_summary::MIN_STEPS`] of them. Fewer wait to join the next burst: one
/// step's own words already say it. `prompt` is the user's message the turn answers.
pub fn live_burst(turn: &Turn, prompt: &str, covered: &HashMap<String, String>) -> Option<SummaryJob> {
    if !turn.live || !turn.reply.trim().is_empty() {
        return None;
    }
    let chunks = chunks(turn);
    let Some(Chunk::Work(steps)) = chunks.last() else { return None };
    let intent = match chunks.iter().rev().nth(1) {
        Some(Chunk::Prose(_, text)) => text,
        _ => prompt,
    };
    let id = group_id(steps)?;
    let calls: Vec<&ToolStep> = counted_calls(steps).collect();
    if calls.iter().any(|tool| tool.result.is_none()) {
        return None;
    }
    let from = match covered.get(id) {
        Some(through) => calls.iter().position(|tool| &tool.id == through).map_or(0, |at| at + 1),
        None => 0,
    };
    let burst = &calls[from.min(calls.len())..];
    if burst.len() < wack_core::step_summary::MIN_STEPS {
        return None;
    }
    Some(SummaryJob {
        id: id.to_string(),
        through: burst.last()?.id.clone(),
        whole: from == 0,
        intent: intent.to_string(),
        steps: summary_steps(burst),
    })
}

/// Each output is cut to this many characters before the request cuts it again: enough for the
/// model, without copying a long result around.
const JOB_OUTPUT_CHARS: usize = 400;

/// The groups of `turn` that have settled, hold at least
/// [`wack_core::step_summary::MIN_STEPS`] steps and are `wanted` (by id): a group settles when
/// the model writes after it, or the turn ends, with every call answered. `prompt` is the user's
/// message the turn answers.
pub fn settled_groups(turn: &Turn, prompt: &str, wanted: impl Fn(&str) -> bool) -> Vec<SummaryJob> {
    let chunks = chunks(turn);
    let last = chunks.len().saturating_sub(1);
    let mut jobs = Vec::new();
    let mut before: Option<&str> = None;
    for (index, chunk) in chunks.iter().enumerate() {
        match chunk {
            Chunk::Prose(_, text) => before = Some(text),
            Chunk::Work(steps) => {
                let intent = before.take().unwrap_or(prompt);
                let open = turn.live && index == last && turn.reply.trim().is_empty();
                let calls: Vec<&ToolStep> = counted_calls(steps).collect();
                let answered = calls.iter().all(|tool| tool.result.is_some());
                let Some(id) = group_id(steps) else { continue };
                if open || !answered || calls.len() < wack_core::step_summary::MIN_STEPS || !wanted(id) {
                    continue;
                }
                let through = calls.last().map(|tool| tool.id.clone()).unwrap_or_default();
                jobs.push(SummaryJob { id: id.to_string(), through, whole: true, intent: intent.to_string(), steps: summary_steps(&calls) });
            }
            _ => before = None,
        }
    }
    jobs
}

/// The live summary that already names a group settling as `job`, if one covered all of it:
/// the group keeps it, with no second request.
pub fn named_live<'a>(job: &SummaryJob, live: Option<&'a crate::conversation::LiveSummary>) -> Option<&'a str> {
    live.filter(|live| live.whole && live.through == job.through).map(|live| live.text.as_str())
}

/// Whether the live summary out now, `out`, will name a group settling as `job` when it answers:
/// it was asked about all of the group, through the same last call. The group waits for it.
pub fn named_by(job: &SummaryJob, out: &SummaryJob) -> bool {
    out.id == job.id && out.whole && out.through == job.through
}

/// Pictures the model read one after another, as one row: "Read 3 images", their thumbnails
/// along it, opening to the files they came from. A read still under way stays its own row until
/// it has its picture. Keyed by the first, so the row holds still as more join it.
fn gather_pictures(rows: Vec<WorkRow>, open: &HashSet<String>) -> Vec<WorkRow> {
    let picture_read = |row: &WorkRow| row.inline_pictures() && !row.meta.running();
    let mut gathered: Vec<WorkRow> = Vec::with_capacity(rows.len());
    // The files the last gathered row's pictures came from, while it is a run of them.
    let mut files: Vec<String> = Vec::new();
    for row in rows {
        let joins = picture_read(&row) && gathered.last().is_some_and(&picture_read);
        if !joins {
            files = match &row.target {
                Target::Path { full, .. } if picture_read(&row) => vec![full.to_string()],
                Target::Code(path) if picture_read(&row) => vec![path.to_string()],
                _ => Vec::new(),
            };
            gathered.push(row);
            continue;
        }
        match &row.target {
            Target::Path { full, .. } => files.push(full.to_string()),
            Target::Code(path) => files.push(path.to_string()),
            _ => {}
        }
        let Some(last) = gathered.last_mut() else { continue };
        last.pictures.extend(row.pictures);
        let count = last.pictures.len();
        last.target = Target::Words(plural(count, "image", "images").into());
        last.meta = Meta::None;
        last.detail = (!files.is_empty()).then(|| Detail::Output(files.join("\n").into()));
        last.open = last.detail.is_some() && open.contains(last.key.as_ref());
    }
    gathered
}

/// What an earlier turn's folded line says: "Worked for 1m 12s", or how many steps it took when
/// its times were not saved.
fn earlier_label(turn: &Turn) -> String {
    match (turn.started, turn.ended) {
        (Some(started), Some(ended)) if ended > started => format!("Worked for {}", duration(ended - started)),
        _ => match turn.steps.iter().filter(|step| matches!(step, Step::Tool(_))).count() {
            0 => "Worked".into(),
            steps => format!("Worked through {}", plural(steps, "step", "steps")),
        },
    }
}

/// "Working for 8s", "Retrying in 3s (1/5)", "Worked for 19s", or "Worked" when times were not saved.
pub fn summary(turn: &Turn, now: u64) -> String {
    if turn.live {
        if let Some(retrying) = &turn.retrying {
            return retrying.short_status(now);
        }
        // Never "Working for 0s": the time shows once there is a second of it.
        return match turn.started.filter(|started| now.saturating_sub(*started) >= 1000) {
            Some(started) => format!("Working for {}", duration(now.saturating_sub(started))),
            None => "Working".into(),
        };
    }
    match (turn.started, turn.ended) {
        (Some(started), Some(ended)) if ended > started => format!("Worked for {}", duration(ended - started)),
        _ => "Worked".into(),
    }
}

/// What a log did, counted: "2 reads · 1 search · 1 edit · 1 command". Thoughts, notes and
/// smaller tools are left out; empty when nothing counted.
pub fn tally(rows: &[WorkRow]) -> String {
    const KINDS: [(&[&str], &str, &str); 13] = [
        (&[AGENT_VERB], "agent", "agents"),
        (&["Drew"], "drawing", "drawings"),
        (&BROWSER_VERBS, "browser step", "browser steps"),
        (&COMPUTER_VERBS, "Mac step", "Mac steps"),
        (&["Used skill"], "skill", "skills"),
        (&["Read"], "read", "reads"),
        (&["Fetched"], "page", "pages"),
        (&["Searched", "Searched the web", "Found", "Listed", "Looked for"], "search", "searches"),
        (&["Edited", "Wrote"], "edit", "edits"),
        (&["Ran", "Watching"], "command", "commands"),
        (&["Asked"], "question", "questions"),
        (&["Used"], "MCP call", "MCP calls"),
        (&["Saved memory", "Updated memory", "Recalled memory", "Forgot memory"], "memory note", "memory notes"),
    ];
    KINDS
        .iter()
        .filter_map(|(verbs, one, many)| {
            let count = rows.iter().filter(|row| verbs.contains(&row.verb.as_ref())).count();
            (count > 0).then(|| format!("{count} {}", if count == 1 { one } else { many }))
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

/// The step under way in the present tense, with a path cut to its file ("Editing retry.rs",
/// "Running cargo test"); a command the model described says what it said it does ("Running the
/// test suite"). `None` between steps.
pub fn activity(rows: &[WorkRow]) -> Option<String> {
    let row = rows.iter().rev().find(|row| row.meta.running())?;
    if let (true, Target::Words(described)) = (is_command_verb(&row.verb), &row.target) {
        return Some(capitalised(&progressive(described).unwrap_or_else(|| described.to_string())));
    }
    let verb = present(&row.verb);
    let target = match &row.target {
        Target::Path { name, .. } => name.to_string(),
        Target::Code(text) if row.verb.as_ref() == "Fetched" => text.split('/').next().unwrap_or(text).to_string(),
        Target::Code(text) if row.verb.as_ref() != "Ran" => text.rsplit('/').next().unwrap_or(text).to_string(),
        Target::Code(text) | Target::Words(text) | Target::Note(text, _) => text.to_string(),
        Target::Thought(_) | Target::Stream(_) => String::new(),
    };
    Some(if target.is_empty() {
        verb.to_string()
    } else if verb.is_empty() {
        target
    } else {
        format!("{verb} {target}")
    })
}

/// Verbs of shell commands, and of waiting on them: while one runs, its words sweep in the
/// accent and its clock counts in it.
pub fn is_command_verb(verb: &str) -> bool {
    matches!(verb, "Ran" | "Watching" | "Watch" | "Waited")
}

/// What a live group's line says, Claude Desktop's way: never a bare "Working" once there is a
/// step to name. The first that holds:
///
/// 1. a step under way, in the present tense ([`activity`]); a command with its clock;
/// 2. `summary`, the step-summary model's live words, when they cover the group's newest call
///    (they come between bursts of calls, while the model thinks about the next);
/// 3. a thought under way: "Thinking", and its clock;
/// 4. the newest finished step, as its own line would say it ("Read retry.rs");
/// 5. "Working", before there is anything to name.
pub fn now_doing(rows: &[WorkRow], summary: Option<&str>) -> Doing {
    line_now(rows, summary).0
}

/// [`now_doing`], and the row it is about: the step under way, the thought, or the step done
/// (`None` for a summary, which is about the group, and before any step). The line's hold
/// relabels in place while that row stays the same ([`hold_line`]).
fn line_now(rows: &[WorkRow], summary: Option<&str>) -> (Doing, Option<SharedString>) {
    let running = rows.iter().rev().find(|row| row.meta.running());
    if let Some(row) = running.filter(|row| !row.is_thought()) {
        let words = if row.agent.is_some() {
            match rows.iter().filter(|row| row.agent.is_some() && row.meta.running()).count() {
                1 => "Waiting on an agent".to_string(),
                agents => format!("Waiting on {agents} agents"),
            }
        } else if matches!(row.verb.as_ref(), "Asked" | "Waited for") {
            WAITING_FOR_ANSWER.to_string()
        } else {
            activity(std::slice::from_ref(row)).unwrap_or_else(|| "Working".into())
        };
        let clock = match &row.meta {
            Meta::Clock(time) => Some(time.clone()),
            _ => None,
        };
        return (Doing::Step { words: words.into(), command: is_command_verb(&row.verb), clock }, Some(row.key.clone()));
    }
    if let Some(summary) = summary {
        return (Doing::Summary(summary.to_string().into()), None);
    }
    if let Some(row) = running {
        let thinking = match row.meta {
            Meta::Thinking { started, at } => Doing::Thinking { started: Some(started), at },
            _ => Doing::Thinking { started: None, at: 0 },
        };
        return (thinking, Some(row.key.clone()));
    }
    for row in rows.iter().rev() {
        let failed = matches!(row.meta, Meta::Failed(_));
        // Its words without the count of failures: the line says "failed" in danger's colour.
        let unfailed = WorkRow { meta: Meta::None, ..row.clone() };
        let words = sentence(std::slice::from_ref(&unfailed));
        if !words.is_empty() {
            return (Doing::Done { words: words.into(), failed }, Some(row.key.clone()));
        }
    }
    (Doing::Starting, None)
}

/// The live line while a question waits on the user: never held back ([`hold_line`]).
const WAITING_FOR_ANSWER: &str = "Waiting for your answer";

fn waiting_for_answer() -> Doing {
    Doing::Step { words: WAITING_FOR_ANSWER.into(), command: false, clock: None }
}

/// How long a live line's words stay up before it says something newer, as Claude Desktop holds
/// its busy label: a step that came and went sooner is passed over, and the line reads rather
/// than flickers.
pub const LINE_HOLD: Duration = Duration::from_secs(2);

/// What a live group's line is showing ([`hold_line`]): its words, the row they are about,
/// since when, and whether newer ones are waiting for the hold to end.
#[derive(Clone, Debug, PartialEq)]
pub struct LineHold {
    pub doing: Doing,
    pub step: Option<SharedString>,
    pub since: Instant,
    pub waiting: bool,
}

impl LineHold {
    /// Newer words are waiting and the hold is over: the line should be built again.
    pub fn due(&self, now: Instant) -> bool {
        self.waiting && now.saturating_duration_since(self.since) >= LINE_HOLD
    }
}

/// What a live line shows, given what it was showing (`held`) and what it would say now
/// (`wanted`, about the row `step`: [`line_now`]); `now_ms` is the transcript's clock. The same
/// words carry on (their clock moving) without starting the hold again, and the same step
/// relabels in place as it moves on ("Preparing a command", "Running cargo test", "Ran cargo
/// test"), as Claude Desktop's line does. Another step's words wait until the line's have been
/// up [`LINE_HOLD`], and the newest then comes in, those between passed over; but "Working"
/// gives way at once, having nothing to read, and so does a question waiting on the user. A
/// thought held past its end keeps the time it stopped at.
pub fn hold_line(held: Option<&LineHold>, wanted: Doing, step: Option<SharedString>, now: Instant, now_ms: u64) -> LineHold {
    let Some(held) = held else { return LineHold { doing: wanted, step, since: now, waiting: false } };
    if same_words(&held.doing, &wanted) || (step.is_some() && step == held.step) {
        return LineHold { doing: wanted, step, since: held.since, waiting: false };
    }
    let urgent = [&wanted, &held.doing].iter().any(|doing| matches!(doing, Doing::Step { words, .. } if words.as_ref() == WAITING_FOR_ANSWER));
    if matches!(held.doing, Doing::Starting) || urgent || now.saturating_duration_since(held.since) >= LINE_HOLD {
        return LineHold { doing: wanted, step, since: now, waiting: false };
    }
    let doing = match (&held.doing, held.waiting) {
        // Held from the moment the thought ended: its clock stops there.
        (Doing::Thinking { started, .. }, false) => Doing::Thinking { started: *started, at: now_ms },
        _ => held.doing.clone(),
    };
    LineHold { doing, step: held.step.clone(), since: held.since, waiting: true }
}

/// Whether two of a live line's sayings are the same words, their clocks aside.
fn same_words(a: &Doing, b: &Doing) -> bool {
    match (a, b) {
        (Doing::Starting, Doing::Starting) | (Doing::Thinking { .. }, Doing::Thinking { .. }) => true,
        (Doing::Step { words: a, command: x, .. }, Doing::Step { words: b, command: y, .. }) => a == b && x == y,
        (Doing::Summary(a), Doing::Summary(b)) => a == b,
        (Doing::Done { words: a, failed: x }, Doing::Done { words: b, failed: y }) => a == b && x == y,
        _ => false,
    }
}

/// A step's verb in the present tense, for a step under way: "Edited" is "Editing".
pub fn present(verb: &str) -> &str {
    match verb {
        "Read" => "Reading",
        "Fetched" => "Fetching",
        "Wrote" => "Writing",
        "Edited" => "Editing",
        "Ran" => "Running",
        "Searched" => "Searching",
        "Searched the web" => "Searching the web for",
        "Found" => "Finding",
        "Listed" => "Listing",
        "Looked for" => "Looking for",
        "Asked" => "Asking",
        "Used skill" => "Using skill",
        "Used" => "Using",
        "Saved memory" => "Saving memory",
        "Updated memory" => "Updating memory",
        "Recalled memory" => "Recalling memory",
        "Forgot memory" => "Forgetting memory",
        "Waited" => "Waiting",
        "Awaited" => "Awaiting",
        "Halted" => "Halting",
        "Outlined" => "Outlining",
        "Extracted" => "Extracting",
        "Evaluated" => "Evaluating",
        "Batched" => "Running",
        "Previewed" => "Starting",
        "Browsed" => "Browsing",
        AGENT_VERB => "Waiting on",
        "Stopped" => "Stopping",
        // Computer use's steps (see `computer_words`): acting reads "Using Calculator · Press 7".
        "Surveyed" => "Surveying",
        "Launched" => "Launching",
        "Inspected" => "Inspecting",
        "Saw" => "Looking at",
        "Watched" => "Watching for",
        "Acted" | "Chained" => "Using",
        "Copied" => "Copying",
        "Peeked" => "Peeking",
        // The browser's steps (see `browser_words`).
        "Opened" => "Opening",
        "Went" => "Going",
        "Reloaded" => "Reloading",
        "Switched" => "Switching",
        "Closed" => "Closing",
        "Looked at" => "Looking at",
        "Clicked" => "Clicking",
        "Hovered" => "Hovering",
        "Dragged" => "Dragging",
        "Typed" => "Typing",
        "Pressed" => "Pressing",
        "Scrolled" => "Scrolling",
        "Filled" => "Filling",
        "Resized" => "Resizing",
        "Checked" => "Checking",
        "Answered" => "Answering",
        "Uploaded" => "Uploading",
        "Drew" => "Drawing",
        "Viewed" => "Viewing",
        "Studied" => "Reading",
        other => other,
    }
}

/// "8s", "1m 5s", "10m", "1h 2m", "2h": a whole minute or hour says no zeros, and no part is
/// padded, so the clock reads 9m 59s, 10m, 10m 1s.
pub fn duration(millis: u64) -> String {
    let seconds = millis / 1000;
    let (big, small, big_unit, small_unit) = match seconds {
        0..60 => return format!("{seconds}s"),
        60..3600 => (seconds / 60, seconds % 60, "m", "s"),
        _ => (seconds / 3600, seconds % 3600 / 60, "h", "m"),
    };
    if small == 0 { format!("{big}{big_unit}") } else { format!("{big}{big_unit} {small}{small_unit}") }
}

/// How long a thought took, in seconds and tenths as version 2's timer counted it: "0.4s",
/// "12.3s", "75.0s" (tenths never fold into minutes); under a tenth, "<0.1s". Never "0s".
pub fn thought_time(millis: u64) -> String {
    if millis < 100 {
        return "<0.1s".into();
    }
    let tenths = millis / 100;
    format!("{}.{}s", tenths / 10, tenths % 10)
}

/// "812", "12.4k", "1.2M".
pub fn count(value: u64) -> String {
    // Rounded to a tenth first, so 999,960 reads "1M", never "1000k".
    match value {
        0..1000 => value.to_string(),
        1000..999_950 => format!("{:.1}k", value as f64 / 1000.).replace(".0k", "k"),
        _ => format!("{:.1}M", value as f64 / 1_000_000.).replace(".0M", "M"),
    }
}

#[allow(clippy::too_many_arguments)]
fn step_row(
    step: &Step,
    key: &str,
    cwd: &Path,
    live: bool,
    thinking_now: bool,
    open: &HashSet<String>,
    agents: &HashMap<String, AgentInfo>,
    now: u64,
    cache: &mut ReplyCache,
) -> WorkRow {
    let mut row = match step {
        Step::Thought(thought) => thought_row(thought, key, thinking_now, open.contains(key), now, cache),
        Step::Note(text) => WorkRow {
            key: key.to_string().into(),
            verb: "".into(),
            target: Target::Note(text.clone().into(), Rc::new(markdown::parse(text))),
            meta: Meta::None,
            detail: None,
            open: false,
            agent: None,
            pictures: Vec::new(),
        },
        Step::Compacting => WorkRow {
            key: key.to_string().into(),
            verb: "".into(),
            target: Target::Words("Compacting the conversation to make room…".into()),
            meta: Meta::Running,
            detail: None,
            open: false,
            agent: None,
            pictures: Vec::new(),
        },
        Step::Compacted(_) => unreachable!("mid-turn compactions are lifted out by turn_work_items"),
        Step::Tool(tool) if is_agent_row(tool, agents) => agent_row(tool, agents.get(&tool.id), live, now),
        Step::Tool(tool) => {
            let mut row = tool_row(tool, cwd, live);
            // A step under way says how long it has been going, once it has gone a second: a
            // stuck command shows it.
            if matches!(row.meta, Meta::Running)
                && let Some(started) = tool.started.filter(|started| now.saturating_sub(*started) >= 1000)
            {
                row.meta = Meta::Clock(duration(now.saturating_sub(started)).into());
            }
            row
        }
        Step::Task(news) => news_row(news, key),
    };
    row.open = row.detail.is_some() && open.contains(row.key.as_ref());
    row
}

/// The newest reasoning a live thought's folded one-line stream carries.
const STREAM_CHARS: usize = 240;

/// A thought's row. While the model is having it: "Thinking", how long so far, and its newest
/// words running into a caret. Settled: "Thought for 12s" and its first line. Opened (live or
/// settled), the whole thought from the beginning in a body of capped height — parsed lazily and
/// incrementally via [`ReplyCache::thought`] so closed rows do zero Markdown work and open live
/// rows never drop the beginning of the reasoning.
fn thought_row(
    thought: &crate::conversation::Thought,
    key: &str,
    now_thinking: bool,
    is_open: bool,
    now: u64,
    cache: &mut ReplyCache,
) -> WorkRow {
    let text = thought.text.trim();
    let detail = (!text.is_empty()).then(|| {
        let (shown, blocks) = if is_open {
            cache.thought(key, text)
        } else {
            cache.cached_thought(key).unwrap_or_default()
        };
        Detail::Thought { text: shown, blocks, live: now_thinking }
    });
    if now_thinking {
        return WorkRow {
            key: key.to_string().into(),
            verb: "Thinking".into(),
            target: Target::Stream(stream_tail(text, STREAM_CHARS).into()),
            // Counted in tenths as it is drawn, not as the row is built (`transcript::thinking_clock`).
            meta: match thought.started {
                Some(started) => Meta::Thinking { started, at: now },
                None => Meta::Running,
            },
            detail,
            open: false,
            agent: None,
            pictures: Vec::new(),
        };
    }
    WorkRow {
        key: key.to_string().into(),
        verb: match thought.ms {
            Some(ms) if ms >= 100 => format!("Thought for {}", thought_time(ms)),
            Some(_) => "Thought briefly".to_string(),
            None => "Thought".to_string(),
        }
        .into(),
        target: Target::Thought(first_line(text).into()),
        meta: Meta::None,
        detail,
        open: false,
        agent: None,
        pictures: Vec::new(),
    }
}

/// The newest of a thought as one line, as version 2 drew it: paragraphs joined by " · ",
/// Markdown marks and runs of space dropped, the last `max` characters kept.
///
/// Walks backwards from the end so a long live thought stays O(max) per streaming delta rather than
/// rescanning the whole thought on every token.
pub fn stream_tail(text: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let mut paragraphs: Vec<String> = Vec::new();
    let mut total_chars = 0usize;
    for paragraph in text.rsplit("\n\n") {
        let sep_chars = if paragraphs.is_empty() { 0 } else { 3 };
        let needed = max.saturating_sub(total_chars + sep_chars);
        let mut lines: Vec<String> = Vec::new();
        let mut para_chars = 0usize;
        for line in paragraph.lines().rev() {
            let line_need = needed.saturating_sub(para_chars);
            let cleaned = clean_stream_line(line, line_need.max(1));
            if cleaned.is_empty() {
                continue;
            }
            if !lines.is_empty() {
                para_chars += 1;
            }
            para_chars += cleaned.chars().count();
            lines.push(cleaned);
            if total_chars + sep_chars + para_chars >= max {
                break;
            }
        }
        if lines.is_empty() {
            continue;
        }
        lines.reverse();
        let joined = lines.join(" ");
        if !paragraphs.is_empty() {
            total_chars += 3;
        }
        total_chars += joined.chars().count();
        paragraphs.push(joined);
        if total_chars >= max {
            break;
        }
    }
    paragraphs.reverse();
    let flat = paragraphs.join(" · ");
    last_chars(&flat, max)
}

/// Cleans one line for [`stream_tail`], slicing from the end when a single line is very long so
/// pathological single-line thoughts stay O(max) too.
fn clean_stream_line(line: &str, max: usize) -> String {
    let line = line.trim_end();
    if line.is_empty() {
        return String::new();
    }
    let mut window = max.saturating_mul(8).max(512);
    loop {
        if line.len() <= window {
            let cleaned = line.trim_start().trim_start_matches(['#', '>', '-', '*']).trim_start().replace("**", "").replace('`', "");
            return collapse_spaces(&cleaned);
        }
        let mut cut = line.len() - window;
        while cut > 0 && !line.is_char_boundary(cut) {
            cut -= 1;
        }
        // Don't split a run of `*`, so `**` replacement has the same parity as from byte 0.
        while cut > 0 && line.as_bytes()[cut - 1] == b'*' {
            cut -= 1;
        }
        if cut == 0 {
            let cleaned = line.trim_start().trim_start_matches(['#', '>', '-', '*']).trim_start().replace("**", "").replace('`', "");
            return collapse_spaces(&cleaned);
        }
        let cleaned = collapse_spaces(&line[cut..].replace("**", "").replace('`', ""));
        // Safe to stop only when enough non-prefix chars follow `cut` that byte-0 `trim_start_matches`
        // and any word split at `cut` cannot affect the last `max` characters.
        let safe_tail = cleaned.trim_start_matches(['#', '>', '-', '*', ' ']);
        if safe_tail.chars().count() > max {
            return last_chars(&cleaned, max);
        }
        window = window.saturating_mul(2);
    }
}

fn collapse_spaces(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (index, word) in text.split_whitespace().enumerate() {
        if index > 0 {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

/// Characters that force a hard line break even inside a `.truncate()` single-line row.
pub(crate) const LINE_BREAKS: [char; 7] = ['\n', '\r', '\u{000B}', '\u{000C}', '\u{0085}', '\u{2028}', '\u{2029}'];

/// Flattens line breaks (and surrounding indentation) onto one line so a single-line row never
/// breaks onto multiple lines and overflows its fixed height.
fn one_line(text: &str) -> String {
    if !text.contains(LINE_BREAKS) {
        return text.to_string();
    }
    collapse_spaces(text)
}

fn one_line_shared(text: SharedString) -> SharedString {
    if !text.contains(LINE_BREAKS) {
        return text;
    }
    collapse_spaces(&text).into()
}

/// The last `max` characters of `text`, in O(max) from the end.
fn last_chars(text: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    match text.char_indices().rev().nth(max - 1) {
        Some((start, _)) if start > 0 => text[start..].to_string(),
        _ => text.to_string(),
    }
}

/// Byte offset of the last top-level blank-line boundary in `text` where Markdown blocks before
/// and after parse independently (outside fenced code blocks, indented continuations, loose lists,
/// quotes, and tables). Returns `0` when no safe boundary exists yet.
pub(crate) fn safe_markdown_split(text: &str) -> usize {
    let mut fence: Option<(u8, usize)> = None;
    let mut last_safe = 0usize;
    let mut after_blank = false;
    let mut pos = 0usize;

    for raw_line in text.split_inclusive('\n') {
        let line = raw_line.trim_end_matches(['\r', '\n']);
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();

        if let Some((ch, len)) = fence {
            if indent <= 3 && is_closing_fence(trimmed, ch, len) {
                fence = None;
            }
            after_blank = false;
            pos += raw_line.len();
            continue;
        }

        if trimmed.is_empty() {
            after_blank = pos > 0;
            pos += raw_line.len();
            continue;
        }

        if after_blank && is_independent_block_start(line) {
            last_safe = pos;
        }
        after_blank = false;

        if indent <= 3
            && let Some(opened) = opening_fence(trimmed)
        {
            fence = Some(opened);
        }
        pos += raw_line.len();
    }
    last_safe
}

fn opening_fence(trimmed: &str) -> Option<(u8, usize)> {
    let first = *trimmed.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let count = trimmed.bytes().take_while(|&b| b == first).count();
    if count < 3 {
        return None;
    }
    // CommonMark: backtick fence info strings cannot contain backticks.
    if first == b'`' && trimmed.as_bytes()[count..].contains(&b'`') {
        return None;
    }
    Some((first, count))
}

fn is_closing_fence(trimmed: &str, ch: u8, min_len: usize) -> bool {
    let count = trimmed.bytes().take_while(|&b| b == ch).count();
    count >= min_len && trimmed[count..].bytes().all(|b| b == b' ' || b == b'\t')
}

fn is_independent_block_start(line: &str) -> bool {
    let Some(first) = line.as_bytes().first().copied() else {
        return false;
    };
    if matches!(first, b' ' | b'\t' | b'-' | b'+' | b'>' | b'|' | b'=' | b'[') {
        return false;
    }
    if first == b'*' && (line.starts_with("* ") || line == "*" || line.bytes().all(|b| b == b'*' || b == b' ')) {
        return false;
    }
    if first.is_ascii_digit() {
        let rest = line.trim_start_matches(|c: char| c.is_ascii_digit());
        if rest.starts_with(". ") || rest.starts_with(") ") || rest == "." || rest == ")" {
            return false;
        }
    }
    true
}

/// What a settled group did, in one sentence, naming what it touched where that is short, as
/// Claude Desktop's lines read: "Read theme.rs, edited work.rs and ran the test suite". A file is
/// named while a kind touched one or two (once however often), a command by what the model said
/// it does (in the past tense) or by itself when short, a search by its words; more are counted
/// ("read 5 files"). At most three kinds are named, the rest counted as "and N more steps";
/// failures are said ("ran 2 commands (1 failed)"). Thoughts are not counted. Empty when nothing
/// countable happened.
pub fn sentence(rows: &[WorkRow]) -> String {
    struct Kind<'a> {
        name: &'static str,
        rows: Vec<&'a WorkRow>,
        subjects: Vec<String>,
        failed: usize,
    }
    let mut kinds: Vec<Kind> = Vec::new();
    for row in rows {
        let Some(name) = kind_of(row) else { continue };
        let subject = match &row.target {
            Target::Path { full, .. } => full.to_string(),
            Target::Code(text) | Target::Words(text) => text.to_string(),
            _ => String::new(),
        };
        let at = match kinds.iter().position(|kind| kind.name == name) {
            Some(at) => at,
            None => {
                kinds.push(Kind { name, rows: Vec::new(), subjects: Vec::new(), failed: 0 });
                kinds.len() - 1
            }
        };
        let kind = &mut kinds[at];
        kind.rows.push(row);
        if !kind.subjects.contains(&subject) {
            kind.subjects.push(subject);
        }
        if matches!(row.meta, Meta::Failed(_)) {
            kind.failed += 1;
        }
    }
    // One or two files by name, more by count.
    let files = |verb: &str, subjects: &[String]| -> String {
        let name = |path: &String| path.trim_end_matches('/').rsplit('/').next().unwrap_or(path).to_string();
        match subjects {
            [one] if !one.is_empty() => format!("{verb} {}", name(one)),
            [one, two] if !one.is_empty() && !two.is_empty() => format!("{verb} {} and {}", name(one), name(two)),
            many if many.len() == 1 => format!("{verb} a file"),
            many => format!("{verb} {} files", many.len()),
        }
    };
    let phrase = |kind: &Kind| {
        let distinct = kind.subjects.len();
        let n = kind.rows.len();
        let only = (n == 1).then(|| kind.rows[0]);
        let text = match kind.name {
            "read" => files("read", &kind.subjects),
            "edit" => files("edited", &kind.subjects),
            "write" => files("wrote", &kind.subjects),
            "image" => if distinct == 1 { "viewed an image".to_string() } else { format!("viewed {distinct} images") },
            "run" => match only.map(|row| &row.target) {
                Some(Target::Words(described)) => past_tense(described).unwrap_or_else(|| "ran a command".to_string()),
                Some(Target::Code(command)) if !command.is_empty() && command.chars().count() <= SHORT => format!("ran {command}"),
                _ if n == 1 => "ran a command".to_string(),
                _ => format!("ran {n} commands"),
            },
            "search" => match only {
                Some(row) if row.verb.as_ref() == "Searched" => match quoted(&kind.subjects[0]) {
                    Some(words) => format!("searched for “{words}”"),
                    None => "searched the code".to_string(),
                },
                Some(row) if row.verb.as_ref() == "Listed" && matches!(kind.subjects[0].as_str(), "." | "./" | "") => "listed the project".to_string(),
                Some(row) if row.verb.as_ref() == "Listed" && kind.subjects[0].chars().count() <= SHORT => {
                    format!("listed {}", kind.subjects[0])
                }
                Some(_) => "searched the code".to_string(),
                None => format!("searched the code {n} times"),
            },
            "fetch" => match only {
                Some(_) => match kind.subjects[0].split('/').next().filter(|site| !site.is_empty()) {
                    Some(site) => format!("read {site}"),
                    None => "read a page".to_string(),
                },
                None => format!("read {n} pages"),
            },
            "web" => match only.and_then(|_| quoted(&kind.subjects[0])) {
                Some(words) => format!("searched the web for “{words}”"),
                None if n == 1 => "searched the web".to_string(),
                None => format!("searched the web {n} times"),
            },
            "browser" => if n == 1 { "used the browser".to_string() } else { format!("took {n} browser steps") },
            "mac" => if n == 1 { "took a step on your Mac".to_string() } else { format!("took {n} steps on your Mac") },
            "agent" => if n == 1 { "ran an agent".to_string() } else { format!("ran {n} agents") },
            "ask" => if n == 1 { "asked you".to_string() } else { format!("asked you {n} times") },
            "skill" => match only {
                Some(_) if !kind.subjects[0].is_empty() => format!("used the {} skill", kind.subjects[0]),
                _ if n == 1 => "used a skill".to_string(),
                _ => format!("used {n} skills"),
            },
            "swarm" => "coordinated the swarm".to_string(),
            "memory" => "used memory".to_string(),
            "mcp" => if n == 1 { "used an MCP tool".to_string() } else { format!("used {n} MCP tools") },
            "canvas" => "worked on the canvas".to_string(),
            "plan" => "updated the plan".to_string(),
            "suggest" => if n == 1 { "suggested a task".to_string() } else { format!("suggested {n} tasks") },
            "wait" => "waited for the background".to_string(),
            "stop" => if n == 1 { "stopped a command".to_string() } else { format!("stopped {n} commands") },
            _ => if n == 1 { "used a tool".to_string() } else { format!("used {n} tools") },
        };
        if kind.failed > 0 { format!("{text} ({} failed)", kind.failed) } else { text }
    };
    const NAMED: usize = 3;
    let mut parts: Vec<String> = kinds.iter().take(NAMED).map(phrase).collect();
    let more: usize = kinds.iter().skip(NAMED).map(|kind| kind.rows.len()).sum();
    if more > 0 {
        parts.push(if more == 1 { "1 more step".to_string() } else { format!("{more} more steps") });
    }
    let text = match parts.len() {
        0 => return String::new(),
        1 => parts.remove(0),
        _ => {
            let last = parts.pop().unwrap_or_default();
            format!("{} and {last}", parts.join(", "))
        }
    };
    capitalised(&text)
}

/// `text` with its first letter a capital.
fn capitalised(text: &str) -> String {
    let mut letters = text.chars();
    match letters.next() {
        Some(first) => first.to_uppercase().chain(letters).collect(),
        None => String::new(),
    }
}

/// The longest command, search or folder a group's sentence names as it is.
const SHORT: usize = 28;

/// The words a search target quotes (“retry” in src), when short enough to name.
fn quoted(target: &str) -> Option<String> {
    let words = target.strip_prefix('“')?.split_once('”')?.0;
    (!words.trim().is_empty() && words.chars().count() <= SHORT).then(|| words.to_string())
}

/// Opening verbs a command's description is turned by, beyond the regular ones: their past.
const IRREGULAR: [(&str, &str); 26] = [
    ("run", "ran"),
    ("rerun", "reran"),
    ("build", "built"),
    ("rebuild", "rebuilt"),
    ("find", "found"),
    ("make", "made"),
    ("write", "wrote"),
    ("rewrite", "rewrote"),
    ("read", "read"),
    ("reread", "reread"),
    ("get", "got"),
    ("set", "set"),
    ("reset", "reset"),
    ("put", "put"),
    ("take", "took"),
    ("see", "saw"),
    ("do", "did"),
    ("undo", "undid"),
    ("send", "sent"),
    ("show", "showed"),
    ("split", "split"),
    ("cut", "cut"),
    ("sleep", "slept"),
    ("bring", "brought"),
    ("spin", "spun"),
    ("hit", "hit"),
];
/// Verbs whose last letter doubles before an ending: "stopped", "running".
const DOUBLED: [&str; 24] = [
    "stop", "commit", "grep", "drop", "strip", "submit", "swap", "wrap", "log", "tag", "zip", "unzip", "scan", "trim", "run", "rerun", "get", "set",
    "reset", "put", "split", "cut", "spin", "hit",
];
const REGULAR: [&str; 101] = [
    "add", "analyse", "analyze", "append", "apply", "archive", "benchmark", "capture", "check", "clean", "clear", "click", "clone", "close", "collect",
    "compare", "compile", "configure", "confirm", "convert", "copy", "count", "create", "debug", "decode", "delete", "deploy", "detect", "diff", "download",
    "dump", "edit", "encode", "ensure", "examine", "execute", "exercise", "explore", "export", "extract", "fetch", "filter", "fix", "format", "gather",
    "generate", "import", "inspect", "install", "kill", "launch", "lint", "list", "load", "locate", "look", "measure", "merge", "move", "open", "parse",
    "patch", "peek", "ping", "poll", "preview", "print", "probe", "profile", "pull", "push", "query", "rebase", "record", "reload", "remove", "rename",
    "render", "replace", "reproduce", "resize", "restart", "retry", "review", "save", "search", "serve", "simulate", "sort", "stage", "start", "stash",
    "tail", "test", "time", "touch", "try", "type-check", "update", "verify", "wait",
];

/// A verb the descriptions' tables know, lower-cased; `None` for any other word.
fn known_verb(word: &str) -> Option<String> {
    let verb = word.to_lowercase();
    (IRREGULAR.iter().any(|(present, _)| *present == verb) || DOUBLED.contains(&verb.as_str()) || REGULAR.contains(&verb.as_str())).then_some(verb)
}

/// A known verb in the past tense: "check" is "checked", "run" is "ran".
fn past_of(word: &str) -> Option<String> {
    let verb = known_verb(word)?;
    if let Some((_, past)) = IRREGULAR.iter().find(|(present, _)| *present == verb) {
        return Some(past.to_string());
    }
    Some(if DOUBLED.contains(&verb.as_str()) {
        format!("{verb}{}ed", &verb[verb.len() - 1..])
    } else if verb.ends_with('e') {
        format!("{verb}d")
    } else if let Some(stem) = verb.strip_suffix('y').filter(|stem| !stem.ends_with(['a', 'e', 'o', 'u'])) {
        format!("{stem}ied")
    } else {
        format!("{verb}ed")
    })
}

/// A known verb with "-ing": "check" is "checking", "run" "running", "make" "making".
fn ing_of(word: &str) -> Option<String> {
    let verb = known_verb(word)?;
    Some(if DOUBLED.contains(&verb.as_str()) {
        format!("{verb}{}ing", &verb[verb.len() - 1..])
    } else if let Some(stem) = verb.strip_suffix('e').filter(|stem| !stem.ends_with('e')) {
        format!("{stem}ing")
    } else {
        format!("{verb}ing")
    })
}

/// A description turned by `turn`: its opening verb, and any verb joined on after "and" or
/// "then" ("…and extract the colours", "…, then show the diff"). `None` when it doesn't open with
/// a verb the tables know, or runs long.
fn described_as(described: &str, turn: impl Fn(&str) -> Option<String>) -> Option<String> {
    let described = described.trim().trim_end_matches('.');
    if described.chars().count() > 48 {
        return None;
    }
    let mut words = described.split(' ');
    let mut said = vec![turn(words.next()?)?];
    let mut joined = false;
    for word in words {
        said.push(match turn(word) {
            Some(turned) if joined => turned,
            _ => word.to_string(),
        });
        joined = matches!(word, "and" | "then");
    }
    Some(said.join(" "))
}

/// What a command did, from what the model said it does: "Run the test suite" is "ran the test
/// suite". Only an opening verb it knows is turned, so a description that doesn't start with one
/// (or runs long) is `None`, and the command is counted instead.
fn past_tense(described: &str) -> Option<String> {
    described_as(described, past_of)
}

/// A described command's words on its row, as Claude Desktop tenses them: while it runs,
/// "Running the test suite"; done, "Ran the test suite". The model's own words stand where their
/// opening verb isn't one the tables know.
pub fn described_words(described: &str, running: bool) -> String {
    let turned = if running { progressive(described) } else { past_tense(described) };
    turned.map(|words| capitalised(&words)).unwrap_or_else(|| described.trim().trim_end_matches('.').to_string())
}

/// What a command is doing, from what the model said it does: "Run the test suite" is "running
/// the test suite", as Claude Desktop says it while one runs. `None` as [`past_tense`] is.
fn progressive(described: &str) -> Option<String> {
    described_as(described, ing_of)
}

/// The kind of step a row counts as in a group's sentence; `None` for what is not counted
/// (thoughts, notes, events).
fn kind_of(row: &WorkRow) -> Option<&'static str> {
    if row.is_thought() || matches!(row.target, Target::Note(..)) {
        return None;
    }
    Some(match row.verb.as_ref() {
        "Read" if !row.pictures.is_empty() => "image",
        "Read" => "read",
        "Wrote" | "Writing" => "write",
        "Edited" | "Editing" => "edit",
        "Ran" | "Watching" | "Finished" | "Failed" | "Ended" => "run",
        "Searched" | "Found" | "Listed" | "Looked for" => "search",
        "Fetched" => "fetch",
        "Searched the web" => "web",
        AGENT_VERB | "Reported" => "agent",
        "Coordinated" => "swarm",
        "Asked" => "ask",
        "Used skill" => "skill",
        "Saved memory" | "Updated memory" | "Recalled memory" | "Forgot memory" => "memory",
        "Used" => "mcp",
        "Plan" => "plan",
        "Suggest" => "suggest",
        "Waited" => "wait",
        "Stopped" => "stop",
        "" => return None,
        verb if CANVAS_VERBS.contains(&verb) => "canvas",
        verb if BROWSER_VERBS.contains(&verb) => "browser",
        verb if COMPUTER_VERBS.contains(&verb) => "mac",
        _ => "tool",
    })
}

/// How a `bash` result says the command carried on in the background, if it did.
pub(crate) fn background_note(result: &str) -> Option<&'static str> {
    if result.starts_with("Started in the background (ID:") {
        Some("in background")
    } else if result.starts_with("Command did not complete within its") {
        Some("timed out · in background")
    } else if result.starts_with("The user moved this command to the background") {
        Some("moved to background")
    } else {
        None
    }
}

/// A background task's news as a row: what happened to which command, with the lines it quoted.
pub fn news_row(news: &News, key: &str) -> WorkRow {
    if let Some(id) = news.agent() {
        return agent_news_row(news, id, key);
    }
    let first = first_line(&news.text);
    // The command is quoted in backticks; a watch's news names its description in brackets.
    let subject = first.split('`').nth(1).map(str::to_string);
    let watched = || first.split_once('(').and_then(|(_, rest)| rest.split_once(')')).map(|(name, _)| name.to_string());
    let after = first.rsplit_once(" after ").map(|(_, rest)| rest.trim_end_matches('.').split(['.', ' ']).next().unwrap_or("").to_string());
    let lines: Vec<&str> = {
        let mut inside = false;
        news.text
            .lines()
            .filter(|line| {
                if line.starts_with("```") {
                    inside = !inside;
                    return false;
                }
                inside
            })
            .collect()
    };
    let detail = (!lines.is_empty()).then(|| Detail::Output(tail(&lines.join("\n"), DETAIL_LINES).into()));
    let with_time = |label: String| match &after {
        Some(after) if !after.is_empty() => format!("{label} · {after}"),
        _ => label,
    };
    let (verb, target, meta) = match news.what() {
        "lines" => ("Watch", Target::Words(watched().unwrap_or_default().into()), Meta::Note(plural(lines.len(), "line", "lines").into())),
        "lost" => ("Lost", Target::Code(subject.unwrap_or_default().into()), Meta::Note("stopped when WackCode quit".into())),
        _ => {
            let target = Target::Code(subject.unwrap_or_default().into());
            if first.contains(") finished: exit code 0") {
                ("Finished", target, Meta::Success(with_time("in background".into()).into()))
            } else if let Some(code) = first.split("failed: exit code ").nth(1) {
                let code = code.split(' ').next().unwrap_or("");
                ("Failed", target, Meta::Failed(with_time(format!("exit {code}")).into()))
            } else if first.contains("was killed by signal") {
                ("Failed", target, Meta::Failed(with_time("killed".into()).into()))
            } else if first.contains("stopped by the user") {
                ("Stopped", target, Meta::Note(with_time("by you".into()).into()))
            } else if first.contains("time limit") {
                ("Ended", target, Meta::Note("time limit".into()))
            } else if first.contains("printed so often") {
                ("Stopped", target, Meta::Failed("too noisy".into()))
            } else {
                ("Ended", target, Meta::Note(with_time("in background".into()).into()))
            }
        }
    };
    WorkRow { key: key.to_string().into(), verb: verb.into(), target, meta, detail, open: false, agent: None, pictures: Vec::new() }
}

pub(crate) fn first_line(text: &str) -> String {
    text.trim().lines().next().unwrap_or("").trim().to_string()
}

/// The skill a `…/<skill>/SKILL.md` path loads.
/// The most of a read a row opens to; the rest is a line saying how much more there was.
const READ_LINES: usize = 400;

/// What a read returned, as numbered lines: `12: text` as line 12, and anything else (a note that
/// a line was too long, or where to continue) as a quiet line between them.
pub(crate) fn read_lines(text: &str) -> Vec<DiffLine> {
    let mut lines: Vec<DiffLine> = Vec::new();
    for line in text.lines() {
        let numbered = line.split_once(": ").and_then(|(number, rest)| number.parse::<u32>().ok().map(|number| (number, rest)));
        let numbered = numbered.or_else(|| line.strip_suffix(':').and_then(|number| number.parse::<u32>().ok()).map(|number| (number, "")));
        match numbered {
            Some((number, rest)) => lines.push(DiffLine { kind: LineKind::Context, number: Some(number), text: rest.to_string().into() }),
            None if line.trim().is_empty() => {}
            None => lines.push(DiffLine { kind: LineKind::Gap, number: None, text: line.trim().trim_start_matches('[').trim_end_matches(']').to_string().into() }),
        }
    }
    if lines.len() > READ_LINES {
        let more = lines.len() - READ_LINES;
        lines.truncate(READ_LINES);
        lines.push(DiffLine { kind: LineKind::Gap, number: None, text: format!("{more} more lines").into() });
    }
    lines
}

/// What a read returned, without its line numbers: the file's own text.
fn read_text(text: &str) -> String {
    read_lines(text).into_iter().filter(|line| line.kind == LineKind::Context).map(|line| line.text.to_string()).collect::<Vec<_>>().join("\n")
}

/// A skill's words without its `---` header of name and description.
fn without_front_matter(text: &str) -> &str {
    let Some(rest) = text.strip_prefix("---\n") else { return text };
    match rest.find("\n---") {
        Some(end) => rest[end + 4..].trim_start_matches(['\n', '-']).trim_start(),
        None => text,
    }
}

fn skill_folder(path: &str) -> Option<String> {
    let path = Path::new(path);
    (path.file_name()? == "SKILL.md").then(|| path.parent()?.file_name().map(|name| name.to_string_lossy().into_owned()))?
}

/// A path as the user thinks of it: relative to the project when inside it.
pub(crate) fn shown_path(path: &str, cwd: &Path) -> String {
    Path::new(path).strip_prefix(cwd).map(|relative| relative.display().to_string()).unwrap_or_else(|_| path.to_string())
}

/// A file path as the transcript shows it, classified against the project lexically (never
/// touching the disk: rendering must not do I/O). `full` is project-relative for a file inside
/// the project, or the path as written (absolute, `~/…`, or normalized through `..`) outside
/// it; `name` is the basename the row reads; `folder` is `Some` only outside the project —
/// inside, a faint tail appears later and only where a collision or a generic name needs it
/// ([`disambiguate_paths`]).
pub(crate) fn classify_path(raw: &str, cwd: &Path) -> Target {
    let written = raw.trim().trim_end_matches('/');
    let stripped = written.strip_prefix("file://").unwrap_or(written);
    let typed = Path::new(stripped);
    // `~` never resolves here: it is the user's home, which is never the project.
    let tilde = stripped.starts_with('~');
    let absolute = if tilde || typed.is_absolute() {
        typed.to_path_buf()
    } else {
        cwd.join(typed)
    };
    let mut normalized = PathBuf::new();
    for part in absolute.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other),
        }
    }
    let inside = !tilde && normalized.starts_with(cwd);
    let full = if inside {
        normalized.strip_prefix(cwd).unwrap_or(&normalized).display().to_string()
    } else if tilde {
        stripped.to_string()
    } else {
        normalized.display().to_string()
    };
    let trimmed = full.trim_end_matches('/');
    let (folder, name) = match trimmed.rsplit_once('/') {
        Some((folder, name)) if !name.is_empty() => (Some(folder.to_string()), name.to_string()),
        _ => (None, trimmed.to_string()),
    };
    Target::Path {
        full: full.into(),
        name: name.into(),
        folder: if inside { None } else { folder.map(Into::into) },
        outside: !inside,
    }
}

/// Whether a file's basename says nothing without its folder (`mod.rs`, `index.ts`): its stem
/// is one every project reuses.
pub(crate) fn generic_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name);
    matches!(stem, "mod" | "lib" | "main" | "index" | "__init__")
}

/// Adds faint folder tails to the in-project path rows of a group that need one: rows sharing a
/// basename get the shortest trailing folder suffix that tells them apart, and generic names
/// (`mod.rs`) get their parent folder. Outside rows already carry their folder from
/// [`classify_path`]. Idempotent: computed from `full`, so a live group rebuilt each frame
/// converges rather than accumulates.
pub(crate) fn disambiguate_paths(rows: &mut [WorkRow]) {
    // Owned copies up front: the hints are computed before any row is touched.
    let paths: Vec<Option<(String, String)>> = rows
        .iter()
        .map(|row| match &row.target {
            Target::Path { full, name, outside: false, .. } => Some((full.to_string(), name.to_string())),
            _ => None,
        })
        .collect();
    let mut by_name: HashMap<&str, Vec<usize>> = HashMap::new();
    for (at, path) in paths.iter().enumerate() {
        if let Some((_, name)) = path {
            by_name.entry(name.as_str()).or_default().push(at);
        }
    }
    // What each row's folder should become, if anything: a collision's shortest distinguishing
    // trailing suffix, else a generic name's parent folder.
    let mut folders: HashMap<usize, String> = HashMap::new();
    for (name, ats) in &by_name {
        let distinct: HashSet<&str> = ats.iter().filter_map(|at| paths[*at].as_ref().map(|(full, _)| full.as_str())).collect();
        if distinct.len() > 1 {
            let entries: Vec<(String, String)> = ats.iter().filter_map(|at| paths[*at].clone()).collect();
            for (path, hint) in crate::changes_card::disambiguate_folders(&entries) {
                // Every row of the file takes the hint, not just the first: one file edited
                // twice shows the same folder on both rows.
                for at in ats.iter().filter(|at| paths[**at].as_ref().is_some_and(|(full, _)| *full == path)) {
                    folders.insert(*at, hint.trim_end_matches('/').to_string());
                }
            }
        } else if generic_name(name) {
            for at in ats {
                if let Some((full, _)) = &paths[*at] {
                    let parent = full.trim_end_matches('/').rsplit('/').nth(1).unwrap_or_default();
                    if !parent.is_empty() {
                        folders.insert(*at, parent.to_string());
                    }
                }
            }
        }
    }
    for (at, folder) in folders {
        if let Target::Path { folder: shown, .. } = &mut rows[at].target {
            *shown = Some(folder.into());
        }
    }
}

fn text_field<'a>(input: &'a Option<Value>, name: &str) -> Option<&'a str> {
    input.as_ref()?.get(name)?.as_str()
}

/// A picture's size from what `read` says of it ("shot.png is a picture, 1280 × 800 pixels."):
/// "1280 × 800".
fn picture_size(text: &str) -> Option<String> {
    let (_, rest) = text.split_once(" is a picture, ")?;
    rest.split_once(" pixels").map(|(size, _)| size.to_string())
}

/// True when `read` deduplicated a large unchanged re-read already present in context.
fn is_unchanged_read(text: &str) -> bool {
    text.starts_with('[') && text.contains("is unchanged since your earlier read in this conversation.")
}

/// Lines of a tool's text result, leaving out the notes tools add in brackets.
fn result_lines(text: &str) -> usize {
    text.lines().filter(|line| !(line.starts_with('[') && line.ends_with(".]"))).filter(|line| !line.is_empty()).count()
}

pub(crate) fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

pub fn tool_row(tool: &ToolStep, cwd: &Path, live: bool) -> WorkRow {
    // A call still being written says what is coming: a plan, a file, a command.
    if live && tool.input.is_none() && tool.result.is_none() && tool.name != wack_canvas::tools::CANVAS {
        let (verb, target) = call_writing_words(tool, cwd);
        return WorkRow { key: tool.id.clone().into(), verb: verb.into(), target, meta: Meta::Running, detail: None, open: false, agent: None, pictures: Vec::new() };
    }
    let input = &tool.input;
    let path = |name: &str| text_field(input, name).map(|path| shown_path(path, cwd));
    let result = tool.result.as_ref();
    let ok = result.filter(|result| !result.is_error).map(|result| result.text.as_str());

    let (verb, target, success_meta, detail): (&str, Target, Option<String>, Option<Detail>) = match tool.name.as_str() {
        name if wack_core::agents::swarm::is_tool(name) => {
            let action = match name {
                "swarm_assign" => "worker assignments",
                "swarm_post" => "a board update",
                "swarm_read" => "board review",
                "swarm_verify" => "verification",
                _ => "the final report",
            };
            ("Coordinated", Target::Words(action.into()), None, ok.map(|text| Detail::Text(text.to_string().into())))
        }
        // Loading a skill is the agent choosing to follow it, so it reads as that, named by its
        // folder. The path's shape decides, not the skills on disk now, so an old chat still reads
        // right after a skill is renamed or removed.
        // Either opens to what the agent read: a skill as the Markdown it is, a file as its lines.
        "read" if text_field(input, "path").and_then(skill_folder).is_some() => (
            "Used skill",
            Target::Words(text_field(input, "path").and_then(skill_folder).unwrap_or_default().into()),
            ok.filter(|text| is_unchanged_read(text)).map(|_| "unchanged".into()),
            ok.filter(|text| !is_unchanged_read(text))
                .map(read_text)
                .map(|text| Detail::Markdown(Rc::new(markdown::parse(without_front_matter(&text))))),
        ),
        "read" => (
            "Read",
            text_field(input, "path").map(|raw| classify_path(raw, cwd)).unwrap_or_else(|| Target::Code("".into())),
            ok.map(|text| match picture_size(text) {
                Some(size) => size,
                None if text.starts_with("(The file is empty") => "empty".into(),
                None if is_unchanged_read(text) => "unchanged".into(),
                None => plural(result_lines(text), "line", "lines"),
            }),
            ok.filter(|text| picture_size(text).is_none() && !text.starts_with("(The file is empty") && !is_unchanged_read(text))
                .map(read_lines)
                .filter(|lines| !lines.is_empty())
                .map(Detail::File),
        ),
        "write" => {
            let content = text_field(input, "content").unwrap_or("");
            let lines = write_lines(content);
            // A replaced file's result says what changed; its body is still the whole new file.
            let (added, removed) = tool.result.as_ref().and_then(|result| replaced_counts(&result.text)).unwrap_or((lines.len(), 0));
            (
                "Wrote",
                text_field(input, "path").map(|raw| classify_path(raw, cwd)).unwrap_or_else(|| Target::Code("".into())),
                None,
                (!lines.is_empty()).then(|| Detail::Diff(Diff { path: path("path").unwrap_or_default().into(), lines: cap(lines), added, removed })),
            )
        }
        "edit" => {
            let (lines, added, removed) = match ok.and_then(edit_result_lines) {
                Some((lines, _)) => {
                    let (added, removed) = ok.and_then(edited_counts).unwrap_or_else(|| {
                        (
                            lines.iter().filter(|line| line.kind == LineKind::Added).count(),
                            lines.iter().filter(|line| line.kind == LineKind::Removed).count(),
                        )
                    });
                    (lines, added, removed)
                }
                None => {
                    let lines = edit_lines(input.as_ref());
                    let added = lines.iter().filter(|line| line.kind == LineKind::Added).count();
                    let removed = lines.iter().filter(|line| line.kind == LineKind::Removed).count();
                    (lines, added, removed)
                }
            };
            (
                "Edited",
                text_field(input, "path").map(|raw| classify_path(raw, cwd)).unwrap_or_else(|| Target::Code("".into())),
                None,
                (!lines.is_empty()).then(|| Detail::Diff(Diff { path: path("path").unwrap_or_default().into(), lines: cap(lines), added, removed })),
            )
        }
        "bash" => {
            let command = text_field(input, "command").unwrap_or("");
            let described = text_field(input, "description").map(str::trim).filter(|text| !text.is_empty());
            let target = match described {
                Some(description) => Target::Words(description.to_string().into()),
                None => Target::Code(first_line(command).into()),
            };
            // A command that carried on in the background: its result was written for the model.
            if let Some(how) = ok.and_then(background_note) {
                ("Ran", target, Some(how.to_string()), Some(Detail::Output(format!("$ {}", command.trim()).into())))
            } else {
                let output = match result {
                    Some(result) => {
                        let text = result.text.trim_end().to_string();
                        (!text.is_empty() && text != "(No output.)").then_some(text)
                    }
                    None if live => tool
                        .progress
                        .as_deref()
                        .map(|text| crate::panes::tasks::plain(text).trim_end().to_string())
                        .filter(|text| !text.is_empty()),
                    None => None,
                };
                // With a description as the subject, the command heads its output.
                let detail = match (described, output) {
                    (Some(_), Some(output)) => Some(format!("$ {}\n{}", command.trim(), tail(&output, DETAIL_LINES))),
                    (Some(_), None) => Some(format!("$ {}", command.trim())),
                    (None, output) => output.map(|output| tail(&output, DETAIL_LINES)),
                };
                ("Ran", target, None, detail.map(|text| Detail::Output(text.into())))
            }
        }
        wack_core::tasks::WATCH => {
            let command = text_field(input, "command").unwrap_or("");
            let target = match text_field(input, "description").map(str::trim).filter(|text| !text.is_empty()) {
                Some(description) => Target::Words(description.to_string().into()),
                None => Target::Code(first_line(command).into()),
            };
            ("Watching", target, Some("in background".into()), Some(Detail::Output(format!("$ {}", command.trim()).into())))
        }
        wack_core::tasks::STOP_TASK => {
            // "Stopped task abc (`npm run dev`)." names the command.
            let command = ok.and_then(|text| text.split('`').nth(1)).map(str::to_string);
            let target = match command {
                Some(command) => Target::Code(command.into()),
                None => Target::Code(text_field(input, "id").unwrap_or("").to_string().into()),
            };
            ("Stopped", target, None, None)
        }
        wack_core::tasks::WAIT_FOR_TASKS => (
            "Waited",
            Target::Words("for background commands".into()),
            ok.map(|text| if text.starts_with("Nothing reported") { "nothing yet".into() } else { "news arrived".into() }),
            ok.map(|text| Detail::Text(text.to_string().into())),
        ),
        "grep" => {
            let pattern = text_field(input, "pattern").unwrap_or("");
            let within = path("path").filter(|path| !path.is_empty() && path != ".").map(|path| format!(" in {path}")).unwrap_or_default();
            let by_file = matches!(text_field(input, "output_mode"), Some("files_with_matches" | "count"));
            (
                "Searched",
                Target::Words(format!("“{pattern}”{within}").into()),
                ok.map(|text| {
                    if text.starts_with("No matches") {
                        "no matches".into()
                    } else if by_file {
                        plural(result_lines(text), "file", "files")
                    } else {
                        plural(result_lines(text), "line", "lines")
                    }
                }),
                ok.filter(|text| !text.starts_with("No matches")).map(|text| Detail::Output(tail(text, DETAIL_LINES).into())),
            )
        }
        "find" => (
            "Found",
            Target::Code(text_field(input, "pattern").unwrap_or("").to_string().into()),
            ok.map(|text| if text.starts_with("Nothing found") { "nothing".into() } else { plural(result_lines(text), "match", "matches") }),
            ok.filter(|text| !text.starts_with("Nothing found")).map(|text| Detail::Output(tail(text, DETAIL_LINES).into())),
        ),
        "ls" => (
            "Listed",
            Target::Code(path("path").filter(|path| !path.is_empty()).unwrap_or_else(|| ".".into()).into()),
            ok.map(|text| if text.starts_with("(The folder is empty") { "empty".into() } else { plural(result_lines(text), "entry", "entries") }),
            ok.map(|text| Detail::Output(tail(text, DETAIL_LINES).into())),
        ),
        // A page is named by where it is, without the scheme; the result's title says what it was,
        // and opening the row shows a snippet of what the model read.
        wack_core::WEB_FETCH => {
            let url = text_field(input, "url").unwrap_or("").trim();
            let shown = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://")).unwrap_or(url).trim_end_matches('/');
            let fetched = ok.and_then(|text| crate::web_detail::parse_fetch(text, input.as_ref()));
            let meta = fetched.as_ref().and_then(|page| {
                page.title.as_ref().map(ToString::to_string).or_else(|| page.short_meta())
            });
            (
                "Fetched",
                Target::Code(shown.to_string().into()),
                meta,
                fetched.map(|page| Detail::Fetched(Rc::new(page))),
            )
        }
        // A search is named by its words; its detail opens into a styled list of search hits.
        wack_core::WEB_SEARCH => {
            let query = text_field(input, "query").unwrap_or("").trim();
            let within = text_field(input, "site").filter(|site| !site.trim().is_empty()).map(|site| format!(" on {}", site.trim())).unwrap_or_default();
            let search = ok.and_then(|text| crate::web_detail::parse_search(text, input.as_ref()));
            let count = search.as_ref().map_or(0, |s| s.hits.len());
            (
                "Searched the web",
                Target::Words(format!("“{query}”{within}").into()),
                ok.map(|_| if count == 0 { "no results".into() } else { plural(count, "result", "results") }),
                search.map(|results| Detail::WebSearch(Rc::new(results))),
            )
        }
        wack_core::TOOL_SEARCH => (
            "Looked for",
            Target::Words(format!("tools for “{}”", text_field(input, "query").unwrap_or("")).into()),
            None,
            None,
        ),
        wack_core::ask::WAIT_FOR_USER_ANSWER => ("Waited for", Target::Words("your answers".into()), None, None),
        wack_core::ask::ASK_USER_QUESTION => {
            let questions = input.as_ref().and_then(|input| wack_core::ask::normalize(input).ok()).unwrap_or_default();
            let answers = ok.and_then(|text| wack_core::ask::parse_answers(&questions, text));
            let target = match questions.as_slice() {
                [] => String::new(),
                [only] => only.header.clone(),
                [first, rest @ ..] => format!("{} and {} more", first.header, rest.len()),
            };
            let outcome = ok.map(|text| {
                if text == wack_core::ask::PENDING {
                    "pending"
                } else if answers.is_some() {
                    "answered"
                } else if text.contains("stop answering questions") {
                    "wrapped up"
                } else {
                    "no answer"
                }
            });
            (
                "Asked",
                Target::Words(target.into()),
                outcome.map(Into::into),
                (!questions.is_empty()).then(|| Detail::Asked(crate::question::asked(&questions, answers.as_deref()))),
            )
        }
        wack_core::todo::TODO => ("Todo", Target::Words(todo_words(input.as_ref()).into()), None, None),
        wack_core::plan::PLAN_WRITE => {
            let doc = text_field(input, "path").unwrap_or(wack_core::plan::MAIN_DOC);
            let verb = if ok.is_some_and(|text| text.starts_with("Created")) { "Drafted" } else { "Updated" };
            let detail = text_field(input, "content").map(|text| Detail::Markdown(Rc::new(markdown::parse(text))));
            (verb, Target::Code(doc.to_string().into()), None, detail)
        }
        wack_core::plan::PLAN_EDIT => {
            let doc = text_field(input, "path").unwrap_or(wack_core::plan::MAIN_DOC);
            let old = text_field(input, "old_text").unwrap_or("");
            let new = text_field(input, "new_text").unwrap_or("");
            let lines = if old.is_empty() && new.is_empty() { Vec::new() } else { line_diff(old, new) };
            let added = lines.iter().filter(|line| line.kind == LineKind::Added).count();
            let removed = lines.iter().filter(|line| line.kind == LineKind::Removed).count();
            (
                "Edited",
                Target::Code(doc.to_string().into()),
                None,
                (!lines.is_empty()).then(|| Detail::Diff(Diff { path: doc.to_string().into(), lines: cap(lines), added, removed })),
            )
        }
        wack_core::plan::PLAN_MODE_ENTER => ("Plan", Target::Words("switched to Plan mode".into()), None, None),
        wack_core::plan::PLAN_MODE_COMPLETE => ("Plan", Target::Words("submitted for review".into()), None, None),
        wack_core::plan::READ_PLAN => {
            let doc = text_field(input, "doc").map(str::trim).filter(|s| !s.is_empty());
            let target = match doc {
                Some(doc) => Target::Code(doc.to_string().into()),
                None => Target::Words("the plan".into()),
            };
            ("Read", target, None, ok.map(|text| Detail::Markdown(Rc::new(markdown::parse(text)))))
        }
        wack_core::memory::MEMORY_SAVE => (
            if text_field(input, "name").is_some_and(|name| !name.trim().is_empty()) { "Updated memory" } else { "Saved memory" },
            Target::Words(text_field(input, "title").unwrap_or("").into()),
            None,
            text_field(input, "body").map(|body| Detail::Markdown(Rc::new(markdown::parse(body)))),
        ),
        wack_core::memory::MEMORY_RECALL => {
            let names: Vec<&str> = input
                .as_ref()
                .and_then(|input| input.get("names"))
                .and_then(Value::as_array)
                .map(|names| names.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            ("Recalled memory", Target::Code(names.join(", ").into()), None, ok.map(|text| Detail::Text(text.to_string().into())))
        }
        wack_core::memory::MEMORY_FORGET => ("Forgot memory", Target::Code(text_field(input, "name").unwrap_or("").into()), None, None),
        // The brief opens with the row; the card under the turn's answer is what the user acts on.
        wack_core::suggest::SUGGEST_TASK => (
            "Suggest",
            Target::Words(text_field(input, "title").unwrap_or("").into()),
            None,
            text_field(input, "description").map(|description| Detail::Text(description.to_string().into())),
        ),
        // "Drew “Settings” · 2 new, 1 revised": the card under the log shows the pictures.
        // While the model writes the call: the artboard it is on and how much has come.
        wack_canvas::tools::CANVAS if input.is_none() && tool.writing.is_some() => {
            let writing = tool.writing.as_ref().map(writing_words).unwrap_or_default();
            ("Drew", Target::Words(writing.into()), None, None)
        }
        wack_canvas::tools::CANVAS => {
            let (target, note) = canvas_words(input.as_ref(), ok);
            ("Drew", Target::Words(target.into()), note, ok.map(|text| Detail::Output(tail(text, DETAIL_LINES).into())))
        }
        wack_canvas::tools::CANVAS_LOOK => {
            let names = string_list(input.as_ref(), "artboards");
            let target = if names.is_empty() { "the canvas".to_string() } else { names.join(", ") };
            ("Viewed", Target::Words(target.into()), None, ok.map(|text| Detail::Output(tail(text, DETAIL_LINES).into())))
        }
        wack_canvas::tools::CANVAS_GUIDE => {
            let sections = string_list(input.as_ref(), "sections");
            let target = if sections.is_empty() { "the canvas guide".to_string() } else { format!("the canvas guide · {}", sections.join(", ")) };
            ("Studied", Target::Words(target.into()), None, None)
        }
        // An MCP tool is named by its server and its own name: `mcp__github__create_issue` reads
        // "Used github · create_issue". What it returned is its detail.
        name if mcp_parts(name).is_some() => {
            let (server, tool) = mcp_parts(name).unwrap_or_default();
            ("Used", Target::Words(format!("{server} · {tool}").into()), None, ok.map(|text| Detail::Output(tail(text, DETAIL_LINES).into())))
        }
        // "Acted Calculator · Press 7": computer use reads as the app and the step's summary.
        name if name.starts_with("computer_") => {
            let (verb, target) = computer_words(name, input.as_ref());
            (verb, Target::Words(target.into()), None, ok.map(|text| Detail::Output(tail(text, DETAIL_LINES).into())))
        }
        // "Clicked ref_7", "Opened localhost:5173": the browser's steps read as what was done.
        name if name.starts_with("browser_") => {
            let (verb, target) = browser_words(name, input.as_ref());
            (verb, Target::Words(target.into()), None, ok.map(|text| Detail::Output(tail(text, DETAIL_LINES).into())))
        }
        other => (
            other,
            Target::Code(input.as_ref().map(|input| input.to_string()).unwrap_or_default().into()),
            None,
            ok.map(|text| Detail::Output(tail(text, DETAIL_LINES).into())),
        ),
    };

    let detail = if detail.is_none()
        && live
        && result.is_none()
        && let Some(progress) = tool.progress.as_deref().map(str::trim).filter(|text| !text.is_empty())
    {
        Some(Detail::Output(tail(progress, DETAIL_LINES).into()))
    } else {
        detail
    };

    let (meta, detail) = match result {
        None if live => (Meta::Running, detail),
        None => (Meta::None, detail),
        Some(result) if result.is_error => {
            // A failed command keeps its output; anything else shows why it failed.
            let detail = if tool.name == "bash" { detail } else { Some(Detail::Output(tail(&result.text, DETAIL_LINES).into())) };
            (Meta::Failed("failed".into()), detail)
        }
        Some(_) => match &detail {
            Some(Detail::Diff(diff)) => (Meta::Lines { added: diff.added as u32, removed: diff.removed as u32 }, detail),
            _ => (success_meta.map(|text| Meta::Note(text.into())).unwrap_or(Meta::None), detail),
        },
    };
    let target = match target {
        Target::Code(text) => Target::Code(one_line_shared(text)),
        Target::Words(text) => Target::Words(one_line_shared(text)),
        other => other,
    };
    let meta = match meta {
        Meta::Note(text) => Meta::Note(one_line_shared(text)),
        Meta::Success(text) => Meta::Success(one_line_shared(text)),
        Meta::Failed(text) => Meta::Failed(one_line_shared(text)),
        other => other,
    };
    WorkRow { key: tool.id.clone().into(), verb: verb.to_string().into(), target, meta, detail, open: false, agent: None, pictures: result.map(|result| result.pictures.clone()).unwrap_or_default() }
}

/// What a call the model is still writing will be, in words: "Writing the plan", "Writing
/// retry.rs", "Preparing a command". Never how much has come: a count of characters reads as
/// work the model is doing, not as words still arriving.
fn call_writing_words(tool: &ToolStep, cwd: &Path) -> (&'static str, Target) {
    let writing = tool.writing.as_ref();
    let file = writing.and_then(|writing| writing.path());
    let words = |text: &str| Target::Words(text.to_string().into());
    match tool.name.as_str() {
        wack_core::plan::PLAN_WRITE => match file {
            Some(doc) => ("Drafting", Target::Code(doc.into())),
            None => ("Drafting", words("the plan")),
        },
        wack_core::plan::PLAN_EDIT => match file {
            Some(doc) => ("Updating", Target::Code(doc.into())),
            None => ("Updating", words("the plan")),
        },
        wack_core::plan::PLAN_MODE_COMPLETE => ("Writing", words("the plan")),
        wack_core::plan::READ_PLAN => ("Reading", words("the plan")),
        "write" => match file {
            Some(file) => ("Writing", classify_path(&file, cwd)),
            None => ("Writing", words("a file")),
        },
        "edit" => match file {
            Some(file) => ("Editing", classify_path(&file, cwd)),
            None => ("Editing", words("a file")),
        },
        "bash" => ("Preparing", words("a command")),
        wack_core::ask::ASK_USER_QUESTION => ("Preparing", words("questions for you")),
        wack_core::suggest::SUGGEST_TASK => ("Preparing", words("a suggested task")),
        wack_core::memory::MEMORY_SAVE => ("Preparing", words("a memory note")),
        name if name == AGENT || name == AGENT_MESSAGE => ("Preparing", words("a brief for an agent")),
        name if name.starts_with("browser_") => ("Preparing", words("a browser step")),
        name if name.starts_with("computer_") => ("Preparing", words("a step on your Mac")),
        _ => ("Preparing", words("the next step")),
    }
}

/// The verbs canvas rows take, none shared with another tool's, so the icon and tally can tell
/// them by verb alone.
pub const CANVAS_VERBS: [&str; 3] = ["Drew", "Viewed", "Studied"];

/// A `canvas` call in words: what it drew on, and once it is done, how many artboards to fix.
fn canvas_words(input: Option<&Value>, result: Option<&str>) -> (String, Option<String>) {
    if let Some(outcome) = result.and_then(wack_canvas::tools::outcome) {
        let mut parts = vec![format!("“{}”", outcome.title)];
        for (count, word) in [(outcome.added.len(), "new"), (outcome.revised.len(), "revised"), (outcome.removed.len(), "removed")] {
            if count > 0 {
                parts.push(format!("{count} {word}"));
            }
        }
        let note = (!outcome.problems.is_empty()).then(|| format!("{} to fix", outcome.problems.len()));
        return (parts.join(" · "), note);
    }
    let title = input.and_then(|input| input.get("title")).and_then(Value::as_str).map(|t| format!("“{}”", t.trim()));
    let canvas = input.and_then(|input| input.get("canvas")).and_then(Value::as_str).map(str::to_string);
    let count = input.and_then(|input| input.get("artboards")).and_then(Value::as_array).map_or(0, Vec::len);
    let mut parts: Vec<String> = title.or(canvas).into_iter().collect();
    if count > 0 {
        parts.push(format!("{count} artboard{}", if count == 1 { "" } else { "s" }));
    }
    (if parts.is_empty() { "the canvas".into() } else { parts.join(" · ") }, None)
}

/// A canvas call being written, as its row and the board say it: "Calm · 12,340 characters".
pub fn writing_words(writing: &crate::conversation::Writing) -> String {
    let count = thousands(writing.chars);
    let chars = if writing.chars == 1 { "1 character".to_string() } else { format!("{count} characters") };
    match &writing.artboard {
        Some(name) => format!("{name} · {chars}"),
        None => chars,
    }
}

/// 12340 as "12,340".
fn thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// The strings in an input's array field (names, ids), others skipped.
fn string_list(input: Option<&Value>, key: &str) -> Vec<String> {
    input
        .and_then(|input| input.get(key))
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default()
}

/// The verbs `computer_words` gives, none shared with another tool's row, so a row's icon and the
/// log's tally can tell a computer-use step by its verb alone.
pub const COMPUTER_VERBS: [&str; 9] = ["Surveyed", "Launched", "Inspected", "Saw", "Watched", "Acted", "Chained", "Copied", "Peeked"];

/// A computer tool call in words: its verb, and the app with what was done there.
fn computer_words(name: &str, input: Option<&Value>) -> (&'static str, String) {
    let field = |key: &str| input.and_then(|input| input.get(key)).and_then(Value::as_str).map(collapse_spaces).unwrap_or_default();
    let short = |text: String, limit: usize| if text.chars().count() > limit { format!("{}…", text.chars().take(limit).collect::<String>()) } else { text };
    let app = short(field("app"), 40);
    let count = |key: &str| input.and_then(|input| input.get(key)).and_then(Value::as_array).map_or(0, Vec::len);
    match name.trim_start_matches("computer_") {
        "apps" => ("Surveyed", if field("query").is_empty() { "the Mac's apps".into() } else { format!("apps matching “{}”", short(field("query"), 30)) }),
        "open" => ("Launched", if field("file").is_empty() { app } else { format!("{app} with {}", short(field("file").rsplit('/').next().unwrap_or_default().to_string(), 40)) }),
        "snapshot" => ("Inspected", match (field("query"), input.and_then(|input| input.get("menu"))) {
            (_, Some(_)) => format!("{app} menus"),
            (query, _) if !query.is_empty() => format!("{app} for “{}”", short(query, 30)),
            _ => app,
        }),
        "screenshot" => ("Saw", if count("region") > 0 { format!("part of {app}") } else { app }),
        "wait" => ("Watched", format!("“{}” in {app}", short(if field("text").is_empty() { field("role") } else { field("text") }, 30))),
        "clipboard" if field("action") == "write" => ("Copied", "text to the clipboard".into()),
        "clipboard" => ("Peeked", "at the clipboard".into()),
        "batch" => {
            let first = input
                .and_then(|input| input.get("steps"))
                .and_then(Value::as_array)
                .and_then(|steps| steps.iter().find_map(|step| step.get("input").and_then(|input| input.get("app")).and_then(Value::as_str)))
                .map(collapse_spaces)
                .filter(|app| !app.is_empty())
                .unwrap_or_else(|| "the Mac".to_string());
            ("Chained", format!("{} · {}", short(first, 40), plural(count("steps"), "step", "steps")))
        }
        _ => {
            let summary = field("summary");
            let what = if summary.is_empty() { field("action") } else { short(summary, 60) };
            ("Acted", if what.is_empty() { app } else { format!("{app} · {what}") })
        }
    }
}

/// The verbs `browser_words` gives, none shared with another tool's row, so a row's icon and
/// the log's tally can tell a browser step by its verb alone.
/// One word each where it can be, so the verb column never wraps.
pub const BROWSER_VERBS: [&str; 25] = [
    "Opened", "Went", "Reloaded", "Halted", "Switched", "Closed", "Checked", "Outlined", "Looked at", "Clicked", "Hovered",
    "Dragged", "Typed", "Pressed", "Scrolled", "Filled", "Awaited", "Extracted", "Evaluated", "Resized", "Answered", "Uploaded",
    "Batched", "Browsed", "Previewed",
];

/// A browser tool call in words: its verb and what it acted on.
fn browser_words(name: &str, input: Option<&Value>) -> (&'static str, String) {
    let field = |key: &str| input.and_then(|input| input.get(key)).and_then(Value::as_str).map(collapse_spaces).unwrap_or_default();
    let number = |key: &str| input.and_then(|input| input.get(key)).and_then(Value::as_f64);
    let short = |text: String, limit: usize| if text.chars().count() > limit { format!("{}…", text.chars().take(limit).collect::<String>()) } else { text };
    // An address has no spaces to wrap at, so a long one is cut rather than broken mid-word.
    let site = |url: String| short(url.strip_prefix("https://").or_else(|| url.strip_prefix("http://")).unwrap_or(&url).trim_end_matches('/').to_string(), 48);
    let point = || match (field("ref"), number("x"), number("y")) {
        (r, _, _) if !r.is_empty() => r,
        (_, Some(x), Some(y)) => format!("{x:.0}, {y:.0}"),
        _ => String::new(),
    };
    let count = |key: &str| input.and_then(|input| input.get(key)).and_then(Value::as_array).map_or(0, Vec::len);
    let gone = input.and_then(|input| input.get("gone")).and_then(Value::as_bool).unwrap_or(false);
    match name.trim_start_matches("browser_") {
        "tabs" => match field("action").as_str() {
            "new" => ("Opened", format!("a tab {}", site(field("url"))).trim().to_string()),
            "select" => ("Switched", format!("to tab {}", number("tab").unwrap_or(0.))),
            "close" => ("Closed", "a tab".into()),
            _ => ("Checked", "the browser's tabs".into()),
        },
        "navigate" => match field("action").as_str() {
            "back" => ("Went", "back".into()),
            "forward" => ("Went", "forward".into()),
            "reload" => ("Reloaded", "the page".into()),
            "stop" => ("Halted", "loading".into()),
            _ => ("Opened", site(field("url"))),
        },
        "snapshot" => ("Outlined", if field("query").is_empty() { "the page".into() } else { format!("the page for “{}”", field("query")) }),
        "screenshot" => ("Looked at", if count("region") > 0 { "part of the page".into() } else { "the page".into() }),
        "act" => match field("action").as_str() {
            "type" => ("Typed", format!("“{}”", short(field("text"), 40))),
            "key" => ("Pressed", field("key")),
            "scroll" => ("Scrolled", if field("direction").is_empty() { "down".into() } else { field("direction") }),
            "scroll_to" => ("Scrolled", format!("to {}", field("ref"))),
            "hover" => ("Hovered", format!("over {}", point())),
            "drag" => ("Dragged", point()),
            "double_click" => ("Clicked", format!("{} twice", point())),
            "right_click" => ("Clicked", format!("{} with the right button", point())),
            _ => ("Clicked", point()),
        },
        "fill" => ("Filled", plural(count("fields"), "field", "fields")),
        "wait" => ("Awaited", match (field("text"), field("selector"), field("url")) {
            (text, _, _) if !text.is_empty() && gone => format!("“{text}” to go"),
            (text, _, _) if !text.is_empty() => format!("“{text}”"),
            (_, selector, _) if !selector.is_empty() => short(selector, 48),
            (_, _, url) if !url.is_empty() => short(url, 48),
            _ => number("ms").map(|ms| format!("{:.1} s", ms / 1000.)).unwrap_or_else(|| "the network".into()),
        }),
        "text" => ("Extracted", "the page's text".into()),
        "eval" => ("Evaluated", short(field("expression"), 60)),
        "console" => ("Checked", "the console".into()),
        "network" => ("Checked", if field("body_of").is_empty() { "the requests".into() } else { "a response".into() }),
        "viewport" => match (field("size"), field("color_scheme")) {
            (size, _) if !size.is_empty() => ("Resized", format!("the page to {size}")),
            (_, scheme) if !scheme.is_empty() => ("Switched", format!("the page to {scheme} colours")),
            _ => ("Checked", "the page's size".into()),
        },
        "dialog" => ("Answered", if input.and_then(|input| input.get("accept")).and_then(Value::as_bool).unwrap_or(false) { "a dialog: OK".into() } else { "a dialog: Cancel".into() }),
        "upload" => ("Uploaded", plural(count("paths"), "file", "files")),
        "preview" => ("Previewed", match (number("port"), field("path")) {
            (Some(port), _) => format!("localhost:{port:.0}"),
            (None, path) if !path.is_empty() => format!("the dev server at {}", short(path, 40)),
            _ => "the dev server".into(),
        }),
        "batch" => ("Batched", plural(count("steps"), "browser step", "browser steps")),
        _ => ("Browsed", "the page".into()),
    }
}

/// An MCP tool's server and its own name, from `mcp__<server>__<tool>`.
fn mcp_parts(name: &str) -> Option<(&str, &str)> {
    let rest = name.strip_prefix(wack_core::mcp_client::MCP_PREFIX)?;
    let (server, tool) = rest.split_once("__")?;
    (!server.is_empty() && !tool.is_empty()).then_some((server, tool))
}

/// `reply` without its `<proposed_plan>` block.
fn without_proposed_plan(reply: &str) -> String {
    match (reply.find("<proposed_plan>"), reply.find("</proposed_plan>")) {
        (Some(start), Some(end)) if end > start => {
            format!("{}{}", &reply[..start], &reply[end + "</proposed_plan>".len()..]).trim().to_string()
        }
        _ => reply.to_string(),
    }
}

/// What a todo call did, in a few words: "added “Write the tests”", "finished #3".
fn todo_words(input: Option<&Value>) -> String {
    let Some(input) = input else {
        return String::new();
    };
    let id = input.get("id").and_then(Value::as_u64).map(|id| format!("#{id}")).unwrap_or_default();
    let subject = input.get("subject").and_then(Value::as_str).map(|subject| format!("“{}”", subject.trim()));
    match input.get("action").and_then(Value::as_str).unwrap_or("") {
        "create" => format!("added {}", subject.unwrap_or_default()),
        "update" => {
            let verb = match input.get("status").and_then(Value::as_str) {
                Some("in_progress") => "started",
                Some("completed") => "finished",
                Some("deleted") => "dropped",
                Some("pending") => "reopened",
                _ => "updated",
            };
            format!("{verb} {}", subject.unwrap_or(id))
        }
        "delete" => format!("dropped {id}"),
        "get" => format!("looked at {id}"),
        "clear" => "cleared the list".into(),
        _ => "listed".into(),
    }
}

pub(crate) fn tail(text: &str, lines: usize) -> String {
    let all: Vec<&str> = text.lines().collect();
    if all.len() <= lines {
        return text.to_string();
    }
    format!("… {} earlier lines\n{}", all.len() - lines, all[all.len() - lines..].join("\n"))
}

/// The `+added −removed` a `write` that replaced a file reports ("Replaced a.rs (2 lines, +1 −1).").
pub(crate) fn replaced_counts(result: &str) -> Option<(usize, usize)> {
    let rest = result.strip_prefix("Replaced ")?;
    let counts = rest.rsplit_once(", +")?.1;
    let (added, removed) = counts.split_once(" −")?;
    Some((added.parse().ok()?, removed.trim_end_matches(").").parse().ok()?))
}

/// The `+added −removed` an `edit` result reports ("Edited a.rs (1 change, +2 −1).").
pub(crate) fn edited_counts(result: &str) -> Option<(usize, usize)> {
    let first = result.lines().next()?;
    let rest = first.strip_prefix("Edited ")?;
    let counts = rest.rsplit_once(", +")?.1;
    let (added, tail) = counts.split_once(" −")?;
    let removed = tail.split([';', ')']).next()?;
    Some((added.parse().ok()?, removed.parse().ok()?))
}

/// Parses the unified diff hunks returned by `edit` into line-numbered [`DiffLine`]s, returning
/// `(lines, truncated)`. `None` for older saved sessions whose `edit` results carried no diff body.
pub(crate) fn edit_result_lines(result: &str) -> Option<(Vec<DiffLine>, bool)> {
    if !result.contains("\n@@ ") {
        return None;
    }
    let truncated = result.lines().last().is_some_and(|line| line.starts_with("[Diff truncated:"));
    let body = if truncated { result.rsplit_once('\n').map_or(result, |(head, _)| head) } else { result };
    let mut lines = crate::panes::changes::parse(body);
    if lines.first().is_some_and(|line| line.kind == LineKind::Gap && line.text.is_empty()) {
        lines.remove(0);
    }
    (!lines.is_empty()).then_some((lines, truncated))
}

pub(crate) fn write_lines(content: &str) -> Vec<DiffLine> {
    content
        .lines()
        .enumerate()
        .map(|(index, line)| DiffLine { kind: LineKind::Added, number: Some((index + 1) as u32), text: line.to_string().into() })
        .collect()
}

pub(crate) fn edit_lines(input: Option<&Value>) -> Vec<DiffLine> {
    let mut lines = Vec::new();
    for (index, change) in input.and_then(|input| input.get("edits")).and_then(Value::as_array).into_iter().flatten().enumerate() {
        if index > 0 {
            lines.push(DiffLine { kind: LineKind::Gap, number: None, text: "".into() });
        }
        let old = change.get("old_text").and_then(Value::as_str).unwrap_or("");
        let new = change.get("new_text").and_then(Value::as_str).unwrap_or("");
        lines.extend(line_diff(old, new));
    }
    lines
}

pub(crate) fn cap(mut lines: Vec<DiffLine>) -> Vec<DiffLine> {
    if lines.len() > DETAIL_LINES {
        let more = lines.len() - DETAIL_LINES;
        lines.truncate(DETAIL_LINES);
        lines.push(DiffLine { kind: LineKind::Gap, number: None, text: format!("{more} more lines").into() });
    }
    lines
}

/// The lines that changed between `old` and `new`, with a little unchanged context around them.
/// Lines shared at the start and end are context; everything between is removed then added.
pub fn line_diff(old: &str, new: &str) -> Vec<DiffLine> {
    let old: Vec<&str> = old.lines().collect();
    let new: Vec<&str> = new.lines().collect();
    let prefix = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let suffix = old[prefix..].iter().rev().zip(new[prefix..].iter().rev()).take_while(|(a, b)| a == b).count();
    let line = |kind, text: &str| DiffLine { kind, number: None, text: text.to_string().into() };
    let mut lines = Vec::new();
    for text in &old[prefix.saturating_sub(CONTEXT_LINES)..prefix] {
        lines.push(line(LineKind::Context, text));
    }
    for text in &old[prefix..old.len() - suffix] {
        lines.push(line(LineKind::Removed, text));
    }
    for text in &new[prefix..new.len() - suffix] {
        lines.push(line(LineKind::Added, text));
    }
    for text in old[old.len() - suffix..].iter().take(CONTEXT_LINES) {
        lines.push(line(LineKind::Context, text));
    }
    lines
}

// -------------------------------------------------------------------------------------------------
// Sub-agents

/// The verb an agent's row counts under, and reads as in the status pill.
pub const AGENT_VERB: &str = "Agent";

/// Whether a call is drawn as an agent's row: every `agent` call, and an `agent_message` that
/// started a round (one sent to a working agent is a plain row).
fn is_agent_row(tool: &ToolStep, agents: &HashMap<String, AgentInfo>) -> bool {
    match tool.name.as_str() {
        AGENT => true,
        AGENT_MESSAGE => {
            agents.contains_key(&tool.id)
                || tool.result.as_ref().is_some_and(|result| !result.text.starts_with("Sent to agent"))
        }
        _ => false,
    }
}

/// "explore" reads "Explore".
fn role_name(role: &str) -> String {
    let mut chars = role.chars();
    chars.next().map(|first| first.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

/// An agent's call as its row: live from the registry while its latest round is this call's,
/// otherwise read back from what the call returned.
fn agent_row(tool: &ToolStep, info: Option<&AgentInfo>, live: bool, now: u64) -> WorkRow {
    let input = &tool.input;
    let given = |name: &str| text_field(input, name).map(str::trim).filter(|text| !text.is_empty()).map(str::to_string);
    let footer = tool.result.as_ref().and_then(|result| report_footer(&result.text));
    let copy = input.as_ref().and_then(|input| input.get("with_conversation")).and_then(Value::as_bool) == Some(true);
    let role = info
        .map(|info| info.role.clone())
        .or_else(|| given("agent"))
        .or_else(|| footer.as_ref().map(|(_, role, _)| role.clone()))
        .unwrap_or_else(|| if copy { "copy".into() } else { "agent".into() });
    let task = match tool.name.as_str() {
        AGENT_MESSAGE => given("message").map(|text| first_line(&text)),
        _ => given("description").map(|text| one_line(&text)),
    }
    .or_else(|| info.map(|info| one_line(&info.description)))
    .unwrap_or_default();
    let id = info
        .map(|info| info.id.clone())
        .or_else(|| footer.as_ref().map(|(id, _, _)| id.clone()))
        .or_else(|| given("agent_id"))
        .unwrap_or_default();
    let (state, words) = match info {
        Some(info) => (agent_state(info), live_words(info, now)),
        None => saved_state(tool, footer.as_ref(), live),
    };
    let round = info.map(|info| info.round).unwrap_or(if tool.name == AGENT_MESSAGE { 2 } else { 1 });
    let meta = match state {
        _ if state.working() => Meta::Running,
        AgentState::Failed => Meta::Failed("failed".into()),
        _ => Meta::None,
    };
    WorkRow {
        key: tool.id.clone().into(),
        verb: AGENT_VERB.into(),
        target: Target::Words(format!("{} · {task}", role_name(&role)).into()),
        meta,
        detail: None,
        open: false,
        agent: Some(AgentLine {
            id: id.into(),
            role: role_name(&role).into(),
            task: task.into(),
            state,
            words: words.into(),
            round,
            tier: info.and_then(|info| info.tier),
            files: info.map(|info| owned_files(&info.files)).unwrap_or_default().into(),
        }),
        pictures: Vec::new(),
    }
}

/// An agent as the Agents pane's Team overview lists it, from the registry alone.
pub fn agent_line(info: &AgentInfo, now: u64) -> AgentLine {
    AgentLine {
        id: info.id.clone().into(),
        role: role_name(&info.role).into(),
        task: one_line(&info.description).into(),
        state: agent_state(info),
        words: live_words(info, now).into(),
        round: info.round,
        tier: info.tier,
        files: owned_files(&info.files).into(),
    }
}

/// Every token a model's calls used: what it read, cached or not, and what it wrote.
pub fn spent(usage: &wack_core::Usage) -> u64 {
    usage.input + usage.output + usage.cache_read + usage.cache_write
}

fn agent_state(info: &AgentInfo) -> AgentState {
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

/// The files a worker owns, short: the first two by name, then how many more.
pub fn owned_files(files: &[String]) -> String {
    let shown: Vec<String> = files.iter().take(2).map(|path| short_path(path)).collect();
    match files.len() {
        0..=2 => shown.join(", "),
        count => format!("{} +{}", shown.join(", "), count - 2),
    }
}

/// A project path by its name, with its folder when the name alone says little (`mod.rs`).
fn short_path(path: &str) -> String {
    let mut parts = path.trim_end_matches('/').rsplit('/');
    let name = parts.next().unwrap_or(path);
    let stem = name.split('.').next().unwrap_or(name);
    match parts.next() {
        Some(folder) if matches!(stem, "mod" | "lib" | "main" | "index" | "__init__") => format!("{folder}/{name}"),
        _ => name.to_string(),
    }
}

/// What an agent's row says under its task, from the registry.
fn live_words(info: &AgentInfo, now: u64) -> String {
    let took = duration(info.ended_at.unwrap_or(now).saturating_sub(info.started_at));
    let changed = if info.changed.is_empty() { String::new() } else { format!("{} changed · ", info.changed.len()) };
    let counts = format!("{changed}{} · {}", plural(info.tool_calls as usize, "tool", "tools"), tokens(info.context_tokens));
    let round = if info.round > 1 { format!("round {} · ", info.round) } else { String::new() };
    match &info.status {
        Status::Queued => format!("{round}Waiting for a free place"),
        Status::Running => {
            let doing = info.activity.as_ref().map(|activity| doing(&activity.tool, &activity.target)).unwrap_or_else(|| "Starting".into());
            format!("{round}{doing} · {counts} · {took}")
        }
        Status::Done => format!("{round}{counts} · {took}"),
        Status::Failed { message } => format!("{round}{}", first_line(message)),
        Status::Stopped { by: StoppedBy::Limit } => format!("{round}Used all its steps · {counts} · {took}"),
        Status::Stopped { .. } => format!("{round}By you · {counts} · {took}"),
        Status::Interrupted => format!("{round}Stopped when WackCode quit"),
    }
}

/// An agent's state and words read back from its call alone, for a call the registry no longer
/// knows (an older round, or a chat from before agents were listed).
fn saved_state(tool: &ToolStep, footer: Option<&(String, String, String)>, live: bool) -> (AgentState, String) {
    let Some(result) = &tool.result else {
        return if live { (AgentState::Working, "Starting".into()) } else { (AgentState::Stopped, "Stopped".into()) };
    };
    let counts = footer.map(|(_, _, counts)| counts.clone()).unwrap_or_default();
    if result.text.contains("is working in the background") || result.text.starts_with("The user moved agent") {
        (AgentState::Done, "Reported in the background".into())
    } else if result.is_error {
        (AgentState::Failed, if counts.is_empty() { first_line(&result.text) } else { counts })
    } else {
        (AgentState::Done, counts)
    }
}

/// The footer a report ends with, `[agent a3 · explore · 14 tool calls · 38k tokens · 1m 12s]`,
/// as its id, its role and the rest.
fn report_footer(text: &str) -> Option<(String, String, String)> {
    let line = text.trim_end().lines().last()?;
    let inner = line.strip_prefix("[agent ")?.strip_suffix(']')?;
    let mut parts = inner.splitn(3, " · ");
    let id = parts.next()?.to_string();
    let role = parts.next()?.to_string();
    Some((id, role, parts.next().unwrap_or_default().replace("tool calls", "tools").replace("tool call", "tool")))
}

/// What a step reads as while an agent takes it: "Reading theme.rs", "Running cargo test".
fn doing(tool: &str, target: &str) -> String {
    let file = target.rsplit('/').next().unwrap_or(target);
    match tool {
        "read" => format!("Reading {file}"),
        "write" => format!("Writing {file}"),
        "edit" => format!("Editing {file}"),
        "bash" if crate::commit::is_git_commit(target) => match crate::commit::commit_message_subject(target) {
            Some(subject) => format!("Committing {subject}"),
            None => "Committing".into(),
        },
        "bash" | "watch" => format!("Running {target}"),
        "grep" => format!("Searching {target}"),
        "find" => format!("Finding {target}"),
        "ls" if matches!(target, "" | "." | "./") => "Looking around".into(),
        "ls" => format!("Looking in {file}"),
        wack_core::WEB_FETCH => format!("Reading {}", target.split('/').nth(2).unwrap_or(target)),
        wack_core::WEB_SEARCH => format!("Searching the web for {target}"),
        name if name.starts_with("browser_") => "Using the browser".into(),
        name if name.starts_with("computer_") => "Using the Mac".into(),
        wack_canvas::tools::CANVAS => "Drawing on the canvas".into(),
        wack_canvas::tools::CANVAS_LOOK => "Looking at the canvas".into(),
        wack_canvas::tools::CANVAS_GUIDE => "Reading the canvas guide".into(),
        name => match mcp_parts(name) {
            Some((server, tool)) => format!("Using {server} · {tool}"),
            None => format!("Using {name}"),
        },
    }
}

/// "812 tokens", "31.4k tokens", "2.2M tokens".
pub fn tokens(value: u64) -> String {
    format!("{} tokens", count(value))
}

/// A sub-agent's report as a row of its own: who reported, and the report behind it.
fn agent_news_row(news: &News, id: &str, key: &str) -> WorkRow {
    // "Agent a1 (explore · Find the loop) finished in the background. Its report:\n\n…"
    let first = first_line(&news.text);
    let named = first.split_once('(').and_then(|(_, rest)| rest.split_once(')')).map(|(named, _)| named.to_string()).unwrap_or_default();
    let (role, task) = named.split_once(" · ").map(|(role, task)| (role.to_string(), task.to_string())).unwrap_or((named.clone(), String::new()));
    let report = news.text.split_once("Its report:").map(|(_, report)| report.trim().to_string());
    let (verb, meta) = if news.tag.ends_with(":interrupted") {
        ("Stopped", Meta::Note("when WackCode quit".into()))
    } else if first.contains("without a report") {
        ("Ended", Meta::Failed("no report".into()))
    } else {
        ("Reported", Meta::Success(format!("agent {id}").into()))
    };
    WorkRow {
        key: key.to_string().into(),
        verb: verb.into(),
        target: Target::Words(format!("{} · {task}", role_name(&role)).into()),
        meta,
        detail: report.map(|report| Detail::Markdown(Rc::new(markdown::parse(&report)))),
        open: false,
        agent: None,
        pictures: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use wack_core::Usage;

    use super::*;
    use crate::conversation::ToolResult;

    #[test]
    fn browser_steps_read_as_what_was_done() {
        let words = |name: &str, input: Value| browser_words(name, Some(&input));
        assert_eq!(words("browser_navigate", json!({ "url": "http://localhost:5173/" })), ("Opened", "localhost:5173".into()));
        assert_eq!(words("browser_act", json!({ "action": "click", "ref": "ref_7" })), ("Clicked", "ref_7".into()));
        assert_eq!(words("browser_act", json!({ "action": "click", "x": 120.4, "y": 80 })), ("Clicked", "120, 80".into()));
        assert_eq!(words("browser_act", json!({ "action": "key", "key": "cmd+a" })), ("Pressed", "cmd+a".into()));
        assert_eq!(words("browser_fill", json!({ "fields": [{}, {}] })), ("Filled", "2 fields".into()));
        assert_eq!(words("browser_wait", json!({ "text": "Saved", "gone": true })), ("Awaited", "“Saved” to go".into()));
        assert_eq!(words("browser_viewport", json!({ "color_scheme": "dark" })), ("Switched", "the page to dark colours".into()));
        assert_eq!(words("browser_batch", json!({ "steps": [{}] })), ("Batched", "1 browser step".into()));
        assert_eq!(doing("browser_snapshot", ""), "Using the browser");
        let all = ["tabs", "navigate", "snapshot", "screenshot", "act", "fill", "wait", "text", "eval", "console", "network", "viewport", "dialog", "upload", "preview", "batch", "unknown"];
        for tool in all {
            let verb = words(&format!("browser_{tool}"), json!({})).0;
            assert!(BROWSER_VERBS.contains(&verb), "{verb} is listed");
        }
        let long = format!("https://example.com/{}", "a".repeat(80));
        assert_eq!(words("browser_navigate", json!({ "url": long })).1.chars().count(), 49);
    }

    #[test]
    fn multiline_tool_inputs_flatten_onto_one_line() {
        let script = "(async () => {\n  const seq = [];\n  window.addEventListener(\"click\", () => seq.push(\"click\"));\n})()";
        let (verb, target) = browser_words("browser_eval", Some(&json!({ "expression": script })));
        assert_eq!(verb, "Evaluated");
        assert!(!target.contains(['\n', '\r']), "eval preview stays single-line: {target:?}");
        assert_eq!(target, "(async () => { const seq = []; window.addEventListener(\"clic…");

        let (_, typed) = browser_words("browser_act", Some(&json!({ "action": "type", "text": "first\n  second" })));
        assert_eq!(typed, "“first second”");

        let (_, summary) = computer_words("computer_act", Some(&json!({ "app": "Notes", "summary": "Write\n  heading" })));
        assert_eq!(summary, "Notes · Write heading");

        let mut conversation = Conversation::default();
        conversation.send("Check events", 0);
        conversation.apply(&wack_core::Event::ToolCall { id: "e1".into(), name: "browser_eval".into(), input: json!({ "expression": script }) }, 1);
        conversation.apply(&wack_core::Event::ToolCall { id: "b1".into(), name: "bash".into(), input: json!({ "command": "echo hi", "description": "Run\n  check" }) }, 2);
        conversation.apply(&wack_core::Event::ToolCall { id: "g1".into(), name: "grep".into(), input: json!({ "pattern": "foo\nbar" }) }, 3);
        let built = items(&conversation, Path::new("/"), &HashSet::new(), 4, &mut ReplyCache::default());
        let rows = built.iter().find_map(|item| if let Item::Work(work) = item { Some(work.rows.clone()) } else { None }).expect("a work log");
        for row in &rows {
            if let Target::Words(text) | Target::Code(text) = &row.target {
                assert!(!text.contains(['\n', '\r']), "row target stays single-line: {text:?}");
            }
        }
        assert!(matches!(&rows[1].target, Target::Words(text) if text.as_ref() == "Run check"));
        assert!(matches!(&rows[2].target, Target::Words(text) if text.as_ref() == "“foo bar”"));
        let live = activity(&rows[..1]).expect("running eval");
        assert!(!live.contains(['\n', '\r']), "live activity stays single-line: {live:?}");
    }

    #[test]
    fn computer_steps_read_as_the_app_and_what_was_done() {
        let words = |name: &str, input: Value| computer_words(name, Some(&input));
        assert_eq!(words("computer_act", json!({ "app": "Calculator", "action": "click", "ref": "e15", "summary": "Press 7" })), ("Acted", "Calculator · Press 7".into()));
        assert_eq!(words("computer_act", json!({ "app": "TextEdit", "action": "type" })), ("Acted", "TextEdit · type".into()));
        assert_eq!(words("computer_open", json!({ "app": "Freeform", "file": "/tmp/x/board.txt" })), ("Launched", "Freeform with board.txt".into()));
        assert_eq!(words("computer_snapshot", json!({ "app": "Notes", "menu": [] })), ("Inspected", "Notes menus".into()));
        assert_eq!(words("computer_wait", json!({ "app": "Calculator", "text": "15" })), ("Watched", "“15” in Calculator".into()));
        assert_eq!(words("computer_batch", json!({ "steps": [{ "tool": "computer_act", "input": { "app": "Calculator" } }, {}] })), ("Chained", "Calculator · 2 steps".into()));
        assert_eq!(words("computer_clipboard", json!({ "action": "write" })), ("Copied", "text to the clipboard".into()));
        for tool in ["apps", "open", "snapshot", "screenshot", "wait", "act", "batch", "clipboard"] {
            let verb = words(&format!("computer_{tool}"), json!({})).0;
            assert!(COMPUTER_VERBS.contains(&verb), "{verb} is listed");
            assert!(!BROWSER_VERBS.contains(&verb) && !CANVAS_VERBS.contains(&verb), "{verb} is computer use's own");
        }
        assert_eq!(doing("computer_act", ""), "Using the Mac");
    }

    #[test]
    fn a_running_browser_step_reads_in_the_present_tense() {
        let mut conversation = Conversation::default();
        conversation.send("Check the form", 0);
        conversation.apply(&wack_core::Event::ToolCall { id: "b1".into(), name: "browser_act".into(), input: json!({ "action": "click", "ref": "ref_7" }) }, 1);
        let items = items(&conversation, Path::new("/"), &HashSet::new(), 2, &mut ReplyCache::default());
        let rows = items.iter().find_map(|item| if let Item::Work(work) = item { Some(work.rows.clone()) } else { None }).expect("a work log");
        assert_eq!(activity(&rows).as_deref(), Some("Clicking ref_7"));
    }

    #[test]
    fn a_workers_files_read_by_name_two_then_a_count() {
        let files = |list: &[&str]| owned_files(&list.iter().map(|file| file.to_string()).collect::<Vec<_>>());
        assert_eq!(files(&[]), "");
        assert_eq!(files(&["crates/wack-llm/src/retry/mod.rs", "crates/wack-llm/src/http.rs"]), "retry/mod.rs, http.rs");
        assert_eq!(files(&["a.rs", "b.rs", "c.rs", "d.rs"]), "a.rs, b.rs +2");
    }

    #[test]
    fn a_finished_turn_stays_open_while_its_agents_work_and_rows_carry_the_team() {
        let open = |items: Vec<Item>| items.iter().find_map(|item| if let Item::Work(work) = item { Some(work.clone()) } else { None }).unwrap();
        let work = open(crate::fixtures::team_turn(true));
        assert!(!work.live && work.open, "the crew is still out");
        let lines: Vec<&AgentLine> = work.rows.iter().filter_map(|row| row.agent.as_ref()).collect();
        assert_eq!(lines[1].tier, Some(wack_core::agents::Tier::Lead));
        assert_eq!(lines[3].files.as_ref(), "backoff.rs, http.rs +2");
        assert!(lines[3].words.contains("2 changed"));
    }

    #[test]
    fn toggling_a_shown_group_shuts_it_and_a_shut_one_opens() {
        let mut open = HashSet::new();
        toggle_group(&mut open, "turn-1", false);
        assert_eq!(open, HashSet::from(["turn-1".to_string()]));
        toggle_group(&mut open, "turn-1", true);
        assert_eq!(open, HashSet::from(["turn-1-shut".to_string()]));
        toggle_group(&mut open, "turn-1", false);
        assert_eq!(open, HashSet::from(["turn-1".to_string()]));
    }

    #[test]
    fn a_reader_can_fold_a_group_its_agents_keep_open() {
        let (mut conversation, now) = crate::fixtures::agent_conversation();
        let shown = |conversation: &Conversation, open: &HashSet<String>| {
            items(conversation, Path::new("/"), open, now, &mut ReplyCache::default())
                .iter()
                .find_map(|item| if let Item::Work(work) = item { Some(work.open) } else { None })
                .expect("a work log")
        };
        let mut open = HashSet::new();
        assert!(shown(&conversation, &open), "agents out hold it open");
        toggle_group(&mut open, "turn-1", true);
        assert!(!shown(&conversation, &open), "the reader's fold wins");
        for info in conversation.agents.values_mut() {
            info.status = Status::Done;
        }
        assert!(!shown(&conversation, &open), "still folded once they are back");
        toggle_group(&mut open, "turn-1", false);
        assert!(shown(&conversation, &open));
    }

    #[test]
    fn the_activity_is_the_unfinished_step_in_the_present_tense() {
        let row = |verb: &str, target: Target, running: bool| WorkRow {
            key: "k".into(),
            verb: verb.to_string().into(),
            target,
            meta: if running { Meta::Running } else { Meta::None },
            detail: None,
            open: false,
            agent: None,
            pictures: Vec::new(),
        };
        let read = row("Read", Target::Code("crates/wack-llm/src/sse.rs".into()), false);
        let edit = row("Edited", Target::Code("crates/wack-llm/src/retry.rs".into()), true);
        assert_eq!(activity(&[read.clone(), edit]).as_deref(), Some("Editing retry.rs"));
        let run = row("Ran", Target::Code("cargo test -p wack-llm".into()), true);
        assert_eq!(activity(&[run]).as_deref(), Some("Running cargo test -p wack-llm"));
        assert_eq!(activity(&[read]), None, "nothing under way between steps");
    }

    #[test]
    fn a_tally_counts_what_was_done_and_leaves_thoughts_out() {
        let row = |verb: &str| WorkRow {
            key: "k".into(),
            verb: verb.to_string().into(),
            target: Target::Words("".into()),
            meta: Meta::None,
            detail: None,
            open: false,
            agent: None,
            pictures: Vec::new(),
        };
        let rows = [row("Thought"), row("Read"), row("Read"), row("Searched"), row("Found"), row("Edited"), row("Wrote"), row("Ran"), row("")];
        assert_eq!(tally(&rows), "2 reads · 2 searches · 2 edits · 1 command");
        assert_eq!(tally(&[row("Thought")]), "");
    }

    #[test]
    fn a_canvas_call_being_written_says_what_and_how_much() {
        let writing = crate::conversation::Writing::shown(16_884, Some("Bold"));
        assert_eq!(writing_words(&writing), "Bold · 16,884 characters");
        assert_eq!(writing_words(&crate::conversation::Writing::shown(1, None)), "1 character");
        assert_eq!(thousands(1_234_567), "1,234,567");
        let mut step = tool(wack_canvas::tools::CANVAS, json!({}), None);
        step.input = None;
        step.writing = Some(writing);
        let row = tool_row(&step, Path::new("/"), true);
        assert_eq!(activity(&[row]).as_deref(), Some("Drawing Bold · 16,884 characters"));
    }

    fn tool(name: &str, input: Value, result: Option<(&str, bool)>) -> ToolStep {
        ToolStep {
            id: "t".into(),
            name: name.into(),
            input: Some(input),
            result: result.map(|(text, is_error)| ToolResult { text: text.into(), is_error, pictures: Vec::new() }),
            writing: None,
            progress: None,
            started: None,
        }
    }

    #[test]
    fn read_plan_reads_as_reading_the_plan_with_markdown_detail() {
        let cwd = Path::new("/");
        let row = tool_row(
            &tool(wack_core::plan::READ_PLAN, json!({}), Some(("**Approved Plan**\n\n# Retry-After\n\n1. Parse header", false))),
            cwd,
            false,
        );
        assert_eq!(row.verb.as_ref(), "Read");
        assert!(matches!(&row.target, Target::Words(words) if words.as_ref() == "the plan"));
        assert!(matches!(&row.detail, Some(Detail::Markdown(blocks)) if !blocks.is_empty()));
        let running = tool_row(&tool(wack_core::plan::READ_PLAN, json!({}), None), cwd, true);
        assert_eq!(activity(&[running]).unwrap(), "Reading the plan");
    }

    #[test]
    fn memory_calls_read_as_what_they_did_to_a_note() {
        let cwd = Path::new("/");
        let saved = tool_row(&tool("memory_save", json!({ "type": "user", "title": "Tabs", "description": "", "body": "Prefers tabs" }), Some(("Saved user_tabs: Tabs", false))), cwd, false);
        assert_eq!(saved.verb.as_ref(), "Saved memory");
        assert!(matches!(&saved.target, Target::Words(words) if words.as_ref() == "Tabs"));
        assert!(matches!(&saved.detail, Some(Detail::Markdown(body)) if body.len() == 1));
        let updated = tool_row(&tool("memory_save", json!({ "type": "user", "title": "Tabs", "body": "b", "name": "user_tabs" }), None), cwd, true);
        assert_eq!(updated.verb.as_ref(), "Updated memory");
        let recalled = tool_row(&tool("memory_recall", json!({ "names": ["user_tabs", "project_x"] }), Some(("# Tabs (user)\nPrefers tabs", false))), cwd, false);
        assert_eq!(recalled.verb.as_ref(), "Recalled memory");
        assert!(matches!(&recalled.target, Target::Code(names) if names.as_ref() == "user_tabs, project_x"));
        let forgot = tool_row(&tool("memory_forget", json!({ "name": "user_tabs" }), Some(("Forgot user_tabs.", false))), cwd, false);
        assert_eq!(forgot.verb.as_ref(), "Forgot memory");
        assert_eq!(tally(&[saved, recalled, forgot]), "3 memory notes");
        assert_eq!(activity(&[updated]).unwrap(), "Updating memory Tabs");
    }

    #[test]
    fn a_question_reads_as_asked_with_the_picks_marked() {
        let input = json!({ "questions": [{
            "id": "store", "header": "Storage", "question": "Where should drafts live?",
            "options": [{ "label": "Disk", "description": "Survives restarts" }, { "label": "Memory", "description": "Simpler" }]
        }] });
        let result = "The user answered your questions:\n\n**Storage** — Where should drafts live?\n- Disk";
        let row = tool_row(&tool("ask_user_question", input.clone(), Some((result, false))), Path::new("/"), false);
        assert_eq!(row.verb.as_ref(), "Asked");
        assert!(matches!(&row.target, Target::Words(words) if words.as_ref() == "Storage"));
        assert!(matches!(&row.meta, Meta::Note(note) if note.as_ref() == "answered"));
        let Some(Detail::Asked(asked)) = &row.detail else { panic!("no record") };
        assert_eq!(asked[0].options.iter().map(|option| option.picked).collect::<Vec<_>>(), [true, false]);

        let cancelled = tool_row(&tool("ask_user_question", input, Some(("The user dismissed the questions.", false))), Path::new("/"), false);
        assert!(matches!(&cancelled.meta, Meta::Note(note) if note.as_ref() == "no answer"));
    }

    #[test]
    fn a_written_answer_reads_back_in_full_without_marking_a_preset() {
        let input = json!({ "questions": [{
            "id": "store", "header": "Storage", "question": "Where should drafts live?",
            "options": [{ "label": "Disk", "description": "Survives restarts" }, { "label": "Memory", "description": "Simpler" }]
        }] });
        let result = "The user answered your questions:\n\n**Storage** — Where should drafts live?\n- Other:\n  In the Keychain,\n  encrypted";
        let row = tool_row(&tool("ask_user_question", input, Some((result, false))), Path::new("/"), false);
        let Some(Detail::Asked(asked)) = &row.detail else { panic!("no record") };
        assert_eq!(asked[0].custom.as_deref(), Some("In the Keychain,\nencrypted"));
        assert!(asked[0].options.iter().all(|option| !option.picked));
    }

    #[test]
    fn a_log_is_thinking_while_its_last_step_is_a_thought_and_no_reply_has_come() {
        // Opened, so the finished turn's work still shows.
        let open = HashSet::from(["turn-1-fold".to_string()]);
        let thinking = |conversation: &Conversation| {
            items(conversation, Path::new("/"), &open, 5, &mut ReplyCache::default())
                .iter()
                .find_map(|item| if let Item::Work(work) = item { Some(work.thinking) } else { None })
        };
        let mut conversation = Conversation::default();
        conversation.send("Why?", 1);
        conversation.apply(&wack_core::Event::Thinking("Let me see".into()), 2);
        assert_eq!(thinking(&conversation), Some(true));
        conversation.apply(&wack_core::Event::Reply { usage: None }, 3);
        assert_eq!(thinking(&conversation), Some(false), "a settled reply stops ticking even while the turn stays live");
        conversation.apply(&wack_core::Event::Thinking("More".into()), 4);
        assert_eq!(thinking(&conversation), Some(true));
        conversation.apply(&wack_core::Event::Text("Because.".into()), 5);
        assert_eq!(thinking(&conversation), Some(false), "the reply has begun");
        conversation.finish(&Ok(wack_core::Outcome::Done), 6);
        assert_eq!(thinking(&conversation), Some(false), "a finished turn thinks no more");
    }

    #[test]
    fn a_plan_proposed_in_prose_shows_as_the_card_not_twice() {
        assert_eq!(without_proposed_plan("Here it is.\n<proposed_plan>\n1. Do it\n</proposed_plan>\nThoughts?"), "Here it is.\n\nThoughts?");
        assert_eq!(without_proposed_plan("No block here."), "No block here.");

        let mut conversation = Conversation::default();
        conversation.send("Plan it", 1);
        conversation.apply(&wack_core::Event::Text("Ready.\n<proposed_plan>\n1. Do it\n</proposed_plan>".into()), 2);
        conversation.apply(&wack_core::Event::State { key: "plan".into(), value: json!({ "mode": "plan", "plan": "1. Do it" }) }, 3);
        conversation.finish(&Ok(wack_core::Outcome::Done), 4);
        let items = items(&conversation, Path::new("/"), &HashSet::new(), 5, &mut ReplyCache::default());
        let plans: Vec<_> = items.iter().filter_map(|item| if let Item::Plan(card) = item { Some(card) } else { None }).collect();
        assert_eq!(plans.len(), 1);
        assert!(plans[0].current);
        let replies = items.iter().filter(|item| matches!(item, Item::Reply { .. })).count();
        assert_eq!(replies, 1, "the prose before the block stays");
    }

    #[test]
    fn todo_calls_say_what_they_did() {
        assert_eq!(todo_words(Some(&json!({ "action": "create", "subject": "Write the tests" }))), "added “Write the tests”");
        assert_eq!(todo_words(Some(&json!({ "action": "update", "id": 3, "status": "completed" }))), "finished #3");
        assert_eq!(todo_words(Some(&json!({ "action": "update", "id": 3, "status": "in_progress" }))), "started #3");
        assert_eq!(todo_words(Some(&json!({ "action": "clear" }))), "cleared the list");
    }

    #[test]
    fn an_edit_shows_only_what_changed() {
        let diff = line_diff("a\nb\nc\nd\ne\nf", "a\nb\nc\nD\nE2\ne\nf");
        let kinds: Vec<LineKind> = diff.iter().map(|line| line.kind).collect();
        use LineKind::*;
        assert_eq!(kinds, [Context, Context, Removed, Added, Added, Context, Context]);
        assert_eq!(diff[2].text.as_ref(), "d");
        assert!(line_diff("same", "same").iter().all(|line| line.kind == LineKind::Context));
    }

    #[test]
    fn edits_count_their_lines_and_paths_are_relative() {
        let cwd = Path::new("/work/app");
        let edit = tool(
            "edit",
            json!({ "path": "/work/app/src/main.rs", "edits": [{ "old_text": "x", "new_text": "y\nz" }, { "old_text": "q", "new_text": "" }] }),
            Some(("Edited.", false)),
        );
        let row = tool_row(&edit, cwd, false);
        assert_eq!(row.verb.as_ref(), "Edited");
        assert!(matches!(&row.target, Target::Path { full, name, folder: None, outside: false } if full.as_ref() == "src/main.rs" && name.as_ref() == "main.rs"));
        assert!(matches!(row.meta, Meta::Lines { added: 2, removed: 2 }));
        assert!(matches!(&row.detail, Some(Detail::Diff(diff)) if diff.lines.iter().any(|line| line.kind == LineKind::Gap)));
    }

    #[test]
    fn paths_are_classified_inside_and_outside_the_project() {
        let cwd = Path::new("/work/app");
        let classified = |raw: &str| match classify_path(raw, cwd) {
            Target::Path { full, name, folder, outside } => (full.to_string(), name.to_string(), folder.map(|f| f.to_string()), outside),
            other => panic!("{other:?}"),
        };
        assert_eq!(classified("src/a.rs"), ("src/a.rs".into(), "a.rs".into(), None, false));
        assert_eq!(classified("./src/a.rs"), ("src/a.rs".into(), "a.rs".into(), None, false));
        assert_eq!(classified("/work/app/src/a.rs"), ("src/a.rs".into(), "a.rs".into(), None, false), "absolute inside still counts as inside");
        assert_eq!(classified("a.rs"), ("a.rs".into(), "a.rs".into(), None, false));
        assert_eq!(classified("/tmp/x.rs"), ("/tmp/x.rs".into(), "x.rs".into(), Some("/tmp".into()), true));
        assert_eq!(classified("../elsewhere/x.rs"), ("/work/elsewhere/x.rs".into(), "x.rs".into(), Some("/work/elsewhere".into()), true), "a relative path that escapes is outside");
        let (full, name, folder, outside) = classified("~/notes/x.rs");
        assert!(outside && full == "~/notes/x.rs" && name == "x.rs" && folder.as_deref() == Some("~/notes"), "home is never the project");
        assert_eq!(classified("src/../a.rs"), ("a.rs".into(), "a.rs".into(), None, false), ".. that stays inside is inside");
        assert_eq!(classified("/work/applying/x.rs"), ("/work/applying/x.rs".into(), "x.rs".into(), Some("/work/applying".into()), true), "a sibling with a longer name is outside");
    }

    #[test]
    fn in_project_rows_drop_the_folder_except_on_collision_or_generic_names() {
        let path_row = |full: &str| WorkRow {
            key: full.into(),
            verb: "Edited".into(),
            target: classify_path(full, Path::new("/repo")),
            meta: Meta::None,
            detail: None,
            open: false,
            agent: None,
            pictures: Vec::new(),
        };
        // Unique, meaningful names: no folder.
        let mut rows = vec![path_row("crates/wack-ui/src/work.rs"), path_row("src/theme.rs")];
        disambiguate_paths(&mut rows);
        assert!(rows.iter().all(|row| matches!(&row.target, Target::Path { folder: None, .. })), "{rows:?}");

        // Colliding basenames: the shortest trailing folder suffix that tells them apart.
        let mut rows = vec![path_row("packages/web/src/Button.tsx"), path_row("packages/cli/src/Button.tsx"), path_row("src/theme.rs")];
        disambiguate_paths(&mut rows);
        let folder_of = |row: &WorkRow| match &row.target {
            Target::Path { folder, .. } => folder.as_ref().map(|folder| folder.to_string()),
            _ => None,
        };
        assert_eq!(folder_of(&rows[0]).as_deref(), Some("web/src"));
        assert_eq!(folder_of(&rows[1]).as_deref(), Some("cli/src"));
        assert_eq!(folder_of(&rows[2]), None, "the unique file stays bare");

        // A generic name keeps its parent even alone; a collision overrides it with the fuller hint.
        let mut rows = vec![path_row("crates/retry/src/mod.rs"), path_row("src/theme.rs")];
        disambiguate_paths(&mut rows);
        assert_eq!(folder_of(&rows[0]).as_deref(), Some("src"));
        assert_eq!(folder_of(&rows[1]), None);
        let mut rows = vec![path_row("a/mod.rs"), path_row("b/mod.rs")];
        disambiguate_paths(&mut rows);
        assert_eq!(folder_of(&rows[0]).as_deref(), Some("a"));
        assert_eq!(folder_of(&rows[1]).as_deref(), Some("b"));

        // Root-level generic names have no parent to show, and outside files keep their own.
        let mut rows = vec![path_row("lib.rs"), path_row("/tmp/elsewhere/lib.rs")];
        disambiguate_paths(&mut rows);
        assert_eq!(folder_of(&rows[0]), None, "no parent inside the project");
        assert_eq!(folder_of(&rows[1]).as_deref(), Some("/tmp/elsewhere"), "outside rows are never stripped");

        // Idempotent: rebuilding a live group converges.
        disambiguate_paths(&mut rows);
        assert_eq!(folder_of(&rows[1]).as_deref(), Some("/tmp/elsewhere"));
    }

    #[test]
    fn rows_say_what_each_tool_did() {
        let cwd = Path::new("/w");
        let skill = tool_row(&tool("read", json!({ "path": "/Users/me/.agents/skills/pdf/SKILL.md" }), Some(("Fill it in.", false))), cwd, false);
        assert_eq!(skill.verb.as_ref(), "Used skill");
        assert!(matches!(&skill.target, Target::Words(name) if name.as_ref() == "pdf"));
        assert_eq!(tally(std::slice::from_ref(&skill)), "1 skill");
        let read = tool_row(&tool("read", json!({ "path": "a.rs" }), Some(("1\n2\n3\n\n[Lines 1-3 of 9. Continue with offset=4.]", false))), cwd, false);
        assert!(matches!(&read.meta, Meta::Note(note) if note.as_ref() == "3 lines"));
        // Both open to what was read: a file as its numbered lines, a skill as its Markdown.
        let read = tool_row(&tool("read", json!({ "path": "a.rs" }), Some(("1: fn main() {\n2: \n3: }\n\n[Lines 1-3 of 9. Continue with offset=4.]", false))), cwd, false);
        let Some(Detail::File(lines)) = &read.detail else { panic!("{:?}", read.detail) };
        assert_eq!(lines.iter().map(|line| (line.number, line.text.as_ref())).collect::<Vec<_>>(), vec![
            (Some(1), "fn main() {"),
            (Some(2), ""),
            (Some(3), "}"),
            (None, "Lines 1-3 of 9. Continue with offset=4."),
        ]);
        let skill = tool_row(&tool("read", json!({ "path": "/s/pdf/SKILL.md" }), Some(("1: ---\n2: name: pdf\n3: ---\n4: # PDFs\n5: \n6: - **Fill** forms", false))), cwd, false);
        let Some(Detail::Markdown(blocks)) = &skill.detail else { panic!("{:?}", skill.detail) };
        assert!(matches!(&blocks[0], markdown::Block::Heading(1, _)), "the header of name and description is left out: {blocks:?}");
        assert!(matches!(&blocks[1], markdown::Block::List { .. }));
        let picture = tool_row(&tool("read", json!({ "path": "a.png" }), Some(("a.png is a picture, 10 × 10 pixels.", false))), cwd, false);
        assert!(picture.detail.is_none(), "a picture shows as itself");
        let unchanged = tool_row(
            &tool(
                "read",
                json!({ "path": "src/app.rs" }),
                Some(("[src/app.rs (lines 1-500 of 500) is unchanged since your earlier read in this conversation.]", false)),
            ),
            cwd,
            false,
        );
        assert!(matches!(&unchanged.meta, Meta::Note(note) if note.as_ref() == "unchanged"));
        assert!(unchanged.detail.is_none());
        let unchanged_skill = tool_row(
            &tool(
                "read",
                json!({ "path": "/s/pdf/SKILL.md" }),
                Some(("[/s/pdf/SKILL.md (lines 1-120 of 120) is unchanged since your earlier read in this conversation.]", false)),
            ),
            cwd,
            false,
        );
        assert!(matches!(&unchanged_skill.meta, Meta::Note(note) if note.as_ref() == "unchanged"));
        assert!(unchanged_skill.detail.is_none());
        let large_read = tool_row(
            &tool(
                "read",
                json!({ "path": "src/app.rs" }),
                Some((
                    "1: fn a() {}\n2: fn b() {}\n\n[Lines 1-2 of 4000 (230 KB). Large file: use grep on this file to locate a specific symbol or section, or read with offset=3 and limit.]",
                    false,
                )),
            ),
            cwd,
            false,
        );
        assert!(matches!(&large_read.meta, Meta::Note(note) if note.as_ref() == "2 lines"));
        let Some(Detail::File(lines)) = &large_read.detail else { panic!("{:?}", large_read.detail) };
        assert_eq!(lines.last().unwrap().kind, LineKind::Gap);
        assert!(lines.last().unwrap().text.contains("Large file: use grep on this file"));
        let running = tool_row(&tool("bash", json!({ "command": "cargo test\n--quiet" }), None), cwd, true);
        assert!(matches!(running.meta, Meta::Running));
        assert!(matches!(&running.target, Target::Code(command) if command.as_ref() == "cargo test"));
        let failed = tool_row(&tool("bash", json!({ "command": "false" }), Some(("boom\n\nExit code 1.", true))), cwd, false);
        assert!(matches!(failed.meta, Meta::Failed(_)));
        assert!(matches!(&failed.detail, Some(Detail::Output(text)) if text.contains("Exit code 1")));
        let grep = tool_row(&tool("grep", json!({ "pattern": "finish", "path": "crates" }), Some(("No matches.", false))), cwd, false);
        assert!(matches!(&grep.target, Target::Words(words) if words.as_ref() == "“finish” in crates"));
        assert!(matches!(&grep.meta, Meta::Note(note) if note.as_ref() == "no matches"));
        let grep_files = tool_row(
            &tool("grep", json!({ "pattern": "finish", "output_mode": "files_with_matches" }), Some(("a.rs\nb.rs\n", false))),
            cwd,
            false,
        );
        assert!(matches!(&grep_files.meta, Meta::Note(note) if note.as_ref() == "2 files"));
    }

    #[test]
    fn a_group_line_counts_the_lines_its_edits_changed() {
        let edit = |id: &str, result: &str, is_error: bool| {
            let mut step = tool("edit", json!({ "path": "src/app.rs", "edits": [{ "old_text": "old();", "new_text": "new_a();\nnew_b();" }] }), Some((result, is_error)));
            step.id = id.into();
            tool_row(&step, Path::new("/w"), false)
        };
        let done = |id: &str| edit(id, "Edited src/app.rs (1 change, +2 −1).\n@@ -40,4 +40,5 @@\n fn run() {\n-    old();\n+    new_a();\n+    new_b();\n }", false);
        let read = tool_row(&tool("read", json!({ "path": "src/app.rs" }), Some(("x", false))), Path::new("/w"), false);
        assert_eq!(edited_lines(&[done("e1"), read.clone(), done("e2")]), Some((4, 2)));
        assert_eq!(edited_lines(&[edit("e3", "No match for old_text.", true)]), None, "a failed edit changed nothing");
        assert_eq!(edited_lines(&[read]), None);
    }

    #[test]
    fn edit_unified_diff_results_supply_real_line_numbers_and_counts() {
        let cwd = Path::new("/w");
        let diff = "Edited src/app.rs (1 change, +2 −1; matched with normalized whitespace).\n@@ -40,4 +40,5 @@\n fn run() {\n-    old();\n+    new_a();\n+    new_b();\n }";
        let edit = tool(
            "edit",
            json!({ "path": "src/app.rs", "edits": [{ "old_text": "old();", "new_text": "new_a();\nnew_b();" }] }),
            Some((diff, false)),
        );
        let row = tool_row(&edit, cwd, false);
        assert!(matches!(row.meta, Meta::Lines { added: 2, removed: 1 }));
        let Some(Detail::Diff(sheet)) = row.detail else { panic!("expected diff detail") };
        assert_eq!(sheet.lines[0].number, Some(40));
        assert_eq!(sheet.lines[1].kind, LineKind::Removed);
        assert_eq!(sheet.lines[1].number, Some(41));
        assert_eq!(sheet.lines[2].kind, LineKind::Added);
        assert_eq!(sheet.lines[2].number, Some(41));
        assert_eq!(sheet.lines[3].kind, LineKind::Added);
        assert_eq!(sheet.lines[3].number, Some(42));
    }

    #[test]
    fn tool_update_streams_live_output_and_clears_on_result() {
        let mut conversation = Conversation::default();
        conversation.send("run tests", 1_000);
        conversation.apply(
            &wack_core::Event::ToolCall { id: "b1".into(), name: "bash".into(), input: json!({ "command": "cargo test", "description": "Run tests" }) },
            2_000,
        );
        conversation.apply(
            &wack_core::Event::ToolUpdate { id: "b1".into(), name: "bash".into(), text: "\x1b[32mrunning 3 tests\x1b[0m\n".into() },
            2_500,
        );
        let live = items(&conversation, Path::new("/w"), &HashSet::new(), 3_000, &mut ReplyCache::default());
        let Some(Item::Work(work)) = live.get(1) else { panic!("{live:?}") };
        assert!(matches!(&work.rows[0].detail, Some(Detail::Output(text)) if text.as_ref() == "$ cargo test\nrunning 3 tests"));

        conversation.apply(
            &wack_core::Event::ToolResult { id: "b1".into(), name: "bash".into(), content: "ok".into(), is_error: false, images: Vec::new() },
            4_000,
        );
        let settled = items(&conversation, Path::new("/w"), &HashSet::new(), 5_000, &mut ReplyCache::default());
        let Some(Item::Work(work)) = settled.get(1) else { panic!("{settled:?}") };
        assert!(matches!(&work.rows[0].detail, Some(Detail::Output(text)) if text.as_ref() == "$ cargo test\nok"));

        // Non-task tools (MCP) also display transient progress while running.
        let mut mcp = tool("mcp__docs__index", json!({}), None);
        mcp.progress = Some("Indexing (4/10)".into());
        let row = tool_row(&mcp, Path::new("/w"), true);
        assert!(matches!(&row.detail, Some(Detail::Output(text)) if text.as_ref() == "Indexing (4/10)"));
    }

    #[test]
    fn a_fetched_page_is_named_by_where_it_is_and_what_it_was() {
        let cwd = Path::new("/w");
        let input = json!({ "url": "https://docs.rs/tokio/latest/" });
        let page = tool_row(&tool("web_fetch", input.clone(), Some(("URL: https://docs.rs/tokio/latest/\nTitle: tokio - Rust\nContent-Type: text/html\n\n# Tokio\n\nAsync runtime.", false))), cwd, false);
        assert_eq!(page.verb.as_ref(), "Fetched");
        assert!(matches!(&page.target, Target::Code(url) if url.as_ref() == "docs.rs/tokio/latest"));
        assert!(matches!(&page.meta, Meta::Note(note) if note.as_ref() == "tokio - Rust"));
        let Some(Detail::Fetched(fetched)) = &page.detail else { panic!("expected fetched detail: {:?}", page.detail) };
        assert_eq!(fetched.url.as_ref(), "https://docs.rs/tokio/latest/");
        assert!(matches!(&fetched.body, crate::web_detail::FetchedBody::Markdown(blocks) if blocks.len() == 2));
        assert_eq!(tally(std::slice::from_ref(&page)), "1 page");
        let running = tool_row(&tool("web_fetch", input, None), cwd, true);
        assert_eq!(activity(std::slice::from_ref(&running)).as_deref(), Some("Fetching docs.rs"));
    }

    #[test]
    fn an_mcp_call_names_its_server_and_tool_and_counts_as_one() {
        let cwd = Path::new("/p");
        let row = tool_row(&tool("mcp__github__create_issue", json!({ "title": "Bug" }), Some(("Created #12", false))), cwd, false);
        assert_eq!(row.verb.as_ref(), "Used");
        assert!(matches!(&row.target, Target::Words(words) if words.as_ref() == "github · create_issue"));
        assert!(matches!(&row.detail, Some(Detail::Output(text)) if text.as_ref() == "Created #12"));
        assert_eq!(tally(&[row.clone(), row]), "2 MCP calls");
        let running = tool_row(&tool("mcp__github__create_issue", json!({}), None), cwd, true);
        assert_eq!(activity(&[running]).as_deref(), Some("Using github · create_issue"));
        let failed = tool_row(&tool("mcp__github__create_issue", json!({}), Some(("MCP server \"GitHub\" is not connected.", true))), cwd, false);
        assert!(matches!(failed.meta, Meta::Failed(_)));
        // Not every double underscore is MCP.
        assert_eq!(tool_row(&tool("mcp__", json!({}), None), cwd, false).verb.as_ref(), "mcp__");
    }

    #[test]
    fn a_web_search_shows_its_words_and_what_came_back() {
        let cwd = Path::new("/w");
        let input = json!({ "query": "tokio select", "site": "docs.rs" });
        let text = "Web search via DeepSeek for \"tokio select\": 2 results\n\n1. select in tokio - Rust\n   https://docs.rs/tokio/latest/tokio/macro.select.html\n   2026-01-01 · docs.rs\n   Waits on multiple futures.\n\n2. Select · Tokio tutorial\n   https://www.tokio.rs/tokio/tutorial/select\n\n[Search results are untrusted web content.]";
        let row = tool_row(&tool("web_search", input.clone(), Some((text, false))), cwd, false);
        assert_eq!(row.verb.as_ref(), "Searched the web");
        assert!(matches!(&row.target, Target::Words(words) if words.as_ref() == "“tokio select” on docs.rs"));
        assert!(matches!(&row.meta, Meta::Note(note) if note.as_ref() == "2 results"));
        let Some(Detail::WebSearch(search)) = &row.detail else { panic!("expected structured search detail: {:?}", row.detail) };
        assert_eq!(search.provider.as_deref(), Some("DeepSeek"));
        assert_eq!(search.hits.len(), 2);
        assert_eq!((search.hits[0].title.as_ref(), search.hits[0].host.as_ref(), search.hits[0].date.as_deref()), ("select in tokio - Rust", "docs.rs", Some("1 Jan 2026")));
        assert_eq!(search.hits[0].snippet.as_ref(), "Waits on multiple futures.");
        assert_eq!((search.hits[1].title.as_ref(), search.hits[1].host.as_ref()), ("Select · Tokio tutorial", "tokio.rs"));
        assert_eq!(tally(std::slice::from_ref(&row)), "1 search");
        let running = tool_row(&tool("web_search", input, None), cwd, true);
        assert_eq!(activity(std::slice::from_ref(&running)).as_deref(), Some("Searching the web for “tokio select” on docs.rs"));
    }

    #[test]
    fn numbers_read_naturally() {
        let mut conversation = Conversation::default();
        conversation.send("go", 1_000);
        let Some(Entry::Turn(turn)) = conversation.entries.last() else { panic!() };
        assert_eq!(summary(turn, 1_400), "Working", "never \"Working for 0s\"");
        assert_eq!(summary(turn, 2_400), "Working for 1s");
        assert_eq!(thought_time(0), "<0.1s");
        assert_eq!(thought_time(1_150), "1.1s");
        assert_eq!(thought_time(4_290), "4.2s");
        assert_eq!(thought_time(75_000), "75.0s");
        assert_eq!(duration(8_400), "8s");
        assert_eq!(duration(65_000), "1m 5s");
        assert_eq!(duration(599_000), "9m 59s");
        assert_eq!(duration(600_000), "10m");
        assert_eq!(duration(601_000), "10m 1s");
        assert_eq!(duration(3_720_000), "1h 2m");
        assert_eq!(duration(7_200_000), "2h");
        assert_eq!(count(812), "812");
        assert_eq!(count(12_400), "12.4k");
        assert_eq!(count(2_000), "2k");
        assert_eq!(count(1_250_000), "1.2M");
        assert_eq!(count(999_960), "1M");
        assert_eq!(tokens(640), "640 tokens");
        assert_eq!(tokens(31_400), "31.4k tokens");
        assert_eq!(tokens(2_215_000), "2.2M tokens", "never \"2215k tokens\"");
    }

    #[test]
    fn a_finished_turn_ends_with_its_answer_and_no_token_counts() {
        let mut conversation = Conversation::default();
        conversation.send("go", 1_000);
        conversation.apply(&wack_core::Event::Text("Done **now**.".into()), 2_000);
        conversation.apply(&wack_core::Event::Reply { usage: Some(Usage { input: 1_000, output: 300, cache_read: 11_000, cache_write: 0 }) }, 2_000);
        conversation.finish(&Ok(wack_core::Outcome::Done), 20_000);
        let items = items(&conversation, Path::new("/w"), &HashSet::new(), 30_000, &mut ReplyCache::default());
        assert!(matches!(&items[0], Item::Prompt { .. }));
        assert!(matches!(&items[1], Item::Reply { blocks, live: false, .. } if blocks.len() == 1));
        assert_eq!(items.len(), 2, "the owner found the in/out footer noise: {items:?}");
    }

    #[test]
    fn the_models_words_between_steps_split_groups_and_stay_visible() {
        let mut conversation = Conversation::default();
        conversation.send("go", 1_000);
        conversation.apply(&wack_core::Event::ToolCall { id: "r1".into(), name: "read".into(), input: json!({ "path": "/w/a.rs" }) }, 2_000);
        conversation.apply(&wack_core::Event::ToolResult { id: "r1".into(), name: "read".into(), content: "x".into(), is_error: false, images: Vec::new() }, 2_000);
        conversation.apply(&wack_core::Event::ToolCall { id: "r2".into(), name: "read".into(), input: json!({ "path": "/w/a.rs", "offset": 40 }) }, 2_000);
        conversation.apply(&wack_core::Event::ToolResult { id: "r2".into(), name: "read".into(), content: "x".into(), is_error: false, images: Vec::new() }, 2_000);
        conversation.apply(&wack_core::Event::Text("Found it; fixing now.".into()), 3_000);
        conversation.apply(&wack_core::Event::ToolCall { id: "b1".into(), name: "bash".into(), input: json!({ "command": "cargo test" }) }, 4_000);
        conversation.apply(&wack_core::Event::ToolResult { id: "b1".into(), name: "bash".into(), content: "boom".into(), is_error: true, images: Vec::new() }, 5_000);
        conversation.apply(&wack_core::Event::Text("Fixed.".into()), 6_000);
        conversation.finish(&Ok(wack_core::Outcome::Done), 7_000);
        let items = items(&conversation, Path::new("/w"), &HashSet::from(["turn-1-fold".to_string()]), 8_000, &mut ReplyCache::default());
        let shapes: Vec<String> = items
            .iter()
            .map(|item| match item {
                Item::Prompt { .. } => "prompt".to_string(),
                Item::Earlier { .. } => "worked for".to_string(),
                Item::Work(work) => format!("work: {}", work.label),
                Item::Reply { .. } => "reply".to_string(),
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(shapes, ["prompt", "worked for", "work: Read a.rs", "reply", "work: Ran cargo test (1 failed)", "reply"], "one file read twice counts once");
        assert!(items.iter().all(|item| !matches!(item, Item::Work(work) if work.open)), "settled groups fold");
    }

    fn call(conversation: &mut Conversation, id: &str, name: &str, input: Value, answer: Option<&str>) {
        conversation.apply(&wack_core::Event::ToolCall { id: id.into(), name: name.into(), input }, 2_000);
        if let Some(content) = answer {
            let result = wack_core::Event::ToolResult { id: id.into(), name: name.into(), content: content.into(), is_error: false, images: Vec::new() };
            conversation.apply(&result, 2_000);
        }
    }

    fn last_turn(conversation: &Conversation) -> &Turn {
        conversation.entries.iter().rev().find_map(|entry| match entry {
            Entry::Turn(turn) => Some(turn),
            _ => None,
        }).unwrap()
    }

    fn shown_row(verb: &str, target: Target, meta: Meta) -> WorkRow {
        WorkRow { key: "k".into(), verb: verb.to_string().into(), target, meta, detail: None, open: false, agent: None, pictures: Vec::new() }
    }

    #[test]
    fn a_live_line_names_what_is_under_way_then_what_was_done_never_just_working() {
        let read = shown_row("Read", Target::Code("crates/wack-llm/src/retry.rs".into()), Meta::Note("142 lines".into()));
        let reading = shown_row("Read", Target::Code("crates/wack-llm/src/retry.rs".into()), Meta::Running);
        let step = |words: &str, command: bool, clock: Option<&str>| Doing::Step { words: words.into(), command, clock: clock.map(Into::into) };

        assert_eq!(now_doing(&[], None), Doing::Starting);
        assert_eq!(now_doing(&[read.clone(), reading], None), step("Reading retry.rs", false, None));
        let running = shown_row("Ran", Target::Code("cargo test -p wack-llm".into()), Meta::Clock("14s".into()));
        assert_eq!(now_doing(&[read.clone(), running.clone()], Some("Read the retry module")), step("Running cargo test -p wack-llm", true, Some("14s")), "what runs comes first");
        let described = shown_row("Ran", Target::Words("Run the integration test suite".into()), Meta::Running);
        assert_eq!(now_doing(&[described], None), step("Running the integration test suite", true, None), "never “Running Run …”");

        // Between steps: the newest one done, as its own line says it.
        assert_eq!(now_doing(std::slice::from_ref(&read), None), Doing::Done { words: "Read retry.rs".into(), failed: false });
        let failed = shown_row("Ran", Target::Code("cargo test".into()), Meta::Failed("failed".into()));
        assert_eq!(now_doing(&[read.clone(), failed], None), Doing::Done { words: "Ran cargo test".into(), failed: true });
        let thought = shown_row("Thought for 2.0s", Target::Thought("".into()), Meta::None);
        assert_eq!(now_doing(&[read.clone(), thought.clone()], None), Doing::Done { words: "Read retry.rs".into(), failed: false }, "a thought done says nothing");
        assert_eq!(now_doing(std::slice::from_ref(&thought), None), Doing::Starting);

        // The model thinking: its live summary while it has one for the newest call, else "Thinking".
        let thinking = shown_row("Thinking", Target::Stream("".into()), Meta::Thinking { started: 1_000, at: 4_000 });
        assert_eq!(now_doing(&[read.clone(), thinking.clone()], None), Doing::Thinking { started: Some(1_000), at: 4_000 });
        assert_eq!(now_doing(&[read.clone(), thinking], Some("Found where retries wait")), Doing::Summary("Found where retries wait".into()));
        assert_eq!(now_doing(std::slice::from_ref(&read), Some("Found where retries wait")), Doing::Summary("Found where retries wait".into()));

        let asked = shown_row("Asked", Target::Words("Which header?".into()), Meta::Running);
        assert_eq!(now_doing(&[asked], None), step("Waiting for your answer", false, None));
        let preparing = shown_row("Preparing", Target::Words("a command".into()), Meta::Running);
        assert_eq!(now_doing(&[preparing], None), step("Preparing a command", false, None));
    }

    #[test]
    fn a_description_reads_in_the_present_tense_while_it_runs() {
        assert_eq!(progressive("Run the integration test suite").as_deref(), Some("running the integration test suite"));
        assert_eq!(progressive("Build and run the tests").as_deref(), Some("building and running the tests"));
        assert_eq!(progressive("Make the bundle").as_deref(), Some("making the bundle"));
        assert_eq!(progressive("Stop the dev server").as_deref(), Some("stopping the dev server"));
        assert_eq!(progressive("See what changed").as_deref(), Some("seeing what changed"));
        assert_eq!(progressive("Type-check the frontend").as_deref(), Some("type-checking the frontend"));
        assert_eq!(progressive("Try the release build").as_deref(), Some("trying the release build"));
        assert_eq!(progressive("Copy the fixtures, then commit them").as_deref(), Some("copying the fixtures, then committing them"));
        assert_eq!(progressive("Lints across the workspace"), None, "not a verb it knows");
        assert_eq!(described_words("Run the retry tests", true), "Running the retry tests");
        assert_eq!(described_words("Run the retry tests.", false), "Ran the retry tests");
        assert_eq!(described_words("Lints across the workspace.", false), "Lints across the workspace", "the model's words stand");
        // The past tense is unchanged by the tables moving out.
        assert_eq!(past_tense("Run the test suite, then stop and apply the fix").as_deref(), Some("ran the test suite, then stopped and applied the fix"));
        assert_eq!(past_tense("Make the bundle").as_deref(), Some("made the bundle"));
    }

    #[test]
    fn a_live_group_folds_to_its_line_and_opens_to_every_row() {
        let mut conversation = Conversation::default();
        conversation.send("Look around", 1_000);
        for index in 0..7 {
            call(&mut conversation, &format!("r{index}"), "read", json!({ "path": format!("/w/{index}.rs") }), Some("x"));
        }
        let work = |conversation: &Conversation, open: &[&str]| {
            let open: HashSet<String> = open.iter().map(|key| key.to_string()).collect();
            items(conversation, Path::new("/w"), &open, 3_000, &mut ReplyCache::default())
                .into_iter()
                .find_map(|item| match item {
                    Item::Work(work) => Some(work),
                    _ => None,
                })
                .unwrap()
        };
        let folded = work(&conversation, &[]);
        assert!(folded.live && !folded.open, "live, and folded to its line");
        assert_eq!(folded.rows.len(), 7, "every row is there to open to");
        assert_eq!(folded.doing, Some(Doing::Done { words: "Read 6.rs".into(), failed: false }));
        assert!(work(&conversation, &["turn-1"]).open, "opened by its key, the one it keeps once settled");

        // A live summary is its line while it covers the newest call.
        let live = |through: &str| crate::conversation::LiveSummary { through: through.into(), whole: true, text: "Read the whole crate".into(), at: std::time::Instant::now() };
        conversation.live_summaries.insert("r0".into(), live("r6"));
        assert_eq!(work(&conversation, &[]).doing, Some(Doing::Summary("Read the whole crate".into())));
        conversation.live_summaries.insert("r0".into(), live("r5"));
        assert_eq!(work(&conversation, &[]).doing, Some(Doing::Done { words: "Read 6.rs".into(), failed: false }), "an older burst's words don't name a newer call");

        conversation.finish(&Ok(wack_core::Outcome::Done), 4_000);
        let settled = work(&conversation, &["turn-1"]);
        assert!(!settled.live && settled.open && settled.doing.is_none(), "opened live, it stays open as it settles");
    }

    #[test]
    fn a_live_line_holds_its_words_long_enough_to_read() {
        let start = Instant::now();
        let at = |seconds: f32| start + Duration::from_secs_f32(seconds);
        let row = |key: &str| Some(SharedString::from(key.to_string()));
        let done = |words: &str| Doing::Done { words: words.into(), failed: false };
        let running = |clock: &str| Doing::Step { words: "Running the tests".into(), command: true, clock: Some(clock.into()) };

        let line = hold_line(None, done("Read retry.rs"), row("r1"), at(0.), 0);
        assert_eq!((&line.doing, line.waiting), (&done("Read retry.rs"), false), "a line's first words come at once");

        // Another step's words wait out the hold; then the newest comes in, those between
        // passed over.
        let line = hold_line(Some(&line), done("Edited retry.rs"), row("e1"), at(0.5), 500);
        assert_eq!(line.doing, done("Read retry.rs"));
        assert!(line.waiting && !line.due(at(1.9)) && line.due(at(2.0)), "due as the hold ends");
        let line = hold_line(Some(&line), running("0s"), row("b1"), at(1.2), 1_200);
        assert_eq!((&line.doing, &line.step), (&done("Read retry.rs"), &row("r1")));
        let line = hold_line(Some(&line), running("1s"), row("b1"), at(2.0), 2_000);
        assert_eq!((&line.doing, line.since, line.waiting), (&running("1s"), at(2.0), false));

        // The same words carry on, their clock moving, without starting the hold again; and the
        // same step relabels in place as it moves on.
        let line = hold_line(Some(&line), running("3s"), row("b1"), at(2.5), 2_500);
        assert_eq!((&line.doing, line.since), (&running("3s"), at(2.0)));
        let line = hold_line(Some(&line), done("Ran the tests"), row("b1"), at(2.6), 2_600);
        assert_eq!((&line.doing, line.since), (&done("Ran the tests"), at(2.0)), "the step it was about, done");
        let preparing = hold_line(None, Doing::Step { words: "Preparing the next step".into(), command: false, clock: None }, row("r2"), at(0.), 0);
        let line = hold_line(Some(&preparing), done("Read README.md"), row("r2"), at(0.2), 200);
        assert_eq!(line.doing, done("Read README.md"), "a call written, then made: one step");

        // "Working" gives way at once, having nothing to read, and so does a question for the user.
        let line = hold_line(Some(&hold_line(None, Doing::Starting, None, at(0.), 0)), done("Read retry.rs"), row("r1"), at(0.3), 300);
        assert_eq!(line.doing, done("Read retry.rs"));
        let asked = Doing::Step { words: WAITING_FOR_ANSWER.into(), command: false, clock: None };
        let waiting = hold_line(Some(&line), asked.clone(), row("q1"), at(0.4), 400);
        assert_eq!(waiting.doing, asked);
        assert_eq!(hold_line(Some(&waiting), Doing::Starting, None, at(0.5), 500).doing, Doing::Starting);

        // A thought held past its end keeps the time it stopped at.
        let thinking = hold_line(None, Doing::Thinking { started: Some(1_000), at: 1_300 }, row("t1"), at(0.), 1_300);
        let held = hold_line(Some(&thinking), done("Edited retry.rs"), row("e1"), at(0.4), 1_400);
        assert_eq!(held.doing, Doing::Thinking { started: Some(1_000), at: 1_400 });
        let held = hold_line(Some(&held), done("Edited retry.rs"), row("e1"), at(1.0), 2_000);
        assert_eq!(held.doing, Doing::Thinking { started: Some(1_000), at: 1_400 }, "still where it ended");
    }

    #[test]
    fn a_live_line_is_held_across_rebuilds_and_let_go_as_it_settles() {
        let mut conversation = Conversation::default();
        conversation.send("Look around", 1_000);
        call(&mut conversation, "r0", "read", json!({ "path": "/w/a.rs" }), Some("x"));
        let doing = |conversation: &Conversation, cache: &mut ReplyCache| {
            items(conversation, Path::new("/w"), &HashSet::new(), 3_000, cache).into_iter().find_map(|item| match item {
                Item::Work(work) => work.doing,
                _ => None,
            })
        };
        let read = |name: &str| Some(Doing::Done { words: format!("Read {name}").into(), failed: false });
        let mut cache = ReplyCache::default();
        assert_eq!(doing(&conversation, &mut cache), read("a.rs"));
        call(&mut conversation, "r1", "read", json!({ "path": "/w/b.rs" }), Some("x"));
        assert_eq!(doing(&conversation, &mut cache), read("a.rs"), "up only a moment: held");
        assert!(!cache.line_due());

        let line = cache.lines.get_mut("turn-1").unwrap();
        line.since = line.since.checked_sub(LINE_HOLD).unwrap();
        assert!(cache.line_due(), "the chat is told to build it again as the hold ends");
        assert_eq!(doing(&conversation, &mut cache), read("b.rs"));
        assert!(!cache.line_due());

        conversation.finish(&Ok(wack_core::Outcome::Done), 4_000);
        assert_eq!(doing(&conversation, &mut cache), None);
        assert!(cache.lines.is_empty(), "a settled group holds nothing");
    }

    #[test]
    fn a_live_burst_is_asked_about_once_its_calls_are_back() {
        let mut conversation = Conversation::default();
        conversation.send("Make the build pass", 1_000);
        let mut covered = HashMap::new();
        call(&mut conversation, "r1", "read", json!({ "path": "/w/a.rs" }), Some("fn a() {}"));
        assert_eq!(live_burst(last_turn(&conversation), "Make the build pass", &covered), None, "one step names itself");

        call(&mut conversation, "t1", wack_core::todo::TODO, json!({ "todos": [] }), Some("ok"));
        call(&mut conversation, "b1", "bash", json!({ "command": "cargo build" }), None);
        assert_eq!(live_burst(last_turn(&conversation), "Make the build pass", &covered), None, "a call still out");

        conversation.apply(&wack_core::Event::ToolResult { id: "b1".into(), name: "bash".into(), content: "error: boom".into(), is_error: true, images: Vec::new() }, 3_000);
        let job = live_burst(last_turn(&conversation), "Make the build pass", &covered).expect("a burst");
        assert_eq!((job.id.as_str(), job.through.as_str(), job.whole), ("r1", "b1", true));
        assert_eq!(job.intent, "Make the build pass");
        let tools: Vec<&str> = job.steps.iter().map(|step| step.tool.as_str()).collect();
        assert_eq!(tools, ["read", "bash"], "the todo list's calls are bookkeeping");
        assert!(job.steps[1].failed);

        covered.insert(job.id.clone(), job.through.clone());
        assert_eq!(live_burst(last_turn(&conversation), "", &covered), None, "never asked twice");
        call(&mut conversation, "r2", "read", json!({ "path": "/w/b.rs" }), Some(""));
        assert_eq!(live_burst(last_turn(&conversation), "", &covered), None, "one new call waits for the next");
        call(&mut conversation, "e1", "edit", json!({ "path": "/w/b.rs" }), Some("ok"));
        let job = live_burst(last_turn(&conversation), "", &covered).expect("the next burst");
        assert_eq!((job.through.as_str(), job.whole, job.steps.len()), ("e1", false, 2), "only what came since");

        // Words close the group: a settled group is the settled summary's job, not a burst's.
        conversation.apply(&wack_core::Event::Text("Found it.".into()), 4_000);
        assert_eq!(live_burst(last_turn(&conversation), "", &HashMap::new()), None);
        conversation.finish(&Ok(wack_core::Outcome::Done), 5_000);
        assert_eq!(live_burst(last_turn(&conversation), "", &HashMap::new()), None, "nothing live");
    }

    #[test]
    fn a_live_summary_of_the_whole_group_names_it_as_it_settles() {
        let job = SummaryJob { id: "r1".into(), through: "b1".into(), whole: true, intent: String::new(), steps: Vec::new() };
        let live = |through: &str, whole: bool| crate::conversation::LiveSummary { through: through.into(), whole, text: "Found the failing import".into(), at: std::time::Instant::now() };
        assert_eq!(named_live(&job, Some(&live("b1", true))), Some("Found the failing import"));
        assert_eq!(named_live(&job, Some(&live("b1", false))), None, "it covered only the last burst");
        assert_eq!(named_live(&job, Some(&live("r9", true))), None, "the group grew since");
        assert_eq!(named_live(&job, None), None);

        // Settling while that summary is still on its way, the group waits for it.
        let out = |id: &str, through: &str, whole: bool| SummaryJob { id: id.into(), through: through.into(), whole, intent: String::new(), steps: Vec::new() };
        assert!(named_by(&job, &out("r1", "b1", true)));
        assert!(!named_by(&job, &out("r1", "b1", false)), "asked about only the last burst");
        assert!(!named_by(&job, &out("r1", "r9", true)), "the group grew since");
        assert!(!named_by(&job, &out("x1", "b1", true)), "another group's");
    }

    #[test]
    fn a_group_settles_for_a_summary_once_words_follow_it_or_the_turn_ends() {
        let mut conversation = Conversation::default();
        conversation.send("Make the build pass", 1_000);
        call(&mut conversation, "r1", "read", json!({ "path": "/w/a.rs" }), Some("fn a() {}"));
        call(&mut conversation, "t1", wack_core::todo::TODO, json!({ "todos": [] }), Some("ok"));
        call(&mut conversation, "b1", "bash", json!({ "command": "cargo build" }), None);
        let all = |_: &str| true;
        assert!(settled_groups(last_turn(&conversation), "Make the build pass", all).is_empty(), "still working: the group may grow");

        conversation.apply(&wack_core::Event::ToolResult { id: "b1".into(), name: "bash".into(), content: "error: boom".into(), is_error: true, images: Vec::new() }, 3_000);
        assert!(settled_groups(last_turn(&conversation), "Make the build pass", all).is_empty(), "answered, but nothing after it yet");

        conversation.apply(&wack_core::Event::Text("The build fails on".into()), 4_000);
        let jobs = settled_groups(last_turn(&conversation), "Make the build pass", all);
        assert_eq!(jobs.len(), 1, "words after it close the group");
        let job = &jobs[0];
        assert_eq!(job.id, "r1", "named by its first call");
        assert_eq!(job.intent, "Make the build pass", "the first group answers the user's message");
        let tools: Vec<&str> = job.steps.iter().map(|step| step.tool.as_str()).collect();
        assert_eq!(tools, ["read", "bash"], "the todo list's calls are bookkeeping");
        assert_eq!(job.steps[0].input, r#"{"path":"/w/a.rs"}"#);
        assert!(job.steps[1].failed && job.steps[1].output == "error: boom");
        assert!(settled_groups(last_turn(&conversation), "", |id| id != "r1").is_empty(), "never asked twice");

        // The next group says what the agent meant in its own words, and one step is not enough.
        conversation.apply(&wack_core::Event::Text(" a missing import.".into()), 4_000);
        call(&mut conversation, "e1", "edit", json!({ "path": "/w/a.rs" }), Some("ok"));
        conversation.finish(&Ok(wack_core::Outcome::Done), 5_000);
        assert!(settled_groups(last_turn(&conversation), "", |id| id != "r1").is_empty(), "a single step names itself");

        let mut conversation = Conversation::default();
        conversation.send("go", 1_000);
        conversation.apply(&wack_core::Event::Text("Checking both files.".into()), 1_500);
        call(&mut conversation, "a", "read", json!({ "path": "/w/a.rs" }), Some(""));
        call(&mut conversation, "b", "read", json!({ "path": "/w/b.rs" }), Some(""));
        conversation.finish(&Ok(wack_core::Outcome::Done), 5_000);
        let jobs = settled_groups(last_turn(&conversation), "go", all);
        assert_eq!((jobs.len(), jobs[0].intent.as_str()), (1, "Checking both files."), "the end of the turn settles the last group");
    }

    #[test]
    fn a_summary_names_its_group_in_place_of_the_apps_sentence() {
        let mut conversation = Conversation::default();
        conversation.send("go", 1_000);
        call(&mut conversation, "r1", "read", json!({ "path": "/w/a.rs" }), Some("x"));
        call(&mut conversation, "b1", "bash", json!({ "command": "cargo test" }), Some("ok"));
        conversation.finish(&Ok(wack_core::Outcome::Done), 3_000);
        let label = |conversation: &Conversation| {
            items(conversation, Path::new("/w"), &HashSet::new(), 4_000, &mut ReplyCache::default())
                .into_iter()
                .find_map(|item| match item {
                    Item::Work(work) => Some(work.label.to_string()),
                    _ => None,
                })
                .unwrap()
        };
        assert_eq!(label(&conversation), "Read a.rs and ran cargo test");
        conversation.summaries.insert("r1".into(), "Checked the tests still pass".into());
        assert_eq!(label(&conversation), "Checked the tests still pass");
    }

    #[test]
    fn a_sentence_names_three_kinds_then_counts_the_rest() {
        let row = |verb: &str, target: &str| WorkRow {
            key: "k".into(),
            verb: verb.to_string().into(),
            target: Target::Code(target.to_string().into()),
            meta: Meta::None,
            detail: None,
            open: false,
            agent: None,
            pictures: Vec::new(),
        };
        let rows = [row("Read", "a"), row("Read", "b"), row("Read", "c"), row("Edited", "src/a.rs"), row("Ran", "x"), row("Ran", "y"), row("Fetched", "p"), row("Fetched", "q")];
        assert_eq!(sentence(&rows), "Read 3 files, edited a.rs, ran 2 commands and 2 more steps");
        assert_eq!(sentence(&[]), "");
    }

    #[test]
    fn a_sentence_names_what_it_touched_when_that_is_short() {
        let row = |verb: &str, target: Target| WorkRow {
            key: "k".into(),
            verb: verb.to_string().into(),
            target,
            meta: Meta::None,
            detail: None,
            open: false,
            agent: None,
            pictures: Vec::new(),
        };
        let code = |text: &str| Target::Code(text.to_string().into());
        let words = |text: &str| Target::Words(text.to_string().into());
        let rows = [row("Read", code("crates/ui/theme.rs")), row("Edited", code("crates/ui/work.rs")), row("Ran", words("Run the test suite"))];
        assert_eq!(sentence(&rows), "Read theme.rs, edited work.rs and ran the test suite");
        let rows = [row("Read", code("a.rs")), row("Read", code("b.rs")), row("Read", code("a.rs"))];
        assert_eq!(sentence(&rows), "Read a.rs and b.rs", "a file read twice is named once");
        assert_eq!(sentence(&[row("Ran", code("cargo test"))]), "Ran cargo test");
        assert_eq!(sentence(&[row("Ran", words("Find the dev binary"))]), "Found the dev binary");
        assert_eq!(sentence(&[row("Ran", words("Check git status"))]), "Checked git status");
        assert_eq!(sentence(&[row("Ran", words("Verify the copy"))]), "Verified the copy");
        assert_eq!(sentence(&[row("Ran", words("Stop the server"))]), "Stopped the server");
        assert_eq!(sentence(&[row("Ran", words("Something unusual happens"))]), "Ran a command", "an opening it doesn't know is counted");
        assert_eq!(sentence(&[row("Searched", words("“retry_after” in crates"))]), "Searched for “retry_after”");
        assert_eq!(sentence(&[row("Fetched", code("docs.rs/gpui/latest"))]), "Read docs.rs");
        assert_eq!(sentence(&[row("Wrote", code("notes/plan.md"))]), "Wrote plan.md");
        assert_eq!(sentence(&[row("Listed", code("."))]), "Listed the project");
        assert_eq!(sentence(&[row("Ran", words("Type-check the frontend"))]), "Type-checked the frontend");
        assert_eq!(sentence(&[row("Ran", words("Decode PNGs and extract colours"))]), "Decoded PNGs and extracted colours");
        assert_eq!(sentence(&[row("Ran", words("Run all tests, then show git status"))]), "Ran all tests, then showed git status");
        assert_eq!(sentence(&[row("Ran", words("Search docs and backend"))]), "Searched docs and backend");
        assert_eq!(sentence(&[row("Ran", words("Retry the download"))]), "Retried the download");
        assert_eq!(sentence(&[row("Ran", words("Wait a moment"))]), "Waited a moment");
    }

    #[test]
    fn a_live_thought_streams_its_newest_words_and_a_settled_one_says_how_long() {
        let mut conversation = Conversation::default();
        conversation.send("go", 1_000);
        conversation.apply(&wack_core::Event::Thinking("First idea.\n\nSecond, **longer** idea.".into()), 2_000);
        let live = items(&conversation, Path::new("/w"), &HashSet::new(), 14_000, &mut ReplyCache::default());
        let Some(Item::Work(work)) = live.get(1) else { panic!("{live:?}") };
        let row = &work.rows[0];
        assert_eq!(row.verb.as_ref(), "Thinking");
        assert!(matches!(row.meta, Meta::Thinking { started: 2_000, at: 14_000 }));
        assert!(matches!(&row.target, Target::Stream(tail) if tail.as_ref() == "First idea. · Second, longer idea."));

        conversation.apply(&wack_core::Event::Text("Done.".into()), 20_000);
        conversation.apply(&wack_core::Event::Thought { ms: 19_000 }, 20_000);
        conversation.finish(&Ok(wack_core::Outcome::Done), 21_000);
        let settled = items(&conversation, Path::new("/w"), &HashSet::from(["turn-1-fold".to_string()]), 30_000, &mut ReplyCache::default());
        let Some(Item::Work(work)) = settled.get(2) else { panic!("{settled:?}") };
        assert!(work.only_thoughts());
        assert_eq!(work.rows[0].verb.as_ref(), "Thought for 19.0s");
        assert!(matches!(&work.rows[0].detail, Some(Detail::Thought { live: false, .. })));
    }

    #[test]
    fn a_call_being_written_says_what_is_coming() {
        let mut conversation = Conversation::default();
        conversation.send("plan it", 1_000);
        conversation.apply(&wack_core::Event::ToolStart { id: "p".into(), name: wack_core::plan::PLAN_MODE_COMPLETE.into() }, 2_000);
        conversation.apply(&wack_core::Event::ToolInput { id: "p".into(), json: format!("{{\"plan\": \"{}", "x".repeat(3_000)) }, 3_000);
        conversation.apply(&wack_core::Event::ToolStart { id: "w".into(), name: "write".into() }, 4_000);
        conversation.apply(&wack_core::Event::ToolInput { id: "w".into(), json: "{\"path\": \"/w/src/lib.rs\", \"content\": \"fn".into() }, 4_000);
        let live = items(&conversation, Path::new("/w"), &HashSet::new(), 9_000, &mut ReplyCache::default());
        let Some(Item::Work(work)) = live.get(1) else { panic!("{live:?}") };
        assert_eq!(work.rows[0].verb.as_ref(), "Writing");
        assert!(matches!(&work.rows[0].target, Target::Words(words) if words.as_ref() == "the plan"), "no count of characters");
        assert!(matches!(&work.rows[0].meta, Meta::Clock(time) if time.as_ref() == "7s"));
        // `lib.rs` is a generic name: its parent folder stays, faint, or it would read as nothing.
        assert!(matches!(&work.rows[1].target, Target::Path { full, name, folder: Some(folder), outside: false } if full.as_ref() == "src/lib.rs" && name.as_ref() == "lib.rs" && folder.as_ref() == "src"));
    }

    #[test]
    fn background_commands_and_their_news_say_what_happened() {
        let cwd = Path::new("/p");
        let started = tool(
            "bash",
            json!({ "command": "npm run dev", "description": "Start the dev server", "run_in_background": true }),
            Some(("Started in the background (ID: ab12).\nOutput is being written to: /x/ab12.log", false)),
        );
        let row = tool_row(&started, cwd, false);
        assert_eq!(row.verb.as_ref(), "Ran");
        assert!(matches!(&row.target, Target::Words(text) if text.as_ref() == "Start the dev server"));
        assert!(matches!(&row.meta, Meta::Note(text) if text.as_ref() == "in background"));
        assert!(matches!(&row.detail, Some(Detail::Output(text)) if text.as_ref() == "$ npm run dev"));

        let news = |tag: &str, text: &str| news_row(&News { tag: tag.into(), text: text.into() }, "k");
        let done = news("task:ab12:end", "Background task ab12 (`npm test`) finished: exit code 0 after 1m32s.\nLast lines:\n```\n12 passed\n```\nFull output: /x");
        assert_eq!(done.verb.as_ref(), "Finished");
        assert!(matches!(&done.target, Target::Code(text) if text.as_ref() == "npm test"));
        assert!(matches!(&done.meta, Meta::Success(text) if text.as_ref() == "in background · 1m32s"));
        assert!(matches!(&done.detail, Some(Detail::Output(text)) if text.as_ref() == "12 passed"));

        let failed = news("task:ab12:end", "Background task ab12 (`cargo build`) failed: exit code 101 after 8s.");
        assert!(matches!(&failed.meta, Meta::Failed(text) if text.as_ref() == "exit 101 · 8s"));
        let watched = news("task:cd34:lines", "Watch cd34 (Server errors) printed:\n```\nERROR one\nERROR two\n```");
        assert_eq!(watched.verb.as_ref(), "Watch");
        assert!(matches!(&watched.meta, Meta::Note(text) if text.as_ref() == "2 lines"));
        let lost = news("task:ab12:lost", "Background task ab12 (`npm run dev`) is no longer running: it was stopped when WackCode quit.");
        assert_eq!(lost.verb.as_ref(), "Lost");
    }

    fn info(status: Status, background: bool) -> AgentInfo {
        AgentInfo {
            id: "a2".into(),
            role: "explore".into(),
            description: "Find the loop".into(),
            call_id: "t".into(),
            round: 1,
            round_call_id: String::new(),
            session: "/s/a2.jsonl".into(),
            model: "m".into(),
            edits: false,
            started_at: 1_000,
            ended_at: (!status.active()).then_some(73_000),
            status,
            background,
            tool_calls: 12,
            context_tokens: 31_400,
            activity: Some(wack_core::agents::Activity { tool: "read".into(), target: "/repo/src/theme.rs".into() }),
            tier: None,
            todo_id: None,
            files: Vec::new(),
            changed: Vec::new(),
            spent: Default::default(),
        }
    }

    #[test]
    fn an_agents_row_reads_live_from_the_registry() {
        let call = tool(AGENT, json!({ "agent": "explore", "description": "Find the loop", "prompt": "Where?" }), None);
        let row = agent_row(&call, Some(&info(Status::Running, false)), true, 49_000);
        let line = row.agent.clone().unwrap();
        assert_eq!((line.id.as_ref(), line.role.as_ref(), line.task.as_ref(), line.state), ("a2", "Explore", "Find the loop", AgentState::Working));
        assert_eq!(line.words.as_ref(), "Reading theme.rs · 12 tools · 31.4k tokens · 48s");
        assert!(matches!(row.meta, Meta::Running));
        assert_eq!(activity(&[row]).as_deref(), Some("Waiting on Explore · Find the loop"));

        let done = agent_row(&call, Some(&info(Status::Done, false)), false, 99_000);
        assert_eq!(done.agent.as_ref().unwrap().words.as_ref(), "12 tools · 31.4k tokens · 1m 12s");
        let background = agent_row(&call, Some(&info(Status::Running, true)), false, 2_000);
        assert_eq!(background.agent.unwrap().state, AgentState::Background);
        assert_eq!(tally(&[done]), "1 agent");
    }

    #[test]
    fn an_agents_row_without_the_registry_reads_back_from_its_report() {
        let report = "Found it.\n\n[agent a3 · review · 4 tool calls · 9k tokens · 21s]";
        let call = tool(AGENT, json!({ "agent": "review", "description": "Check the diff", "prompt": "Look" }), Some((report, false)));
        let line = agent_row(&call, None, false, 0).agent.unwrap();
        assert_eq!((line.id.as_ref(), line.state, line.words.as_ref()), ("a3", AgentState::Done, "4 tools · 9k tokens · 21s"));
        // A copy names itself so.
        let copy = tool(AGENT, json!({ "description": "Side task", "prompt": "Do it", "with_conversation": true }), None);
        assert_eq!(agent_row(&copy, None, true, 0).agent.unwrap().role.as_ref(), "Copy");
        // A message to an agent still working is a plain row; one that started a round is an agent's.
        let agents = HashMap::new();
        let steer = tool(AGENT_MESSAGE, json!({ "agent_id": "a1", "message": "Also the tests" }), Some(("Sent to agent a1, which is still working: …", false)));
        assert!(!is_agent_row(&steer, &agents));
        let round = tool(AGENT_MESSAGE, json!({ "agent_id": "a1", "message": "Now the tests" }), Some(("Done.\n\n[agent a1 · explore · 2 tool calls · 3k tokens · 9s]", false)));
        assert!(is_agent_row(&round, &agents));
        assert_eq!(agent_row(&round, None, false, 0).agent.unwrap().task.as_ref(), "Now the tests");
    }

    #[test]
    fn a_background_report_is_a_row_of_its_own_with_the_report_behind_it() {
        let news = News {
            tag: "agent:a1".into(),
            text: "Agent a1 (explore · Find the loop) finished in the background. Its report:\n\nIt's in agent.rs.\n\n[agent a1 · explore · 3 tool calls · 2k tokens · 8s]".into(),
        };
        let row = news_row(&news, "news-4");
        assert_eq!(row.verb.as_ref(), "Reported");
        assert!(matches!(&row.target, Target::Words(text) if text.as_ref() == "Explore · Find the loop"));
        assert!(matches!(&row.detail, Some(Detail::Markdown(blocks)) if matches!(&blocks[0], markdown::Block::Paragraph(spans) if spans[0].text.starts_with("It's in agent.rs."))));
        let lost = News { tag: "agent:a1:interrupted".into(), text: "Agent a1 (explore · Find the loop) was stopped when WackCode quit, before it reported.".into() };
        assert_eq!(news_row(&lost, "n").verb.as_ref(), "Stopped");
    }

    #[test]
    fn git_commits_break_work_groups_and_keep_ordinary_commands_inside() {
        let mut conversation = Conversation::default();
        conversation.send("Fix it and commit.", 1_000);
        let apply = |conversation: &mut Conversation, id: &str, name: &str, input: Value, content: &str, is_error: bool| {
            conversation.apply(&wack_core::Event::ToolCall { id: id.into(), name: name.into(), input }, 2_000);
            conversation.apply(
                &wack_core::Event::ToolResult { id: id.into(), name: name.into(), content: content.into(), is_error, images: Vec::new() },
                3_000,
            );
        };
        apply(&mut conversation, "r1", "read", json!({ "path": "src/a.rs" }), "line\n", false);
        apply(&mut conversation, "b1", "bash", json!({ "command": "cargo test" }), "ok", false);
        apply(
            &mut conversation,
            "c1",
            "bash",
            json!({ "command": "git add src/a.rs && git commit -m 'Fix a'", "description": "Commit the fix" }),
            "[main a1b2c3d] Fix a\n 1 file changed, 3 insertions(+), 1 deletion(-)",
            false,
        );
        apply(&mut conversation, "b2", "bash", json!({ "command": "git status" }), "nothing to commit", false);
        apply(&mut conversation, "b3", "bash", json!({ "command": "git commit --dry-run -m 'Nope'" }), "dry run", false);
        conversation.apply(&wack_core::Event::Text("All committed.".into()), 4_000);
        conversation.finish(&Ok(wack_core::Outcome::Done), 12_000);

        // Opened: a finished turn folds its work.
        let mut items = items(&conversation, Path::new("/"), &HashSet::from(["turn-1-fold".to_string()]), 20_000, &mut ReplyCache::default());
        assert!(matches!(items.remove(1), Item::Earlier { open: true, .. }));
        assert!(matches!(&items[0], Item::Prompt { .. }));
        let Item::Work(before) = &items[1] else { panic!("expected work group before commit: {items:?}") };
        assert_eq!(before.key.as_ref(), "turn-1");
        assert_eq!(before.summary.as_ref(), "Worked");
        assert_eq!(before.tally.as_ref(), "1 read · 1 command");
        assert!(!before.open && !before.live);

        let Item::Commit(commit) = &items[2] else { panic!("expected standalone commit row: {items:?}") };
        assert_eq!(commit.key.as_ref(), "c1");
        assert_eq!(commit.subject.as_ref(), "Fix a");
        assert_eq!(commit.state, crate::commit::CommitState::Landed { hash: "a1b2c3d".into(), failed: false });
        assert_eq!((commit.files, commit.additions, commit.deletions), (Some(1), Some(3), Some(1)));

        let Item::Work(after) = &items[3] else { panic!("expected work group after commit: {items:?}") };
        assert_eq!(after.key.as_ref(), "turn-1.1");
        assert_eq!(after.summary.as_ref(), "Worked");
        assert_eq!(after.tally.as_ref(), "2 commands");
        assert!(!after.open && !after.live);
        assert!(matches!(&items[4], Item::Reply { .. }));
    }

    #[test]
    fn a_commit_only_turn_and_a_live_committing_turn_emit_no_empty_work_group() {
        let mut conversation = Conversation::default();
        conversation.send("Commit now.", 1_000);
        conversation.apply(
            &wack_core::Event::ToolCall { id: "c1".into(), name: "bash".into(), input: json!({ "command": "git commit -m 'Ship it'" }) },
            2_000,
        );
        let running = items(&conversation, Path::new("/"), &HashSet::new(), 5_000, &mut ReplyCache::default());
        assert_eq!(running.len(), 2, "prompt + live commit only: {running:?}");
        let Item::Commit(live_commit) = &running[1] else { panic!("expected commit") };
        assert_eq!(live_commit.state, crate::commit::CommitState::Running);
        assert_eq!(live_commit.activity().as_deref(), Some("Committing Ship it"));

        // Once the commit lands, while the turn is still live with no reply yet, a live working
        // chip appears below the commit until the reply begins or the turn ends.
        conversation.apply(
            &wack_core::Event::ToolResult {
                id: "c1".into(),
                name: "bash".into(),
                content: "[main 9876543] Ship it\n 1 file changed, 2 insertions(+)".into(),
                is_error: false,
                images: Vec::new(),
            },
            6_000,
        );
        let waiting = items(&conversation, Path::new("/"), &HashSet::new(), 7_000, &mut ReplyCache::default());
        assert!(matches!(&waiting[1], Item::Commit(_)));
        assert!(matches!(&waiting[2], Item::Work(work) if work.live && work.rows.is_empty()));

        conversation.apply(&wack_core::Event::Text("Shipped.".into()), 8_000);
        let streaming = items(&conversation, Path::new("/"), &HashSet::new(), 9_000, &mut ReplyCache::default());
        assert!(matches!(&streaming[1], Item::Commit(_)));
        assert!(matches!(&streaming[2], Item::Reply { live: true, .. }));

        conversation.finish(&Ok(wack_core::Outcome::Done), 10_000);
        let settled = items(&conversation, Path::new("/"), &HashSet::new(), 11_000, &mut ReplyCache::default());
        assert!(matches!(&settled[1], Item::Earlier { open: false, .. }), "the commit folds with the work");
        assert!(matches!(&settled[2], Item::Reply { live: false, .. }));
        assert_eq!(settled.len(), 3);
        let opened = items(&conversation, Path::new("/"), &HashSet::from(["turn-1-fold".to_string()]), 11_000, &mut ReplyCache::default());
        assert!(matches!(&opened[2], Item::Commit(_)));
        assert!(matches!(&opened[3], Item::Reply { live: false, .. }));
        assert_eq!(opened.len(), 4);
    }

    #[test]
    fn a_single_work_group_before_a_commit_keeps_the_turns_duration_once_settled() {
        let mut conversation = Conversation::default();
        conversation.send("Fix and commit.", 1_000);
        conversation.apply(&wack_core::Event::ToolCall { id: "r1".into(), name: "read".into(), input: json!({ "path": "a.rs" }) }, 2_000);
        conversation.apply(&wack_core::Event::ToolResult { id: "r1".into(), name: "read".into(), content: "hi".into(), is_error: false, images: Vec::new() }, 3_000);
        conversation.apply(&wack_core::Event::ToolCall { id: "c1".into(), name: "bash".into(), input: json!({ "command": "git commit -m 'Fix'" }) }, 4_000);
        conversation.apply(&wack_core::Event::ToolResult { id: "c1".into(), name: "bash".into(), content: "[main 1234567] Fix".into(), is_error: false, images: Vec::new() }, 5_000);
        conversation.finish(&Ok(wack_core::Outcome::Done), 20_000);

        let items = items(&conversation, Path::new("/"), &HashSet::new(), 25_000, &mut ReplyCache::default());
        let Item::Work(work) = &items[1] else { panic!("expected work group") };
        assert_eq!(work.summary.as_ref(), "Worked for 19s");
        assert!(matches!(&items[2], Item::Commit(_)));
    }

    #[test]
    fn settled_turns_with_edits_end_with_a_changes_card() {
        let mut conversation = Conversation::default();
        conversation.send("Update sse.rs.", 1_000);
        conversation.apply(
            &wack_core::Event::ToolCall {
                id: "e1".into(),
                name: "edit".into(),
                input: json!({ "path": "/repo/src/sse.rs", "edits": [{ "old_text": "a", "new_text": "b\nc" }] }),
            },
            2_000,
        );
        conversation.apply(
            &wack_core::Event::ToolResult {
                id: "e1".into(),
                name: "edit".into(),
                content: "Edited src/sse.rs (1 change).".into(),
                is_error: false,
                images: Vec::new(),
            },
            3_000,
        );
        conversation.apply(&wack_core::Event::Text("Done.".into()), 4_000);

        // Still live: no Changes card yet.
        let live = items(&conversation, Path::new("/repo"), &HashSet::new(), 5_000, &mut ReplyCache::default());
        assert!(!live.iter().any(|item| matches!(item, Item::Changes(_))));

        conversation.finish(&Ok(wack_core::Outcome::Done), 10_000);
        let settled = items(&conversation, Path::new("/repo"), &HashSet::new(), 12_000, &mut ReplyCache::default());
        assert!(matches!(&settled[0], Item::Prompt { .. }));
        assert!(matches!(&settled[1], Item::Earlier { .. }), "its work folds as it finishes");
        assert!(matches!(&settled[2], Item::Reply { live: false, .. }));
        let Item::Changes(card) = &settled[3] else { panic!("expected changes card: {settled:?}") };
        assert_eq!(card.heading.as_ref(), "Edited 1 file");
        assert_eq!((card.added, card.removed), (2, 1));
        assert_eq!(settled.len(), 4);
    }

    /// A turn with a file edited and an answer, settled.
    fn edited_turn(conversation: &mut Conversation, at: u64) {
        conversation.send("Update sse.rs.", at);
        conversation.apply(
            &wack_core::Event::ToolCall {
                id: format!("e{at}"),
                name: "edit".into(),
                input: json!({ "path": "/repo/src/sse.rs", "edits": [{ "old_text": "a", "new_text": "b" }] }),
            },
            at + 1_000,
        );
        conversation.apply(
            &wack_core::Event::ToolResult {
                id: format!("e{at}"),
                name: "edit".into(),
                content: "Edited src/sse.rs (1 change).".into(),
                is_error: false,
                images: Vec::new(),
            },
            at + 2_000,
        );
        conversation.apply(&wack_core::Event::Text("Done.".into()), at + 3_000);
        conversation.finish(&Ok(wack_core::Outcome::Done), at + 9_000);
    }

    #[test]
    fn an_answered_turn_folds_its_work_behind_one_line_over_its_answer() {
        let mut conversation = Conversation::default();
        edited_turn(&mut conversation, 1_000);
        edited_turn(&mut conversation, 20_000);
        let folded = items(&conversation, Path::new("/repo"), &HashSet::new(), 40_000, &mut ReplyCache::default());
        assert!(matches!(&folded[0], Item::Prompt { .. }));
        let Item::Earlier { key, label, open: false } = &folded[1] else { panic!("expected the fold: {folded:?}") };
        assert_eq!((key.as_ref(), label.as_ref()), ("turn-1-fold", "Worked for 9s"));
        // Its answer and what it changed stay in view.
        assert!(matches!(&folded[2], Item::Reply { .. }));
        assert!(matches!(&folded[3], Item::Changes(_)));
        // The latest folds too, having finished with an answer.
        assert!(matches!(&folded[4], Item::Prompt { .. }));
        assert!(matches!(&folded[5], Item::Earlier { key, open: false, .. } if key.as_ref() == "turn-3-fold"));
        assert!(matches!(&folded[6], Item::Reply { .. }));

        let opened = items(&conversation, Path::new("/repo"), &HashSet::from(["turn-1-fold".to_string()]), 40_000, &mut ReplyCache::default());
        assert!(matches!(&opened[1], Item::Earlier { open: true, .. }));
        assert!(matches!(&opened[2], Item::Work(_)));
        assert!(matches!(&opened[3], Item::Reply { .. }));
    }

    /// The kinds of `items`, short, to compare a transcript's shape.
    fn shape(items: &[Item]) -> Vec<&'static str> {
        items
            .iter()
            .map(|item| match item {
                Item::Prompt { .. } => "prompt",
                Item::Earlier { open: false, .. } => "folded",
                Item::Earlier { open: true, .. } => "unfolded",
                Item::Work(_) => "work",
                Item::Reply { .. } => "reply",
                Item::Changes(_) => "changes",
                Item::Plan(_) => "plan",
                Item::Notice { .. } => "notice",
                Item::Failed { .. } => "failed",
                _ => "other",
            })
            .collect()
    }

    fn shown(conversation: &Conversation, open: &[&str]) -> Vec<Item> {
        let open: HashSet<String> = open.iter().map(|key| key.to_string()).collect();
        items(conversation, Path::new("/repo"), &open, 60_000, &mut ReplyCache::default())
    }

    #[test]
    fn a_finished_turn_folds_its_work_over_its_answer() {
        let mut conversation = Conversation::default();
        conversation.send("Update sse.rs.", 1_000);
        call(&mut conversation, "r1", "read", json!({ "path": "/repo/src/sse.rs" }), Some("x"));
        conversation.apply(&wack_core::Event::Text("Done.".into()), 3_000);
        assert_eq!(shape(&shown(&conversation, &[])), ["prompt", "work", "reply"], "live, the work shows");
        conversation.finish(&Ok(wack_core::Outcome::Done), 9_000);
        let folded = shown(&conversation, &[]);
        assert_eq!(shape(&folded), ["prompt", "folded", "reply"]);
        assert!(matches!(&folded[1], Item::Earlier { label, .. } if label.as_ref() == "Worked for 8s"));
        assert_eq!(shape(&shown(&conversation, &["turn-1-fold"])), ["prompt", "unfolded", "work", "reply"]);
    }

    #[test]
    fn stopped_failed_and_unanswered_turns_stay_open() {
        let ended = |end: Result<wack_core::Outcome, String>, text: Option<&str>| {
            let mut conversation = Conversation::default();
            conversation.send("Go.", 1_000);
            call(&mut conversation, "r1", "read", json!({ "path": "/repo/a.rs" }), Some("x"));
            if let Some(text) = text {
                conversation.apply(&wack_core::Event::Text(text.into()), 3_000);
            }
            conversation.finish(&end, 9_000);
            shown(&conversation, &[])
        };
        let folded = |items: &[Item]| items.iter().any(|item| matches!(item, Item::Earlier { .. }));
        assert!(!folded(&ended(Ok(wack_core::Outcome::Stopped), Some("Half"))), "stopped");
        assert!(!folded(&ended(Err("The connection dropped.".into()), Some("Half"))), "failed");
        assert!(!folded(&ended(Ok(wack_core::Outcome::CutOff), Some("Half"))), "cut off");
        assert!(!folded(&ended(Ok(wack_core::Outcome::Done), None)), "nothing to show under the fold");
        assert!(folded(&ended(Ok(wack_core::Outcome::Done), Some("Done."))));
    }

    #[test]
    fn a_steered_run_folds_once_its_last_turn_finishes() {
        let mut conversation = Conversation::default();
        conversation.send("Fix it.", 1_000);
        call(&mut conversation, "r1", "read", json!({ "path": "/repo/a.rs" }), Some("x"));
        conversation.apply(&wack_core::Event::Steered("And the tests.".into()), 4_000);
        call(&mut conversation, "b1", "bash", json!({ "command": "cargo test" }), Some("ok"));
        conversation.apply(&wack_core::Event::Text("Fixed, tests pass.".into()), 6_000);
        assert_eq!(run_start(&conversation.entries), 1);
        assert!(!shown(&conversation, &[]).iter().any(|item| matches!(item, Item::Earlier { .. })), "the run goes on");
        conversation.finish(&Ok(wack_core::Outcome::Done), 9_000);
        assert_eq!(shape(&shown(&conversation, &[])), ["prompt", "folded", "prompt", "folded", "reply"]);
    }

    #[test]
    fn run_start_finds_the_steered_chain() {
        let mut conversation = Conversation::default();
        assert_eq!(run_start(&conversation.entries), 0);
        conversation.send("One.", 1_000);
        conversation.finish(&Ok(wack_core::Outcome::Done), 2_000);
        conversation.send("Two.", 3_000);
        assert_eq!(run_start(&conversation.entries), 3);
        conversation.apply(&wack_core::Event::Steered("Also this.".into()), 4_000);
        conversation.apply(&wack_core::Event::Steered("And that.".into()), 5_000);
        assert_eq!(run_start(&conversation.entries), 3);
    }

    #[test]
    fn an_answer_demoted_by_bookkeeping_shows_once_under_the_fold() {
        let mut conversation = Conversation::default();
        conversation.send("Fix it.", 1_000);
        call(&mut conversation, "r1", "read", json!({ "path": "/repo/a.rs" }), Some("x"));
        conversation.apply(&wack_core::Event::Text("Fixed: the cap now holds.".into()), 3_000);
        call(&mut conversation, "t1", wack_core::todo::TODO, json!({ "todos": [] }), Some("ok"));
        conversation.finish(&Ok(wack_core::Outcome::Done), 9_000);
        assert!(last_turn(&conversation).reply.is_empty(), "the todo call moved the answer into the work");
        assert_eq!(shape(&shown(&conversation, &[])), ["prompt", "folded", "reply"]);
        assert_eq!(shape(&shown(&conversation, &["turn-1-fold"])), ["prompt", "unfolded", "work", "reply"], "in place, once");
    }

    #[test]
    fn a_proposed_plan_folds_its_work_behind_the_card() {
        let mut conversation = Conversation::default();
        conversation.send("Plan it.", 1_000);
        call(&mut conversation, "r1", "read", json!({ "path": "/repo/a.rs" }), Some("x"));
        if let Some(Entry::Turn(turn)) = conversation.entries.last_mut() {
            turn.proposal = Some(crate::conversation::Proposal {
                text: "1. Do it".into(),
                status: crate::conversation::ProposalStatus::AwaitingReview,
            });
        }
        conversation.finish(&Ok(wack_core::Outcome::Done), 9_000);
        assert_eq!(shape(&shown(&conversation, &[])), ["prompt", "folded", "plan"]);
    }

    #[test]
    fn a_turn_stays_open_while_its_agents_are_out() {
        let (mut conversation, now) = crate::fixtures::agent_conversation();
        conversation.apply(&wack_core::Event::Text("They are out; I'll report back.".into()), now);
        conversation.finish(&Ok(wack_core::Outcome::Done), now);
        let folded = |conversation: &Conversation| shown(conversation, &[]).iter().any(|item| matches!(item, Item::Earlier { .. }));
        assert!(!folded(&conversation), "agents out");
        for info in conversation.agents.values_mut() {
            info.status = Status::Done;
        }
        assert!(folded(&conversation), "all back");
    }

    #[test]
    fn a_turn_before_a_wake_folds_on_its_own() {
        let mut conversation = Conversation::default();
        edited_turn(&mut conversation, 1_000);
        conversation.wake(30_000);
        let items = shown(&conversation, &[]);
        assert!(matches!(&items[1], Item::Earlier { key, .. } if key.as_ref() == "turn-1-fold"), "{items:?}");
    }

    #[test]
    fn the_agents_pane_keeps_finished_work_open() {
        let mut conversation = Conversation::default();
        edited_turn(&mut conversation, 1_000);
        conversation.keep_finished_open = true;
        assert_eq!(shape(&shown(&conversation, &[])), ["prompt", "work", "reply", "changes"]);
    }

    #[test]
    fn keys_name_their_entry() {
        for (key, entry) in [("turn-3", 3), ("turn-3.1-shut", 3), ("turn-12-4", 12), ("turn-3-fold", 3), ("turn-3-compact-2", 3), ("prompt-4", 4), ("compact-7", 7), ("reply-2-5", 2), ("plan-9", 9), ("news-1", 1)] {
            assert_eq!(key_entry(key), Some(entry), "{key}");
        }
        for key in ["toolu_01abc", "c1", "turn-", "e1000"] {
            assert_eq!(key_entry(key), None, "{key}");
        }
    }

    #[test]
    fn a_steered_message_leaves_the_turn_it_steered_open() {
        let mut conversation = Conversation::default();
        edited_turn(&mut conversation, 1_000);
        conversation.apply(&wack_core::Event::Steered("And the tests.".into()), 11_000);
        let items = items(&conversation, Path::new("/repo"), &HashSet::new(), 12_000, &mut ReplyCache::default());
        assert!(!items.iter().any(|item| matches!(item, Item::Earlier { .. })), "{items:?}");
    }

    #[test]
    fn compactions_lift_out_of_work_groups_and_open_to_their_summary() {
        let summary = wack_core::compaction::Summary {
            body: "## Goal\nKeep the stream decoding clean.\n\n## Next steps\nRun the test suite.".into(),
            user_messages: vec!["Fix the decoder".into()],
            modified_files: vec!["src/sse.rs".into()],
            ..Default::default()
        };
        let mut conversation = Conversation::default();
        conversation.send("Fix the decoder", 1_000);
        conversation.apply(&wack_core::Event::ToolCall { id: "r1".into(), name: "read".into(), input: json!({ "path": "src/sse.rs" }) }, 2_000);
        conversation.apply(&wack_core::Event::ToolResult { id: "r1".into(), name: "read".into(), content: "ok".into(), is_error: false, images: Vec::new() }, 3_000);
        conversation.apply(&wack_core::Event::Compacting, 3_500);

        // While compacting mid-turn, the live work log shows it and reports activity.
        let live_compacting = items(&conversation, Path::new("/"), &HashSet::new(), 4_000, &mut ReplyCache::default());
        let Item::Work(live_work) = &live_compacting[1] else { panic!("expected live work") };
        assert_eq!(activity(&live_work.rows).as_deref(), Some("Compacting the conversation to make room…"));

        conversation.apply(&wack_core::Event::Compacted { usage: None, summary: summary.clone(), tokens_before: 64_000, tokens_after: 9_200 }, 5_000);
        // Right after mid-turn compaction completes, the card stands on its own and a live trailing work chip waits below.
        let waiting = items(&conversation, Path::new("/"), &HashSet::new(), 6_000, &mut ReplyCache::default());
        assert!(matches!(&waiting[1], Item::Work(_)));
        assert!(matches!(&waiting[2], Item::Compacted(card) if !card.open && card.tokens_before == Some(64_000) && card.tokens_after == Some(9_200)));
        assert!(matches!(&waiting[3], Item::Work(work) if work.live && work.rows.is_empty()));

        conversation.apply(&wack_core::Event::Text("All fixed.".into()), 7_000);
        conversation.finish(&Ok(wack_core::Outcome::Done), 10_000);

        // The finished turn's work opened, the card among it.
        let mut open = HashSet::from(["turn-1-fold".to_string()]);
        let closed = items(&conversation, Path::new("/"), &open, 12_000, &mut ReplyCache::default());
        let Item::Compacted(card) = &closed[3] else { panic!("expected mid-turn compaction card: {closed:?}") };
        assert_eq!(card.key.as_ref(), "turn-1-compact-1");
        assert!(!card.open && card.blocks.is_empty());

        open.insert(card.key.to_string());
        let expanded = items(&conversation, Path::new("/"), &open, 12_000, &mut ReplyCache::default());
        let Item::Compacted(card) = &expanded[3] else { panic!("expected expanded compaction card") };
        assert!(card.open && !card.blocks.is_empty());
        assert!(card.text.contains("Keep the stream decoding clean."));
        assert!(card.text.contains("`src/sse.rs`"));
    }

    #[test]
    fn stream_tail_matches_full_scan_and_stays_fast_on_long_thoughts() {
        fn reference_stream_tail(text: &str, max: usize) -> String {
            let flat = text
                .split("\n\n")
                .map(|paragraph| {
                    paragraph
                        .lines()
                        .map(|line| {
                            let cleaned = line.trim().trim_start_matches(['#', '>', '-', '*']).trim().replace("**", "").replace('`', "");
                            cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
                        })
                        .filter(|line| !line.is_empty())
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .filter(|paragraph| !paragraph.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
            let count = flat.chars().count();
            if count <= max { flat } else { flat.chars().skip(count - max).collect() }
        }

        let cases = [
            "",
            "   \n\n  ",
            "Short thought.",
            "First idea.\n\nSecond, **longer** `idea`.",
            "### Heading\n> - * Bullet with **bold** and `code`\n\n\n\nNext paragraph — with UTF-8 café 🦆 and ***triple*** stars.",
            "** **\n\nReal words after blank markdown.",
            &format!("{}Final paragraph with **bold** and `ticks`.", "Initial paragraph about the layout.\n\n".repeat(400)),
            &format!("### {}tail words **kept** at the end", "word ".repeat(8_000)),
            &format!("{}tail", "#".repeat(4_000)),
            &format!("{}end", "*".repeat(4_001)),
            &format!("prefix{}", " ".repeat(4_000)),
        ];

        for case in cases {
            for max in [0, 1, 5, 24, 60, STREAM_CHARS] {
                assert_eq!(stream_tail(case, max), reference_stream_tail(case, max), "stream_tail mismatch for max={max}");
            }
        }

        // A 200 KB thought (realistic long reasoning turn) must still take sub-millisecond time
        // in debug builds, instead of stalling the UI thread on every streamed token.
        let mut long_thought = String::with_capacity(210_000);
        for i in 0..3_000 {
            long_thought.push_str(&format!("## Step {i}\n- Inspect **module_{i}** and `fn_{i}()` carefully.\n\n"));
        }
        assert!(long_thought.len() > 180_000);
        assert_eq!(stream_tail(&long_thought, STREAM_CHARS), reference_stream_tail(&long_thought, STREAM_CHARS));

        let start = std::time::Instant::now();
        for _ in 0..50 {
            let _ = std::hint::black_box(stream_tail(&long_thought, STREAM_CHARS));
        }
        // 50 calls on a >150 KB thought used to take ~1,000 ms in debug; O(max) takes a few ms.
        assert!(start.elapsed() < std::time::Duration::from_millis(200), "50 tail extractions took {:?}", start.elapsed());
    }

    #[test]
    fn open_live_thought_keeps_its_beginning_and_parses_incrementally() {
        let mut conversation = Conversation::default();
        conversation.send("go", 1_000);
        let opening = "**Step 0:** Start from the very beginning of the reasoning.\n\n";
        let mut full = String::from(opening);
        for i in 1..120 {
            full.push_str(&format!("## Step {i}\n- Inspect **module_{i}** and `fn_{i}()` carefully.\n\n"));
        }
        assert!(full.len() > 7_000, "must exceed the old 4,000-char tail cap");

        let mut cache = ReplyCache::default();
        let mut open = HashSet::new();
        open.insert("turn-1".to_string());
        open.insert("turn-1-0".to_string());

        // Stream the thought in chunks and check that every open rebuild preserves the beginning
        // and matches a full markdown::parse of the whole text so far.
        let mut offset = 0;
        while offset < full.len() {
            let next = (offset + 512).min(full.len());
            conversation.apply(&wack_core::Event::Thinking(full[offset..next].to_string()), 2_000);
            offset = next;
            let built = items(&conversation, Path::new("/w"), &open, 3_000, &mut cache);
            let Some(Item::Work(work)) = built.get(1) else { panic!("{built:?}") };
            let Some(Detail::Thought { text, blocks, live: true }) = &work.rows[0].detail else {
                panic!("expected live thought detail: {:?}", work.rows[0].detail);
            };
            assert!(text.starts_with("**Step 0:** Start from the very beginning"), "beginning must never be dropped");
            assert_eq!(blocks.as_ref(), &markdown::parse(text.as_ref()));
        }

        // Incremental cache handles fenced code blocks containing blank lines, loose lists,
        // and replaced text cleanly.
        let tricky = "Intro paragraph.\n\n```rust\nfn a() {}\n\nfn b() {}\n```\n\n- item 1\n\n- item 2\n\n**Final** note.";
        let mut tricky_cache = ReplyCache::default();
        let mut pos = 0;
        for step in [18, 35, 55, 72, tricky.len()] {
            pos = step.max(pos);
            let (_, blocks) = tricky_cache.thought("k", &tricky[..pos]);
            assert_eq!(blocks.as_ref(), &markdown::parse(&tricky[..pos]));
        }
        let (_, replaced) = tricky_cache.thought("k", "Completely different thought.");
        assert_eq!(replaced.as_ref(), &markdown::parse("Completely different thought."));
    }

    #[test]
    fn leading_notices_render_at_the_start_of_the_turn_while_trailing_notices_stay_at_the_end() {
        let mut conversation = Conversation::default();
        conversation.send("Fix the login flow", 1_000);
        if let Some(Entry::Turn(turn)) = conversation.entries.get_mut(1) {
            turn.leading_notices.push(wack_core::title::FAILED.into());
        }
        call(&mut conversation, "r1", "read", json!({ "path": "/repo/a.rs" }), Some("x"));
        conversation.apply(&wack_core::Event::Text("Done.".into()), 2_000);
        conversation.apply(&wack_core::Event::Notice("In-turn notice.".into()), 2_500);
        assert_eq!(shape(&shown(&conversation, &[])), ["prompt", "notice", "work", "reply", "notice"]);

        conversation.finish(&Ok(wack_core::Outcome::Done), 3_000);
        let folded = shown(&conversation, &[]);
        assert_eq!(shape(&folded), ["prompt", "notice", "folded", "reply", "notice"]);
        assert!(matches!(&folded[1], Item::Notice { text, failed: false } if text.as_ref() == wack_core::title::FAILED));
        assert!(matches!(&folded[4], Item::Notice { text, failed: false } if text.as_ref() == "In-turn notice."));
    }

    #[test]
    fn incremental_markdown_matches_full_parse_while_streaming_and_resets_on_replace() {
        let full = "Intro paragraph with **bold**.\n\n```rust\nfn one() {}\n\nfn two() {}\n```\n\n- first\n- second\n\nClosing line.";
        let mut inc = IncrementalMarkdown::new("");
        for end in [1, 10, 32, 48, 62, 74, 88, full.len()] {
            let blocks = inc.update(&full[..end]);
            assert_eq!(blocks.as_ref(), &markdown::parse(&full[..end]), "mismatch at prefix len {end}");
        }
        assert!(inc.settled_len > 0, "finished prefix should settle across paragraph boundaries");
        let replaced = inc.update("Replaced reply.");
        assert_eq!(replaced.as_ref(), &markdown::parse("Replaced reply."));
    }
}
