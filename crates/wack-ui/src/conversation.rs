//! A chat as the transcript shows it: built from the saved history, then kept current from a
//! run's events. Pure data, no drawing, so it is tested here.
//!
//! The rules both paths share:
//! - A user's message starts a turn. A message sent while the agent works ("steering") ends the
//!   current turn and starts the next, so the transcript reads in the order things happened.
//! - Inside a turn, thinking, tool calls and any text written before a tool call are the turn's
//!   work. Text after the last tool call is the reply. While a reply streams it is the reply; if
//!   a tool call follows, it moves into the work as a note.
//! - Feature state saved in the session (`plan`, `todo`) is folded in as it comes, so the mode in
//!   force, the plan awaiting review and the todo list read the same after a relaunch as live.
//!   A plan is shown on the turn that proposed it; only the one still awaiting a decision
//!   (`awaiting`) offers actions. A new message, Discard or Approve clears it.
//! - A background task's news (a note tagged `task:`) is shown where the model read it: in the
//!   work of a turn still working, or, when the model had finished its reply (the chat was idle
//!   and woke), as its own entry followed by the turn that answers it, with no prompt before it.
//! - The user's messages are numbered by counting `Entry::Prompt`s ([`Conversation::prompt_number`]),
//!   exactly as the session counts them (`wack_agent::session`), so rewinding, editing or
//!   retrying "message 3" means the same message to both. A rewind just made is
//!   `Entry::Rewound`, last, until the next run.

use serde_json::Value;
use wack_core::{
    AgentMode, Event, HistoryEntry, Message, Outcome, RetryNotice, Role, Usage,
    llm::Block,
    plan::{PLAN_STATE, PlanState},
    skills::CommandUse,
    tasks::NOTE_PREFIX,
    agents::{AgentInfo, NOTE_PREFIX as AGENT_NOTE_PREFIX},
    mcp_client::NOTE_PREFIX as MCP_NOTE_PREFIX,
    todo::{TODO_STATE, TodoList},
};

use crate::{
    pictures::Picture,
    suggestions::{self, Started, View as SuggestionView},
};

#[derive(Clone, Debug, PartialEq)]
pub enum Entry {
    /// What the user sent. For a slash command `text` is the expanded prompt the model got and
    /// `command` what the user typed, which the transcript shows instead. `suggestion` is the
    /// suggested task the message started, its tail already split from `text`.
    /// `pictures` are the ones the user attached.
    /// `files` are the text files that went with it (picked, dropped, pasted, terminal); `text` is
    /// the message without them.
    /// `refs` are the chats a Chat chat's message referenced with `@`, split from its words.
    Prompt {
        text: String,
        steered: bool,
        command: Option<CommandUse>,
        suggestion: Option<Started>,
        pictures: Vec<Picture>,
        files: Vec<crate::attachments::FileAttachment>,
        refs: Vec<wack_core::chat_refs::ChatRef>,
    },
    Turn(Turn),
    /// The older conversation was summarised here.
    Compacted(Compaction),
    /// Something about the chat rather than a turn: a manual compaction under way or failed.
    Notice { text: String, failed: bool },
    /// A background task reported while the chat was idle.
    News(News),
    /// The user rewound the chat to here and nothing has run since, so it can be undone.
    /// `files`: the rewind put files back too.
    Rewound { files: bool, canvas: bool },
}

/// A compaction boundary in the conversation: what the summary carried into the model's context.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Compaction {
    pub summary: wack_core::compaction::Summary,
    pub tokens_before: Option<u64>,
    pub tokens_after: Option<u64>,
}

/// A background task's news as the model read it.
#[derive(Clone, Debug, PartialEq)]
pub struct News {
    /// `task:<id>:<what>`, or `agent:<id>` for a sub-agent's report (`agent:<id>:interrupted`
    /// for one a quit stopped).
    pub tag: String,
    pub text: String,
}

impl News {
    /// The sub-agent this is from, if it is a sub-agent's.
    pub fn agent(&self) -> Option<&str> {
        self.tag.strip_prefix(AGENT_NOTE_PREFIX).map(|rest| rest.split(':').next().unwrap_or_default())
    }

    /// The task's id, from the tag.
    pub fn task(&self) -> &str {
        self.tag.strip_prefix(NOTE_PREFIX).and_then(|rest| rest.split(':').next()).unwrap_or_default()
    }

    /// What happened: `end`, `lines` or `lost`.
    pub fn what(&self) -> &str {
        self.tag.rsplit(':').next().unwrap_or_default()
    }
}

/// An automatic retry in progress: why the last attempt failed, which retry this is, and when
/// the next attempt fires so the transcript and composer can tick a live countdown.
#[derive(Clone, Debug, PartialEq)]
pub struct RetryState {
    pub reason: String,
    /// 1-based retry number (1 for the first retry, i.e. attempt 2).
    pub retry: u32,
    /// Total automatic retries before giving up.
    pub max_retries: u32,
    /// When the backoff wait began (ms since 1970).
    pub started_at: u64,
    /// Total wait duration in milliseconds.
    pub wait_ms: u64,
}

impl RetryState {
    pub fn from_notice(notice: &RetryNotice, now: u64) -> Self {
        let retry = notice.attempt.saturating_sub(1).max(1);
        let max_retries = notice.max_attempts.saturating_sub(1).max(retry);
        let reason = notice.reason.trim().trim_end_matches('.').to_string();
        Self {
            reason: if reason.is_empty() { "Temporary provider error".into() } else { reason },
            retry,
            max_retries,
            started_at: now,
            wait_ms: notice.wait.as_millis() as u64,
        }
    }

    /// Whole seconds remaining in this backoff wait (0 once the retry is being sent).
    pub fn remaining_secs(&self, now: u64) -> u64 {
        let target = self.started_at.saturating_add(self.wait_ms);
        target.saturating_sub(now).div_ceil(1000)
    }

    /// How far through the wait we are, `0.0..=1.0`.
    pub fn progress(&self, now: u64) -> f32 {
        if self.wait_ms == 0 {
            return 1.0;
        }
        (now.saturating_sub(self.started_at) as f32 / self.wait_ms as f32).clamp(0.0, 1.0)
    }

    /// Headline for the inline retry card ("Retrying in 3s" or "Retrying now…").
    pub fn headline(&self, now: u64) -> String {
        let secs = self.remaining_secs(now);
        if secs > 0 { format!("Retrying in {secs}s") } else { "Retrying now…".into() }
    }

