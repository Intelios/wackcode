//! The transcript: one chat read as a document, quietly (direction D, chosen with the owner on
//! 2026-11-27 after Claude Desktop and Antigravity).
//!
//! - Two inks: the model's words, and what each step acted on (a file's name, a command), in the
//!   body ink; everything else about the work in grey. Nothing about a step has a box: only the
//!   user's bubble and code, diffs and output have a ground.
//! - The user's message is a bubble on the right, evenly rounded. Under it, while the pointer is
//!   over it, Copy, Edit, Rewind and Retry (`rewind.rs`); right-clicking it offers the same.
//!   Being edited, it is a field in place of the bubble.
//! - A turn reads as the model wrote it: its words between steps are running text, never folded
//!   away, and each run of steps between them is a group. A group is one line at the reply's
//!   size (`Type::WorkLine`, as Claude Desktop sets its activity lines at its prose size), folded
//!   until the reader opens it, live or settled (the owner's pick, 2026-12-05, after Claude
//!   Desktop). Settled, the line is what it did, its chevron after the words ("Read 3 files and
//!   ran a command ›"); opened, every row hangs under it, indented, in words alone, no icons: the
//!   verb in grey, what it acted on in the body ink (a file in the project by its name alone —
//!   its folder is the user's own tree, so it is noise — with the folder faint only when the file
//!   is outside the project, or when a collision or a generic name like `mod.rs` would read
//!   ambiguous without it; a command in mono), then what came of it (+/− in the diff colours, a
//!   pass in success's, a
//!   failure in danger's). A row with more to show (a diff, a command's output) opens in place.
//!   Opening and closing move: what opens grows under its line as its chevron turns
//!   ([`unfolding`]).
//! - Live, a group's line is the flocking working mark (`flock.rs`) and what it is doing now,
//!   shining ([`Doing`], `work::now_doing`), never a bare "Working" once there is a step to name:
//!   the step under way in the present tense ("Reading retry.rs"); between bursts of calls, the
//!   step-summary model's live words for them; "Thinking" and its clock, the thought's newest
//!   words running past after them as its own row's do; else the newest step
//!   done ("Read retry.rs"). As Claude Desktop's does, it relabels in place while it is about
//!   the same step ("Preparing a command", then "Running cargo test"), and another step's words
//!   wait until its own have been up two seconds, so a step that came and went is passed over
//!   rather than flickering past (`work::hold_line`). A running shell command names itself on the
//!   line, sweeping a continuous accent wave across the words, its elapsed timer in the accent;
//!   its row, opened, does the same. The accent is only ever on what is live and on actions.
//! - A settled group's line names what it touched where that is short ("Read theme.rs and ran
//!   the test suite", `work::sentence`). With Step summaries on, the small model's own line
//!   replaces it once it comes ("Added a test and found the dev binary"), rising in lit by the
//!   accent ([`NAMED`]). Pictures read one after another are one row, "Read 3 images", their
//!   thumbnails along it and along the folded line, each opening the lightbox.
//! - A thought is the duck and "Thought for 12.3s ›"; live, the duck paddles, "Thinking" shines,
//!   its clock counts and its newest words run past beside it, version 2's stream. Opened, its
//!   words are plain grey text under the line in a body of capped height that scrolls inside,
//!   live too, following the newest words until the reader scrolls up.
//! - A turn folds all its work behind "Worked for 1m 12s ›" over its answer (`Item::Earlier`)
//!   as soon as its run finishes with one, or once the user has answered it. A run stopped,
//!   failed or cut off stays open until then, and so does a turn whose agents are still out.
//! - A call still being written says what is coming ("Writing the plan", "Editing a file"), never
//!   how many characters have come: a count reads as work the model is doing.
//! - Diffs, output and code are sheets: rounded, a hairline round the code's own ground. A
//!   reply's code adds a head naming its language, with a copy button.
//! - The reply is running text in the UI face, with inline code in mono: identifiers and
//!   expressions in the syntax keyword ink, source references (`file:line`) in the cooler title
//!   ink at base weight.
//!
//! Everything sits on the stage's glass; running text is ink alone, and the few grounds are the
//! theme's washes, never solid fills that would cut a hole in the picture.
//!
//! Draws [`Item`]s, one at a time, so the chat can hand them to GPUI's virtual list. Building
//! items from a conversation is `work.rs`; parsing replies is `markdown.rs`.

use std::{
    cell::RefCell,
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use gpui::{
    Animation, AnimationExt, AnyElement, App, Bounds, Element, ElementId, FontStyle, FontWeight, GlobalElementId,
    Hsla, InspectorElementId, LayoutId, Pixels, ShapedLine, SharedString, StrikethroughStyle, StyledText, TextRun,
    Transformation, UnderlineStyle, Window, div, font, prelude::*, px, radians, relative,
};

use crate::{
    icon::Icon,
    markdown::{self, Span},
    select::{BlockId, Join, Scope, SelectableText, Selection},
    tags::Tag,
    theme::Theme,
    typography::{MONO_FONT, Type, Typography, UI_FONT},
};

#[derive(Clone, Debug)]
pub enum Item {
    /// What the user sent. A slash command shows as `command`, with `text` (the prompt the model
    /// got) behind its name. `suggestion` captions a message that started a suggested task.
    /// `pictures` are the ones the user attached, under the bubble.
    Prompt {
        /// Which of the user's messages it is (from 0), as the session counts them.
        number: usize,
        text: SharedString,
        steered: bool,
        command: Option<CommandShown>,
        suggestion: Option<SharedString>,
        pictures: Vec<crate::pictures::Picture>,
        /// Attached text files sent with it, expandable to show the exact text the model got.
        files: Vec<AttachedFileShown>,
    },
    Work(Work),
    /// A turn the user has since answered, its work folded to one line ("Worked for 1m 12s")
    /// over its answer. Opened, its work follows the line as it was.
    Earlier { key: SharedString, label: SharedString, open: bool },
    /// A `git commit` call, lifted out of the work log as its own milestone row.
    Commit(crate::commit::CommitRow),
    /// A reply's prose. `live`: still streaming in, so its newest words are fresh ink. `images`
    /// are what the reply's pictures resolved to (`crate::pictures::ReplyImage`), which its
    /// `Pictures` blocks draw inline, where the model wrote them. `key` makes the figures' element
    /// ids the reply's own: block keys repeat from one reply to the next.
    /// `source` is the reply's text while it streams, which the transcript reveals a little at
    /// a time ([`Reveals`]); `None` once settled.
    Reply { key: SharedString, blocks: Rc<Vec<markdown::Block>>, images: Vec<crate::pictures::ReplyImage>, live: bool, source: Option<SharedString> },
    /// Facts about a finished turn: time, tokens.
    Footer(SharedString),
    Notice { text: SharedString, failed: bool },
    /// An automatic retry backoff wait in progress (gateway timeout, rate limit, dropped stream).
    Retrying(RetryBanner),
    /// A turn that failed (after exhausting auto-retries or on a non-retryable error), offering
    /// an inline Retry action when it is the latest turn and the chat is idle.
    Failed { key: SharedString, message: SharedString, can_retry: bool, indented: bool },
    /// A background task reported while the chat was idle: one log row on its own.
    News(WorkRow),
    /// A compaction boundary whose summary opens in place.
    Compacted(crate::compaction_card::CompactionCard),
    /// A proposed plan: the transcript's hero card.
    Plan(crate::plan_card::PlanCard),
    /// The files a settled turn edited or created, with inline diffs and a link to Changes.
    Changes(crate::changes_card::ChangesCard),
    /// The follow-ups a settled turn filed, under its answer.
    Suggestions(crate::suggestion::Tray),
    /// What a turn drew on a canvas, under its log.
    Canvas(crate::canvas_card::CanvasCard),
    // The Chat area's transcript (`chat_transcript`): a chat read as a messenger reads.
    /// A quiet time divider, by when the conversation resumed: its words are made when drawn.
    ChatDivider(u64),
    /// The duck and the agent's name over a reply.
    ChatSpeaker { live: bool },
    /// Some of a reply's prose; `copy` holds the words of a settled reply's last bubble.
    ChatBubble { key: SharedString, blocks: Rc<Vec<markdown::Block>>, images: Vec<crate::pictures::ReplyImage>, copy: Option<SharedString> },
    /// "Thought it over", folded.
    ChatThought { key: SharedString, text: SharedString, open: bool },
    /// What the agent did, as chips.
    ChatChips(Vec<crate::chat_transcript::Chip>),
    /// What the duck is up to while it works.
    ChatTyping(crate::chat_transcript::Mood),
    /// The files a settled reply wrote in the scratchpad, which show in the Finder.
    ChatFiles(Vec<crate::chat_transcript::ScratchFile>),
    /// The conversation was compacted here; clicking opens the summary.
    ChatTidied(crate::compaction_card::CompactionCard),
    /// A rewind just made, which Undo takes back until anything runs.
    Rewound { files: bool, canvas: bool, plan: bool },
}

/// An automatic retry in progress, drawn inline in the transcript so the user knows why the
/// response paused and can trigger the next attempt immediately if they wish.
#[derive(Clone, Debug)]
pub struct RetryBanner {
    pub key: SharedString,
    /// "Retrying in 3s" or "Retrying now…".
    pub headline: SharedString,
    /// "Retry 2 of 5".
    pub attempt: SharedString,
    /// What went wrong ("Gateway timeout", "The provider answered with HTTP 504: Gateway timeout").
    pub reason: SharedString,
    /// Progress through this backoff wait, `0.0..=1.0`.
    pub progress: f32,
    /// Still counting down (shows the "Retry now" button).
    pub waiting: bool,
    /// Indented to line up with Chat area bubbles.
    pub indented: bool,
}

impl RetryBanner {
    pub fn from_state(state: &crate::conversation::RetryState, key: &str, now: u64, indented: bool) -> Self {
        Self {
            key: format!("{key}-retry").into(),
            headline: state.headline(now).into(),
            attempt: format!("Retry {} of {}", state.retry, state.max_retries).into(),
            reason: state.reason.clone().into(),
            progress: state.progress(now),
            waiting: state.remaining_secs(now) > 0,
            indented,
        }
    }
}

/// A slash command as the user typed it.
#[derive(Clone, Debug)]
pub struct CommandShown {
    pub swarm: Option<crate::panes::agents::SwarmSummary>,
    /// `/pdf`.
    pub name: SharedString,
    pub args: SharedString,
    /// Toggles the prompt sent to the agent open beneath the bubble.
    pub key: SharedString,
    pub open: bool,
}

/// An attached text file on a user message, expandable to show the exact text the model received.
#[derive(Clone, Debug)]
pub struct AttachedFileShown {
    pub key: SharedString,
    pub name: SharedString,
    pub text: SharedString,
    pub lines: usize,
    pub open: bool,
}

/// One run of steps between the model's words: tool calls and the reasoning around them.
/// Settled, it folds to one sentence of what it did (`label`); live, to one line of what it is
/// doing (`doing`). Either opens to every row.
#[derive(Clone, Debug)]
pub struct Work {
    pub key: SharedString,
    /// "Working for 8s" while `live`, "Worked for 19s" after. Read by tests only: the composer
    /// asks `work::summary` itself.
    pub summary: SharedString,
    /// What it did, counted (`work::tally`).
    pub tally: SharedString,
    /// What a settled group says folded: "Read 3 files, edited a file and ran 2 commands"
    /// (`work::sentence`).
    pub label: SharedString,
    pub live: bool,
    /// What a live group's line says (`work::now_doing`, held long enough to read by
    /// `work::hold_line`); `None` once it settles.
    pub doing: Option<Doing>,
    /// The model is reasoning now: its last row is a thought still coming, before any reply.
    pub thinking: bool,
    pub open: bool,
    pub rows: Vec<WorkRow>,
    /// When the step-summary model's words for it arrived this session, so its line can show
    /// them coming in ([`NAMED`]): its settled summary, or while live, its live one.
    pub named: Option<std::time::Instant>,
    /// The lines its edits added and removed, shown on its folded line once it settles; `None`
    /// when its edits changed none (`work::edited_lines`).
    pub lines: Option<(u32, u32)>,
}

/// What a live group's line says it is doing (`work::doing`), Claude Desktop's way: never a bare
/// "Working" once there is a step to name.
#[derive(Clone, Debug, PartialEq)]
pub enum Doing {
    /// Before its first step: "Working".
    Starting,
    /// The step under way, in the present tense: "Reading retry.rs", "Preparing a command".
    /// A shell command (`command`) sweeps in the accent and its clock counts in it too.
    Step { words: SharedString, command: bool, clock: Option<SharedString> },
    /// The step-summary model's line for the work so far: "Found where Retry-After is parsed".
    Summary(SharedString),
    /// The model reasoning now: "Thinking" and its clock, counted from `started` (`at`: when the
    /// row was built, the time a scene shows). Held on the line past the thought's end
    /// (`work::hold_line`), `at` is when it ended and the clock stays there.
    Thinking { started: Option<u64>, at: u64 },
    /// Between steps: the newest finished one as its own line would say it ("Read retry.rs"),
    /// `failed` when it failed.
    Done { words: SharedString, failed: bool },
}

impl Work {
    /// A group of reasoning alone draws as its thoughts, with no sentence over them.
    pub fn only_thoughts(&self) -> bool {
        !self.rows.is_empty() && self.rows.iter().all(WorkRow::is_thought)
    }
}

#[derive(Clone, Debug)]
pub struct WorkRow {
    pub key: SharedString,
    pub verb: SharedString,
    pub target: Target,
    pub meta: Meta,
    pub detail: Option<Detail>,
    pub open: bool,
    /// A sub-agent's call: drawn as a row of its own, which opens the agent's pane.
    pub agent: Option<AgentLine>,
    /// What the call returned to look at (a screenshot), under the row.
    pub pictures: Vec<crate::pictures::Picture>,
}

/// A sub-agent as its row in the work log shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentLine {
    /// `a1`; empty while the call is still being written.
    pub id: SharedString,
    /// "Explore", or "Copy" for one started from the conversation.
    pub role: SharedString,
    /// What it was asked to do, in the parent's few words.
    pub task: SharedString,
    pub state: AgentState,
    /// Its latest step and its counts: "Reading theme.rs · 12 tools · 31k tokens · 0:48".
    pub words: SharedString,
    /// Rounds after the first: "round 2".
    pub round: u32,
    /// In a Team, which model it runs on: the lead's or the crew's. `None` outside a Team.
    pub tier: Option<wack_core::agents::Tier>,
    /// The files its brief gave it, short: "retry.rs, http.rs +2". Empty when none were named.
    pub files: SharedString,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentState {
    Queued,
    Working,
    /// Working, and the parent carried on: it reports later.
    Background,
    Done,
    Failed,
    Stopped,
    Interrupted,
}

impl AgentState {
    pub fn working(self) -> bool {
        matches!(self, AgentState::Queued | AgentState::Working | AgentState::Background)
    }
}

impl WorkRow {
    pub fn is_thought(&self) -> bool {
        matches!(self.target, Target::Thought(_) | Target::Stream(_))
    }

    /// Pictures read from files show as thumbnails along the row; what other steps returned to
    /// look at (a browser's or the Mac's screenshot) shows under it, larger.
    pub fn inline_pictures(&self) -> bool {
        self.verb.as_ref() == "Read" && !self.pictures.is_empty()
    }
}

#[derive(Clone, Debug)]
pub enum Target {
    /// A path or a command, in mono.
    Code(SharedString),
    /// A file the step acted on, already classified against the project (`work::classify_path`):
    /// `full` is project-relative inside it, or as written outside; `name` is what the row
    /// shows; `folder` is the faint tail, present only outside the project, on a basename
    /// collision, or for a generic name (`mod.rs`) — never for an ordinary project file.
    Path { full: SharedString, name: SharedString, folder: Option<SharedString>, outside: bool },
    /// Words: a search, what a call does.
    Words(SharedString),
    /// What the model said between steps, shown whole: its text, and that parsed as Markdown.
    Note(SharedString, Rc<Vec<markdown::Block>>),
    /// A settled thought: its first line, after "Thought for 12s".
    Thought(SharedString),
    /// A thought still coming: the newest of it, flattened to one line that runs into a caret.
    Stream(SharedString),
}

#[derive(Clone, Debug)]
pub enum Meta {
    None,
    Note(SharedString),
    /// Something that ended well, in the success colour: a background build that passed.
    Success(SharedString),
    Lines { added: u32, removed: u32 },
    Failed(SharedString),
    Running,
    /// Running, for this long: "12s".
    Clock(SharedString),
    /// A thought under way since `started` (milliseconds since 1970): its clock counts tenths
    /// as it is drawn (`thinking_clock`), so it moves smoothly between the chat's rebuilds.
    /// `at` is when the row was built, the time a scene shows.
    Thinking { started: u64, at: u64 },
}

impl Meta {
    pub fn running(&self) -> bool {
        matches!(self, Meta::Running | Meta::Clock(_) | Meta::Thinking { .. })
    }
}

/// A live thought's time: now, in a live chat; when the row was built, in a scene.
fn thinking_clock(started: u64, at: u64, handlers: &Handlers) -> SharedString {
    let now = if handlers.clock { crate::chat::now_millis().max(at) } else { at };
    crate::work::thought_time(now.saturating_sub(started)).into()
}

#[derive(Clone, Debug)]
pub enum Detail {
    Diff(Diff),
    /// What a read returned, numbered as it was read, in a sheet that scrolls.
    File(Vec<DiffLine>),
    /// A command's output or a tool's error, in mono.
    Output(SharedString),
    /// Words, plain.
    Text(SharedString),
    /// Words the model or an agent wrote in Markdown (a report, a note, a skill), drawn as such.
    Markdown(Rc<Vec<markdown::Block>>),
    /// A thought, in a body of capped height: the newest of it while `live` (pinned to its
    /// end), all of it once settled (scrolling inside the body). `blocks` is `text` parsed.
    Thought { text: SharedString, blocks: Rc<Vec<markdown::Block>>, live: bool },
    /// What the agent asked, with the user's picks.
    Asked(Vec<crate::question::Asked>),
    /// Results returned by `web_search`: monograms, clickable titles, domains, dates, and snippets.
    WebSearch(Rc<crate::web_detail::WebSearchDetail>),
    /// Preview snippet of a page read by `web_fetch`.
    Fetched(Rc<crate::web_detail::WebFetchDetail>),
}

#[derive(Clone, Debug)]
pub struct Diff {
    pub path: SharedString,
    pub lines: Vec<DiffLine>,
    pub added: usize,
    pub removed: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: LineKind,
    pub number: Option<u32>,
    pub text: SharedString,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineKind {
    Context,
    Added,
    Removed,
    /// A break between separate changes, or a note that lines were left out.
    Gap,
}

pub type Handler<T> = Rc<dyn Fn(T, &mut Window, &mut App)>;

/// What clicking does, supplied by the chat that owns the transcript.
#[derive(Clone)]
pub struct Handlers {
    /// Opens or closes a work log or a row, by key.
    pub toggle: Handler<SharedString>,
    /// Opens a link from a reply.
    pub open_link: Handler<String>,
    /// Reduce Motion is on: what would loop holds still.
    pub still: bool,
    /// What the user's messages offer, and the one being edited or asked about.
    pub prompts: crate::rewind::Prompts,
    /// A live chat: clocks read the time as they are drawn. A scene's keep the time its items
    /// were built with.
    pub clock: bool,
    /// When each group or row was last opened or closed, by key, so it can move as it does.
    pub folds: Rc<HashMap<String, Fold>>,
    /// Where each opened thought is scrolled, and whether it follows its newest words.
    pub follows: Follows,
    /// How much of each streaming reply has been shown (`Reveals`).
    pub reveals: Reveals,
    /// Window-wide text selection state.
    pub selection: Selection,
    /// Which scrollable surface owns these items (`Transcript`, `Agents`, …).
    pub scope: Scope,
    /// Deterministic reading-order index of the item currently being rendered.
    pub(crate) item_index: usize,
    /// Sequential sub-block counter within `item_index`.
    pub(crate) sub_index: Rc<std::cell::Cell<usize>>,
}

impl Handlers {
    /// Clicks that do nothing: for scenes.
    pub fn inert() -> Self {
        Self {
            toggle: Rc::new(|_, _, _| {}),
            open_link: Rc::new(|_, _, _| {}),
            still: false,
            prompts: Default::default(),
            clock: false,
            folds: Default::default(),
            follows: Default::default(),
            reveals: Default::default(),
            selection: Selection::new(),
            scope: Scope::Transcript,
            item_index: 0,
            sub_index: Rc::new(std::cell::Cell::new(0)),
        }
    }

    /// Binds these handlers to a shared text selection surface.
    pub fn with_selection(self, selection: Selection, scope: Scope) -> Self {
        Self { selection, scope, ..self }
    }

    /// Clones these handlers for transcript item `index`, resetting the per-item sub-block
    /// counter so reading-order [`BlockId`]s stay stable across redraws and virtual list scrolling.
    pub fn for_item(&self, index: usize) -> Self {
        Self {
            item_index: index,
            sub_index: Rc::new(std::cell::Cell::new(0)),
            ..self.clone()
        }
    }

    pub(crate) fn next_block(&self) -> BlockId {
        let sub = self.sub_index.get();
        self.sub_index.set(sub + 1);
        BlockId(self.item_index, sub)
    }

    pub(crate) fn selectable_plain(&self, text: impl Into<SharedString>, join: Join, theme: &Theme) -> AnyElement {
        let text: SharedString = text.into();
        if text.is_empty() {
            return text.into_any_element();
        }
        SelectableText::plain(self.next_block(), self.scope, self.selection.clone(), text, join, theme.selection).into_any_element()
    }

    /// `key` was opened or closed a moment ago, so it is still moving. Never with Reduce Motion.
    pub(crate) fn folding(&self, key: &str) -> Option<Fold> {
        if self.still {
            return None;
        }
        self.folds.get(key).copied().filter(|fold| fold.at.elapsed() < FOLD + FOLD_SLACK)
    }
}

/// Each opened thought's scroll, by its row's key, kept by the chat so it outlives a redraw: a
/// thought still coming follows its newest words until the reader scrolls up, and follows again
/// once they are back at its end.
#[derive(Clone, Default)]
pub struct Follows(Rc<std::cell::RefCell<HashMap<SharedString, Follow>>>);

/// A thought body's scroll, and whether it follows its newest words.
type Follow = (gpui::ScrollHandle, Rc<std::cell::Cell<bool>>);

impl Follows {
    /// The scroll for `key`'s body, and whether it follows; a new one follows.
    pub(crate) fn of(&self, key: &SharedString) -> Follow {
        self.0.borrow_mut().entry(key.clone()).or_insert_with(|| (gpui::ScrollHandle::new(), Rc::new(std::cell::Cell::new(true)))).clone()
    }
}

/// How much of each streaming reply the transcript has shown, by its key, kept by the chat so it
/// outlives a redraw. Text arrives from the model in bursts; shown as it arrives it jumps a line
/// at a time. Instead the reply is revealed a few characters a frame, faster the further behind
/// it is (version 2's `useSmoothText`: a sixth of what is waiting each frame, at least 2, at most
/// 64), so it flows in at the pace the model writes. Its newest words arrive as fresh ink
/// (`freshen`), which settles into plain ink soon after the reveal stops, so a pause never
/// leaves the latest words faint.
#[derive(Clone, Default)]
pub struct Reveals(Rc<std::cell::RefCell<HashMap<SharedString, Reveal>>>);

struct Reveal {
    /// Bytes of the source shown, on a character boundary.
    shown: usize,
    /// When the reveal last stepped, and when it last showed more.
    stepped: Instant,
    grew: Instant,
    /// The shown text parsed incrementally across completed paragraph/block boundaries.
    parsed: crate::work::IncrementalMarkdown,
}

/// How long the newest words take to settle into plain ink once no more come.
const FRESH_SETTLE: Duration = Duration::from_millis(450);
/// One frame of the reveal's pace (aligned with `chat.rs`'s 33 ms `EVENT_PACE` so streaming
/// reveals smoothly at ~30 Hz without spinning `CVDisplayLink` at 60/120 Hz).
const REVEAL_STEP_MS: u64 = 33;
const REVEAL_FRAME: f32 = 1. / 60.;

/// How far `shown` (bytes) of `source` reveals after `frames` frames: `backlog / 6` characters a
/// frame, between 2 and 64. Always lands on a character boundary.
pub(crate) fn reveal_step(source: &str, shown: usize, frames: u32) -> usize {
    let mut at = shown.min(source.len());
    while !source.is_char_boundary(at) {
        at -= 1;
    }
    for _ in 0..frames {
        let waiting = source[at..].chars().count();
        if waiting == 0 {
            break;
        }
        let step = waiting.div_ceil(6).clamp(2, 64).min(waiting);
        at += source[at..].char_indices().nth(step).map_or(source.len() - at, |(offset, _)| offset);
    }
    at
}

impl Reveals {
    /// The blocks of `source` to draw now for the reply `key`, how fresh its newest words are
    /// (1 just arrived, 0 settled), and whether it is still moving (more frames are wanted). A
    /// reply first seen mid-stream shows what has come at once.
    fn step(&self, key: &SharedString, source: &SharedString) -> (Rc<Vec<markdown::Block>>, f32, bool) {
        let now = Instant::now();
        let mut map = self.0.borrow_mut();
        let reveal = map.entry(key.clone()).or_insert_with(|| Reveal {
            shown: source.len(),
            stepped: now,
            grew: now - FRESH_SETTLE,
            parsed: crate::work::IncrementalMarkdown::new(source),
        });
        if reveal.shown > source.len() || !source.is_char_boundary(reveal.shown) {
            // The text was replaced, not added to: start over at the same place, or its end.
            reveal.shown = reveal.shown.min(source.len());
        }
        let frames = (now.duration_since(reveal.stepped).as_secs_f32() / REVEAL_FRAME).round().clamp(0., 8.) as u32;
        let before = reveal.shown;
        if frames > 0 {
            reveal.shown = reveal_step(source, reveal.shown, frames);
            reveal.stepped = now;
        }
        let blocks = if reveal.shown != before {
            reveal.grew = now;
            reveal.parsed.update(&source[..reveal.shown])
        } else {
            reveal.parsed.blocks()
        };
        let fresh = 1. - (now.duration_since(reveal.grew).as_secs_f32() / FRESH_SETTLE.as_secs_f32()).clamp(0., 1.);
        let moving = reveal.shown < source.len() || fresh > 0.;
        (blocks, fresh, moving)
    }

    /// Snaps the reveal straight to `source`'s current end with settled ink (used when the window
    /// is unfocused so streaming text stays up to date with zero extra smooth-reveal wakeups).
    fn snap(&self, key: &SharedString, source: &SharedString) -> Rc<Vec<markdown::Block>> {
        let now = Instant::now();
        let mut map = self.0.borrow_mut();
        let reveal = map.entry(key.clone()).or_insert_with(|| Reveal {
            shown: source.len(),
            stepped: now,
            grew: now - FRESH_SETTLE,
            parsed: crate::work::IncrementalMarkdown::new(source),
        });
        reveal.shown = source.len();
        reveal.stepped = now;
        reveal.grew = now - FRESH_SETTLE;
        reveal.parsed.update(source)
    }

    /// A reply that settled: what it showed is no longer needed.
    fn forget(&self, key: &SharedString) {
        if let Ok(mut map) = self.0.try_borrow_mut() {
            map.remove(key);
        }
    }
}

/// A group or row just opened or closed: when, and which toggle it was, so each plays afresh.
#[derive(Clone, Copy, Debug)]
pub struct Fold {
    pub at: Instant,
    pub count: u64,
}

/// How long a group or row takes to open or close.
pub const FOLD: Duration = Duration::from_millis(300);
/// How long after that a toggle still counts as moving: the first frame can come a little late.
const FOLD_SLACK: Duration = Duration::from_millis(150);

/// A slash command's bubble: its name in the accent (a button that shows the prompt the agent
/// got), then what was typed after it.
fn command_bubble(bubble: gpui::Div, command: &CommandShown, theme: &Theme, handlers: &Handlers) -> gpui::Div {
    let toggle = handlers.toggle.clone();
    let key = command.key.clone();
    bubble.flex().flex_wrap().items_baseline().gap(px(6.)).child(
        div()
            .id(ElementId::Name(format!("{}-name", command.key).into()))
            .flex_none()
            .typography(Type::Prompt)
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme.accent_text)
            .hover(|name| name.underline())
            .cursor_pointer()
            .tooltip(crate::tooltip::tip(if command.open { "Hide the prompt sent to the agent" } else { "Show the prompt sent to the agent" }))
            .on_click(move |_, window, cx| toggle(key.clone(), window, cx))
            .child(command.name.clone())
            .tag("command-name"),
    )
    .when(!command.args.is_empty(), |bubble| {
        bubble.child(div().flex_none().text_color(theme.text_faint).child("·"))
            .child(div().min_w_0().max_w_full().child(prompt_text(&command.args, theme, handlers)))
    })
}

/// A user message's words, with path-like and quoted `@` mentions as version 2 drew them: in
/// mono, in the accent, on a soft accent ground with a hairline round it.
fn prompt_text(text: &SharedString, theme: &Theme, handlers: &Handlers) -> AnyElement {
    let segments = wack_core::files::split_mentions(text);
    if !segments.iter().any(|segment| segment.mention) {
        return handlers.selectable_plain(text.clone(), Join::Paragraph, theme);
    }
    let mut grounds = Vec::new();
    let mut shown = String::with_capacity(text.len() + 16);
    let mut runs: Vec<TextRun> = Vec::new();
    for segment in segments {
        let start = shown.len();
        if segment.mention {
            // Padded inside its ground by a thin space at each end, as version 2's token was.
            shown.push_str(crate::grounds::PAD);
            shown.push_str(segment.text);
            shown.push_str(crate::grounds::PAD);
            grounds.push(mention_ground(start..shown.len(), theme));
        } else {
            shown.push_str(segment.text);
        }
        runs.push(TextRun {
            len: shown.len() - start,
            font: font(if segment.mention { MONO_FONT } else { Type::Prompt.style().family }),
            color: if segment.mention { theme.accent_text } else { theme.text },
            background_color: None,
            underline: None,
            strikethrough: None,
        });
    }
    let shown = SharedString::from(shown);
    let styled = StyledText::new(shown.clone()).with_runs(runs);
    SelectableText::styled(handlers.next_block(), handlers.scope, handlers.selection.clone(), shown, styled, Join::Paragraph, theme.selection)
        .with_grounds(grounds, Type::Prompt.style().size)
        .into_any_element()
}

/// An `@` mention's ground: the accent, faint, edged a little stronger. Shared with the composer.
pub fn mention_ground(range: std::ops::Range<usize>, theme: &Theme) -> crate::grounds::Ground {
    crate::grounds::Ground { range, colour: theme.accent_wash, edge: Some(Hsla { a: theme.accent_line.a * 0.6, ..theme.accent_line }) }
}

/// The prompt a slash command sent, opened beneath its bubble.
fn sent_prompt(key: &SharedString, text: &SharedString, theme: &Theme, handlers: &Handlers) -> impl IntoElement {
    let copied = text.clone();
    div()
        .max_w(relative(BUBBLE_SHARE))
        .w_full()
        .flex()
        .flex_col()
        .gap(px(6.))
        .p(px(12.))
        .rounded(px(12.))
        .bg(theme.surface)
        .border_1()
        .border_color(theme.border)
        .child(
            div()
                .flex()
                .items_center()
                .child(div().flex_1().typography(Type::Label).text_color(theme.text_dim).child("Prompt sent to the agent"))
                .child(crate::copy::CopyButton::new(format!("{key}-prompt"), copied, "Copy prompt", "copy-prompt")),
        )
        .child(
            div()
                .id(ElementId::Name(format!("{key}-text").into()))
                .max_h(px(SENT_PROMPT_MAX))
                .overflow_y_scroll()
                .typography(Type::StepMono)
                .text_color(theme.text_soft)
                .child(handlers.selectable_plain(text.clone(), Join::Paragraph, theme)),
        )
        .tag("command-prompt")
}

/// A long skill scrolls inside its box.
const SENT_PROMPT_MAX: f32 = 320.;

/// Space above `item`, given the item before it.
fn gap_above(item: &Item, previous: Option<&Item>) -> f32 {
    if let Some(gap) = crate::chat_transcript::gap_above(item, previous) {
        return gap;
    }
    match (previous, item) {
        (None, _) => 0.,
        (_, Item::Prompt { steered: true, .. }) => 24.,
        (_, Item::Prompt { .. }) => 40.,
        (_, Item::Footer(_)) => 12.,
        (_, Item::Changes(_)) => 16.,
        (_, Item::Suggestions(_)) => 14.,
        (_, Item::Canvas(_)) => 12.,
        (Some(Item::Commit(_)), Item::Commit(_)) => 6.,
        (Some(Item::Work(_)), Item::Commit(_)) => 8.,
        (Some(Item::Commit(_)), Item::Work(_)) => 8.,
        (Some(Item::Work(_)), Item::Work(_)) => 6.,
        (Some(Item::Earlier { .. }), Item::Reply { .. }) => 10.,
        (Some(Item::Earlier { .. }), _) => 6.,
        (Some(Item::Work(_)), Item::Compacted(_)) => 12.,
        (Some(Item::Compacted(_)), Item::Work(_)) => 12.,
        // Under the row of actions every message keeps.
        (Some(Item::Prompt { .. }), _) => 2.,
        (_, Item::Rewound { .. }) => 20.,
        // A line about the work sits close to the words around it.
        (Some(Item::Reply { .. }), Item::Work(_)) => 12.,
        (Some(Item::Work(_)), Item::Reply { .. }) => 10.,
        _ => 16.,
    }
}

/// One transcript item, with the space it keeps from the one before.
pub fn item(item: &Item, previous: Option<&Item>, theme: &Theme, handlers: &Handlers) -> AnyElement {
    if let Some(body) = crate::chat_transcript::item(item, theme, handlers, handlers.still) {
        return div().pt(px(gap_above(item, previous))).child(body).into_any_element();
    }
    let body = match item {
        Item::Prompt { number, text, steered, command, suggestion, pictures, files } => {
            let number = *number;
            let editing = handlers.prompts.editing.as_ref().filter(|(editing, _)| *editing == number).map(|(_, field)| field);
            let card = handlers.prompts.card.as_ref().filter(|card| card.number == number);
            let group = SharedString::from(format!("prompt-{number}"));
            let copy: SharedString = match command {
                Some(command) if command.args.is_empty() => command.name.clone(),
                Some(command) => format!("{} {}", command.name, command.args).into(),
                None => text.clone(),
            };
            let bubble = div()
                .max_w(relative(BUBBLE_SHARE))
                .px(px(16.))
                .py(px(10.))
                .rounded(px(BUBBLE_RADIUS))
                .bg(theme.hover)
                .border_1()
                .border_color(theme.border)
                .typography(Type::Prompt)
                .text_color(theme.text);
            let bubble = match (editing, command) {
                (Some(field), _) => crate::rewind::editor(field, BUBBLE_SHARE, theme),
                (None, None) => bubble.child(prompt_text(text, theme, handlers)).into_any_element(),
                (None, Some(command)) => command_bubble(bubble, command, theme, handlers).into_any_element(),
            };
            div()
                .id(ElementId::NamedInteger("prompt".into(), number as u64))
                .group(group.clone())
                .flex()
                .flex_col()
                .items_end()
                .gap(px(4.))
                .when(handlers.prompts.chat, |prompt| {
                    prompt.on_mouse_down(gpui::MouseButton::Right, move |event, window, cx| {
                        cx.stop_propagation();
                        window.dispatch_action(Box::new(crate::actions::OpenPromptMenu { number, position: event.position }), cx);
                    })
                })
                .when(*steered, |prompt| {
                    prompt.child(div().pr(px(6.)).typography(Type::Meta).text_color(theme.text_faint).child("Sent while working"))
                })
                .when(!pictures.is_empty(), |prompt| {
                    prompt.child(crate::pictures::Strip { pictures: pictures.clone(), key: format!("prompt-{}", pictures[0].key).into(), align_end: true })
                })
                .when(!files.is_empty(), |prompt| {
                    prompt.child(
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .items_end()
                            .gap(px(6.))
                            .children(files.iter().map(|file| file_chip(file, theme, handlers))),
                    )
                })
                .when(!text.is_empty() || command.is_some() || editing.is_some(), |prompt| prompt.child(bubble))
                .when_some(suggestion.as_ref(), |prompt, caption| {
                    prompt.child(
                        div()
                            .pr(px(6.))
                            .flex()
                            .items_center()
                            .gap(px(5.))
                            .typography(Type::Meta)
                            .text_color(theme.text_dim)
                            .child(Icon::Bulb.view(px(11.), theme.accent_text))
                            .child(caption.clone()),
                    )
                })
                .when_some(command.as_ref().filter(|command| command.open), |prompt, command| {
                    prompt.child(sent_prompt(&command.key, text, theme, handlers))
                })
                .map(|prompt| match card {
                    Some(card) => prompt.child(crate::rewind::card(card, theme)),
                    // The editor's own buttons stand where the actions would.
                    None if editing.is_some() => prompt.child(div().h(px(10.))),
                    None => prompt.child(crate::rewind::actions(number, copy, &handlers.prompts, group, theme)),
                })
                .when_some(command.as_ref().and_then(|c| c.swarm.as_ref()), |prompt, swarm| {
                    prompt.child(swarm.card(theme, handlers.still))
                })
                .tag("prompt")
                .into_any_element()
        }
        Item::Rewound { files, canvas, plan } => crate::rewind::rewound(*files, *canvas, *plan, theme),
        Item::Work(work) => work_log(work, theme, handlers),
        Item::Earlier { key, label, open } => fold_line(key, label, *open, theme, handlers),
        Item::Commit(commit) => crate::commit::view(commit, theme, handlers),
        Item::Reply { key, blocks, images, live, source } => match source.as_ref().filter(|_| *live && !handlers.still) {
            Some(source) => LiveReply {
                key: key.clone(),
                source: source.clone(),
                images: images.clone(),
                theme: theme.clone(),
                handlers: handlers.clone(),
            }
            .into_any_element(),
            None => {
                handlers.reveals.forget(key);
                reply_inked(key, blocks, images, 0., theme, handlers).into_any_element()
            }
        },
        Item::Plan(card) => crate::plan_card::plan_card(card, theme).into_any_element(),
        Item::Changes(card) => crate::changes_card::view(card, theme, handlers).into_any_element(),
        Item::Suggestions(tray) => crate::suggestion::tray(tray, theme, handlers).into_any_element(),
        Item::Canvas(card) => crate::canvas_card::view(card, theme).into_any_element(),
        Item::Footer(text) => div().typography(Type::Meta).text_color(theme.text_faint).child(text.clone()).into_any_element(),
        Item::Notice { text, failed } => div()
            .typography(Type::Step)
            .text_color(if *failed { theme.danger } else { theme.text_dim })
            .child(handlers.selectable_plain(text.clone(), Join::Paragraph, theme))
            .into_any_element(),
        Item::Retrying(banner) => retry_banner(banner, theme, handlers),
        Item::Failed { key, message, can_retry, indented } => failed_banner(key, message, *can_retry, *indented, theme, handlers),
        Item::News(row) => log_row(row, false, theme, handlers),
        // Drawn above by `chat_transcript::item`.
        Item::ChatDivider(_)
        | Item::ChatSpeaker { .. }
        | Item::ChatBubble { .. }
        | Item::ChatThought { .. }
        | Item::ChatChips(_)
        | Item::ChatTyping(_)
        | Item::ChatFiles(_)
        | Item::ChatTidied(_) => div().into_any_element(),
        Item::Compacted(card) => crate::compaction_card::view(card, theme, handlers),
    };
    div().pt(px(gap_above(item, previous))).child(body).into_any_element()
}

/// The room a thought's clock keeps.
const CLOCK_WIDTH: f32 = 34.;

/// The most of the column a prompt's bubble takes, and its corners.
const BUBBLE_SHARE: f32 = 0.78;
const BUBBLE_RADIUS: f32 = 20.;
/// An agent row's duck, and the space after a mark or between a row's parts.
const GLYPH: f32 = 14.;
const GLYPH_GAP: f32 = 8.;
/// A space in the UI face at its size: between a verb and the words that finish its phrase.
const WORD_SPACE: f32 = 3.5;
/// How far an opened group's rows sit in from its line.
const INDENT: f32 = 20.;
/// A line about the work, and a row under an opened one.
const LINE: f32 = 24.;
const ROW: f32 = 27.;
/// An openable line's hover ground reaches this far past its words, without moving them.
const HOVER_PAD: f32 = 6.;

/// A group of steps, folded to its one line until opened, Claude Desktop's way. Settled, the line
/// is what it did ("Read 3 files and ran a command"); live, what it is doing now ([`Doing`]).
/// Opened, every row hangs under it, indented. Reasoning alone is just its thoughts, flush with
/// the words around them.
fn work_log(work: &Work, theme: &Theme, handlers: &Handlers) -> AnyElement {
    if work.live && work.rows.is_empty() {
        return starting(work, theme, handlers);
    }
    if work.only_thoughts() {
        return div()
            .flex()
            .flex_col()
            .children(work.rows.iter().map(|row| thought_line(row, work.live, Type::WorkLine, theme, handlers)))
            .into_any_element();
    }
    let head = if let (true, Some(doing)) = (work.live, &work.doing) {
        Some(live_line(work, doing, theme, handlers))
    } else if work.label.is_empty() {
        None
    } else {
        // Pictures the group read show along its folded line too, so they are a click away.
        let pictures: Vec<crate::pictures::Picture> = if work.open {
            Vec::new()
        } else {
            work.rows.iter().filter(|row| row.inline_pictures()).flat_map(|row| row.pictures.iter().cloned()).collect()
        };
        let named = work.named.filter(|at| at.elapsed() < NAMED && !handlers.still);
        Some(fold_line_with(&work.key, &work.label, work.open, LineExtras { pictures, named, lines: work.lines }, theme, handlers))
    };
    let indented = head.is_some();
    // Its rows are drawn while it is open, and while it folds shut.
    let body = (work.open || head_less(work) || handlers.folding(&work.key).is_some()).then(|| {
        div()
            .flex()
            .flex_col()
            .when(indented, |rows| rows.pl(px(INDENT)))
            .children(work.rows.iter().map(|row| log_row(row, work.live, theme, handlers)))
            .into_any_element()
    });
    let body = match body {
        Some(rows) if head_less(work) => Some(rows),
        Some(rows) => unfolding(rows, &work.key, work.open, rows_height(&work.rows), handlers),
        None => None,
    };
    div().flex().flex_col().children(head).children(body).into_any_element()
}

/// What a line opens to, under it. Just toggled, it grows open or folds shut: its height eases
/// between nothing and `height` as it fades in or out. `height` is an estimate: anything past it
/// shows as the opening ends. Closed and still, nothing.
pub(crate) fn unfolding(body: AnyElement, key: &SharedString, open: bool, height: f32, handlers: &Handlers) -> Option<AnyElement> {
    let Some(fold) = handlers.folding(key) else {
        return open.then_some(body);
    };
    let id = ElementId::NamedInteger(format!("{key}-fold").into(), fold.count);
    let element = div().overflow_hidden().child(body).with_animation(id, Animation::new(FOLD).with_easing(crate::motion::spring), move |frame, t| {
        let shown = if open { t } else { 1. - t };
        if open && t >= 1. {
            frame
        } else {
            frame.max_h(px(height * shown)).opacity(shown)
        }
    });
    Some(element.into_any_element())
}

/// A line's chevron: pointing on when shut, down when open, turning between them as it is
/// toggled.
pub(crate) fn chevron(key: &SharedString, open: bool, colour: Hsla, handlers: &Handlers) -> AnyElement {
    chevron_sized(key, open, colour, 11., handlers)
}

/// A group's line's chevron, a touch larger to sit with its larger words.
const LINE_CHEVRON: f32 = 12.;

/// [`chevron`], `size` points across.
fn chevron_sized(key: &SharedString, open: bool, colour: Hsla, size: f32, handlers: &Handlers) -> AnyElement {
    let quarter = std::f32::consts::FRAC_PI_2;
    let icon = Icon::ChevronRight.view(px(size), colour);
    let turned = match handlers.folding(key) {
        None => icon.with_transformation(Transformation::rotate(radians(if open { quarter } else { 0. }))).into_any_element(),
        Some(fold) => icon
            .with_animation(ElementId::NamedInteger(format!("{key}-turn").into(), fold.count), Animation::new(FOLD).with_easing(crate::motion::spring), move |icon, t| {
                icon.with_transformation(Transformation::rotate(radians(quarter * if open { t } else { 1. - t })))
            })
            .into_any_element(),
    };
    div().flex_none().child(turned).into_any_element()
}

/// About how tall `rows` stand, for their opening: a line each, an opened row's sheet, an
/// agent's lines of words, a row's pictures.
fn rows_height(rows: &[WorkRow]) -> f32 {
    let mut height = 0.;
    for row in rows {
        height += if row.agent.is_some() {
            ROW + 33.
        } else if row.is_thought() {
            LINE
        } else if let Target::Note(text, _) = &row.target {
            12. + 18. * (text.len() as f32 / 90.).ceil().max(1.)
        } else {
            ROW
        };
        if !row.pictures.is_empty() && !row.inline_pictures() {
            height += 128.;
        }
        if row.open {
            height += row.detail.as_ref().map_or(0., detail_height);
        }
    }
    height
}

/// About how tall an opened row's detail stands, with the space round it.
fn detail_height(detail: &Detail) -> f32 {
    let lines = |text: &str| text.lines().count().max(1) as f32;
    let wrapped = |text: &str| (text.len() as f32 / 90.).ceil().max(1.) + text.matches("\n\n").count() as f32;
    12. + match detail {
        Detail::Diff(diff) => (diff.lines.len() as f32 * 20. + 14.).min(422.),
        Detail::File(lines) => (lines.len() as f32 * 20. + 14.).min(FILE_SHEET + 2.),
        Detail::Output(text) => (lines(text) * 20. + 22.).min(322.),
        Detail::Thought { text, .. } => (wrapped(text) * 18.).min(THOUGHT_BODY),
        Detail::Text(text) => wrapped(text) * 18.,
        Detail::Markdown(blocks) => (blocks.len() as f32 * 30.).min(MARKDOWN_SHEET + 24.),
        Detail::Asked(asked) => asked.len() as f32 * 64.,
        Detail::WebSearch(search) => crate::web_detail::search_height(search),
        Detail::Fetched(fetched) => crate::web_detail::fetch_height(fetched),
    }
}

/// A settled group with nothing countable to name (only notes or events) shows its rows bare.
fn head_less(work: &Work) -> bool {
    !work.live && work.label.is_empty()
}

/// A settled group's line, or an earlier turn's: what it did, grey, the chevron after the words.
fn fold_line(key: &SharedString, label: &SharedString, open: bool, theme: &Theme, handlers: &Handlers) -> AnyElement {
    fold_line_with(key, label, open, LineExtras::default(), theme, handlers)
}

/// What a settled group's line carries after its words.
#[derive(Default)]
struct LineExtras {
    /// Pictures it read, as thumbnails.
    pictures: Vec<crate::pictures::Picture>,
    /// When its words were named a moment ago, so they come in.
    named: Option<std::time::Instant>,
    /// The lines its edits added and removed.
    lines: Option<(u32, u32)>,
}

/// Lines added and removed, "+12 −3", in the diff's fixed colours: only the sides that moved, so
/// a new file is "+12", not "+12 −0". Nothing when neither did.
fn line_counts(added: u32, removed: u32, style: Type, theme: &Theme) -> Option<AnyElement> {
    (added > 0 || removed > 0).then(|| {
        div()
            .flex_none()
            .flex()
            .gap(px(5.))
            .typography(style)
            .when(added > 0, |lines| lines.child(div().text_color(theme.diff_added).child(format!("+{added}"))))
            .when(removed > 0, |lines| lines.child(div().text_color(theme.diff_removed).child(format!("−{removed}"))))
            .into_any_element()
    })
}

/// How long a group's new summary takes to come in.
pub const NAMED: Duration = Duration::from_millis(700);

/// A summary coming in: it rises into place from a touch below and fades up, lit in the accent
/// at first and settling to the line's own colour.
fn named_label(key: &SharedString, label: &SharedString, theme: &Theme) -> AnyElement {
    let (from, to) = (theme.accent_text, theme.text_dim);
    div()
        .min_w_0()
        .truncate()
        .child(label.clone())
        .with_animation(SharedString::from(format!("{key}-named")), Animation::new(NAMED).with_easing(gpui::ease_out_quint()), move |label, t| {
            // The accent fades off the line's own colour, so the end is exactly the line at rest.
            let lit = to.blend(Hsla { a: from.a * 0.8 * (1. - t), ..from });
            label.opacity(0.15 + 0.85 * t).relative().top(px(4. * (1. - t))).text_color(lit)
        })
        .into_any_element()
}

/// Flattens line breaks onto one line: GPUI honours hard `\n` breaks even under `.truncate()`,
/// so a multi-line string inside a fixed-height row would grow vertically and overlap its
/// neighbours.
fn single_line(text: &SharedString) -> SharedString {
    if !text.contains(crate::work::LINE_BREAKS) {
        return text.clone();
    }
    text.split_whitespace().collect::<Vec<_>>().join(" ").into()
}

/// [`fold_line`], with what [`LineExtras`] carries after the words: the thumbnails of the
/// pictures it read and the lines its edits changed. Its words come in when they were named a
/// moment ago.
fn fold_line_with(key: &SharedString, label: &SharedString, open: bool, extras: LineExtras, theme: &Theme, handlers: &Handlers) -> AnyElement {
    let LineExtras { pictures, named, lines } = extras;
    let label = single_line(label);
    let thumbs = (!pictures.is_empty()).then(|| crate::pictures::Thumbs { pictures, key: format!("{key}-line-thumbs").into() });
    let counts = lines.and_then(|(added, removed)| line_counts(added, removed, Type::WorkLine, theme));
    let words = match named {
        Some(_) => named_label(key, &label, theme),
        None => div().min_w_0().truncate().child(label).into_any_element(),
    };
    let toggle = handlers.toggle.clone();
    let id = key.clone();
    let key_for_chevron = key.clone();
    let key = key.clone();
    let (hover, bright) = (theme.hover, theme.text);
    div()
        .flex()
        .child(
            div()
                .id(id)
                .h(px(LINE))
                .min_w_0()
                .ml(px(-HOVER_PAD))
                .px(px(HOVER_PAD))
                .flex()
                .items_center()
                .gap(px(6.))
                .rounded(px(7.))
                .cursor_pointer()
                .typography(Type::WorkLine)
                .text_color(theme.text_dim)
                .hover(move |line| line.bg(hover).text_color(bright))
                .on_click(move |_, window, cx| toggle(key.clone(), window, cx))
                .child(words)
                .children(thumbs.map(|thumbs| div().flex_none().pl(px(3.)).child(thumbs)))
                .children(counts.map(|counts| div().flex_none().pl(px(2.)).child(counts)))
                .child(chevron_sized(&key_for_chevron, open, theme.text_faint, LINE_CHEVRON, handlers))
                .tag("work-line"),
        )
        .into_any_element()
}

/// A live group's line: the working mark, then what it is doing now ([`Doing`]) with a light
/// passing along the words. A running command sweeps across in the accent, its clock counting
/// in the accent after it; a thought's clock counts its tenths; a summary just come rises in.
/// Clicking it opens the group to every row and folds it back, as a settled one's does.
fn live_line(work: &Work, doing: &Doing, theme: &Theme, handlers: &Handlers) -> AnyElement {
    let id = SharedString::from(format!("{}-doing", work.key));
    let toggle = handlers.toggle.clone();
    let key = work.key.clone();
    let (hover, bright, base) = (theme.hover, theme.text, theme.text_dim);
    let shining = |words: &SharedString| crate::motion::shining_text(id.clone(), single_line(words), base, theme.accent_text, handlers.still);
    let faint = |text: SharedString| div().flex_none().typography(Type::Meta).text_color(theme.text_faint).child(text).into_any_element();
    // Folded while the model thinks, its newest words run past after the clock, as the thought's
    // own row draws them open ([`thought_stream`]); held past the thought's end, they stop.
    let stream = match doing {
        Doing::Thinking { .. } if work.thinking => work.rows.iter().rev().find_map(|row| match &row.target {
            Target::Stream(tail) if row.meta.running() && !tail.is_empty() => Some((row.key.clone(), tail.clone())),
            _ => None,
        }),
        _ => None,
    };
    let (words, after): (AnyElement, Option<AnyElement>) = match doing {
        Doing::Starting => (shining(&"Working".into()), None),
        Doing::Step { words, command: true, clock } => (
            crate::motion::sweeping_text(id.clone(), single_line(words), (0., 1.), base, theme.accent_text, handlers.still),
            clock.clone().map(|time| command_clock(time, theme)),
        ),
        Doing::Step { words, command: false, clock } => (shining(words), clock.clone().map(faint)),
        Doing::Summary(summary) => {
            let summary = single_line(summary);
            match work.named.filter(|at| at.elapsed() < NAMED && !handlers.still) {
                Some(_) => (named_label(&work.key, &summary, theme), None),
                None => (shining(&summary), None),
            }
        }
        Doing::Thinking { started, at } => {
            // Counting while the model thinks; held past the thought's end, stopped at `at`.
            let clock = |started: u64| match work.thinking {
                true => thinking_clock(started, *at, handlers),
                false => crate::work::thought_time(at.saturating_sub(started)).into(),
            };
            (shining(&"Thinking".into()), started.map(|started| div().flex_none().min_w(px(CLOCK_WIDTH)).child(faint(clock(started))).into_any_element()))
        }
        Doing::Done { words, failed } => (
            shining(words),
            failed.then(|| div().flex_none().typography(Type::Meta).text_color(theme.danger).child("failed").into_any_element()),
        ),
    };
    div()
        .flex()
        .child(
            div()
                .id(SharedString::from(format!("{}-line", work.key)))
                .h(px(LINE))
                .min_w_0()
                .ml(px(-HOVER_PAD))
                .px(px(HOVER_PAD))
                .flex()
                .items_center()
                .gap(px(7.))
                .rounded(px(7.))
                .cursor_pointer()
                .typography(Type::WorkLine)
                .text_color(base)
                // The stream fills the line, so a wash behind all of it would be a bar: it brightens instead.
                .map(|line| match stream.is_some() {
                    true => line.flex_1().hover(move |line| line.text_color(bright)),
                    false => line.hover(move |line| line.bg(hover).text_color(bright)),
                })
                .on_click(move |_, window, cx| toggle(key.clone(), window, cx))
                .child(live_dot(&work.key, theme, handlers))
                .child(div().min_w_0().when(stream.is_some(), |words| words.flex_none()).truncate().child(words))
                .children(after)
                .when_some(stream, |line, (row, tail)| line.child(thought_stream(&row, tail, Type::WorkLine, theme, handlers.still)))
                .child(div().ml(px(-2.)).child(chevron_sized(&work.key, work.open, theme.text_faint, LINE_CHEVRON, handlers)))
                .tag("work-line"),
        )
        .into_any_element()
}

/// A running command's clock, in mono and the accent, so its seconds tick without the words
/// beside them shifting.
fn command_clock(time: SharedString, theme: &Theme) -> AnyElement {
    div()
        .flex_none()
        .typography(Type::Meta)
        .font_family(MONO_FONT)
        .text_color(theme.accent_text)
        .child(time)
        .tag("running-command-timer")
        .into_any_element()
}

/// The working mark, flocking while something is under way (`flock.rs`).
fn live_dot(key: &SharedString, theme: &Theme, handlers: &Handlers) -> AnyElement {
    crate::flock::mark(SharedString::from(format!("{key}-dot")), theme.accent, handlers.still)
}

/// Inline auto-retry status card: warm warning accent, live countdown, reason, subtle progress
/// hairline, and a "Retry now" pill to skip the remaining wait.
fn retry_banner(banner: &RetryBanner, theme: &Theme, handlers: &Handlers) -> AnyElement {
    let icon = Icon::Reload.view(px(13.), theme.warning);
    let icon: AnyElement = if handlers.still {
        icon.into_any_element()
    } else {
        crate::motion::paced(
            Duration::from_millis(1600),
            crate::motion::AMBIENT_FAST_MS,
            crate::motion::Inactive::Pause,
            crate::motion::step_delay_ms,
            move |t| match t {
                Some(t) => icon.with_transformation(Transformation::rotate(radians(t * std::f32::consts::TAU))).into_any_element(),
                None => icon.into_any_element(),
            },
        )
    };
    let badge = div()
        .flex_none()
        .size(px(26.))
        .rounded_full()
        .bg(Hsla { a: 0.14, ..theme.warning })
        .flex()
        .items_center()
        .justify_center()
        .child(icon);
    let text = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(2.))
        .child(
            div()
                .flex()
                .items_center()
                .flex_wrap()
                .gap(px(6.))
                .child(div().typography(Type::StepStrong).text_color(theme.text_soft).child(banner.headline.clone()))
                .child(div().typography(Type::Meta).text_color(theme.text_faint).child("·"))
                .child(div().typography(Type::Meta).text_color(theme.text_faint).child(banner.attempt.clone())),
        )
        .child(div().typography(Type::Small).text_color(theme.text_dim).child(handlers.selectable_plain(banner.reason.clone(), Join::Paragraph, theme)));
    let action = banner.waiting.then(|| {
        let hover = theme.hover;
        let edge = theme.border_strong;
        div()
            .id(SharedString::from(format!("{}-now", banner.key)))
            .flex_none()
            .h(px(26.))
            .px(px(10.))
            .rounded_full()
            .bg(theme.window)
            .border_1()
            .border_color(theme.border)
            .flex()
            .items_center()
            .gap(px(5.))
            .cursor_pointer()
            .hover(move |pill| pill.bg(hover).border_color(edge))
            .tooltip(crate::tooltip::tip("Skip the backoff wait and retry right away"))
            .on_click(|_, window, cx| window.dispatch_action(Box::new(crate::actions::RetryNow), cx))
            .child(Icon::Reload.view(px(11.), theme.text_soft))
            .child(div().typography(Type::Meta).text_color(theme.text_soft).child("Retry now"))
            .tag("retry-now")
    });
    let progress = banner.progress.clamp(0., 1.);
    let bar = div()
        .w_full()
        .h(px(2.5))
        .rounded_full()
        .bg(Hsla { a: 0.12, ..theme.warning })
        .overflow_hidden()
        .child(div().h_full().w(relative(progress)).rounded_full().bg(Hsla { a: 0.78, ..theme.warning }));
    let card = div()
        .w_full()
        .rounded(px(12.))
        .bg(theme.surface)
        .border_1()
        .border_color(Hsla { a: 0.28, ..theme.warning })
        .overflow_hidden()
        .child(
            div()
                .px(px(12.))
                .pt(px(10.))
                .pb(px(9.))
                .bg(Hsla { a: 0.05, ..theme.warning })
                .flex()
                .flex_col()
                .gap(px(9.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .child(badge)
                        .child(text)
                        .children(action),
                )
                .child(bar),
        )
        .tag("retry-banner");
    let wrap = div().when(banner.indented, |row| row.pl(px(30.))).child(card);
    crate::motion::enter(SharedString::from(format!("{}-enter", banner.key)), wrap).into_any_element()
}

/// Inline failure card for a turn that ended in error, with a one-click Retry action when idle.
fn failed_banner(key: &SharedString, message: &SharedString, can_retry: bool, indented: bool, theme: &Theme, handlers: &Handlers) -> AnyElement {
    let plan_limit = message.contains(wack_core::chatgpt::CHATGPT_LIMIT);
    let offer_retry = !plan_limit && can_retry && (!handlers.prompts.chat || handlers.prompts.idle);
    let hover = theme.hover;
    let edge = theme.border_strong;
    let retry = offer_retry.then(|| {
        div()
            .id(SharedString::from(format!("{key}-retry-failed")))
            .flex_none()
            .h(px(26.))
            .px(px(10.))
            .rounded_full()
            .bg(theme.window)
            .border_1()
            .border_color(theme.border)
            .flex()
            .items_center()
            .gap(px(5.))
            .cursor_pointer()
            .hover(move |pill| pill.bg(hover).border_color(edge))
            .tooltip(crate::tooltip::tip("Try this turn again without losing earlier steps"))
            .on_click(|_, window, cx| window.dispatch_action(Box::new(crate::actions::RetryFailedTurn), cx))
            .child(Icon::Reload.view(px(11.), theme.text_soft))
            .child(div().typography(Type::Meta).text_color(theme.text_soft).child("Retry"))
            .tag("retry-failed")
    });
    let badge = div()
        .flex_none()
        .size(px(26.))
        .rounded_full()
        .bg(Hsla { a: 0.14, ..theme.danger })
        .flex()
        .items_center()
        .justify_center()
        .child(Icon::Alert.view(px(13.), theme.danger));
    let card = div()
        .w_full()
        .rounded(px(12.))
        .bg(theme.surface)
        .border_1()
        .border_color(Hsla { a: 0.30, ..theme.danger })
        .overflow_hidden()
        .child(
            div()
                .px(px(12.))
                .py(px(10.))
                .bg(Hsla { a: 0.05, ..theme.danger })
                .flex()
                .items_center()
                .gap(px(10.))
                .child(badge)
                .child(div().flex_1().min_w_0().typography(Type::Step).text_color(theme.danger).child(handlers.selectable_plain(message.clone(), Join::Paragraph, theme)))
                .when(plan_limit, |card| card.child(crate::button::Button::new(format!("{key}-plan-usage"), "Manage usage", crate::button::Kind::Primary)
                    .action(crate::actions::ChatGptUsage)))
                .children(retry),
        )
        .tag("failed-banner");
    div().when(indented, |row| row.pl(px(30.))).child(card).into_any_element()
}

/// A live turn before its first step: the working mark flocks and "Working" shines, the line
/// its group grows from, so nothing jumps when the first step lands.
fn starting(work: &Work, theme: &Theme, handlers: &Handlers) -> AnyElement {
    let id = SharedString::from(format!("{}-starting", work.key));
    div()
        .h(px(LINE))
        .flex()
        .items_center()
        .gap(px(7.))
        .typography(Type::WorkLine)
        .text_color(theme.text_dim)
        .child(live_dot(&work.key, theme, handlers))
        .child(crate::motion::shining_text(id, "Working".into(), theme.text_dim, theme.accent_text, handlers.still))
        .tag("work-starting")
        .into_any_element()
}

/// A file's name, then its folder faint when the row carries one: only for a file outside the
/// project, a basename collision, or a generic name (`work::classify_path` decides; the data
/// says, the row does not re-split anything).
fn path_words(name: &SharedString, folder: &Option<SharedString>, theme: &Theme) -> AnyElement {
    div()
        .min_w_0()
        .flex()
        .items_center()
        .gap(px(6.))
        .overflow_hidden()
        .child(div().flex_none().typography(Type::StepStrong).text_color(theme.text).child(name.clone()))
        .children(folder.clone().map(|folder| div().min_w_0().truncate().typography(Type::Step).text_color(theme.text_faint).child(folder)))
        .into_any_element()
}

/// A row under an opened group, words only: its verb, grey; what it acted on, in the body ink;
/// then what came of it, and a chevron when it opens. No icon, no mark, no box. A step under
/// way shines in its verb, in the present tense; a running shell command sweeps continuously
/// across the whole command and tints its timer in the accent; a failure says so in danger's
/// colour, and only there. `live`: the row is in a run still going, so it lands as it arrives.
fn log_row(row: &WorkRow, live: bool, theme: &Theme, handlers: &Handlers) -> AnyElement {
    if let Some(agent) = &row.agent {
        return agent_row(&row.key, agent, theme);
    }
    if row.is_thought() {
        return thought_line(row, live, Type::Step, theme, handlers);
    }
    if let Target::Note(_, blocks) = &row.target {
        return div()
            .py(px(4.))
            .child(prose_column(&row.key, blocks, &[], 0., Prose::quiet(theme.text_soft, theme.text), theme, handlers))
            .into_any_element();
    }
    let running = row.meta.running();
    let running_command = running && crate::work::is_command_verb(&row.verb);
    // A command the model described ("Run the test suite") says so in its own words: "Ran"
    // before them would only repeat them.
    let described = row.verb.as_ref() == "Ran" && matches!(row.target, Target::Words(_));
    // Its words in the tense of where it is, as Claude Desktop says them: "Running the test
    // suite", then "Ran the test suite".
    let shown = match &row.target {
        Target::Words(text) if described => Target::Words(single_line(&crate::work::described_words(text, running).into())),
        Target::Words(text) => Target::Words(single_line(text)),
        Target::Code(text) => Target::Code(single_line(text)),
        target => target.clone(),
    };
    let present_verb = crate::work::present(&row.verb);
    // Split a single 0..1 sweep proportionally across verb + target so the accent wave crosses
    // "Running cargo test …" seamlessly as one motion.
    let target_chars = match &shown {
        Target::Code(text) | Target::Words(text) => text.chars().count(),
        _ => 0,
    };
    let verb_chars = if !row.verb.is_empty() && !described { present_verb.chars().count() } else { 0 };
    let total_chars = (verb_chars + target_chars).max(1) as f32;
    let verb_span = (0., verb_chars as f32 / total_chars);
    let target_span = (verb_span.1, 1.);

    let target = match &shown {
        Target::Code(text) if running_command => {
            let id = SharedString::from(format!("{}-cmd-sweep", row.key));
            let base = theme.text;
            div()
                .min_w_0()
                .truncate()
                .typography(Type::StepMono)
                .text_color(base)
                .child(crate::motion::sweeping_text(id, text.clone(), target_span, base, theme.accent_text, handlers.still))
                .into_any_element()
        }
        Target::Words(text) if running_command => {
            let id = SharedString::from(format!("{}-cmd-sweep", row.key));
            let base = theme.text;
            div()
                .min_w_0()
                .truncate()
                .typography(Type::Step)
                .text_color(base)
                .child(crate::motion::sweeping_text(id, text.clone(), target_span, base, theme.accent_text, handlers.still))
                .into_any_element()
        }
        Target::Words(text) if described && running => {
            let id = SharedString::from(format!("{}-doing", row.key));
            div().min_w_0().truncate().typography(Type::Step).text_color(theme.text).child(crate::motion::shining_text(id, text.clone(), theme.text, theme.accent_text, handlers.still)).into_any_element()
        }
        Target::Path { name, folder, .. } => path_words(name, folder, theme),
        Target::Code(text) => div().min_w_0().truncate().typography(Type::StepMono).text_color(theme.text).child(text.clone()).into_any_element(),
        Target::Words(text) => div().min_w_0().truncate().typography(Type::Step).text_color(theme.text).child(text.clone()).into_any_element(),
        Target::Note(..) | Target::Thought(_) | Target::Stream(_) => div().into_any_element(),
    };
    let small = |text: SharedString, colour: Hsla| div().flex_none().typography(Type::Meta).text_color(colour).child(single_line(&text));
    let meta: Option<AnyElement> = match &row.meta {
        Meta::None | Meta::Running => None,
        Meta::Note(text) => Some(small(text.clone(), theme.text_faint).into_any_element()),
        // Words alone, in their colour: a glyph beside them would only say it twice.
        Meta::Success(text) => Some(small(text.clone(), theme.success).into_any_element()),
        Meta::Failed(text) => Some(small(text.clone(), theme.danger).into_any_element()),
        Meta::Clock(time) if running_command => Some(command_clock(time.clone(), theme)),
        Meta::Clock(time) => Some(small(time.clone(), theme.text_faint).into_any_element()),
        Meta::Thinking { started, at } => Some(small(thinking_clock(*started, *at, handlers), theme.text_faint).into_any_element()),
        Meta::Lines { added, removed } => line_counts(*added, *removed, Type::Meta, theme),
    };
    let verb = if running_command {
        let id = SharedString::from(format!("{}-doing", row.key));
        let words = SharedString::from(present_verb.to_string());
        let base = if handlers.still { theme.accent_text } else { theme.text_dim };
        crate::motion::sweeping_text(id, words, verb_span, base, theme.accent_text, handlers.still)
    } else if running {
        let id = SharedString::from(format!("{}-doing", row.key));
        let words = SharedString::from(present_verb.to_string());
        crate::motion::shining_text(id, words, theme.text_dim, theme.accent_text, handlers.still)
    } else {
        row.verb.clone().into_any_element()
    };
    let openable = row.detail.is_some();
    let inline_pictures = row.inline_pictures();
    let toggle = handlers.toggle.clone();
    let key = row.key.clone();
    let hover = theme.hover;
    let line = div()
        .id(row.key.clone())
        .h(px(ROW))
        .min_w_0()
        .ml(px(-HOVER_PAD))
        .px(px(HOVER_PAD))
        .flex()
        .items_center()
        .gap(px(GLYPH_GAP))
        .rounded(px(7.))
        .when(openable, |line| {
            line.cursor_pointer().hover(move |line| line.bg(hover)).on_click(move |_, window, cx| toggle(key.clone(), window, cx))
        })
        // The verb and its words read as one phrase ("Editing a file"): a space between them, not
        // the wider gap that sets a path or a command apart from its verb.
        .child(
            div()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(if matches!(row.target, Target::Words(_)) { WORD_SPACE } else { GLYPH_GAP }))
                .when(!row.verb.is_empty() && !described, |phrase| {
                    phrase.child(
                        div()
                            .flex_none()
                            .typography(Type::Step)
                            .text_color(if running_command && handlers.still { theme.accent_text } else { theme.text_dim })
                            .child(verb),
                    )
                })
                .child(target),
        )
        .children(meta)
        .when(inline_pictures, |line| {
            line.child(crate::pictures::Thumbs { pictures: row.pictures.clone(), key: format!("{}-thumbs", row.key).into() })
        })
        .when(openable, |line| line.child(chevron(&row.key, row.open, theme.text_faint, handlers)));
    let line = if running_command { line.tag("running-command").into_any_element() } else { line.into_any_element() };
    let line = div().min_w_0().flex().child(line);
    let line = if live && running { crate::motion::land(SharedString::from(format!("{}-land", row.key)), line, handlers.still) } else { line.into_any_element() };
    div()
        .flex()
        .flex_col()
        .child(line)
        .when(!row.pictures.is_empty() && !inline_pictures, |column| {
            column.child(div().pt(px(2.)).pb(px(6.)).child(crate::pictures::Strip {
                pictures: row.pictures.clone(),
                key: format!("{}-shots", row.key).into(),
                align_end: false,
            }))
        })
        .children(opened_detail(row, 4., theme, handlers))
        .into_any_element()
}