    /// Compact label for the composer's status tab ("Retrying in 3s (1/5)" or "Retrying… (1/5)").
    pub fn short_status(&self, now: u64) -> String {
        let secs = self.remaining_secs(now);
        if secs > 0 {
            format!("Retrying in {secs}s ({}/{})", self.retry, self.max_retries)
        } else {
            format!("Retrying… ({}/{})", self.retry, self.max_retries)
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Turn {
    pub steps: Vec<Step>,
    /// Text since the last tool call.
    pub reply: String,
    /// Milliseconds since 1970, when known.
    pub started: Option<u64>,
    pub ended: Option<u64>,
    pub usage: Usage,
    pub live: bool,
    pub waiting_for_answer: bool,
    pub end: Option<TurnEnd>,
    /// A retry is pending: why it failed, which retry it is, and when the next try fires.
    pub retrying: Option<RetryState>,
    /// The plan this turn proposed for review.
    pub proposal: Option<Proposal>,
    /// Things the app told the user at the start of the turn (such as an automatic title that
    /// could not be generated), shown above the turn's work and reply; not saved.
    pub leading_notices: Vec<String>,
    /// Things the app told the user during the turn, such as a plan it could not read. Shown
    /// after the reply; not saved, so they do not come back after a relaunch.
    pub notices: Vec<String>,
    /// Live thinking deltas join the last thought until anything else happens.
    thinking_open: bool,
    /// Number of steps already committed to the session, so a pre-text retry reset can cleanly
    /// discard an abandoned attempt's thinking or incomplete tool call without touching earlier work.
    committed_steps: usize,
}

/// The model's reasoning, as one step of a turn.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Thought {
    pub text: String,
    /// When its first words came, while it is live (milliseconds since 1970).
    pub started: Option<u64>,
    /// How long the model thought, once known: measured by the agent from its first reasoning
    /// tokens to the first words or call after it (`Event::Thought`, saved with the reply), or
    /// here from its first words to whatever came next.
    pub ms: Option<u64>,
}

impl Thought {
    pub fn new(text: impl Into<String>) -> Self {
        Self { text: text.into(), ..Self::default() }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    Thought(Thought),
    /// Text the model wrote between tool calls.
    Note(String),
    Tool(ToolStep),
    /// Auto-compaction running inside a live turn.
    Compacting,
    /// Auto-compaction finished inside a turn: lifted out of work logs as its own card.
    Compacted(Compaction),
    /// A background task reported while the turn worked.
    Task(News),
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolStep {
    pub id: String,
    pub name: String,
    /// `None` while the call is still being written.
    pub input: Option<Value>,
    pub result: Option<ToolResult>,
    /// A call as it is written, before its input is whole: how much has come, and for a canvas
    /// call what it is drawing.
    pub writing: Option<Writing>,
    /// Transient live progress emitted while the tool is running (`Event::ToolUpdate`).
    /// Never saved to disk; cleared when `result` arrives.
    pub progress: Option<String>,
    /// When the model began writing it, while live (milliseconds since 1970).
    pub started: Option<u64>,
}

/// A call while the model writes it: how much has come, the start of it (where a path is), and
/// for a `canvas` call the artboard it is on.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Writing {
    pub chars: usize,
    pub artboard: Option<String>,
    /// The first few hundred characters, where a call names its file.
    head: String,
    /// The end of what has come, where the next name may start.
    tail: String,
}

impl Writing {
    /// A call this far along, for gallery scenes.
    pub fn shown(chars: usize, artboard: Option<&str>) -> Self {
        Self { chars, artboard: artboard.map(str::to_string), head: String::new(), tail: String::new() }
    }

    /// The file the call names, once its `path` (or `file_path`) has come whole.
    pub fn path(&self) -> Option<String> {
        for key in ["\"path\"", "\"file_path\""] {
            let Some(at) = self.head.find(key) else { continue };
            let rest = self.head[at + key.len()..].trim_start().strip_prefix(':')?.trim_start().strip_prefix('"')?;
            let end = rest.find('"')?;
            return Some(rest[..end].to_string());
        }
        None
    }

    /// Takes the next piece of the call's input.
    fn push(&mut self, json: &str, track_canvas: bool) {
        const TAIL: usize = 400;
        const HEAD: usize = 300;
        self.chars += json.chars().count();
        if self.head.len() < HEAD {
            self.head.extend(json.chars().take(HEAD - self.head.len()));
        }
        if !track_canvas {
            return;
        }
        self.tail.push_str(json);
        if self.tail.contains("\"name\"")
            && let Some(name) = wack_canvas::tools::writing_name(&self.tail)
        {
            self.artboard = Some(name);
        }
        if self.tail.len() > TAIL {
            let mut cut = self.tail.len() - TAIL;
            while !self.tail.is_char_boundary(cut) {
                cut += 1;
            }
            self.tail.drain(..cut);
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolResult {
    pub text: String,
    pub is_error: bool,
    /// The pictures it returned, as the model was sent them.
    pub pictures: Vec<Picture>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TurnEnd {
    Done,
    Stopped,
    CutOff,
    Refused,
    Failed(String),
}

/// Where a proposed plan stands in the chat's planning lifecycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProposalStatus {
    /// Submitted and waiting on the user's decision.
    AwaitingReview,
    /// Approved by the user and active (or carried out) in Build mode.
    Approved,
    /// Currently being revised in Plan or Ultra Plan mode before a replacement lands.
    Revising,
    /// Superseded by a newer plan revision in this chat.
    Revised,
    /// Abandoned by the user (Discard, or returning to Build without approving a draft).
    Discarded,
}

impl ProposalStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::AwaitingReview => "Awaiting review",
            Self::Approved => "Approved",
            Self::Revising => "Revising",
            Self::Revised => "Revised",
            Self::Discarded => "Discarded",
        }
    }
}

/// Identifies a plan document in a chat, linking transcript cards and the Plan side pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PlanDocId {
    /// A proposal attached to conversation entry `index`.
    Turn(usize),
    /// A plan surviving in session state after its proposing turn was compacted away.
    Saved,
}

/// One plan revision shown in the Plan side pane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanDoc {
    pub id: PlanDocId,
    /// 1-based revision number in chronological order within the chat.
    pub version: usize,
    pub title: String,
    pub markdown: String,
    pub ultra: bool,
    pub status: ProposalStatus,
}

/// Extracts a concise display title from a Markdown plan: the first `#` heading near the top
/// (stripped of inline formatting), else the first non-empty non-rule line, else a fallback.
pub fn plan_title(markdown: &str) -> String {
    let heading = markdown.lines().map(str::trim).take(8).find_map(|line| {
        let stripped = line.strip_prefix('#')?.trim_start_matches('#').trim();
        (!stripped.is_empty()).then_some(stripped)
    });
    let raw = heading.or_else(|| {
        markdown
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty() && !line.chars().all(|c| matches!(c, '-' | '=' | '*' | '_')))
    });
    let Some(raw) = raw else {
        return "Implementation plan".to_string();
    };
    // Strip inline Markdown emphasis/code markers by parsing that single line.
    let plain = match crate::markdown::parse(raw).into_iter().next() {
        Some(crate::markdown::Block::Paragraph(spans) | crate::markdown::Block::Heading(_, spans)) => {
            crate::markdown::plain_text(&spans)
        }
        _ => raw.to_string(),
    };
    let trimmed = plain.trim();
    if trimmed.is_empty() {
        return "Implementation plan".to_string();
    }
    let short: String = trimmed.chars().take(120).collect();
    if short.len() < trimmed.len() { format!("{short}…") } else { short }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Proposal {
    pub text: String,
    /// Proposed in Ultra Plan: drawn in the prism.
    pub ultra: bool,
    pub status: ProposalStatus,
}

/// The plan card's passing state: a Discard waiting to be confirmed, a word after Copy or Save.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlanView {
    pub confirming_discard: bool,
    pub notice: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Conversation {
    /// One public swarm board per originating slash command, even across steering turns.
    pub boards: std::collections::BTreeMap<usize, wack_core::agents::swarm::Board>,
    pub entries: Vec<Entry>,
    /// The mode in force and the plan awaiting review, as the session last recorded them.
    pub plan: PlanState,
    /// The entry whose turn holds the plan awaiting review.
    pub awaiting: Option<usize>,
    pub todos: TodoList,
    pub plan_view: PlanView,
    /// The chat's sub-agents as its registry has them now, by the call that started each one's
    /// latest round. Kept by the chat, not folded from events: they work outside the run.
    pub agents: std::collections::HashMap<String, AgentInfo>,
    /// Suggested tasks this chat's own messages started, by suggestion id. Read from the
    /// transcript the way version 2 did, so it is right after a relaunch too.
    pub started: std::collections::HashSet<String>,
    /// What cards' state comes from besides the transcript — dismissals, queue and opened
    /// chats — kept by the chat, which knows the store and its queue.
    pub suggestion_view: SuggestionView,
    /// MCP notes saved before the message of the run they belong to, held for its turn.
    held_notices: Vec<String>,
    /// Every saved picture of the conversation, oldest first: what a reply's `img:` reference
    /// is looked up in.
    pub pictures: Vec<Picture>,
    /// The step-summary model's labels for settled groups, by the id of each group's first call
    /// (`wack_core::step_summary`). Kept by the chat, beside its session file.
    pub summaries: std::collections::HashMap<String, String>,
    /// When each summary that arrived this session did, so its line shows it coming in.
    pub named: std::collections::HashMap<String, std::time::Instant>,
    /// The step-summary model's words for live groups' work so far, by group id, as each burst
    /// of calls settles: what a live group's line says between steps. Never saved: the group's
    /// own summary replaces it once it settles.
    pub live_summaries: std::collections::HashMap<String, LiveSummary>,
    /// Finished turns keep their work open rather than folding it behind "Worked for" over their
    /// answer: a sub-agent's view, whose work is the point.
    pub keep_finished_open: bool,
}

/// The step-summary model's words for a live group's latest burst of calls.
#[derive(Clone, Debug, PartialEq)]
pub struct LiveSummary {
    /// The newest call they cover: the line shows them while it is still the group's newest.
    pub through: String,
    /// They cover the group from its first call, so they can name the group when it settles.
    pub whole: bool,
    pub text: String,
    /// When they arrived, so the line shows them coming in.
    pub at: std::time::Instant,
}

impl Turn {
    fn new(started: Option<u64>, live: bool) -> Self {
        Self { started, live, ..Self::default() }
    }

    /// Moves the reply so far into the work, because a tool call or thinking follows it.
    fn settle_reply(&mut self) {
        let text = std::mem::take(&mut self.reply);
        if !text.trim().is_empty() {
            self.steps.push(Step::Note(text.trim().to_string()));
        }
    }

    /// Drops a live `Step::Compacting` placeholder when the turn moved on without compacting
    /// (for instance, a threshold compaction that failed silently before retrying the request).
    fn clear_compacting(&mut self) {
        if matches!(self.steps.last(), Some(Step::Compacting)) {
            self.steps.pop();
        }
    }

    fn push_text(&mut self, text: &str) {
        self.clear_compacting();
        self.thinking_open = false;
        self.retrying = None;
        self.reply.push_str(text);
    }

    /// Whether the model is currently streaming reasoning tokens.
    pub fn is_thinking(&self) -> bool {
        self.thinking_open
    }

    fn push_thinking(&mut self, text: &str, streaming: bool, now: Option<u64>) {
        // Ignore leading whitespace-only deltas so they neither open an empty row nor start the
        // live thinking clock before actual reasoning arrives.
        if streaming && !self.thinking_open && text.trim().is_empty() {
            return;
        }
        self.clear_compacting();
        self.retrying = None;
        self.settle_reply();
        match self.steps.last_mut() {
            Some(Step::Thought(thought)) if streaming && self.thinking_open => thought.text.push_str(text),
            _ => self.steps.push(Step::Thought(Thought { text: text.to_string(), started: now, ms: None })),
        }
        self.thinking_open = streaming;
    }

    /// The live thought is over: something else came at `now`. Its time is how long it ran,
    /// until the agent says how long the model really thought.
    fn close_thought(&mut self, now: u64) {
        if !self.thinking_open {
            return;
        }
        self.thinking_open = false;
        if let Some(Step::Thought(thought)) = self.steps.last_mut()
            && thought.ms.is_none()
            && let Some(started) = thought.started
        {
            thought.ms = Some(now.saturating_sub(started));
        }
    }

    /// The reply now ending thought for `ms`: its latest thought takes that time.
    fn set_thought_time(&mut self, ms: u64) {
        let thought = self.steps.iter_mut().rev().find_map(|step| match step {
            Step::Thought(thought) => Some(thought),
            _ => None,
        });
        if let Some(thought) = thought {
            thought.ms = Some(ms);
        }
    }

    fn tool(&mut self, id: &str) -> Option<&mut ToolStep> {
        self.steps.iter_mut().rev().find_map(|step| match step {
            Step::Tool(tool) if tool.id == id => Some(tool),
            _ => None,
        })
    }

    fn push_tool(&mut self, id: &str, name: &str, input: Option<Value>) {
        self.clear_compacting();
        self.thinking_open = false;
        self.retrying = None;
        self.settle_reply();
        match self.tool(id) {
            Some(tool) => {
                if input.is_some() {
                    tool.input = input;
                }
            }
            None => self.steps.push(Step::Tool(ToolStep { id: id.into(), name: name.into(), input, result: None, writing: None, progress: None, started: None })),
        }
    }

    /// A piece of a call's input as the model writes it, so the transcript can say what is
    /// coming ("Writing the plan", "Writing retry.rs") and the canvas board what it draws.
    fn push_tool_input(&mut self, id: &str, json: &str) {
        if let Some(tool) = self.tool(id)
            && tool.input.is_none()
        {
            let is_canvas = tool.name == wack_canvas::tools::CANVAS;
            tool.writing.get_or_insert_with(Writing::default).push(json, is_canvas);
        }
    }

    fn push_tool_update(&mut self, id: &str, text: &str) {
        if let Some(tool) = self.tool(id)
            && tool.result.is_none()
        {
            tool.progress = Some(text.to_string());
        }
    }

    /// The reply being written was cut off for a steered message: a tool call it had only begun
    /// never ran and is not in the conversation, so it goes; thinking stops being live.
    fn interrupt(&mut self) {
        self.steps.retain(|step| !matches!(step, Step::Tool(tool) if tool.input.is_none() && tool.result.is_none()));
        self.thinking_open = false;
        self.retrying = None;
        self.committed_steps = self.steps.len();
    }

    /// Discards uncommitted thinking or incomplete tool calls from an attempt that failed before
    /// producing any visible text and is about to be retried cleanly.
    fn reset_attempt(&mut self) {
        self.steps.truncate(self.committed_steps);
        self.thinking_open = false;
    }

    /// Drops any incomplete tool call when entering a retry wait (keeping any visible partial text
    /// that was already saved to the session).
    fn begin_retry(&mut self, notice: &RetryNotice, now: u64) {
        self.steps.retain(|step| !matches!(step, Step::Tool(tool) if tool.input.is_none() && tool.result.is_none()));
        self.thinking_open = false;
        self.committed_steps = self.steps.len();
        self.retrying = Some(RetryState::from_notice(notice, now));
    }