/// A thought: the duck, then "Thought for 12.3s", grey, its chevron after. While the model is
/// having it, the duck paddles and "Thinking" shines, its clock counting. Either opens to the
/// thought itself, plain grey words under the line. `kind` is its line's type: a thought on its
/// own between the model's words is a group's line ([`Type::WorkLine`]); one among an opened
/// group's rows is a row ([`Type::Step`]).
fn thought_line(row: &WorkRow, live: bool, kind: Type, theme: &Theme, handlers: &Handlers) -> AnyElement {
    let streaming = matches!(row.target, Target::Stream(_));
    let openable = row.detail.is_some();
    let toggle = handlers.toggle.clone();
    let key = row.key.clone();
    let alone = kind == Type::WorkLine;
    let (ink, bright) = if alone { (theme.text_dim, theme.text) } else { (theme.text_dim, theme.text_soft) };
    let hover = theme.hover;
    let label = if streaming {
        let id = SharedString::from(format!("{}-thinking", row.key));
        crate::motion::shining_text(id, "Thinking".into(), ink, theme.accent_text, handlers.still)
    } else {
        row.verb.clone().into_any_element()
    };
    let duck = div().flex_none().child(Icon::Duck.view(px(if alone { 14. } else { 13. }), if streaming { bright } else { ink }));
    let duck = if streaming { crate::motion::paddling(duck) } else { duck };
    let clock = match &row.meta {
        Meta::Clock(time) => Some(time.clone()),
        Meta::Thinking { started, at } => Some(thinking_clock(*started, *at, handlers)),
        _ => None,
    };
    // Shut while it comes, its newest words run past beside the clock, as version 2's did.
    let words = match &row.target {
        Target::Stream(tail) if !row.open && !tail.is_empty() => Some(tail.clone()),
        _ => None,
    };
    let line = div()
        .id(row.key.clone())
        .h(px(LINE))
        .min_w_0()
        .ml(px(-HOVER_PAD))
        .px(px(HOVER_PAD))
        .flex()
        .items_center()
        .gap(px(if alone { 7. } else { 6. }))
        .rounded(px(7.))
        .typography(kind)
        .text_color(ink)
        .when(openable, |line| {
            line.cursor_pointer().on_click(move |_, window, cx| toggle(key.clone(), window, cx))
        })
        // The stream fills the row, so a wash behind all of it would be a bar: it brightens instead.
        .when(openable && words.is_none(), |line| line.hover(move |line| line.bg(hover).text_color(bright)))
        .when(words.is_some(), |line| line.flex_1())
        .child(duck)
        .child(div().flex_none().child(label))
        .when_some(clock, |line, time| {
            // Wide enough for "88.8s", so what follows holds still as it counts.
            line.child(div().flex_none().min_w(px(CLOCK_WIDTH)).typography(Type::Meta).text_color(theme.text_faint).child(time))
        })
        .when_some(words, |line, words| line.child(thought_stream(&row.key, words, kind, theme, handlers.still)))
        .when(openable, |line| line.child(chevron_sized(&row.key, row.open, theme.text_faint, if alone { LINE_CHEVRON } else { 11. }, handlers)))
        .tag("thought-line");
    let line = div().flex().child(line);
    let line = if live && streaming { crate::motion::land(SharedString::from(format!("{}-land", row.key)), line, handlers.still) } else { line.into_any_element() };
    div()
        .flex()
        .flex_col()
        .child(line)
        .children(opened_detail(row, 2., theme, handlers))
        .into_any_element()
}

/// How much of the stream's width, from its left edge, its oldest words fade in over.
const STREAM_FADE: f32 = 0.28;
/// Where along the stream the words have brightened from dim to soft.
const STREAM_SOFT: f32 = 0.7;

fn hsla_bits(c: Hsla) -> [u32; 4] {
    [c.h.to_bits(), c.s.to_bits(), c.l.to_bits(), c.a.to_bits()]
}

thread_local! {
    /// Small LRU cache of shaped thought-stream lines so unrelated redraws (clock ticks, tab
    /// switches, animations) reuse the already-shaped line instead of calling CoreText twice per
    /// frame.
    static THOUGHT_STREAM_CACHE: RefCell<Vec<(u64, Arc<ShapedLine>)>> = const { RefCell::new(Vec::new()) };
}

/// A live thought's newest words running past, version 2's stream: anchored at the right, so
/// each new word slides the line left and the oldest drift out through a fade at the left edge;
/// dim old words brighten towards the accent at a blinking caret, the write head. The line is
/// shaped as it is painted, so each letter's colour comes from where it lands.
fn thought_stream(_key: &SharedString, text: SharedString, kind: Type, theme: &Theme, still: bool) -> AnyElement {
    let (dim, soft) = (theme.text_dim, theme.text_soft);
    let head = theme.text.blend(Hsla { a: 0.6, ..theme.accent_text });
    let style = kind.style();
    let stream = gpui::canvas(
        |_, _, _| (),
        move |bounds, (), window, cx| {
            let size = px(style.size);
            let width = f32::from(bounds.size.width).max(1.);
            let width_key = (width * 2.).round() as u32;
            let mut hasher = DefaultHasher::new();
            (text.as_ref(), width_key, style.size.to_bits(), hsla_bits(dim), hsla_bits(soft), hsla_bits(head)).hash(&mut hasher);
            let cache_key = hasher.finish();

            let line = THOUGHT_STREAM_CACHE.with(|cache| {
                let mut cache = cache.borrow_mut();
                if let Some(pos) = cache.iter().position(|(k, _)| *k == cache_key) {
                    let entry = cache.remove(pos);
                    let line = entry.1.clone();
                    cache.push(entry);
                    return Some(line);
                }
                None
            });
            let line = line.unwrap_or_else(|| {
                let run = |len: usize, color: Hsla| TextRun { len, font: font(UI_FONT), color, background_color: None, underline: None, strikethrough: None };
                let plain = window.text_system().shape_line(text.clone(), size, &[run(text.len(), soft)], None);
                let left_rel = width - f32::from(plain.width());
                // Each letter's colour by where it lands, in steps, so neighbours share a run.
                let colour_at = |x: f32| -> Hsla {
                    let at = ((x / width).clamp(0., 1.) * 32.).round() / 32.;
                    if at < STREAM_FADE {
                        Hsla { a: dim.a * (at / STREAM_FADE), ..dim }
                    } else if at < STREAM_SOFT {
                        dim.blend(Hsla { a: (at - STREAM_FADE) / (STREAM_SOFT - STREAM_FADE), ..soft })
                    } else {
                        soft.blend(Hsla { a: (at - STREAM_SOFT) / (1. - STREAM_SOFT), ..head })
                    }
                };
                let mut runs: Vec<TextRun> = Vec::new();
                for (at, letter) in text.char_indices() {
                    let x = left_rel + f32::from(plain.x_for_index(at));
                    let colour = colour_at(x);
                    match runs.last_mut() {
                        Some(last) if last.color == colour => last.len += letter.len_utf8(),
                        _ => runs.push(run(letter.len_utf8(), colour)),
                    }
                }
                let shaped = Arc::new(window.text_system().shape_line(text.clone(), size, &runs, None));
                THOUGHT_STREAM_CACHE.with(|cache| {
                    let mut cache = cache.borrow_mut();
                    if cache.len() >= 8 {
                        cache.remove(0);
                    }
                    cache.push((cache_key, shaped.clone()));
                });
                shaped
            });
            let left = bounds.right() - line.width();
            let height = px(style.line_height);
            let origin = gpui::point(left, bounds.top() + (bounds.size.height - height) / 2.);
            window.with_content_mask(Some(gpui::ContentMask { bounds }), |window| {
                let _ = line.paint(origin, height, gpui::TextAlign::Left, None, window, cx);
            });
        },
    )
    .flex_1()
    .min_w_0()
    .h(px(LINE));
    let caret = div().flex_none().w(px(1.5)).h(px(13.)).rounded(px(1.)).bg(theme.accent);
    let caret = if still {
        caret.into_any_element()
    } else {
        // On, then off, as a text caret blinks — scheduled only on its 450 ms toggles (~2.2 Hz),
        // never every display refresh.
        crate::motion::paced(
            Duration::from_millis(900),
            crate::motion::AMBIENT_FAST_MS,
            crate::motion::Inactive::Pause,
            crate::motion::toggle_delay_ms,
            move |t| caret.opacity(if t.is_none_or(|t| t < 0.5) { 1. } else { 0. }).into_any_element(),
        )
    };
    div().flex_1().min_w_0().flex().items_center().gap(px(2.)).child(stream).child(caret).tag("thought-stream").into_any_element()
}