    fn push_result(&mut self, id: &str, text: &str, is_error: bool, pictures: Vec<Picture>) {
        self.thinking_open = false;
        if let Some(tool) = self.tool(id) {
            tool.progress = None;
            tool.result = Some(ToolResult { text: text.to_string(), is_error, pictures });
        }
        self.committed_steps = self.steps.len();
    }

    fn add_usage(&mut self, usage: Option<Usage>) {
        self.thinking_open = false;
        self.committed_steps = self.steps.len();
        if let Some(usage) = usage {
            self.usage.input += usage.input;
            self.usage.output += usage.output;
            self.usage.cache_read += usage.cache_read;
            self.usage.cache_write += usage.cache_write;
        }
    }

    /// Tool calls still waiting for a result.
    pub fn running_tools(&self) -> impl Iterator<Item = &ToolStep> {
        self.steps.iter().filter_map(|step| match step {
            Step::Tool(tool) if tool.result.is_none() => Some(tool),
            _ => None,
        })
    }
}

impl Conversation {
    /// The canvas call the model is writing now, if any: what the board says is coming.
    pub fn canvas_writing(&self) -> Option<Writing> {
        let Some(Entry::Turn(turn)) = self.entries.last() else { return None };
        turn.steps.iter().rev().find_map(|step| match step {
            Step::Tool(tool) if tool.name == wack_canvas::tools::CANVAS && tool.input.is_none() => tool.writing.clone(),
            _ => None,
        })
    }

    /// Only prompt/turn pairs carry a user's intent. Wakes, work and app notes are separate.
    pub fn autocomplete_context(&self) -> Option<wack_core::autocomplete::Context> {
        let mut context = wack_core::autocomplete::Context::default();
        let mut latest = true;
        for pair in self.entries.windows(2).rev() {
            let [Entry::Prompt { text, command, .. }, Entry::Turn(turn)] = pair else { continue };
            let complete = matches!(turn.end, Some(TurnEnd::Done)) && !turn.live;
            let reply = if complete { turn.reply.trim() } else { "" };
            if latest && reply.is_empty() {
                return None;
            }
            latest = false;
            let typed = command.as_ref().map(CommandUse::line);
            if !context.push(typed.as_deref().unwrap_or(text), reply) {
                break;
            }
        }
        (!latest).then_some(context)
    }

    /// The transcript of a saved chat.
    pub fn from_history(history: &[HistoryEntry]) -> Self {
        let mut conversation = Self::default();
        for (index, entry) in history.iter().enumerate() {
            match entry {
                HistoryEntry::Compacted { summary, tokens_before, tokens_after } => {
                    let compaction = Compaction {
                        summary: summary.clone(),
                        tokens_before: *tokens_before,
                        tokens_after: *tokens_after,
                    };
                    if mid_turn_compaction(history, index + 1)
                        && let Some(turn) = conversation.current()
                    {
                        turn.settle_reply();
                        turn.thinking_open = false;
                        turn.steps.push(Step::Compacted(compaction));
                    } else {
                        conversation.close_turn(None);
                        conversation.entries.push(Entry::Compacted(compaction));
                    }
                }
                HistoryEntry::Message { message, usage, at, command, thought_ms } => {
                    conversation.replay(message, *usage, *at, command.clone(), *thought_ms)
                }
                HistoryEntry::State { key, value } => {
                    if let Some(board) = wack_core::agents::swarm::Board::saved(key, value) {
                        conversation.board(board);
                    } else {
                        conversation.apply_state(key, value);
                    }
                }
                HistoryEntry::Note { tag, text, at } if tag.starts_with(NOTE_PREFIX) || tag.starts_with(AGENT_NOTE_PREFIX) => {
                    conversation.news(News { tag: tag.clone(), text: text.clone() }, *at, false)
                }
                // A server that failed or stopped: the model was told, and the transcript says so.
                HistoryEntry::Note { tag, text, .. } if tag.starts_with(MCP_NOTE_PREFIX) => conversation.held_notices.push(text.clone()),
                HistoryEntry::Note { tag, text, .. } => conversation.answer_questions(tag, text),
                // Always last; added after the final turn closes.
                HistoryEntry::Rewound { .. } => {}
            }
        }
        conversation.flush_notices();
        conversation.close_turn(None);
        Self::close_questions(&mut conversation.entries);
        if let Some(HistoryEntry::Rewound { files, canvas }) = history.last() {
            conversation.entries.push(Entry::Rewound { files: *files, canvas: *canvas });
        }
        conversation
    }