/// A sub-agent's row: its duck (paddling while it works), its role and task, how it stands, and a
/// line of what it is doing or did. The whole row opens its work in the Agents pane.
pub fn agent_row(key: &SharedString, agent: &AgentLine, theme: &Theme) -> AnyElement {
    // A queued agent hasn't started: its duck waits, dimmed.
    let working = matches!(agent.state, AgentState::Working | AgentState::Background);
    let (word, colour) = agent_state_word(agent.state, theme);
    let duck = div().flex_none().w(px(GLYPH)).h(px(ROW)).flex().items_center().justify_center().child(if working {
        crate::motion::paddling(div().child(Icon::Duck.view(px(13.), theme.accent_text))).into_any_element()
    } else {
        Icon::Duck.view(px(13.), theme.text_faint).into_any_element()
    });
    let id = agent.id.clone();
    let hover = theme.hover;
    div()
        .id(key.clone())
        .ml(px(-HOVER_PAD))
        .px(px(HOVER_PAD))
        .pb(px(3.))
        .rounded(px(8.))
        .flex()
        .items_start()
        .gap(px(GLYPH_GAP))
        .when(!agent.id.is_empty(), |row| {
            row.cursor_pointer()
                .hover(move |row| row.bg(hover))
                .tooltip(crate::tooltip::tip("Show this agent's work"))
                .on_click(move |_, window, cx| window.dispatch_action(Box::new(crate::actions::ShowAgent { id: id.clone() }), cx))
        })
        .child(duck)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .h(px(ROW))
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(div().flex_none().typography(Type::StepStrong).text_color(theme.text_soft).child(agent.role.clone()))
                        .children(agent.tier.map(|tier| tier_chip(tier, theme)))
                        .child(div().flex_1().min_w_0().truncate().typography(Type::Step).text_color(theme.text_dim).child(single_line(&agent.task)))
                        .when(!agent.id.is_empty(), |line| {
                            line.child(div().flex_none().typography(Type::Meta).font_family(MONO_FONT).text_color(theme.text_faint).child(agent.id.clone()))
                        })
                        .child(div().flex_none().typography(Type::Meta).text_color(colour).child(word))
                        .when(!agent.id.is_empty(), |line| line.child(Icon::ChevronRight.view(px(11.), theme.text_faint))),
                )
                .when(!agent.words.is_empty(), |text| {
                    text.child(div().truncate().typography(Type::Meta).text_color(theme.text_faint).child(single_line(&agent.words)))
                })
                .when(!agent.files.is_empty(), |text| {
                    text.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(5.))
                            .child(Icon::File.view(px(10.), theme.text_faint))
                            .child(div().flex_1().min_w_0().truncate().typography(Type::Meta).font_family(MONO_FONT).text_color(theme.text_dim).child(single_line(&agent.files)))
                            .tag("agent-files"),
                    )
                }),
        )
        .tag("agent-row")
        .into_any_element()
}

/// Which model a Team's worker runs on, as a small pill beside its role: the lead's in the
/// lead's words, the crew's quieter.
pub fn tier_chip(tier: wack_core::agents::Tier, theme: &Theme) -> impl IntoElement + use<> {
    use wack_core::agents::Tier;
    let (word, text, edge) = match tier {
        Tier::Lead => ("lead", theme.text_soft, theme.border_strong),
        Tier::Crew => ("crew", theme.text_dim, theme.border),
    };
    div()
        .flex_none()
        .h(px(17.))
        .px(px(7.))
        .rounded_full()
        .border_1()
        .border_color(edge)
        .flex()
        .items_center()
        .typography(Type::Meta)
        .text_color(text)
        .child(word)
        .tag(match tier {
            Tier::Lead => "tier-lead",
            Tier::Crew => "tier-crew",
        })
}

/// How an agent stands, in a word, and its colour: working in the accent, the ends in their
/// fixed meanings.
pub fn agent_state_word(state: AgentState, theme: &Theme) -> (&'static str, Hsla) {
    match state {
        AgentState::Queued => ("Queued", theme.text_faint),
        AgentState::Working => ("Working", theme.accent_text),
        AgentState::Background => ("In background", theme.accent_text),
        AgentState::Done => ("Done", theme.success),
        AgentState::Failed => ("Failed", theme.danger),
        AgentState::Stopped => ("Stopped", theme.text_dim),
        AgentState::Interrupted => ("Interrupted", theme.warning),
    }
}

/// A row's detail under it while it is open, growing open and folding shut as it is toggled.
fn opened_detail(row: &WorkRow, above: f32, theme: &Theme, handlers: &Handlers) -> Option<AnyElement> {
    let detail = row.detail.as_ref()?;
    if !row.open && handlers.folding(&row.key).is_none() {
        return None;
    }
    let body = div().pt(px(above)).pb(px(8.)).child(detail_view(detail, &row.key, theme, handlers)).into_any_element();
    unfolding(body, &row.key, row.open, detail_height(detail), handlers)
}

/// What a row opens into, under it: a diff or output in a sheet, the questions it asked, or a
/// thought's words.
fn detail_view(detail: &Detail, key: &SharedString, theme: &Theme, handlers: &Handlers) -> AnyElement {
    match detail {
        Detail::Diff(diff) => diff_sheet(diff, key, theme, handlers).into_any_element(),
        Detail::Output(text) => sheet(theme)
            .child(nested(
                div()
                    .id(SharedString::from(format!("{key}-output")))
                    .max_h(px(320.))
                    .overflow_y_scroll()
                    .px(px(14.))
                    .py(px(10.))
                    .typography(Type::Code)
                    .text_color(theme.text_dim)
                    .child(handlers.selectable_plain(text.clone(), Join::Paragraph, theme)),
                format!("{key}-output"),
                handlers,
            ))
            .into_any_element(),
        Detail::Asked(asked) => div().py(px(4.)).child(crate::question::asked_view(asked, theme)).into_any_element(),
        Detail::Thought { blocks, live, .. } => thought_body(blocks, *live, key, theme, handlers),
        Detail::File(lines) => file_sheet(lines, key, theme, handlers).into_any_element(),
        Detail::Markdown(blocks) => sheet(theme)
            .child(nested(
                div()
                    .id(SharedString::from(format!("{key}-words")))
                    .max_h(px(MARKDOWN_SHEET))
                    .overflow_y_scroll()
                    .px(px(16.))
                    .py(px(12.))
                    .child(prose_column(key, blocks, &[], 0., Prose::quiet(theme.text_body, theme.text), theme, handlers)),
                format!("{key}-words"),
                handlers,
            ))
            .into_any_element(),
        Detail::Text(text) => div()
            .typography(Type::Step)
            .text_color(theme.text_dim)
            .child(handlers.selectable_plain(text.clone(), Join::Paragraph, theme))
            .into_any_element(),
        Detail::WebSearch(search) => crate::web_detail::search_view(search, key, theme, handlers),
        Detail::Fetched(fetched) => crate::web_detail::fetch_view(fetched, key, theme, handlers),
    }
}

/// The tallest a thought's open body grows; the rest scrolls inside it, so opening a long
/// thought never sends the page scrolling endlessly (version 2 capped it the same way).
const THOUGHT_BODY: f32 = 320.;

/// A thought opened: its words, grey, drawn as the Markdown they were written in (lists, bold,
/// code), indented under the duck's line, in a body of capped height that scrolls. Live, the body
/// follows its end so the newest reasoning shows as it comes, until the reader scrolls up to read
/// back; scrolling back down to the end follows again.
fn thought_body(blocks: &Rc<Vec<markdown::Block>>, live: bool, key: &SharedString, theme: &Theme, handlers: &Handlers) -> AnyElement {
    let prose = if live { Prose::quiet(theme.text_soft, theme.text) } else { Prose::quiet(theme.text_dim, theme.text_soft) };
    let paragraphs = prose_column(key, blocks, &[], 0., prose, theme, handlers);
    let (scroll, follow) = handlers.follows.of(key);
    if live && follow.get() {
        scroll.scroll_to_bottom();
    }
    // Up leaves the end, so the words stay where the reader is; scrolling back down to the end
    // picks the newest back up (zero-delta gesture endings never re-engage follow). The wheel
    // stays in the body while it can move (`nested_scroll`).
    let scrolled: crate::nested_scroll::Scrolled = Rc::new(move |dy, at_end| {
        if dy > 0. {
            follow.set(false);
        } else if dy < 0. && at_end {
            follow.set(true);
        }
    });
    let area = div()
        .id(SharedString::from(format!("{key}-body")))
        .pl(px(INDENT - 1.))
        .pr(px(12.))
        .max_h(px(THOUGHT_BODY))
        .overflow_y_scroll()
        .child(paragraphs);
    crate::nested_scroll::wrap(key, scroll, area, Some(scrolled)).into_any_element()
}

/// A scroll area inside the transcript that keeps the wheel to itself (`nested_scroll`). `area`
/// carries its id and `overflow_y_scroll`; the chat keeps its scroll under `key`.
pub(crate) fn nested(area: gpui::Stateful<gpui::Div>, key: String, handlers: &Handlers) -> gpui::Div {
    let key = SharedString::from(key);
    let (scroll, _) = handlers.follows.of(&key);
    div().relative().child(area.track_scroll(&scroll)).child(crate::nested_scroll::capture(&key, scroll, None))
}

/// The tallest a file that was read, or a Markdown sheet, grows before it scrolls inside.
const FILE_SHEET: f32 = 420.;
const MARKDOWN_SHEET: f32 = 360.;

/// What a read returned: its lines, numbered as the file numbers them, in a sheet.
fn file_sheet(lines: &[DiffLine], key: &SharedString, theme: &Theme, handlers: &Handlers) -> impl IntoElement {
    let body = div().flex().flex_col().py(px(6.)).children(lines.iter().map(|line| diff_line_in(line, theme, handlers)));
    sheet(theme).child(nested(div().id(SharedString::from(format!("{key}-file"))).max_h(px(FILE_SHEET)).overflow_y_scroll().child(body), format!("{key}-file"), handlers))
}

/// A sheet: code, a diff or output, on the code's ground inside a hairline. No band, no seam:
/// the row above it already says what it holds.
pub(crate) fn sheet(theme: &Theme) -> gpui::Div {
    div().rounded(px(10.)).border_1().border_color(theme.border).bg(theme.code_ground).overflow_hidden().flex().flex_col()
}

/// A reply's code block head: what it holds and its copy button, over a hairline.
pub(crate) fn head_band(theme: &Theme) -> gpui::Div {
    div().flex_none().h(px(30.)).px(px(12.)).flex().items_center().gap(px(8.)).border_b_1().border_color(theme.border)
}

fn diff_sheet(diff: &Diff, key: &SharedString, theme: &Theme, handlers: &Handlers) -> impl IntoElement {
    let lines = div().flex().flex_col().py(px(6.)).children(diff.lines.iter().map(|line| diff_line_in(line, theme, handlers)));
    sheet(theme).child(nested(div().id(SharedString::from(format!("{key}-diff"))).max_h(px(420.)).overflow_y_scroll().child(lines), format!("{key}-diff"), handlers))
}

/// One line of a diff: number, sign and text, on the added or removed ground. Shared by edit
/// diffs in the transcript and the Changes pane.
pub fn diff_line(line: &DiffLine, theme: &Theme) -> AnyElement {
    diff_line_core(line, theme, None)
}

/// One line of a diff inside a transcript item, with selectable code text (skipping line numbers
/// and `+`/`−` gutters).
pub(crate) fn diff_line_in(line: &DiffLine, theme: &Theme, handlers: &Handlers) -> AnyElement {
    diff_line_core(line, theme, Some((handlers.next_block(), handlers.scope, handlers.selection.clone())))
}

/// One line of a diff in a standalone pane (e.g. Changes), with selectable code text.
pub fn diff_line_selectable(line: &DiffLine, id: BlockId, scope: Scope, selection: Selection, theme: &Theme) -> AnyElement {
    diff_line_core(line, theme, Some((id, scope, selection)))
}

fn diff_line_core(line: &DiffLine, theme: &Theme, target: Option<(BlockId, Scope, Selection)>) -> AnyElement {
    if line.kind == LineKind::Gap {
        return div()
            .h(px(19.))
            .pl(px(54.))
            .flex()
            .items_center()
            .typography(Type::Meta)
            .text_color(theme.text_faint)
            .child(if line.text.is_empty() { SharedString::from("⋯") } else { line.text.clone() })
            .into_any_element();
    }
    let (ground, sign, ink, sign_colour) = match line.kind {
        LineKind::Added => (Some(theme.diff_added_ground), "+", theme.text_body, theme.diff_added),
        LineKind::Removed => (Some(theme.diff_removed_ground), "−", theme.text_body, theme.diff_removed),
        _ => (None, " ", theme.text_soft, theme.text_faint),
    };
    let text_el: AnyElement = match target {
        Some((id, scope, selection)) => SelectableText::plain(id, scope, selection, line.text.clone(), Join::Line, theme.selection).into_any_element(),
        None => line.text.clone().into_any_element(),
    };
    div()
        .min_h(px(19.))
        .flex()
        .typography(Type::Code)
        .when_some(ground, |row, ground| row.bg(ground))
        .child(
            div()
                .flex_none()
                .w(px(40.))
                .pr(px(10.))
                .text_right()
                .text_color(theme.text_faint)
                .child(line.number.map(|n| n.to_string()).unwrap_or_default()),
        )
        .child(div().flex_none().w(px(14.)).text_color(sign_colour).child(sign))
        .child(div().flex_1().min_w_0().pr(px(12.)).text_color(ink).child(text_el))
        .into_any_element()
}