    fn replay(&mut self, message: &Message, usage: Option<Usage>, at: Option<u64>, command: Option<CommandUse>, thought_ms: Option<u64>) {
        match message.role {
            Role::User => {
                let results: Vec<_> = message
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        Block::ToolResult { tool_use_id, content, is_error, images } => {
                            Some((tool_use_id, content, *is_error, images.iter().map(Picture::of_image).collect::<Vec<_>>()))
                        }
                        _ => None,
                    })
                    .collect();
                let text = message.text();
                let attached = Picture::of_message(&message.content);
                self.remember(&attached);
                if results.is_empty() {
                    self.begin(&text, false, at, false, command, attached);
                    return;
                }
                for (.., pictures) in &results {
                    self.remember(pictures);
                }
                if let Some(turn) = self.current() {
                    for (id, content, is_error, pictures) in results {
                        turn.push_result(id, content, is_error, pictures);
                    }
                    if at.is_some() {
                        turn.ended = at;
                    }
                }
                // Text beside tool results was sent while the agent worked.
                if !text.trim().is_empty() {
                    self.begin(&text, true, at, false, None, attached);
                }
            }
            Role::Assistant => {
                self.flush_notices();
                let Some(turn) = self.current() else {
                    return;
                };
                for block in &message.content {
                    match block {
                        Block::Text { text } => turn.push_text(text),
                        Block::Thinking { text, .. } if !text.trim().is_empty() => {
                            turn.push_thinking(text, false, None);
                            if let Some(ms) = thought_ms {
                                turn.set_thought_time(ms);
                            }
                        }
                        Block::ToolUse { id, name, input } => turn.push_tool(id, name, Some(input.clone())),
                        _ => {}
                    }
                }
                turn.add_usage(usage);
                if at.is_some() {
                    turn.ended = at;
                }
            }
        }
    }

    fn board(&mut self, board: wack_core::agents::swarm::Board) {
        if let Some(index) = self.entries.iter().rposition(|entry| matches!(entry, Entry::Prompt { command: Some(c), .. } if c.is_swarm())) {
            self.boards.insert(index, board);
        }
    }

    /// Folds in a feature's saved state.
    pub fn apply_state(&mut self, key: &str, value: &Value) {
        match key {
            key if key.starts_with(wack_core::agents::swarm::PREFIX) => {
                if let Ok(board) = serde_json::from_value(value.clone()) { self.board(board); }
            }
            PLAN_STATE => {
                let Some(state) = PlanState::from_value(value) else {
                    return;
                };
                match &state.plan {
                    Some(text) if self.plan.plan.as_ref() != Some(text) || self.awaiting.is_none() => {
                        for entry in &mut self.entries {
                            if let Entry::Turn(turn) = entry
                                && let Some(proposal) = &mut turn.proposal
                                && matches!(proposal.status, ProposalStatus::AwaitingReview | ProposalStatus::Revising)
                            {
                                proposal.status = ProposalStatus::Revised;
                            }
                        }
                        let ultra = state.mode == AgentMode::UltraPlan;
                        let index = self.entries.iter().rposition(|entry| matches!(entry, Entry::Turn(_)));
                        if let Some(index) = index
                            && let Entry::Turn(turn) = &mut self.entries[index]
                        {
                            turn.proposal = Some(Proposal {
                                text: text.clone(),
                                ultra,
                                status: ProposalStatus::AwaitingReview,
                            });
                        }
                        self.awaiting = index;
                        self.plan_view = PlanView::default();
                    }
                    Some(_) => {}
                    None => {
                        if let Some(index) = self.awaiting.take() {
                            let new_turn_followed = self.entries.len() > index + 1;
                            if let Some(Entry::Turn(turn)) = self.entries.get_mut(index)
                                && let Some(proposal) = &mut turn.proposal
                            {
                                proposal.status = if state.mode == AgentMode::Build
                                    && new_turn_followed
                                    && state.approved.as_deref() == Some(proposal.text.as_str())
                                {
                                    ProposalStatus::Approved
                                } else if state.mode.planning() {
                                    ProposalStatus::Revising
                                } else {
                                    ProposalStatus::Discarded
                                };
                            }
                        } else if state.mode == AgentMode::Build && state.draft.is_none() {
                            // Returning to Build while revising abandons the draft.
                            for entry in &mut self.entries {
                                if let Entry::Turn(turn) = entry
                                    && let Some(proposal) = &mut turn.proposal
                                    && proposal.status == ProposalStatus::Revising
                                {
                                    proposal.status = ProposalStatus::Discarded;
                                }
                            }
                        }
                        self.plan_view = PlanView::default();
                    }
                }
                self.plan = state;
            }
            TODO_STATE => self.todos = TodoList::from_value(value).unwrap_or_default(),
            _ => {}
        }
    }

    /// The plan awaiting review, if any.
    pub fn awaiting_plan(&self) -> Option<&Proposal> {
        match self.entries.get(self.awaiting?) {
            Some(Entry::Turn(turn)) => turn.proposal.as_ref(),
            _ => None,
        }
    }

    /// The user discarded the plan: back to Build, the proposal kept as discarded.
    pub fn discard_plan(&mut self) {
        if let Some(index) = self.awaiting.take()
            && let Some(Entry::Turn(turn)) = self.entries.get_mut(index)
            && let Some(proposal) = &mut turn.proposal
        {
            proposal.status = ProposalStatus::Discarded;
        }
        for entry in &mut self.entries {
            if let Entry::Turn(turn) = entry
                && let Some(proposal) = &mut turn.proposal
                && proposal.status == ProposalStatus::Revising
            {
                proposal.status = ProposalStatus::Discarded;
            }
        }
        self.plan.mode = AgentMode::Build;
        self.plan.plan = None;
        self.plan.draft = None;
        self.plan_view = PlanView::default();
    }

    /// Every plan document in this chat in chronological order, plus any active session-state plan
    /// whose proposing turn was compacted away.
    pub fn plans(&self) -> Vec<PlanDoc> {
        let mut docs: Vec<PlanDoc> = Vec::new();
        for (index, entry) in self.entries.iter().enumerate() {
            if let Entry::Turn(turn) = entry
                && let Some(proposal) = &turn.proposal
            {
                let version = docs.len() + 1;
                docs.push(PlanDoc {
                    id: PlanDocId::Turn(index),
                    version,
                    title: plan_title(&proposal.text),
                    markdown: proposal.text.clone(),
                    ultra: proposal.ultra,
                    status: proposal.status,
                });
            }
        }
        // After compaction, the proposing turn may be gone while session state still holds the plan.
        let fallback = if let Some(text) = &self.plan.plan {
            let covered = self.awaiting.is_some()
                && docs.iter().any(|doc| doc.status == ProposalStatus::AwaitingReview && doc.markdown == *text);
            (!covered).then_some((text, ProposalStatus::AwaitingReview, self.plan.mode == AgentMode::UltraPlan))
        } else if let Some(text) = &self.plan.draft {
            let covered = docs.iter().any(|doc| doc.markdown == *text);
            (!covered).then_some((text, ProposalStatus::Revising, self.plan.mode == AgentMode::UltraPlan))
        } else if let Some(text) = &self.plan.approved {
            let covered = docs.iter().any(|doc| doc.status == ProposalStatus::Approved && doc.markdown == *text);
            (!covered).then_some((text, ProposalStatus::Approved, false))
        } else {
            None
        };
        if let Some((text, status, ultra)) = fallback {
            let version = docs.len() + 1;
            docs.push(PlanDoc {
                id: PlanDocId::Saved,
                version,
                title: plan_title(text),
                markdown: text.clone(),
                ultra,
                status,
            });
        }
        docs
    }

    /// Looks up a single plan document by id.
    pub fn plan_doc(&self, id: PlanDocId) -> Option<PlanDoc> {
        self.plans().into_iter().find(|doc| doc.id == id)
    }

    /// Resolve the original calls in place, including questions asked before steering.
    fn answer_questions(&mut self, tag: &str, text: &str) {
        if !tag.starts_with(wack_core::ask::ANSWER_PREFIX) { return; }
        if let Some(turn) = self.current() {
            turn.settle_reply();
            turn.waiting_for_answer = false;
        }
        for (id, result) in wack_core::ask::answer_results(tag, text) {
            for entry in self.entries.iter_mut().rev() {
                if let Entry::Turn(turn) = entry
                    && let Some(tool) = turn.tool(&id)
                    && tool.name == wack_core::ask::ASK_USER_QUESTION
                    && let Some(outcome) = &mut tool.result
                    && outcome.text == wack_core::ask::PENDING
                {
                    outcome.text = result.to_string();
                    break;
                }
            }
        }
    }

    /// The turn still being written to, if the last entry is one.
    fn current(&mut self) -> Option<&mut Turn> {
        match self.entries.last_mut() {
            Some(Entry::Turn(turn)) => Some(turn),
            _ => None,
        }
    }

    /// The share of the prompt tokens the provider served from its cache, over every turn: what
    /// was read from cache against everything sent (read, written and uncached). `None` until a
    /// reply reports its usage.
    pub fn cache_rate(&self) -> Option<f32> {
        let (read, sent) = self.entries.iter().fold((0u64, 0u64), |(read, sent), entry| match entry {
            Entry::Turn(turn) => (read + turn.usage.cache_read, sent + turn.usage.input + turn.usage.cache_read + turn.usage.cache_write),
            _ => (read, sent),
        });
        (sent > 0).then(|| read as f32 / sent as f32)
    }

    pub fn last_turn(&self) -> Option<&Turn> {
        self.entries.iter().rev().find_map(|entry| match entry {
            Entry::Turn(turn) => Some(turn),
            _ => None,
        })
    }

    /// Ends the current turn as finished, unless it already ended.
    fn close_turn(&mut self, at: Option<u64>) {
        if let Some(turn) = self.current() {
            if let Some(now) = at {
                turn.close_thought(now);
            }
            turn.clear_compacting();
            turn.live = false;
            turn.thinking_open = false;
            turn.retrying = None;
            turn.committed_steps = turn.steps.len();
            if at.is_some() {
                turn.ended = at;
            }
            if turn.end.is_none() {
                turn.end = Some(TurnEnd::Done);
            }
        }
    }

    /// Shows a background task's news: in the work of a turn that is working, or on its own
    /// with a fresh turn after it when the model had finished (the chat woke for it).
    fn news(&mut self, news: News, at: Option<u64>, live: bool) {
        let after_prompt = matches!(self.entries.iter().rev().nth(1), Some(Entry::Prompt { .. }));
        let working = match self.current() {
            None => false,
            Some(turn) => {
                let empty = turn.steps.is_empty() && turn.reply.trim().is_empty();
                if empty { after_prompt } else { turn.reply.trim().is_empty() || turn.running_tools().next().is_some() }
            }
        };
        if working {
            if let Some(turn) = self.current() {
                turn.thinking_open = false;
                turn.steps.push(Step::Task(news));
            }
            return;
        }
        // An empty turn waiting for this news (a wake) moves after it.
        let waiting = match self.entries.last() {
            Some(Entry::Turn(turn)) if turn.steps.is_empty() && turn.reply.trim().is_empty() => Some((turn.started, turn.live)),
            _ => None,
        };
        let (started, live) = match waiting {
            Some(waiting) => {
                self.entries.pop();
                waiting
            }
            None => {
                self.close_turn(None);
                (at, live)
            }
        };
        self.entries.push(Entry::News(news));
        self.entries.push(Entry::Turn(Turn::new(started.or(at), live)));
    }

    /// The number of the user's message at entry `index`: how many came before it.
    pub fn prompt_number(&self, index: usize) -> usize {
        self.entries[..index.min(self.entries.len())].iter().filter(|entry| matches!(entry, Entry::Prompt { .. })).count()
    }

    /// The user's `number`-th message (from 0).
    pub fn prompt(&self, number: usize) -> Option<&Entry> {
        self.entries.iter().filter(|entry| matches!(entry, Entry::Prompt { .. })).nth(number)
    }

    /// How many messages the user has sent.
    pub fn prompt_count(&self) -> usize {
        self.entries.iter().filter(|entry| matches!(entry, Entry::Prompt { .. })).count()
    }

    /// Takes away the offer to undo a rewind: a run is starting, which writes to the chat.
    /// Whether there was one.
    pub fn forget_rewind(&mut self) -> bool {
        if matches!(self.entries.last(), Some(Entry::Rewound { .. })) {
            self.entries.pop();
            return true;
        }
        false
    }

    /// The chat woke to tell the model what its background tasks reported.
    pub fn wake(&mut self, now: u64) {
        self.close_turn(None);
        self.entries.push(Entry::Turn(Turn::new(Some(now), true)));
    }

    /// Re-opens the latest turn to continue after a failure without losing completed steps.
    pub fn resume(&mut self, now: u64) {
        if let Some(Entry::Turn(turn)) = self.entries.last_mut() {
            turn.live = true;
            turn.end = None;
            turn.ended = None;
            turn.retrying = None;
            turn.committed_steps = turn.steps.len();
            if turn.started.is_none() {
                turn.started = Some(now);
            }
        } else {
            self.entries.push(Entry::Turn(Turn::new(Some(now), true)));
        }
    }

    /// Keeps the saved pictures among `pictures` for replies to name. Live attachments know the
    /// id they will save as (`Attachment::image`), so a reply can name a picture from the very
    /// turn it arrived in.
    fn remember(&mut self, pictures: &[Picture]) {
        for picture in pictures {
            if picture.id.is_some() && !self.pictures.iter().any(|known| known.key == picture.key) {
                self.pictures.push(picture.clone());
            }
        }
    }

    fn begin(&mut self, text: &str, steered: bool, at: Option<u64>, live: bool, command: Option<CommandUse>, pictures: Vec<Picture>) {
        // A Chat chat's message ends in the chats it referenced with `@`: the words keep their
        // `@"Name"`, and the section is the model's, not the transcript's.
        let (words, refs) = wack_core::chat_refs::split(text);
        let text = words.as_str();
        // A turn left waiting after news, which nothing answered, is not shown.
        if let Some(Entry::Turn(turn)) = self.entries.last()
            && !turn.live
            && turn.steps.is_empty()
            && turn.reply.trim().is_empty()
            && matches!(self.entries.iter().rev().nth(1), Some(Entry::News(_)))
        {
            self.entries.pop();
        }
        self.close_turn(if steered { at } else { None });
        // A message that started a suggested task carries a generated tail: it never shows, its
        // words are the prompt, and the suggestion reads as started here.
        let (text, suggestion) = match command {
            Some(_) => (text.to_string(), None),
            None => suggestions::split(text),
        };
        // Long pastes travel as a section after the words; the bubble shows them as files.
        let (text, files) = match command {
            Some(_) => (text, Vec::new()),
            None => {
                let (words, files) = crate::attachments::split(&text);
                (words.to_string(), files)
            }
        };
        if let Some(started) = &suggestion {
            self.started.insert(started.id.clone());
            self.suggestion_view.queued.remove(&started.id);
        }
        self.remember(&pictures);
        self.entries.push(Entry::Prompt { text, steered, command, suggestion, pictures, files, refs });
        let mut turn = Turn::new(at, live);
        turn.notices = std::mem::take(&mut self.held_notices);
        self.entries.push(Entry::Turn(turn));
    }

    /// Hands held MCP notes to the turn now going.
    fn flush_notices(&mut self) {
        if self.held_notices.is_empty() {
            return;
        }
        let held = std::mem::take(&mut self.held_notices);
        match self.current() {
            Some(turn) => turn.notices.extend(held),
            None => self.held_notices = held,
        }
    }

    /// The user sent a message and a run is starting.
    pub fn send(&mut self, text: &str, now: u64) {
        self.begin(text, false, Some(now), true, None, Vec::new());
    }

    /// The user sent a slash command: `text` is what the model gets.
    pub fn send_command(&mut self, text: &str, command: CommandUse, now: u64) {
        self.begin(text, false, Some(now), true, Some(command), Vec::new());
    }

    /// The user sent pictures, with words or a slash command.
    pub fn send_pictures(&mut self, text: &str, command: Option<CommandUse>, pictures: Vec<Picture>, now: u64) {
        self.begin(text, false, Some(now), true, command, pictures);
    }

    pub fn apply(&mut self, event: &Event, now: u64) {
        if let Event::Steered(text) = event {
            self.begin(text, true, Some(now), true, None, Vec::new());
            return;
        }
        if let Event::Noted { tag, text } = event {
            self.answer_questions(tag, text);
            if tag.starts_with(NOTE_PREFIX) || tag.starts_with(AGENT_NOTE_PREFIX) {
                self.news(News { tag: tag.clone(), text: text.clone() }, Some(now), true);
            } else if tag.starts_with(MCP_NOTE_PREFIX) {
                self.held_notices.push(text.clone());
                self.flush_notices();
            }
            return;
        }
        if let Event::ToolResult { images, .. } = event {
            let pictures: Vec<Picture> = images.iter().map(Picture::of_image).collect();
            self.remember(&pictures);
        }
        if let Event::Compacted { summary, tokens_before, tokens_after, .. } = event {
            let compaction = Compaction {
                summary: summary.clone(),
                tokens_before: Some(*tokens_before),
                tokens_after: Some(*tokens_after),
            };
            if let Some(turn) = self.current() {
                if matches!(turn.steps.last(), Some(Step::Compacting)) {
                    *turn.steps.last_mut().expect("checked above") = Step::Compacted(compaction);
                } else {
                    turn.settle_reply();
                    turn.thinking_open = false;
                    turn.steps.push(Step::Compacted(compaction));
                }
                turn.committed_steps = turn.steps.len();
            } else {
                if matches!(self.entries.last(), Some(Entry::Notice { failed: false, .. })) {
                    self.entries.pop();
                }
                self.entries.push(Entry::Compacted(compaction));
            }
            return;
        }
        let Some(turn) = self.current() else {
            return;
        };
        if !matches!(event, Event::Thinking(_) | Event::Thought { .. } | Event::State { .. } | Event::Notice(_) | Event::Context { .. }) {
            turn.close_thought(now);
        }
        match event {
            Event::Text(text) => turn.push_text(text),
            Event::Thinking(text) => turn.push_thinking(text, true, Some(now)),
            Event::Thought { ms } => turn.set_thought_time(*ms),
            Event::ToolStart { id, name } => {
                turn.push_tool(id, name, None);
                if let Some(tool) = turn.tool(id) {
                    tool.started.get_or_insert(now);
                }
            }
            Event::ToolInput { id, json } => turn.push_tool_input(id, json),
            Event::ToolCall { id, name, input } => turn.push_tool(id, name, Some(input.clone())),
            Event::ToolUpdate { id, text, .. } => turn.push_tool_update(id, text),
            Event::ToolResult { id, content, is_error, images, .. } => {
                let pictures: Vec<Picture> = images.iter().map(Picture::of_image).collect();
                turn.push_result(id, content, *is_error, pictures);
            }
            Event::Reply { usage } => turn.add_usage(*usage),
            Event::Retrying(notice) => turn.begin_retry(notice, now),
            Event::RetryReset => turn.reset_attempt(),
            Event::Compacting => {
                turn.settle_reply();
                turn.thinking_open = false;
                turn.steps.push(Step::Compacting);
            }
            Event::Compacted { .. } => {}
            Event::State { key, value } => {
                let (key, value) = (key.clone(), value.clone());
                self.apply_state(&key, &value);
            }
            // Never settles the reply: a notice at the end of a run must not fold it away.
            // Does clear a live `Step::Compacting` placeholder when auto-compaction failed.
            Event::Notice(text) => {
                turn.clear_compacting();
                turn.notices.push(text.clone());
            }
            Event::Interrupted => turn.interrupt(),
            Event::QuestionWaiting => {
                turn.settle_reply();
                turn.waiting_for_answer = true;
            }
            Event::Context { .. } => turn.waiting_for_answer = false,
            Event::Steered(_) | Event::Question { .. } | Event::Noted { .. } => {}
        }
    }

    /// The suggested task a call of this chat filed, by its tool-call id.
    pub fn suggestion(&self, id: &str) -> Option<suggestions::Card> {
        self.entries.iter().find_map(|entry| match entry {
            Entry::Turn(turn) => turn.steps.iter().find_map(|step| match step {
                Step::Tool(tool) if tool.id == id => suggestions::card_from_step(tool),
                _ => None,
            }),
            _ => None,
        })
    }

    // A stopped, failed or interrupted run leaves no card to answer.
    fn close_questions(entries: &mut [Entry]) {
        for entry in entries {
            let Entry::Turn(turn) = entry else { continue; };
            turn.waiting_for_answer = false;
            for step in &mut turn.steps {
                if let Step::Tool(tool) = step
                    && tool.name == wack_core::ask::ASK_USER_QUESTION
                    && let Some(result) = &mut tool.result
                    && result.text == wack_core::ask::PENDING
                {
                    result.text.clear();
                }
            }
        }
    }

    /// The run ended.
    pub fn finish(&mut self, result: &Result<Outcome, String>, now: u64) {
        let end = match result {
            Ok(Outcome::Done) => TurnEnd::Done,
            Ok(Outcome::Stopped) => TurnEnd::Stopped,
            Ok(Outcome::CutOff) => TurnEnd::CutOff,
            Ok(Outcome::Refused) => TurnEnd::Refused,
            Err(message) => TurnEnd::Failed(message.clone()),
        };
        if let Some(turn) = self.current() {
            turn.end = Some(end);
        }
        self.close_turn(Some(now));
        let start = crate::work::run_start(&self.entries);
        Self::close_questions(&mut self.entries[start..]);
    }

    /// A compaction the user asked for has started.
    pub fn begin_compaction(&mut self) {
        self.entries.push(Entry::Notice { text: "Compacting the conversation…".into(), failed: false });
    }

    pub fn finish_compaction(&mut self, result: &Result<Outcome, String>) {
        if matches!(self.entries.last(), Some(Entry::Notice { failed: false, .. })) {
            self.entries.pop();
        }
        match result {
            Ok(Outcome::Done) => {
                if !matches!(self.entries.last(), Some(Entry::Compacted(_))) {
                    self.entries.push(Entry::Compacted(Compaction::default()));
                }
            }
            Ok(_) => {}
            Err(message) => self.entries.push(Entry::Notice { text: message.clone(), failed: true }),
        }
    }
}