pub(crate) fn reply(blocks: &[markdown::Block], theme: &Theme, handlers: &Handlers) -> impl IntoElement {
    reply_inked("reply", blocks, &[], 0., theme, handlers)
}

/// A reply with the pictures it shows resolved (the Chat area's bubbles).
pub(crate) fn reply_inked_pub(key: &str, blocks: &[markdown::Block], images: &[crate::pictures::ReplyImage], fresh: bool, theme: &Theme, handlers: &Handlers) -> impl IntoElement {
    reply_inked(key, blocks, images, if fresh { 1. } else { 0. }, theme, handlers)
}

/// What `reference` resolves to in `images`, with where it sits among the reply's distinct
/// pictures (the lightbox's set, so ← → step through all of them).
fn resolved<'a>(images: &'a [crate::pictures::ReplyImage], reference: &str, set: &[crate::pictures::Picture]) -> Option<(&'a crate::pictures::ReplyImage, usize)> {
    let image = images.iter().find(|image| image.reference == reference)?;
    let index = image.picture.as_ref().and_then(|picture| set.iter().position(|in_set| in_set.key == picture.key)).unwrap_or(0);
    Some((image, index))
}

/// The reply's distinct pictures in the order it first shows them: the lightbox's set.
pub(crate) fn lightbox_set(images: &[crate::pictures::ReplyImage]) -> Vec<crate::pictures::Picture> {
    let mut out: Vec<crate::pictures::Picture> = Vec::new();
    for picture in images.iter().filter_map(|image| image.picture.clone()) {
        if !out.iter().any(|in_set| in_set.key == picture.key) {
            out.push(picture);
        }
    }
    out
}

/// A reply; `fresh` (0 to 1), while it streams in, how fresh its newest words' ink is (`freshen`).
fn reply_inked(key: &str, blocks: &[markdown::Block], images: &[crate::pictures::ReplyImage], fresh: f32, theme: &Theme, handlers: &Handlers) -> impl IntoElement {
    prose_column(key, blocks, images, fresh, Prose::reply(theme), theme, handlers)
}

/// Blocks of Markdown, one under another, in `prose`'s type and inks.
pub(crate) fn prose_column(
    key: &str,
    blocks: &[markdown::Block],
    images: &[crate::pictures::ReplyImage],
    fresh: f32,
    prose: Prose,
    theme: &Theme,
    handlers: &Handlers,
) -> gpui::Div {
    let set = Arc::new(lightbox_set(images));
    let mut column = div().flex().flex_col().gap(px(prose.gap));
    for (index, block) in blocks.iter().enumerate() {
        let last = index + 1 == blocks.len();
        column = column.child(block_view(block, &format!("{key}-b{index}"), if last { fresh } else { 0. }, images, &set, prose, theme, handlers));
    }
    column
}

/// The type and inks Markdown is drawn in: a reply's running text, or the quieter words of the
/// work log (what the model said between steps, its reasoning).
#[derive(Clone, Copy)]
pub(crate) struct Prose {
    pub kind: Type,
    /// Running text.
    pub ink: Hsla,
    /// Bold, inline code and headings: a step brighter.
    pub strong: Hsla,
    /// Between blocks.
    pub gap: f32,
    /// How deep in lists: the marker changes with it.
    pub depth: usize,
}

impl Prose {
    pub fn reply(theme: &Theme) -> Self {
        Prose { kind: Type::Reply, ink: theme.text_body, strong: theme.text, gap: 12., depth: 0 }
    }

    /// The work log's words, in the UI face: `ink` for the text, `strong` for what stands out.
    pub fn quiet(ink: Hsla, strong: Hsla) -> Self {
        Prose { kind: Type::Step, ink, strong, gap: 8., depth: 0 }
    }

    fn nested(self) -> Self {
        Prose { depth: self.depth + 1, ..self }
    }
}

/// A list's marker: a bullet, a hollow one a level in, a small square deeper still.
fn bullet(depth: usize) -> &'static str {
    match depth % 3 {
        0 => "•",
        1 => "◦",
        _ => "▪",
    }
}

/// Renders a streaming reply with paced smooth reveal (~30 Hz) while the window is active, and
/// snaps directly to the latest received text with zero extra timers when unfocused or under
/// Reduce Motion.
struct LiveReply {
    key: SharedString,
    source: SharedString,
    images: Vec<crate::pictures::ReplyImage>,
    theme: Theme,
    handlers: Handlers,
}

impl IntoElement for LiveReply {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for LiveReply {
    type RequestLayoutState = AnyElement;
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
    ) -> (LayoutId, Self::RequestLayoutState) {
        let (shown, fresh) = if cx.reduce_motion() || !window.is_window_active() {
            (self.handlers.reveals.snap(&self.key, &self.source), 0.)
        } else {
            let (shown, fresh, moving) = self.handlers.reveals.step(&self.key, &self.source);
            if moving {
                crate::motion::schedule_after(Duration::from_millis(REVEAL_STEP_MS), window, cx);
            }
            (shown, fresh)
        };
        let mut child = reply_inked(&self.key, &shown, &self.images, fresh, &self.theme, &self.handlers).into_any_element();
        let layout = child.request_layout(window, cx);
        (layout, child)
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        child: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        child: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        child.paint(window, cx);
    }
}

/// How many of a streaming reply's newest characters are still fresh ink.
const FRESH_INK: usize = 24;
/// How far the newest character leans to the accent, and how faint it is: a hint, never so faint
/// that the newest words read as dimmed (over a backdrop, faint text reads as blurred).
const FRESH_TINT: f32 = 0.35;
const FRESH_FADE: f32 = 0.22;

/// Splits the last [`FRESH_INK`] characters of `text` into runs of their own, each leaning to
/// `accent` and fading the newer it is, so words arrive lightly in the accent and settle into ink
/// as more come after them: version 2's fresh ink, by place. `strength` (0 to 1) settles it all
/// into plain ink once the words stop coming.
fn freshen(text: &str, runs: Vec<TextRun>, accent: Hsla, strength: f32) -> Vec<TextRun> {
    let count = text.chars().count();
    let fresh = FRESH_INK.min(count);
    if fresh == 0 {
        return runs;
    }
    let tail = text.char_indices().nth(count - fresh).map_or(text.len(), |(at, _)| at);
    let mut out = Vec::with_capacity(runs.len() + fresh);
    let mut at = 0;
    let mut from_end = fresh;
    for run in runs {
        let end = at + run.len;
        if end <= tail {
            at = end;
            out.push(run);
            continue;
        }
        if at < tail {
            out.push(TextRun { len: tail - at, ..run.clone() });
            at = tail;
        }
        for letter in text[at..end].chars() {
            from_end -= 1;
            let newness = (1. - from_end as f32 / fresh as f32) * strength.clamp(0., 1.);
            let leaned = run.color.blend(Hsla { a: FRESH_TINT * newness, ..accent });
            out.push(TextRun { len: letter.len_utf8(), color: Hsla { a: leaned.a * (1. - FRESH_FADE * newness), ..leaned }, ..run.clone() });
        }
        at = end;
    }
    out
}

/// `fresh`: the block is the newest of a streaming reply, so its tail is fresh ink. `images` and
/// `set` are the reply's resolved pictures and their distinct lightbox set, for `Pictures` blocks.
#[allow(clippy::too_many_arguments)]
pub(crate) fn block_view(
    block: &markdown::Block,
    key: &str,
    fresh: f32,
    images: &[crate::pictures::ReplyImage],
    set: &Arc<Vec<crate::pictures::Picture>>,
    prose: Prose,
    theme: &Theme,
    handlers: &Handlers,
) -> AnyElement {
    use markdown::Block;
    match block {
        Block::Paragraph(spans) => {
            let join = if prose.depth > 0 { Join::Line } else { Join::Paragraph };
            div().typography(prose.kind).text_color(prose.ink).child(rich(spans, fresh, prose.kind, prose, join, theme, handlers)).into_any_element()
        }
        // One picture stands as a figure, framed and captioned; several adjacent ones as a strip.
        Block::Pictures(pictures) => {
            if pictures.len() == 1 {
                let reference = &pictures[0].reference;
                match resolved(images, reference, set) {
                    Some((image, index)) => crate::pictures::Figure { image: image.clone(), pictures: set.clone(), index, key: format!("{key}-figure").into() }.into_any_element(),
                    None => crate::pictures::missing(reference, theme).into_any_element(),
                }
            } else {
                let mut row = div().flex().flex_col().gap(px(6.));
                let resolved_pictures: Vec<crate::pictures::Picture> = pictures
                    .iter()
                    .filter_map(|reference| resolved(images, &reference.reference, set).and_then(|(image, _)| image.picture.clone()))
                    .collect();
                if !resolved_pictures.is_empty() {
                    row = row.child(crate::pictures::Strip { pictures: resolved_pictures, key: format!("{key}-pictures").into(), align_end: false });
                }
                for reference in pictures.iter().filter(|reference| resolved(images, &reference.reference, set).and_then(|(image, _)| image.picture.as_ref()).is_none()) {
                    let message = resolved(images, &reference.reference, set).and_then(|(image, _)| image.unavailable.as_deref());
                    row = row.child(crate::pictures::missing_with(&reference.reference, message, theme));
                }
                row.into_any_element()
            }
        }
        Block::Heading(level, spans) => {
            // Document headings step clearly from H1 to H3+; work-log headings stay quiet.
            let (kind, top_pad, colour) = if prose.kind == Type::Reply {
                match *level {
                    1 => (Type::ReplyTitle, 6., prose.strong),
                    2 => (Type::ReplyHeading, 12., prose.strong),
                    3 => (Type::ReplySubheading, 6., prose.strong),
                    _ => (Type::StepStrong, 4., theme.text_soft),
                }
            } else {
                (Type::StepStrong, 2., prose.strong)
            };
            div()
                .pt(px(top_pad))
                .typography(kind)
                .text_color(colour)
                .child(rich(spans, fresh, kind, prose, Join::Paragraph, theme, handlers))
                .into_any_element()
        }
        Block::List { start, items } => {
            let inner = prose.nested();
            let item_gap = if prose.kind == Type::Reply { 6. } else { 3. };
            let mut list = div().flex().flex_col().gap(px(item_gap));
            // Numbers line up on their dot whatever their width, never wrapping off it (a wide
            // digit and its dot outgrow a tight column); bullets sit a little in.
            let marker_width = match start {
                Some(first) => 14. + 10. * (first + items.len() as u64).to_string().len() as f32,
                None => if prose.kind == Type::Reply { 22. } else { 18. },
            };
            for (index, item) in items.iter().enumerate() {
                let marker: AnyElement = match (item.task, start) {
                    (Some(ticked), _) => task_box(ticked, prose.kind.style().line_height, theme).into_any_element(),
                    (None, Some(first)) => div().whitespace_nowrap().text_color(prose.ink).child(format!("{}.", first + index as u64)).into_any_element(),
                    (None, None) => div().pl(px(4.)).text_color(theme.text_dim).child(bullet(prose.depth)).into_any_element(),
                };
                let mut body = div().flex_1().min_w_0().flex().flex_col().gap(px(item_gap));
                for (place, block) in item.blocks.iter().enumerate() {
                    let newest = if index + 1 == items.len() && place + 1 == item.blocks.len() { fresh } else { 0. };
                    body = body.child(block_view(block, &format!("{key}-{index}-{place}"), newest, images, set, inner, theme, handlers));
                }
                list = list.child(
                    div()
                        .flex()
                        .typography(prose.kind)
                        .child(div().flex_none().w(px(marker_width)).when(start.is_some(), |marker| marker.text_right().pr(px(8.))).child(marker))
                        .child(body),
                );
            }
            list.into_any_element()
        }
        Block::Code { language, text } => code_block(language, text, key, theme, handlers).into_any_element(),
        Block::Quote(blocks) => {
            let quiet = Prose { ink: theme.text_soft, ..prose };
            let mut quote = div().pl(px(14.)).border_l_2().border_color(theme.border_strong).flex().flex_col().gap(px(8.));
            for (index, block) in blocks.iter().enumerate() {
                quote = quote.child(block_view(block, &format!("{key}-q{index}"), if index + 1 == blocks.len() { fresh } else { 0. }, images, set, quiet, theme, handlers));
            }
            quote.into_any_element()
        }
        Block::Rule => div().h(px(1.)).my(px(6.)).bg(theme.border).into_any_element(),
        Block::Table { alignments, header, rows } => table_block(key, alignments, header, rows, theme, handlers).into_any_element(),
    }
}

/// Whether an inline code span names a source location (`file:line` or `:line`): a colon followed
/// directly by a digit, not part of a `::` path or a numeric pair like `12:30`.
fn is_code_ref(text: &str) -> bool {
    let bytes = text.as_bytes();
    for (index, &byte) in bytes.iter().enumerate() {
        if byte != b':' {
            continue;
        }
        let Some(&next) = bytes.get(index + 1) else { continue };
        if !next.is_ascii_digit() {
            continue;
        }
        let clean_prefix = index == 0 || (bytes[index - 1] != b':' && !bytes[index - 1].is_ascii_digit());
        if clean_prefix {
            return true;
        }
    }
    false
}

/// Running text with bold, italic, inline code and links, wrapped as one run of text, in `kind`
/// (the type of the block it is in) and `prose`'s inks. Inline code has two inks: identifiers and
/// expressions carry [`Theme::inline_code_ink`] at medium weight, while source references
/// (`file:line`, `:line`) take the quieter [`Theme::inline_code_ref_ink`] at base weight. Neither
/// sits on a ground. `fresh`: its tail is a streaming reply's newest words.
#[allow(clippy::too_many_arguments)]
fn rich(spans: &[Span], fresh: f32, kind: Type, prose: Prose, join: Join, theme: &Theme, handlers: &Handlers) -> AnyElement {
    let mut text = String::new();
    let mut runs = Vec::new();
    let mut links = Vec::new();
    let base = kind.style().weight;
    for span in spans {
        let start = text.len();
        text.push_str(&span.text);
        let is_ref = span.code && is_code_ref(&span.text);
        let mut face = font(if span.code { MONO_FONT } else { kind.style().family });
        face.weight = if span.bold {
            FontWeight(FontWeight::SEMIBOLD.0.max(base.0))
        } else if span.code && !is_ref {
            FontWeight(base.0.max(FontWeight::MEDIUM.0))
        } else {
            base
        };
        if span.italic {
            face.style = FontStyle::Italic;
        }
        let colour: Hsla = if span.link.is_some() {
            theme.accent_text
        } else if span.code {
            if is_ref { theme.inline_code_ref_ink } else { theme.inline_code_ink }
        } else if span.bold {
            prose.strong
        } else {
            prose.ink
        };
        runs.push(TextRun {
            len: text.len() - start,
            font: face,
            color: colour,
            background_color: None,
            underline: span.link.as_ref().map(|_| UnderlineStyle { color: Some(colour), thickness: px(1.), wavy: false }),
            strikethrough: span.strike.then_some(StrikethroughStyle { color: Some(colour), thickness: px(1.) }),
        });
        if let Some(link) = &span.link {
            links.push((start..text.len(), link.clone()));
        }
    }
    if text.is_empty() {
        return div().into_any_element();
    }
    let runs = if fresh > 0. { freshen(&text, runs, theme.accent_text, fresh) } else { runs };
    let shown = SharedString::from(text);
    let styled = StyledText::new(shown.clone()).with_runs(runs);
    let mut selectable = SelectableText::styled(
        handlers.next_block(),
        handlers.scope,
        handlers.selection.clone(),
        shown,
        styled,
        join,
        theme.selection,
    );
    if !links.is_empty() {
        selectable = selectable.with_links(links, handlers.open_link.clone());
    }
    selectable.into_any_element()
}

/// Computed column layout for a Markdown table: proportional shares summing to 1.0 and the total
/// minimum width below which the table scrolls horizontally rather than crushing columns.
#[derive(Clone, Debug, PartialEq)]
struct TableLayout {
    shares: Vec<f32>,
    min_width: f32,
}

/// Estimated mono advance of inline code at `Type::Step` (14pt), with no pill padding.
const CODE_CELL_ADVANCE: f32 = 8.4;

/// Estimated single-line pixel width of a table cell's spans at `Type::Step` (14pt): monospace
/// inline code is wider per glyph.
fn cell_visual_width(spans: &[Span]) -> f32 {
    let mut width = 0.0_f32;
    for span in spans {
        let len = span.text.chars().count() as f32;
        if span.code {
            width += len * CODE_CELL_ADVANCE;
        } else if span.bold {
            width += len * 8.0;
        } else {
            width += len * 7.4;
        }
    }
    width
}

/// Estimated pixel width of the longest unbreakable word/code identifier in a cell, capped so
/// very long URLs still wrap.
fn cell_token_width(spans: &[Span]) -> f32 {
    let mut longest = 0.0_f32;
    for span in spans {
        let char_w = if span.code { CODE_CELL_ADVANCE } else { 7.4 };
        for token in span.text.split_whitespace() {
            let w = token.chars().count() as f32 * char_w;
            longest = longest.max(w);
        }
    }
    longest.min(240.0)
}

fn table_layout(header: &[Vec<Span>], rows: &[Vec<Vec<Span>>]) -> TableLayout {
    let count = header.len().max(rows.iter().map(Vec::len).max().unwrap_or(0));
    if count == 0 {
        return TableLayout { shares: Vec::new(), min_width: 0. };
    }
    const CELL_PAD: f32 = 26.;
    let mut weights = vec![0.0_f32; count];
    let mut floors = vec![0.0_f32; count];
    for col in 0..count {
        // Medium-weight column headers get extra room so single-word headers never break mid-word.
        let head_w = header.get(col).map_or(0.0, |cell| cell_visual_width(cell) * 1.18) + CELL_PAD;
        let head_token_w = header.get(col).map_or(0.0, |cell| cell_token_width(cell) * 1.18) + CELL_PAD;
        let mut cell_ws: Vec<f32> = rows
            .iter()
            .filter_map(|row| row.get(col))
            .map(|cell| cell_visual_width(cell) + CELL_PAD)
            .collect();
        cell_ws.sort_by(f32::total_cmp);
        let max_token_w = rows
            .iter()
            .filter_map(|row| row.get(col))
            .map(|cell| cell_token_width(cell) + CELL_PAD)
            .fold(head_token_w, f32::max);
        let typical = if cell_ws.is_empty() {
            head_w
        } else {
            let idx = (cell_ws.len() - 1) * 85 / 100;
            cell_ws[idx].max(head_w)
        };
        let prose_cap = typical.clamp(62., 280.);
        weights[col] = prose_cap.max(max_token_w);
        floors[col] = head_w.max(max_token_w.min(200.)).clamp(62., 210.);
    }
    let total_weight: f32 = weights.iter().sum::<f32>().max(1.);
    let shares: Vec<f32> = weights.iter().map(|w| w / total_weight).collect();
    let needed = shares
        .iter()
        .zip(&floors)
        .map(|(share, floor)| if *share > 0.001 { floor / share } else { *floor })
        .fold(0.0_f32, f32::max);
    let min_width = needed.min(floors.iter().sum::<f32>() * 1.15).round();
    TableLayout { shares, min_width }
}

/// Framed Markdown table shared by replies and the Plan side pane: tinted header row, proportional
/// column widths, column alignment, subtle hairlines, and horizontal scroll for wide tables.
fn table_block(
    key: &str,
    alignments: &[markdown::Align],
    header: &[Vec<Span>],
    rows: &[Vec<Vec<Span>>],
    theme: &Theme,
    handlers: &Handlers,
) -> impl IntoElement {
    let layout = table_layout(header, rows);
    let count = layout.shares.len();
    let col_edge = Hsla { a: 0.45, ..theme.border };
    let head_ground = Hsla { a: 0.72, ..theme.hover };
    let alt_ground = Hsla { a: 0.28, ..theme.hover };
    let empty: Vec<Span> = Vec::new();

    let render_row = |cells: &[Vec<Span>], strong: bool, tinted: Option<Hsla>, bottom_border: Option<Hsla>| {
        let mut line = div()
            .w_full()
            .flex()
            .items_stretch()
            .when_some(tinted, |line, ground| line.bg(ground))
            .when_some(bottom_border, |line, edge| line.border_b_1().border_color(edge));
        let kind = if strong { Type::StepStrong } else { Type::Step };
        let ink = if strong { theme.text } else { theme.text_body };
        for index in 0..count {
            let cell = cells.get(index).unwrap_or(&empty);
            let join = if index + 1 < count { Join::Cell } else { Join::Line };
            let align = alignments.get(index).copied().unwrap_or_default();
            let last = index + 1 == count;
            let content = rich(cell, 0., kind, Prose::reply(theme), join, theme, handlers);
            let mut box_cell = div()
                .min_w_0()
                .px(px(12.))
                .py(px(7.))
                .flex()
                .items_start()
                .typography(kind)
                .text_color(ink)
                .when(!last, |el| el.w(relative(layout.shares[index])).flex_none().border_r_1().border_color(col_edge))
                .when(last, |el| el.flex_1());
            box_cell = match align {
                markdown::Align::Left => box_cell,
                markdown::Align::Center => box_cell.justify_center().text_center(),
                markdown::Align::Right => box_cell.justify_end().text_right(),
            };
            line = line.child(box_cell.child(div().min_w_0().max_w_full().child(content)));
        }
        line
    };

    let mut inner = div().w_full().min_w(px(layout.min_width)).flex().flex_col();
    if !header.is_empty() {
        let head_border = if rows.is_empty() { None } else { Some(theme.border_strong) };
        inner = inner.child(render_row(header, true, Some(head_ground), head_border));
    }
    for (row_index, cells) in rows.iter().enumerate() {
        let last_row = row_index + 1 == rows.len();
        let tint = (row_index % 2 == 1).then_some(alt_ground);
        let edge = (!last_row).then_some(theme.border);
        inner = inner.child(render_row(cells, false, tint, edge));
    }

    div()
        .w_full()
        .rounded(px(10.))
        .border_1()
        .border_color(theme.border)
        .bg(theme.surface)
        .overflow_hidden()
        .child(
            div()
                .id(SharedString::from(format!("{key}-table")))
                .w_full()
                .overflow_x_scroll()
                .child(inner),
        )
        .tag("markdown-table")
}

/// A task list's box: ticked in the accent, open as a hairline square.
fn task_box(ticked: bool, line_height: f32, theme: &Theme) -> impl IntoElement {
    div().h(px(line_height)).flex().items_center().child(
        div()
            .size(px(13.))
            .rounded(px(3.5))
            .border_1()
            .flex()
            .items_center()
            .justify_center()
            .map(|square| {
                if ticked {
                    square.bg(theme.accent).border_color(theme.accent).child(Icon::Check.view(px(9.), theme.on_accent))
                } else {
                    square.border_color(theme.border_strong)
                }
            }),
    )
}

/// A reply's code: a sheet whose head band names the language and copies the code.
fn code_block(language: &str, text: &str, key: &str, theme: &Theme, handlers: &Handlers) -> impl IntoElement {
    let copy = crate::copy::CopyButton::new(key.to_string(), text.to_string(), "Copy", "copy-code");
    let shown = if text.is_empty() { " " } else { text };
    let styled = crate::highlight::highlighted(language, shown, theme);
    let code = SelectableText::styled(
        handlers.next_block(),
        handlers.scope,
        handlers.selection.clone(),
        shown.to_string(),
        styled,
        Join::Paragraph,
        theme.selection,
    );
    sheet(theme)
        .child(
            head_band(theme)
                .child(
                    div()
                        .flex_1()
                        .typography(Type::Meta)
                        .font_family(crate::typography::MONO_FONT)
                        .text_color(theme.text_faint)
                        .child(if language.is_empty() { "code".to_string() } else { language.to_string() }),
                )
                .child(copy),
        )
        .child(
            div()
                .id(SharedString::from(format!("{key}-code")))
                .overflow_x_scroll()
                .px(px(14.))
                .pt(px(10.))
                .pb(px(12.))
                .child(
                    div()
                        .typography(Type::Code)
                        .whitespace_nowrap()
                        .text_color(theme.text_body)
                        .child(code),
                ),
        )
}

const ATTACHED_FILE_MAX: f32 = 260.;

/// An attached text file that went with a user message: clicking expands the exact text sent.
fn file_chip(file: &AttachedFileShown, theme: &Theme, handlers: &Handlers) -> impl IntoElement {
    let toggle = handlers.toggle.clone();
    let key = file.key.clone();
    let line_words = if file.lines == 1 { "1 line".to_string() } else { format!("{} lines", file.lines) };
    let toggle_head = div()
        .id(ElementId::Name(format!("{}-head", file.key).into()))
        .h(px(34.))
        .px(px(12.))
        .when(file.open, |head| head.flex_1().min_w_0())
        .flex()
        .items_center()
        .gap(px(8.))
        .cursor_pointer()
        .hover(|head| head.bg(theme.hover))
        .on_click(move |_, window, cx| toggle(key.clone(), window, cx))
        .child(Icon::File.view(px(13.), theme.text_dim))
        .child(div().min_w_0().truncate().typography(Type::StepMono).text_color(theme.text_soft).child(file.name.clone()))
        .child(div().flex_none().typography(Type::Meta).text_color(theme.text_faint).child(line_words))
        .child(if file.open { Icon::ChevronDown } else { Icon::ChevronRight }.view(px(10.), theme.text_faint))
        .tag("attached-file-chip");
    let header = div()
        .flex()
        .items_center()
        .child(toggle_head)
        .when(file.open, |row| {
            let copy = crate::copy::CopyButton::new(format!("{}-copy", file.key), file.text.clone(), "Copy", "copy-attached-file");
            row.child(div().flex_none().pr(px(10.)).child(copy))
        });
    div()
        .max_w(relative(BUBBLE_SHARE))
        .when(file.open, |chip| chip.w_full())
        .rounded(px(10.))
        .bg(theme.raised)
        .border_1()
        .border_color(theme.border)
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(header)
        .when(file.open, |chip| {
            chip.child(
                div()
                    .id(ElementId::Name(format!("{}-body", file.key).into()))
                    .max_h(px(ATTACHED_FILE_MAX))
                    .overflow_y_scroll()
                    .border_t_1()
                    .border_color(theme.border)
                    .bg(theme.surface)
                    .px(px(12.))
                    .py(px(10.))
                    .typography(Type::StepMono)
                    .text_color(theme.text_soft)
                    .child(handlers.selectable_plain(file.text.clone(), Join::Paragraph, theme))
                    .tag("attached-file-content"),
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(len: usize, color: Hsla) -> TextRun {
        TextRun { len, font: font(UI_FONT), color, background_color: None, underline: None, strikethrough: None }
    }

    #[test]
    fn fresh_ink_is_the_newest_words_leaning_to_the_accent_and_faint() {
        let ink = Hsla { h: 0., s: 0., l: 0.9, a: 1. };
        let accent = Hsla { h: 0.9, s: 0.8, l: 0.7, a: 1. };
        let text = "Settled words come first, then the newest ones arrive here at the end.";
        let runs = freshen(text, vec![run(10, ink), run(text.len() - 10, ink)], accent, 1.);
        assert_eq!(runs.iter().map(|run| run.len).sum::<usize>(), text.len(), "every byte keeps a run");
        assert_eq!(runs.len(), 2 + FRESH_INK, "the settled part stays whole; each fresh letter is its own run");
        assert_eq!(runs[0].color, ink, "older words are ink");
        let (older, newest) = (runs[runs.len() - FRESH_INK].color, runs.last().unwrap().color);
        assert!(newest.a < older.a, "the newest letter is the faintest");
        assert!((newest.h - accent.h).abs() < (older.h - accent.h).abs() + 1e-3, "and leans furthest to the accent");
        // Shorter than the fresh tail: all of it is fresh, and nothing is lost.
        let short = freshen("Hi.", vec![run(3, ink)], accent, 1.);
        assert_eq!(short.len(), 3);
        // Never faint enough to read as dimmed, and settled it is plain ink again.
        assert!(newest.a >= 1. - FRESH_FADE - 1e-3);
        let settled = freshen(text, vec![run(text.len(), ink)], accent, 0.);
        assert!(settled.iter().all(|run| run.color == ink));
    }

    #[test]
    fn a_reply_reveals_a_sixth_of_what_waits_each_frame_and_never_splits_a_letter() {
        let source = "a".repeat(600);
        assert_eq!(reveal_step(&source, 0, 1), 64, "at most 64 a frame");
        assert_eq!(reveal_step(&source, 588, 1), 590, "at least 2");
        assert_eq!(reveal_step(&source, 540, 1), 550, "a sixth of the 60 waiting");
        assert_eq!(reveal_step(&source, 598, 5), 600, "never past the end");
        let accents = "é".repeat(10);
        let at = reveal_step(&accents, 0, 1);
        assert!(accents.is_char_boundary(at) && at == 4, "two letters, four bytes");
    }

    #[test]
    fn single_line_flattens_line_breaks_without_touching_plain_lines() {
        let plain: SharedString = "Evaluated document.title".into();
        assert_eq!(single_line(&plain), plain);
        let multiline: SharedString = "(async () => {\n  const seq = [];\r\n  window.addEventListener(\"…".into();
        assert_eq!(single_line(&multiline).as_ref(), "(async () => { const seq = []; window.addEventListener(\"…");
    }

    #[test]
    fn source_refs_are_colon_numbered_code_spans() {
        for text in ["human/turn.rs:212–220", "sword.rs:920", ":781", "emplacement.rs:1394,1399", "items/explosive.rs:9,1354–1356"] {
            assert!(is_code_ref(text), "{text} is a source reference");
        }
        for text in ["World::can_turn", "std::mem::take", "LimbLife.bone: &'static str", "ignore: Option<BodyHandle>", "12:30", "{\"code\": 504}", "error.rs"] {
            assert!(!is_code_ref(text), "{text} is not a source reference");
        }
    }

    #[test]
    fn table_columns_weight_short_and_long_columns_proportionally() {
        let cell = |text: &str| vec![Span { text: text.into(), ..Span::default() }];
        let code_cell = |text: &str| vec![Span { text: text.into(), code: true, ..Span::default() }];
        let header = vec![cell("#"), cell("File"), cell("Description")];
        let rows = vec![
            vec![cell("1"), code_cell("panes/plan.rs"), cell("Dedicated side pane for reading formatted plans with revision switching.")],
            vec![cell("2"), code_cell("plan_card.rs"), cell("Compact transcript card with summary preview and decision actions.")],
        ];
        let layout = table_layout(&header, &rows);
        assert_eq!(layout.shares.len(), 3);
        let sum: f32 = layout.shares.iter().sum();
        assert!((sum - 1.0).abs() < 1e-4, "shares sum to 1: {sum}");
        assert!(layout.shares[0] < layout.shares[1], "narrow # column takes less than File");
        assert!(layout.shares[1] < layout.shares[2], "File column takes less than Description");
        assert!(layout.min_width >= 200. && layout.min_width <= 520., "reasonable 3-col min width: {}", layout.min_width);
    }
}