/// Whether a saved `HistoryEntry::Compacted` happened inside a turn that carried on afterwards
/// (auto-compaction), rather than between turns (manual compaction).
fn mid_turn_compaction(history: &[HistoryEntry], after: usize) -> bool {
    for entry in &history[after..] {
        match entry {
            HistoryEntry::State { .. } | HistoryEntry::Compacted { .. } => continue,
            HistoryEntry::Note { tag, .. } if !tag.starts_with(NOTE_PREFIX) && !tag.starts_with(AGENT_NOTE_PREFIX) => continue,
            HistoryEntry::Message { message, .. } => {
                return message.role == Role::Assistant
                    || message.content.iter().any(|block| matches!(block, Block::ToolResult { .. }));
            }
            HistoryEntry::Note { .. } | HistoryEntry::Rewound { .. } => return false,
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// A chat's file, written line by line as a run writes it.
    fn session_file(folder: &std::path::Path, lines: &[serde_json::Value]) -> std::path::PathBuf {
        let path = folder.join("chat.jsonl");
        let mut text = json!({ "type": "meta", "version": 1, "cwd": folder, "created": 0 }).to_string();
        for line in lines {
            text.push('\n');
            text.push_str(&line.to_string());
        }
        text.push('\n');
        std::fs::write(&path, text).unwrap();
        path
    }

    fn said(role: &str, content: serde_json::Value) -> serde_json::Value {
        json!({ "type": "message", "message": { "role": role, "content": content } })
    }

    #[test]
    fn messages_are_numbered_as_the_session_counts_them_so_a_rewind_lands_on_the_one_shown() {
        let folder = tempfile::tempdir().unwrap();
        let text = |text: &str| json!([{ "type": "text", "text": text }]);
        let path = session_file(
            folder.path(),
            &[
                json!({ "type": "checkpoint", "tree": "a".repeat(40) }),
                said("user", text("one")),
                said("assistant", json!([{ "type": "tool_use", "id": "t1", "name": "bash", "input": { "command": "make" } }])),
                said("user", json!([{ "type": "tool_result", "tool_use_id": "t1", "content": "ok", "is_error": false }])),
                // Steered in while the agent worked.
                said("user", text("steered")),
                said("assistant", text("done")),
                json!({ "type": "message", "message": { "role": "user", "content": [{ "type": "text", "text": "Plan rules" }] }, "note": "contract:plan" }),
                said("user", text("two")),
                said("assistant", text("more")),
                said("user", text("three")),
            ],
        );
        let conversation = Conversation::from_history(&wack_core::history(&path).unwrap());
        assert_eq!(conversation.prompt_count(), 4);
        let numbered: Vec<(usize, String)> = conversation
            .entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| match entry {
                Entry::Prompt { text, .. } => Some((conversation.prompt_number(index), text.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(numbered, [(0, "one".into()), (1, "steered".into()), (2, "two".into()), (3, "three".into())]);

        // Rewinding message 2 leaves messages 0 and 1, and offers its undo last.
        wack_core::rewind::rewind(&path, 2, None, None).unwrap();
        let mut conversation = Conversation::from_history(&wack_core::history(&path).unwrap());
        assert_eq!(conversation.prompt_count(), 2);
        assert!(matches!(conversation.prompt(1), Some(Entry::Prompt { text, .. }) if text == "steered"));
        assert_eq!(conversation.entries.last(), Some(&Entry::Rewound { files: false, canvas: false }));
        assert!(conversation.forget_rewind());
        assert!(!matches!(conversation.entries.last(), Some(Entry::Rewound { .. })));

        // Rewinding the message sent while the agent worked keeps the turn up to it.
        wack_core::rewind::rewind(&path, 1, None, None).unwrap();
        let conversation = Conversation::from_history(&wack_core::history(&path).unwrap());
        assert_eq!(conversation.prompt_count(), 1);
        let Some(Entry::Turn(turn)) = conversation.entries.iter().rev().find(|entry| matches!(entry, Entry::Turn(_))) else {
            panic!("the first turn stays");
        };
        assert!(turn.steps.iter().any(|step| matches!(step, Step::Tool(tool) if tool.name == "bash")));
    }

    #[test]
    fn a_notice_at_the_end_of_a_run_keeps_the_reply() {
        let mut conversation = Conversation::default();
        conversation.send("Plan it", 1);
        conversation.apply(&Event::Text("Here is my plan, badly tagged.".into()), 2);
        conversation.apply(&Event::Notice("The plan could not be read.".into()), 3);
        conversation.finish(&Ok(Outcome::Done), 4);
        let Some(Entry::Turn(turn)) = conversation.entries.last() else { panic!("no turn") };
        assert_eq!(turn.reply, "Here is my plan, badly tagged.");
        assert!(turn.steps.is_empty());
        assert_eq!(turn.notices, vec!["The plan could not be read."]);
    }

    fn plan_state(mode: &str, plan: Option<&str>) -> Event {
        let mut value = json!({ "mode": mode });
        if let Some(plan) = plan {
            value["plan"] = json!(plan);
        }
        Event::State { key: PLAN_STATE.into(), value }
    }

    #[test]
    fn a_proposed_plan_awaits_review_until_a_new_message() {
        let mut conversation = Conversation::default();
        conversation.send("Plan the cache", 1);
        conversation.apply(&plan_state("ultraplan", None), 2);
        conversation.apply(&plan_state("ultraplan", Some("1. Do it")), 3);
        conversation.finish(&Ok(Outcome::Done), 4);
        assert_eq!(conversation.awaiting, Some(1));
        assert_eq!(conversation.awaiting_plan().map(|plan| (plan.text.as_str(), plan.ultra)), Some(("1. Do it", true)));
        assert_eq!(conversation.plan.mode, AgentMode::UltraPlan);

        // The same state saved again changes nothing; a new message consumes it.
        conversation.apply_state(PLAN_STATE, &json!({ "mode": "ultraplan", "plan": "1. Do it" }));
        assert_eq!(conversation.awaiting, Some(1));
        conversation.send("Make it smaller", 5);
        conversation.apply(&plan_state("ultraplan", None), 6);
        assert_eq!(conversation.awaiting, None);
        // The earlier proposal stays on its turn, inert.
        assert!(matches!(&conversation.entries[1], Entry::Turn(turn) if turn.proposal.is_some()));
    }

    #[test]
    fn discarding_returns_to_build_and_saved_state_replays() {
        let history = vec![
            HistoryEntry::Message { message: Message::user("Plan it"), usage: None, at: Some(1), command: None, thought_ms: None },
            HistoryEntry::Message { message: assistant(vec![Block::Text { text: "Here it is.".into() }]), usage: None, at: Some(2), command: None, thought_ms: None },
            HistoryEntry::State { key: PLAN_STATE.into(), value: json!({ "mode": "plan", "plan": "Steps", "approved": "Earlier plan" }) },
            HistoryEntry::State { key: TODO_STATE.into(), value: json!({ "tasks": [{ "id": 1, "subject": "Write", "status": "pending" }], "nextId": 2 }) },
        ];
        let mut conversation = Conversation::from_history(&history);
        assert_eq!(conversation.awaiting, Some(1));
        assert_eq!(conversation.todos.tasks.len(), 1);
        conversation.discard_plan();
        assert_eq!(conversation.awaiting, None);
        assert_eq!(conversation.plan.mode, AgentMode::Build);
        assert_eq!(conversation.plan.plan, None);
        assert_eq!(conversation.plan.draft, None);
        assert_eq!(conversation.plan.approved.as_deref(), Some("Earlier plan"));
        let plans = conversation.plans();
        assert_eq!(plans.len(), 2, "discarded turn proposal + earlier approved plan preserved");
        assert_eq!(plans[0].status, ProposalStatus::Discarded);
        assert_eq!(plans[1].id, PlanDocId::Saved);
        assert_eq!(plans[1].status, ProposalStatus::Approved);
        assert_eq!(plans[1].markdown, "Earlier plan");
    }

    #[test]
    fn plan_revisions_track_status_from_awaiting_to_revising_revised_and_approved() {
        let mut conversation = Conversation::default();
        // v1 proposed
        conversation.send("Plan the side pane", 1);
        conversation.apply(&plan_state("plan", Some("# Plan Side Pane\n\n## Steps\n1. Draft one")), 2);
        conversation.finish(&Ok(Outcome::Done), 3);
        let plans = conversation.plans();
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].title, "Plan Side Pane");
        assert_eq!(plans[0].status, ProposalStatus::AwaitingReview);

        // User sends feedback in Plan mode -> v1 becomes Revising
        conversation.send("Add a revision switcher", 4);
        conversation.apply(&Event::State {
            key: PLAN_STATE.into(),
            value: json!({ "mode": "plan", "draft": "# Plan Side Pane\n\n## Steps\n1. Draft one" }),
        }, 5);
        assert_eq!(conversation.plans()[0].status, ProposalStatus::Revising);

        // v2 proposed -> v1 becomes Revised, v2 is AwaitingReview
        conversation.apply(&plan_state("plan", Some("# Plan Side Pane v2\n\n## Steps\n1. Add switcher")), 6);
        conversation.finish(&Ok(Outcome::Done), 7);
        let plans = conversation.plans();
        assert_eq!(plans.len(), 2);
        assert_eq!((plans[0].version, plans[0].status), (1, ProposalStatus::Revised));
        assert_eq!((plans[1].version, plans[1].status), (2, ProposalStatus::AwaitingReview));

        // User approves in Build mode -> v2 becomes Approved
        conversation.send("Implement the plan.", 8);
        conversation.apply(&Event::State {
            key: PLAN_STATE.into(),
            value: json!({ "mode": "build", "approved": "# Plan Side Pane v2\n\n## Steps\n1. Add switcher" }),
        }, 9);
        let plans = conversation.plans();
        assert_eq!(plans.len(), 2);
        assert_eq!(plans[0].status, ProposalStatus::Revised);
        assert_eq!(plans[1].status, ProposalStatus::Approved);
    }

    #[test]
    fn compacted_session_exposes_saved_approved_plan() {
        let history = vec![
            HistoryEntry::State {
                key: PLAN_STATE.into(),
                value: json!({ "mode": "build", "approved": "# Compacted Plan\n\nKeep going." }),
            },
            HistoryEntry::Message { message: Message::user("Continue"), usage: None, at: Some(10), command: None, thought_ms: None },
        ];
        let conversation = Conversation::from_history(&history);
        let plans = conversation.plans();
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].id, PlanDocId::Saved);
        assert_eq!(plans[0].title, "Compacted Plan");
        assert_eq!(plans[0].status, ProposalStatus::Approved);
    }

    fn assistant(blocks: Vec<Block>) -> Message {
        Message { role: Role::Assistant, content: blocks }
    }

    fn results(pairs: &[(&str, &str)], steered: Option<&str>) -> Message {
        let mut content: Vec<Block> = pairs
            .iter()
            .map(|(id, text)| Block::ToolResult { tool_use_id: (*id).into(), content: (*text).into(), is_error: false, images: Vec::new() })
            .collect();
        if let Some(text) = steered {
            content.push(Block::Text { text: text.into() });
        }
        Message { role: Role::User, content }
    }

    fn at(message: Message, ms: u64, usage: Option<Usage>) -> HistoryEntry {
        HistoryEntry::Message { message, usage, at: Some(ms), command: None, thought_ms: None }
    }

    fn turns(conversation: &Conversation) -> Vec<&Turn> {
        conversation.entries.iter().filter_map(|entry| match entry {
            Entry::Turn(turn) => Some(turn),
            _ => None,
        }).collect()
    }

    #[test]
    fn batched_answers_resolve_original_calls_on_replay_and_live() {
        let ask = wack_core::ask::ASK_USER_QUESTION;
        let mut history = vec![at(Message::user("plan"), 1, None)];
        let mut live = Conversation::default();
        live.send("plan", 1);
        for id in ["a", "b"] {
            let input = json!({});
            let pending = wack_core::ask::PENDING;
            history.push(at(assistant(vec![Block::ToolUse { id: id.into(), name: ask.into(), input: input.clone() }]), 2, None));
            history.push(at(results(&[(id, pending)], None), 3, None));
            live.apply(&Event::ToolCall { id: id.into(), name: ask.into(), input }, 2);
            live.apply(&Event::ToolResult { id: id.into(), name: ask.into(), content: pending.into(), is_error: false, images: vec![] }, 3);
        }
        let tag = r#"answers:[["a",0,3],["b",5,7]]"#;
        let text = "yes\n\nno";
        history.push(noted(tag, text));
        live.apply(&Event::Noted { tag: tag.into(), text: text.into() }, 5);
        for mut conversation in [live, Conversation::from_history(&history)] {
            let turn = conversation.current().unwrap();
            for (id, expected) in [("a", "yes"), ("b", "no")] {
                assert_eq!(turn.tool(id).unwrap().result.as_ref().unwrap().text, expected);
            }
        }
    }

    #[test]
    fn history_folds_narration_into_work_and_keeps_the_last_text_as_the_reply() {
        let usage = Usage { input: 10, output: 5, cache_read: 0, cache_write: 0 };
        let history = vec![
            at(Message::user("fix it"), 1_000, None),
            at(
                assistant(vec![
                    Block::Thinking { text: "look first".into(), signature: None },
                    Block::Text { text: "I'll read the file.".into() },
                    Block::ToolUse { id: "a".into(), name: "read".into(), input: json!({ "path": "x.rs" }) },
                ]),
                3_000,
                Some(usage),
            ),
            at(results(&[("a", "contents")], None), 3_500, None),
            at(assistant(vec![Block::Text { text: "Done.".into() }]), 9_000, Some(usage)),
        ];
        let conversation = Conversation::from_history(&history);
        assert!(matches!(&conversation.entries[0], Entry::Prompt { text, steered: false, .. } if text == "fix it"));
        let turn = turns(&conversation)[0];
        assert!(matches!(&turn.steps[0], Step::Thought(thought) if thought.text == "look first"));
        assert!(matches!(&turn.steps[1], Step::Note(text) if text == "I'll read the file."));
        assert!(matches!(&turn.steps[2], Step::Tool(tool) if tool.result.as_ref().unwrap().text == "contents"));
        assert_eq!(turn.reply, "Done.");
        assert_eq!((turn.started, turn.ended), (Some(1_000), Some(9_000)));
        assert_eq!(turn.usage.output, 10);
        let request = conversation.autocomplete_context().unwrap().request(&wack_core::Model::new("test", None), None);
        let data: Value = serde_json::from_str(&request.model_request.messages[0].text()).unwrap();
        assert_eq!(data["exchanges"], json!([{"user": "fix it", "reply": "Done."}]));
        assert_eq!(turn.end, Some(TurnEnd::Done));
        assert!(!turn.live);
    }

    #[test]
    fn a_message_sent_mid_run_starts_the_next_turn() {
        let history = vec![
            at(Message::user("first"), 0, None),
            at(assistant(vec![Block::ToolUse { id: "a".into(), name: "bash".into(), input: json!({}) }]), 1, None),
            at(results(&[("a", "ok")], Some("actually, b.txt")), 2, None),
            at(assistant(vec![Block::Text { text: "Renamed.".into() }]), 3, None),
        ];
        let conversation = Conversation::from_history(&history);
        let kinds: Vec<&str> = conversation
            .entries
            .iter()
            .map(|entry| match entry {
                Entry::Prompt { steered: true, .. } => "steered",
                Entry::Prompt { .. } => "prompt",
                Entry::Turn(_) => "turn",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, ["prompt", "turn", "steered", "turn"]);
        assert_eq!(turns(&conversation)[1].reply, "Renamed.");
    }

    #[test]
    fn live_events_stream_into_the_same_shape() {
        let mut conversation = Conversation::default();
        conversation.send("go", 100);
        for event in [
            Event::Thinking("hm".into()),
            Event::Thinking("m".into()),
            Event::Text("Checking".into()),
            Event::Text(" now.".into()),
            Event::ToolStart { id: "t".into(), name: "bash".into() },
            Event::ToolCall { id: "t".into(), name: "bash".into(), input: json!({ "command": "ls" }) },
        ] {
            conversation.apply(&event, 200);
        }
        {
            let turn = conversation.last_turn().unwrap();
            assert!(turn.live);
            assert!(matches!(&turn.steps[0], Step::Thought(thought) if thought.text == "hmm"));
            assert!(matches!(&turn.steps[1], Step::Note(text) if text == "Checking now."));
            assert_eq!(turn.running_tools().count(), 1);
            assert!(turn.reply.is_empty());
        }
        conversation.apply(&Event::Retrying(RetryNotice { attempt: 2, max_attempts: 6, wait: std::time::Duration::from_secs(3), reason: "Rate limited.".into() }), 250);
        {
            let retry = conversation.last_turn().unwrap().retrying.as_ref().unwrap();
            assert_eq!(retry.reason, "Rate limited");
            assert_eq!((retry.retry, retry.max_retries), (1, 5));
            assert_eq!(retry.headline(250), "Retrying in 3s");
            assert_eq!(retry.headline(2_500), "Retrying in 1s");
            assert_eq!(retry.headline(3_500), "Retrying now…");
            assert_eq!(retry.short_status(250), "Retrying in 3s (1/5)");
        }
        conversation.apply(&Event::ToolResult { id: "t".into(), name: "bash".into(), content: "a\nb".into(), is_error: false, images: Vec::new() }, 300);
        conversation.apply(&Event::Text("All good.".into()), 400);
        conversation.finish(&Ok(Outcome::Stopped), 500);
        let turn = conversation.last_turn().unwrap();
        assert_eq!(turn.reply, "All good.");
        assert_eq!(turn.end, Some(TurnEnd::Stopped));
        assert_eq!((turn.started, turn.ended), (Some(100), Some(500)));
        assert!(!turn.live && turn.retrying.is_none());
    }

    #[test]
    fn a_failed_run_keeps_its_message_and_compaction_marks_its_place() {
        let mut conversation = Conversation::default();
        conversation.send("go", 0);
        conversation.finish(&Err("The key was refused.".into()), 1);
        assert_eq!(conversation.last_turn().unwrap().end, Some(TurnEnd::Failed("The key was refused.".into())));

        conversation.resume(5);
        assert!(conversation.last_turn().unwrap().live);
        assert_eq!(conversation.last_turn().unwrap().end, None);
        conversation.apply(&Event::Thinking("abandoned".into()), 6);
        conversation.apply(&Event::ToolStart { id: "t1".into(), name: "read".into() }, 7);
        conversation.apply(&Event::RetryReset, 8);
        assert!(conversation.last_turn().unwrap().steps.is_empty(), "RetryReset drops uncommitted partial work");
        conversation.apply(&Event::Text("Recovered.".into()), 9);
        conversation.finish(&Ok(Outcome::Done), 10);
        assert_eq!(conversation.last_turn().unwrap().reply, "Recovered.");
        assert_eq!(conversation.last_turn().unwrap().end, Some(TurnEnd::Done));

        let summary = wack_core::compaction::Summary { body: "## Goal\nKeep going.".into(), ..Default::default() };
        conversation.begin_compaction();
        conversation.apply(
            &Event::Compacted { usage: None, summary: summary.clone(), tokens_before: 42_000, tokens_after: 7_500 },
            2,
        );
        conversation.finish_compaction(&Ok(Outcome::Done));
        assert_eq!(
            conversation.entries.last(),
            Some(&Entry::Compacted(Compaction {
                summary,
                tokens_before: Some(42_000),
                tokens_after: Some(7_500),
            }))
        );
        conversation.begin_compaction();
        conversation.finish_compaction(&Err("There is nothing to compact yet.".into()));
        assert!(matches!(conversation.entries.last(), Some(Entry::Notice { failed: true, .. })));
    }

    #[test]
    fn mid_turn_compaction_matches_between_live_events_and_replayed_history() {
        let summary = wack_core::compaction::Summary {
            body: "## Goal\nFix the retry loop.".into(),
            user_messages: vec!["Fix it".into()],
            modified_files: vec!["src/retry.rs".into()],
            ..Default::default()
        };
        let history = vec![
            at(Message::user("Fix it"), 1_000, None),
            at(assistant(vec![Block::ToolUse { id: "a".into(), name: "read".into(), input: json!({ "path": "src/retry.rs" }) }]), 2_000, None),
            at(results(&[("a", "contents")], None), 3_000, None),
            HistoryEntry::Compacted { summary: summary.clone(), tokens_before: Some(80_000), tokens_after: Some(12_000) },
            HistoryEntry::Note { tag: "contract:build".into(), text: "Build rules".into(), at: Some(3_500) },
            at(assistant(vec![Block::Text { text: "Fixed the retry loop.".into() }]), 5_000, None),
            HistoryEntry::Compacted { summary: summary.clone(), tokens_before: Some(14_000), tokens_after: Some(4_000) },
        ];
        let replayed = Conversation::from_history(&history);
        let request = replayed.autocomplete_context().unwrap().request(&wack_core::Model::new("test", None), None);
        let data: Value = serde_json::from_str(&request.model_request.messages[0].text()).unwrap();
        assert_eq!(data["exchanges"], json!([{"user": "Fix it", "reply": "Fixed the retry loop."}]));

        let mut live = Conversation::default();
        live.send("Fix it", 1_000);
        live.apply(&Event::ToolCall { id: "a".into(), name: "read".into(), input: json!({ "path": "src/retry.rs" }) }, 2_000);
        live.apply(&Event::ToolResult { id: "a".into(), name: "read".into(), content: "contents".into(), is_error: false, images: Vec::new() }, 3_000);
        live.apply(&Event::Compacting, 3_200);
        live.apply(&Event::Notice("Auto-compaction failed (empty summary); continuing with the full conversation.".into()), 3_300);
        assert!(
            matches!(&live.entries[1], Entry::Turn(turn) if !turn.steps.iter().any(|step| matches!(step, Step::Compacting)) && turn.notices.len() == 1),
            "a failed auto-compaction clears the live compacting row and records the notice"
        );
        live.apply(&Event::Compacting, 3_400);
        live.apply(&Event::Compacted { usage: None, summary: summary.clone(), tokens_before: 80_000, tokens_after: 12_000 }, 3_500);
        live.apply(&Event::Text("Fixed the retry loop.".into()), 5_000);
        live.finish(&Ok(Outcome::Done), 5_000);
        live.begin_compaction();
        live.apply(&Event::Compacted { usage: None, summary: summary.clone(), tokens_before: 14_000, tokens_after: 4_000 }, 6_000);
        live.finish_compaction(&Ok(Outcome::Done));

        assert_eq!(replayed.entries.len(), 3, "prompt, turn (with mid-turn compaction), manual compaction");
        assert_eq!(live.entries.len(), 3);
        for conversation in [&replayed, &live] {
            let Entry::Turn(turn) = &conversation.entries[1] else { panic!("expected turn") };
            assert_eq!(turn.reply, "Fixed the retry loop.");
            assert!(matches!(
                &turn.steps[1],
                Step::Compacted(compaction) if compaction.summary == summary && compaction.tokens_before == Some(80_000) && compaction.tokens_after == Some(12_000)
            ));
            assert!(matches!(
                &conversation.entries[2],
                Entry::Compacted(compaction) if compaction.summary == summary && compaction.tokens_before == Some(14_000) && compaction.tokens_after == Some(4_000)
            ));
        }
    }

    #[test]
    fn swarm_cards_stay_with_their_commands_and_only_unfinished_boards_are_interrupted() {
        use wack_core::agents::swarm::{Board, Phase};
        let mut history = Vec::new();
        for (name, phase) in [("first", Phase::Verified), ("second", Phase::Live)] {
            let command = CommandUse { name: "swarm".into(), args: name.into(), kind: wack_core::skills::Kind::Builtin };
            history.push(HistoryEntry::Message { message: Message::user(name), usage: None, at: Some(1), command: Some(command), thought_ms: None });
            let mut board = Board::default();
            board.key = format!("swarm:{name}");
            board.phase = phase;
            history.push(HistoryEntry::State { key: board.key.clone(), value: serde_json::to_value(board).unwrap() });
            history.push(at(assistant(vec![Block::Text { text: "Report".into() }]), 2, None));
        }
        let replayed = Conversation::from_history(&history);
        assert_eq!(replayed.boards[&0].phase, Phase::Verified);
        assert_eq!(replayed.boards[&2].phase, Phase::Interrupted);
        assert_eq!(Conversation::from_history(&history[..3]).boards.len(), 1);
    }

    #[test]
    fn a_command_replays_as_typed() {
        let command = CommandUse { name: "pdf".into(), args: "form.pdf".into(), kind: wack_core::skills::Kind::Skill };
        let history = vec![HistoryEntry::Message { message: Message::user("<skill name=\"pdf\">…</skill>\n\nform.pdf"), usage: None, at: Some(1), command: Some(command.clone()), thought_ms: None }];
        let mut conversation = Conversation::from_history(&history);
        assert!(matches!(&conversation.entries[0], Entry::Prompt { text, command: Some(used), .. } if text.starts_with("<skill") && *used == command));
        conversation.send("Continue", 2);
        conversation.apply(&Event::Text("Ready".into()), 3);
        conversation.finish(&Ok(Outcome::Done), 4);
        let request = conversation.autocomplete_context().unwrap().request(&wack_core::Model::new("test", None), None);
        let data = request.model_request.messages[0].text();
        assert!(data.contains("/pdf form.pdf") && !data.contains("<skill"));
    }

    fn noted(tag: &str, text: &str) -> HistoryEntry {
        HistoryEntry::Note { tag: tag.into(), text: text.into(), at: Some(5) }
    }

    #[test]
    fn task_news_mid_run_joins_the_work() {
        let mut conversation = Conversation::default();
        conversation.send("Build it", 1);
        conversation.apply(&Event::ToolCall { id: "a".into(), name: "bash".into(), input: json!({ "command": "make" }) }, 2);
        conversation.apply(&Event::ToolResult { id: "a".into(), name: "bash".into(), content: "ok".into(), is_error: false, images: Vec::new() }, 3);
        conversation.apply(&Event::Noted { tag: "task:ab12:end".into(), text: "Background task ab12 (`npm test`) finished: exit code 0 after 4s.".into() }, 4);
        conversation.apply(&Event::Noted { tag: "contract:plan".into(), text: "Plan rules".into() }, 4);
        let Some(Entry::Turn(turn)) = conversation.entries.last() else { panic!("no turn") };
        assert!(matches!(&turn.steps[1], Step::Task(news) if news.task() == "ab12" && news.what() == "end"));
        assert_eq!(turn.steps.len(), 2, "other notes stay hidden");
    }

    #[test]
    fn news_after_a_finished_reply_stands_alone_and_its_answer_follows_live_and_replayed() {
        let news = "Background task ab12 (`cargo build`) failed: exit code 101 after 1m32s.";
        let history = vec![
            HistoryEntry::Message { message: Message::user("Build it in the background"), usage: None, at: Some(1), command: None, thought_ms: None },
            HistoryEntry::Message { message: assistant(vec![Block::Text { text: "Started it.".into() }]), usage: None, at: Some(2), command: None, thought_ms: None },
            noted("task:ab12:end", news),
            HistoryEntry::Message { message: assistant(vec![Block::Text { text: "The build failed; fixing it.".into() }]), usage: None, at: Some(6), command: None, thought_ms: None },
        ];
        let replayed = Conversation::from_history(&history);

        let mut live = Conversation::default();
        live.send("Build it in the background", 1);
        live.apply(&Event::Text("Started it.".into()), 2);
        live.finish(&Ok(Outcome::Done), 3);
        live.wake(4);
        live.apply(&Event::Noted { tag: "task:ab12:end".into(), text: news.into() }, 5);
        live.apply(&Event::Text("The build failed; fixing it.".into()), 6);
        live.finish(&Ok(Outcome::Done), 7);

        for conversation in [&replayed, &live] {
            assert_eq!(conversation.entries.len(), 4, "{:?}", conversation.entries);
            assert!(matches!(&conversation.entries[2], Entry::News(item) if item.text == news));
            assert!(matches!(&conversation.entries[3], Entry::Turn(turn) if turn.reply == "The build failed; fixing it."));
        }
        let Entry::Turn(first) = &live.entries[1] else { panic!() };
        assert_eq!(first.reply, "Started it.", "the earlier reply stays a reply");
    }

    #[test]
    fn a_message_that_started_a_suggestion_keeps_its_words_and_records_the_start() {
        let card = suggestions::Card {
            id: "sug-1".into(),
            kind: suggestions::Kind::Bug,
            title: "Fix the flash".into(),
            description: "The queue row blinks.".into(),
        };
        let text = suggestions::compose(&card, None);

        let mut live = Conversation::default();
        live.send(&text, 10);
        let replayed = Conversation::from_history(&[at(Message::user(&text), 10, None)]);
        for conversation in [&live, &replayed] {
            assert!(matches!(
                conversation.entries.first(),
                Some(Entry::Prompt { text: prompt, suggestion: Some(started), .. })
                    if prompt.as_str() == "Fix the flash\n\nThe queue row blinks." && started.id == "sug-1"
            ));
            assert!(conversation.started.contains("sug-1"), "a replay finds the start too");
        }

        // A slash command never splits, so a suggested title leading with '/' stays a command's text.
        let command = CommandUse { name: "pdf".into(), args: String::new(), kind: wack_core::skills::Kind::Skill };
        let mut conversation = Conversation::default();
        conversation.send_command(&text, command, 10);
        assert!(matches!(
            conversation.entries.first(),
            Some(Entry::Prompt { text: prompt, suggestion: None, .. }) if prompt == &text
        ));
        assert!(conversation.started.is_empty());
    }

    #[test]
    fn news_nobody_answered_leaves_no_empty_turn_before_the_next_message() {
        let history = vec![
            HistoryEntry::Message { message: Message::user("Serve it"), usage: None, at: Some(1), command: None, thought_ms: None },
            HistoryEntry::Message { message: assistant(vec![Block::Text { text: "It is up.".into() }]), usage: None, at: Some(2), command: None, thought_ms: None },
            noted("task:ab12:lost", "Background task ab12 (`npm run dev`) is no longer running: it was stopped when WackCode quit."),
            HistoryEntry::Message { message: Message::user("Start it again"), usage: None, at: Some(9), command: None, thought_ms: None },
        ];
        let conversation = Conversation::from_history(&history);
        assert!(matches!(&conversation.entries[2], Entry::News(_)));
        assert!(matches!(&conversation.entries[3], Entry::Prompt { text, .. } if text == "Start it again"));
    }

    #[test]
    fn an_mcp_server_failure_is_a_notice_in_the_turn_it_happened_in() {
        let failed = "MCP server \"GitHub\" isn't available: Command not found: npx. Check it in Settings › MCP servers.";
        // Saved before the user's message: it belongs to the run that message started.
        let history = vec![
            at(Message::user("first"), 1, None),
            at(assistant(vec![Block::Text { text: "Done.".into() }]), 2, None),
            noted("mcp:mcp-1:0000000000000003", failed),
            at(Message::user("second"), 3, None),
            at(assistant(vec![Block::Text { text: "Again.".into() }]), 4, None),
        ];
        let replayed = Conversation::from_history(&history);
        let turns = turns(&replayed);
        assert!(turns[0].notices.is_empty());
        assert_eq!(turns[1].notices, [failed]);

        let mut live = Conversation::default();
        live.send("second", 3);
        live.apply(&Event::Noted { tag: "mcp:mcp-1:0000000000000003".into(), text: failed.into() }, 3);
        live.apply(&Event::Text("Again.".into()), 4);
        assert_eq!(live.last_turn().unwrap().notices, [failed]);
    }

    #[test]
    fn autocomplete_excludes_attachments_and_incomplete_turns() {
        let files = vec![crate::attachments::FileAttachment::file("notes.md", "private text")];
        let mut conversation = Conversation::default();
        conversation.send(&crate::attachments::compose("Check this", &files), 1);
        conversation.apply(&Event::Text("All done".into()), 2);
        assert!(conversation.autocomplete_context().is_none());
        conversation.finish(&Ok(Outcome::Done), 3);
        let request = conversation.autocomplete_context().unwrap().request(&wack_core::Model::new("test", None), None);
        assert!(!request.model_request.messages[0].text().contains("private"));
        conversation.send("keep going", 4);
        conversation.apply(&Event::Text("Partial".into()), 5);
        conversation.finish(&Ok(Outcome::Stopped), 6);
        assert!(conversation.autocomplete_context().is_none());
    }

    #[test]
    fn prompt_splits_attached_files_and_chat_refs_cleanly() {
        let files = vec![
            crate::attachments::FileAttachment::file("notes.md", "one\ntwo"),
            crate::attachments::FileAttachment::file("Terminal output.txt", "error: boom"),
        ];
        let composed = crate::attachments::compose("Check @\"Earlier chat\" with these", &files);
        let with_refs = wack_core::chat_refs::encode(
            &composed,
            &[wack_core::chat_refs::ChatRef { id: "chat-1".into(), name: "Earlier chat".into() }],
        );
        let mut conversation = Conversation::default();
        conversation.send(&with_refs, 1);
        assert!(matches!(
            conversation.entries.first(),
            Some(Entry::Prompt { text, files: parsed, .. })
                if text == "Check @\"Earlier chat\" with these" && parsed == &files
        ));
    }

    #[test]
    fn the_cache_rate_counts_every_prompt_token_sent() {
        let mut conversation = Conversation::default();
        assert_eq!(conversation.cache_rate(), None);
        conversation.send("go", 1);
        conversation.apply(&Event::Reply { usage: Some(Usage { input: 1_000, output: 50, cache_read: 0, cache_write: 9_000 }) }, 2);
        conversation.apply(&Event::Reply { usage: Some(Usage { input: 500, output: 50, cache_read: 9_000, cache_write: 500 }) }, 3);
        // 9,000 read of 20,000 sent.
        assert_eq!(conversation.cache_rate(), Some(0.45));
    }

    fn picture(data: &str, id: &str) -> crate::pictures::Picture {
        crate::pictures::Picture::new(data, Some("shot"), Some(id))
    }

    #[test]
    fn the_pictures_the_user_attached_live_are_remembered() {
        let mut conversation = Conversation::default();
        conversation.send_pictures("What do you see?", None, vec![picture("AAAA", "3f2a9c01b4d7e5f6")], 1);
        assert_eq!(conversation.pictures.len(), 1);
        assert_eq!(conversation.pictures[0].id.as_deref(), Some("3f2a9c01b4d7e5f6"));
        // One without an id (a read of an unsaved file is not one) is not kept.
        conversation.send_pictures("And this?", None, vec![crate::pictures::Picture::new("BBBB", None, None)], 2);
        assert_eq!(conversation.pictures.len(), 1);
    }

    #[test]
    fn the_newest_read_of_a_picture_answers_its_reference() {
        // A file read again after it changed is remembered twice under different ids; the
        // reference's prefix answers with the newest only (`ReplyImage::resolved` reads
        // backwards).
        let mut conversation = Conversation::default();
        conversation.send("go", 1);
        for (data, id) in [("AAAA", "aaaaaaaaaaaaaaaa"), ("BBBB", "bbbbbbbbbbbbbbbb")] {
            conversation.apply(&Event::ToolResult {
                id: format!("t-{id}"),
                name: "read".into(),
                content: "ok".into(),
                is_error: false,
                images: vec![{
                    let mut image = wack_core::llm::Image::new("image/png", data).labelled("design/banner.png");
                    image.id = Some(id.into());
                    image
                }],
            }, 2);
        }
        assert_eq!(conversation.pictures.len(), 2);
        let resolved = crate::pictures::ReplyImage::resolved(
            &crate::markdown::PictureRef { reference: "banner.png".into(), alt: String::new(), caption: None },
            &conversation.pictures,
        );
        assert_eq!(resolved.picture.unwrap().data.as_str(), "BBBB", "the newest read wins");
    }

    #[test]
    fn leading_whitespace_thinking_does_not_start_the_clock_and_stopping_closes_it() {
        let mut conversation = Conversation::default();
        conversation.send("go", 1_000);
        conversation.apply(&Event::Thinking("  \n".into()), 2_000);
        assert!(conversation.last_turn().unwrap().steps.is_empty(), "leading whitespace opens no thought");
        assert!(!conversation.last_turn().unwrap().is_thinking());

        conversation.apply(&Event::Thinking("Make it readonly".into()), 10_000);
        let turn = conversation.last_turn().unwrap();
        assert!(turn.is_thinking());
        assert!(matches!(&turn.steps[0], Step::Thought(t) if t.started == Some(10_000) && t.ms.is_none()));

        conversation.finish(&Ok(Outcome::Stopped), 10_700);
        let turn = conversation.last_turn().unwrap();
        assert!(!turn.is_thinking());
        assert!(matches!(&turn.steps[0], Step::Thought(t) if t.ms == Some(700)));
    }
}
