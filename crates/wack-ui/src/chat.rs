//! One chat's live state: its conversation, the transcript items drawn from it, its composer, and
//! the run in progress. Owned by [`crate::app::AppState`] for as long as the window is open, so
//! switching chats never stops a run or loses a draft.
//!
//! Invariants:
//! - `items` is always what `work::items` would build from `conversation` (for a Chat chat,
//!   `chat_transcript::entry_items`, entry by entry), and `spans[i]` is how
//!   many of them entry `i` made. Only entries that changed are rebuilt, and `list` is told
//!   exactly which items changed, so a long chat costs nothing extra while a reply streams.
//!   Events usually affect the last entry. Answer notes can settle earlier calls in the same run.
//! - One run at a time. The run itself is on Tokio; its events come back through a channel and are
//!   applied a batch at a time. Dropping this model drops the run's task, which stops the run.
//! - The chat's panes (`panes`) live here too, so they outlast switching chats; every change to
//!   their layout goes through `change_layout`, which tells the app to save it.
//! - Messages written while the agent works either wait in `queue` (↩, sent after the run) or go
//!   to the model straight away as steering (⌘↩); `steering` holds those not yet delivered.
//!   Neither is ever silently dropped: when a run ends without sending them, the app puts them
//!   back in the composer.
//! - The chat's shell tasks (`tasks`) live here, not in a run, so a server the agent started
//!   keeps running between turns; dropping the chat stops them. When one has news for the model
//!   the chat tells the app ([`ChatEvent::TasksNews`]), which decides whether to wake it.
//! - The chat's sub-agents (`agents`) live here too, so one working in the background outlives
//!   the run that started it. Stop (Esc) stops every one of them: an agent left running only
//!   spends tokens. A report waiting for the model is [`ChatEvent::AgentsNews`].
//! - A question the agent asks (`asking`) is answered exactly once: answering, cancelling,
//!   stopping or the run ending all clear it. Its drafts live here, so switching chats keeps them.
//! - The message being edited (`editing`) and the card asking what a rewind does (`rewind_card`)
//!   live here too. While a rewind is under way (`rewinding`) nothing may run: the engine is
//!   writing the chat's file. After it the conversation is read again from the file (`reload`).

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use futures::{StreamExt, channel::mpsc};
use gpui::{AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable, FollowMode, ListAlignment, ListState, SharedString, Subscription, Task, px};
use gpui_tokio::Tokio;
use wack_core::{
    Control, Event, HistoryEntry, Job, Outcome, RunEvent, RunSetup, Runner,
    tasks::{Signal, Tasks},
    agents::{Agents, Signal as AgentSignal},
    ask::{Answer, Question},
};

use crate::{
    conversation::{Conversation, Entry, Step},
    panes::{CargoCleanerState, ChatPanes, Layout, PaneKind, PaneModel},
    question::{self, Draft},
    suggestions::{self, View as SuggestionView},
    text_field::{TextField, TextFieldEvent},
    transcript::Item,
    typography::Type,
    work::{self, ReplyCache},
};

pub const FOLLOW_UP_PLACEHOLDER: &str = "Reply, or ask for the next change";
/// Maximum channel items drained per UI turn so a busy producer can never monopolise the main thread.
const MAX_EVENT_BATCH: usize = 4_096;
/// Pace for applying streaming run events (~30 Hz): keeps typing smooth while always yielding back
/// to AppKit and GPUI between batches so high-rate token streams cannot starve the main run loop.
const EVENT_PACE: Duration = Duration::from_millis(33);

/// The subset of a [`ChatSession`]'s state visible outside its own transcript (sidebar rows,
/// tab strip, area switcher dot, and project picker waiting dots). Used by [`crate::app::AppState`]
/// to skip forwarding background-chat redraws when none of these indicators changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BackgroundSummary {
    pub running: bool,
    pub unread: bool,
    pub asking: bool,
    pub computer_ask: bool,
}

/// How many files differ from the last commit, and the lines added and removed across them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChangeCount {
    pub files: usize,
    pub added: usize,
    pub removed: usize,
}

impl ChangeCount {
    pub fn of(files: &[wack_core::git::ChangedFile]) -> Self {
        let (added, removed) = files.iter().filter_map(|file| file.lines).fold((0, 0), |sum, (a, r)| (sum.0 + a, sum.1 + r));
        Self { files: files.len(), added, removed }
    }
}

/// What a chat tells the app.
#[derive(Clone, Debug)]
pub enum ChatEvent {
    /// A run ended, with how.
    Finished(Result<Outcome, String>, usize),
    /// The panes moved, opened or closed: worth saving.
    LayoutChanged,
    /// The mode in force changed without the user: the agent entered Plan, or a plan was
    /// discarded.
    ModeChanged(wack_core::AgentMode),
    /// A background task has news for the model.
    TasksNews,
    /// A sub-agent in the background reported.
    AgentsNews,
    /// The browser tabs' addresses or titles changed: worth saving.
    BrowserTabsChanged(Vec<wack_browser::SavedTab>),
    /// The agent started a canvas: the Canvas pane opens for it.
    AgentStartedCanvas,
    /// The agent created a live plan folder: the Plan pane opens beside the transcript.
    AgentStartedPlan,
    /// A plan was submitted for review: the Plan pane opens beside the transcript.
    PlanProposed,
    /// The agent or a sub-agent opened a tab (Settings › Browser may show the pane).
    AgentOpenedTab,
    /// The agent started a sub-agent: a Team chat's Agents pane may open on its overview.
    AgentStarted,
    /// Groups of steps settled during the run: the step-summary model may name them, when the
    /// user has switched it on. Each group is told once.
    Summarise(Vec<work::SummaryJob>),
    /// A live group's newest burst of calls settled: the step-summary model may name it for the
    /// group's line. Always answered, with `Chat::set_live_summary`, even when summaries are off.
    SummariseLive(work::SummaryJob),
}

/// A picture's saved original in the chat's store: where it is, and its pixels read from its
/// header without decoding it.
#[derive(Clone, Debug)]
struct PictureOriginal {
    path: std::path::PathBuf,
    dimensions: Option<(u32, u32)>,
}

/// How long the model must go, asked again after its calls, without starting another call or
/// its reply before its newest burst is named for the live line (`ChatSession::pause_for_burst`).
const BURST_PAUSE: Duration = Duration::from_millis(1500);


/// `raw` as an absolute path: already-absolute as written, `~` expanded, anything else under
/// `cwd`. Lexical only — it names where a write goes, before the file system is asked.
fn absolutize(cwd: &std::path::Path, raw: &str) -> PathBuf {
    let expanded = if raw == "~" {
        std::env::var_os("HOME").map(|home| PathBuf::from(home).to_string_lossy().into_owned())
    } else if let Some(rest) = raw.strip_prefix("~/") {
        std::env::var_os("HOME").map(|home| format!("{}/{rest}", PathBuf::from(home).to_string_lossy()))
    } else {
        None
    };
    let written = expanded.unwrap_or_else(|| raw.to_string());
    let path = PathBuf::from(&written);
    if path.is_absolute() { path } else { cwd.join(path) }
}

/// The folder an adopt-a-project offer names from the files the model wrote outside the
/// workspace: their longest shared parent, or the one file's parent. `None` when that folder is
/// not on disk, or too broad to adopt (the root, the home folder itself, or inside the
/// workspace).
pub fn adoption_candidate(cwd: &std::path::Path, written: &[PathBuf]) -> Option<PathBuf> {
    let parents: Vec<PathBuf> = written.iter().filter_map(|path| path.parent().map(std::path::Path::to_path_buf)).collect();
    let first = parents.first()?.clone();
    let mut shared = first;
    for parent in &parents[1..] {
        while !parent.starts_with(&shared) {
            if !shared.pop() {
                return None;
            }
        }
    }
    if shared.starts_with(cwd) || shared.parent().is_none() {
        return None;
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
        && shared == home
    {
        return None;
    }
    shared.is_dir().then_some(shared)
}

pub struct ChatSession {
    pub id: String,
    cwd: PathBuf,
    /// A Code chat with no project: the model writes wherever the user says, and absolute paths
    /// it writes outside the workspace are collected for the adopt-a-project offer.
    projectless: bool,
    /// Absolute file paths the model wrote or edited outside the workspace this run of the app,
    /// in order, deduplicated.
    written_outside: Vec<PathBuf>,
    /// The user dismissed the adopt-a-project offer for this run of the app.
    adoption_dismissed: bool,
    /// A Chat area chat: its transcript reads as a messenger's (`chat_transcript`), and `cwd` is
    /// its scratchpad.
    chat_area: bool,
    session_path: PathBuf,
    conversation: Conversation,
    /// Keys of the work logs and rows the user opened.
    open: HashSet<String>,
    /// When each was last opened or closed, so it moves as it does; and how many toggles there
    /// have been, so each plays afresh.
    folds: std::rc::Rc<std::collections::HashMap<String, crate::transcript::Fold>>,
    toggles: u64,
    /// Where each opened thought is scrolled, and whether it follows its newest words.
    follows: crate::transcript::Follows,
    /// What the transcript's rail remembers between frames (`rail::Memory`).
    rail: std::rc::Rc<crate::rail::Memory>,
    /// How much of the streaming reply has been shown (`transcript::Reveals`).
    reveals: crate::transcript::Reveals,
    cache: ReplyCache,
    items: Vec<Item>,
    spans: Vec<usize>,
    pub list: ListState,
    pub composer: Entity<TextField>,
    pub panes: ChatPanes,
    /// Sent one at a time after the run ends.
    pub queue: Vec<String>,
    /// Pictures attached to the message being written.
    pub attachments: Vec<crate::attachments::Attachment>,
    /// Text files attached to the message (picked, dropped, pasted, terminal).
    pub files: Vec<crate::attachments::FileAttachment>,
    /// Pictures of queued messages, by the message's text: sent with it, or back in the tray
    /// when it comes back to the composer. A message with pictures always queues, never steers.
    pub queued_pictures: Vec<(String, Vec<crate::attachments::Attachment>)>,
    /// Handed to the run, not yet delivered to the model.
    pub steering: Vec<String>,
    run: Option<Running>,
    /// Numbers runs, so a finished run's task can never act on the run after it.
    runs_started: u64,
    /// The groups already handed out for a summary this session, by id, so none is asked twice.
    summarised: HashSet<String>,
    /// Live groups' bursts handed out for a live summary: by group, the newest call asked about,
    /// so each call is asked about once (`work::live_burst`).
    live_asked: HashMap<String, String>,
    /// The live summary out now, and when it was asked for: one at a time, later bursts joining
    /// the next.
    live_asking: Option<(work::SummaryJob, std::time::Instant)>,
    /// Groups that settled while the live summary out covered all of them: they wait for its
    /// answer to name them, and are asked about themselves only if it brings none.
    settled_waiting: Vec<work::SummaryJob>,
    /// The wait, after the model is asked again, before its newest burst is named
    /// ([`BURST_PAUSE`]); asking again starts it over, and dropping it ends it.
    burst_pause: Option<Task<()>>,
    /// How full the model's context is, in tokens, when known.
    pub context_tokens: Option<u64>,
    /// The same, part by part, as the last run left it (`wack_core::context`); empty until a
    /// run in this window has ended.
    pub context_parts: Vec<wack_core::context::Part>,
    /// Every token the chat's own model calls used: what its file recorded when last read
    /// (`wack_core::history_with_spend`), plus each reply and compaction since. Its sub-agents'
    /// are in `agents` (`session_tokens`).
    spent: wack_core::Usage,
    /// The project's changed files against its last commit, and the lines added and removed:
    /// what the composer's tab counts. `None` until Git answers, or outside a repository.
    pub changes: Option<ChangeCount>,
    counting: Option<Task<()>>,
    count_again: bool,
    /// Finished while the user was elsewhere.
    pub unread: bool,
    /// The open question card, including while the agent keeps working.
    pub asking: Option<Asking>,
    /// Where focus should go at the next frame: the question card as it arrives, the composer
    /// after it closes.
    pub focus_request: Option<FocusHandle>,
    /// Tasks already done when the current run started: they fold behind "+N done".
    pub todo_faded: HashSet<u64>,
    /// The folded tasks are shown anyway.
    pub todo_show_done: bool,
    /// The todo list is open above the composer; folded, only its count shows.
    pub todos_open: bool,
    /// Commands the agent started, which outlive its runs.
    pub tasks: Tasks,
    /// The list of them is open above its status pill.
    pub tasks_open: bool,
    /// The MCP servers the run is waiting for, for the "Starting MCP servers…" pill.
    pub mcp_starting: Vec<String>,
    /// Runs started for task news since the user last sent a message, and whether waking is
    /// paused because the user stopped the last run.
    pub wakes: u32,
    pub wake_paused: bool,
    /// Sub-agents the agent started, which outlive its runs.
    pub agents: Agents,
    /// How many the registry listed when it last signalled, so a new one is noticed.
    agents_seen: usize,
    /// The chat's browser tabs, which outlive its runs and the Browser pane.
    pub tabs: wack_browser::ChatTabs,
    /// The chat's canvases, which outlive its runs and the Canvas pane.
    pub canvases: wack_canvas::Canvases,
    /// What canvas cards show of each artboard (its name, its newest small picture), found once
    /// and kept until the canvases next signal, so rebuilding a live turn never reads the disk.
    canvas_faces: std::collections::HashMap<(String, String), crate::canvas_card::Face>,
    /// Where the chat's store keeps a picture's original, looked up once per picture id or
    /// reference: `Some` finds the file (with its size, read from its header), `None` when no
    /// file answers, retried after a moment in case a live turn just wrote it. Kept between
    /// rebuilds so a streaming reply never re-reads the disk.
    picture_originals: std::collections::HashMap<String, (std::time::Instant, Option<PictureOriginal>)>,
    /// Comments drafted on the canvases and not sent yet, by canvas: the composer's chip. Found
    /// when the canvases signal.
    pub comment_drafts: Vec<(String, usize)>,
    /// The chat's living plans store (`v3/plans/<chat>/`), which outlives runs and the Plan pane.
    pub plans: wack_core::plan::Plans,
    /// Comments drafted on the living plan and not sent yet: `(plan_slug, comment)`.
    pub plan_comment_drafts: Vec<(String, wack_core::plan::PlanComment)>,
    _canvases_watch: Task<()>,
    _plans_watch: Task<()>,
    _tasks_watch: Task<()>,
    _agents_watch: Task<()>,
    _browser_watch: Task<()>,
    /// The chat's computer use, which outlives its runs: a Code chat's only
    /// (`AppState::ensure_session`).
    pub computer: Option<wack_computer::computer::ChatComputer>,
    /// The user's message being edited in place.
    pub editing: Option<Editing>,
    /// The card under a message asking what a rewind, an edit or a retry does.
    pub rewind_card: Option<crate::rewind::Card>,
    /// What an edit or retry will send once the chat is rewound, resolved when it was asked for.
    pub resend: Option<Job>,
    /// A rewind is under way: the engine is writing the chat's file, so nothing may run.
    pub rewinding: bool,
    /// The words a rewind put back in the composer, which undoing it takes away again.
    pub rewound_words: Option<String>,
    /// The access card's app icon, decoded once per card: (card id, picture).
    computer_icon: Option<(u64, Option<std::sync::Arc<gpui::RenderImage>>)>,
    /// Why the card's last Always allow or Never allow couldn't be saved.
    pub computer_error: Option<(u64, SharedString)>,
    _computer_watch: Option<Task<()>>,
}

/// The user's message being edited in place: its number (from 0) and the field holding its
/// words.
pub struct Editing {
    pub number: usize,
    pub field: Entity<TextField>,
    pub _subscriptions: Vec<Subscription>,
}

/// A copy of one of the user's messages, for sending it again.
#[derive(Clone, Debug)]
pub struct SentPrompt {
    /// The words as the user wrote them: a slash command as typed.
    pub words: String,
    pub pictures: Vec<crate::pictures::Picture>,
    pub files: Vec<crate::attachments::FileAttachment>,
    pub refs: Vec<wack_core::chat_refs::ChatRef>,
}

/// The current card revision and drafts. Appending preserves the active field and tab.
pub struct Asking {
    id: String,
    pub questions: Vec<Question>,
    /// Offer "Write the plan now" (Ultra Plan).
    pub wrap_up: bool,
    pub tab: usize,
    /// The chosen options, per question.
    selected: Vec<Vec<String>>,
    /// The "Other" fields, per question.
    pub others: Vec<Entity<TextField>>,
    /// The options take focus, so 1–4 reach them.
    pub focus: FocusHandle,
    /// Picks so far: each nods the duck.
    pub nods: usize,
    _subscriptions: Vec<Subscription>,
}

impl Asking {
    pub fn drafts(&self, cx: &gpui::App) -> Vec<Draft> {
        self.selected
            .iter()
            .zip(&self.others)
            .map(|(selected, other)| Draft { selected: selected.clone(), custom: other.read(cx).text().to_string() })
            .collect()
    }
}

struct Running {
    number: u64,
    /// Prompts delivered in this run, including steering. A wake or compaction starts at zero.
    prompts: usize,
    control: Control,
    compacting: bool,
    events: Task<()>,
    _tick: Task<()>,
}

impl EventEmitter<ChatEvent> for ChatSession {}

pub fn now_millis() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|time| time.as_millis() as u64).unwrap_or(0)
}

/// Jumps a transcript list to its latest content and re-engages tail-following.
/// While the conversation is shorter than the viewport, `ListAlignment::Top` keeps the first item
/// anchored at the top; once it overflows, GPUI follows new output until the reader scrolls up.
pub fn follow_tail(list: &ListState) {
    list.scroll_to_end();
    list.set_follow_mode(FollowMode::Tail);
}

impl ChatSession {
    /// A chat as saved in `session_path`, or an empty one when it has never run.
    // Each is a separate thing the app owns and hands over once; a struct would only rename them.
    #[allow(clippy::too_many_arguments)]
    pub fn load(
        id: &str,
        cwd: PathBuf,
        session_path: &std::path::Path,
        layout: Layout,
        runner: Runner,
        commands: (Option<String>, Option<String>),
        tasks_folder: PathBuf,
        tabs: wack_browser::ChatTabs,
        canvases: wack_canvas::Canvases,
        plans: wack_core::plan::Plans,
        cargo_cleaner: Entity<CargoCleanerState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut context_tokens = None;
        let mut saved_agents = Vec::new();
        let mut spent = wack_core::Usage::default();
        let mut conversation = if session_path.exists() {
            match wack_core::history_with_spend(session_path) {
                Ok((history, spend)) => {
                    spent = spend;
                    context_tokens = last_context(&history);
                    saved_agents = last_agents(&history);
                    Conversation::from_history(&history)
                }
                Err(message) => {
                    let mut conversation = Conversation::default();
                    conversation.entries.push(Entry::Notice { text: message, failed: true });
                    conversation
                }
            }
        } else {
            Conversation::default()
        };
        conversation.summaries = wack_core::step_summary::load(session_path);
        let mut panes = ChatPanes::new(layout, cwd.clone());
        panes.set_runner(runner);
        panes.set_commands(commands.0, commands.1, cx);
        panes.set_cargo_cleaner(cargo_cleaner);
        let composer = cx.new(|cx| TextField::new(Type::Body, FOLLOW_UP_PLACEHOLDER, cx).multiline(crate::app::COMPOSER_ROWS).takes_pictures().shows_mentions());
        let tasks = Tasks::new(tasks_folder);
        let tasks_watch = watch_tasks(&tasks, cx);
        panes.set_tasks(tasks.clone());
        // The agents the session last listed, so their rows and pane read right before any run;
        // one that was working when the app quit reads as interrupted.
        let agents = Agents::new();
        agents.restore(saved_agents);
        agents.restore_boards(conversation.boards.values().cloned().collect());
        let agents_watch = watch_agents(&agents, cx);
        panes.set_agents(agents.clone());
        let browser_watch = watch_browser(&tabs, cx);
        panes.set_browser(tabs.clone());
        let canvases_watch = watch_canvases(&canvases, cx);
        panes.set_canvases(canvases.clone());
        let plans_watch = watch_plans(&plans, cx);
        panes.set_live_plans(plans.clone());
        panes.set_images(wack_core::images::Images::for_session(session_path));
        panes.set_chat_pictures(std::sync::Arc::new(conversation.pictures.clone()), cx);
        let list = ListState::new(0, ListAlignment::Top, px(800.));
        list.set_follow_mode(FollowMode::Tail);
        let mut chat = Self {
            id: id.to_string(),
            cwd,
            projectless: false,
            written_outside: Vec::new(),
            adoption_dismissed: false,
            chat_area: false,
            session_path: session_path.to_path_buf(),
            conversation,
            open: HashSet::new(),
            folds: Default::default(),
            toggles: 0,
            follows: Default::default(),
            rail: Default::default(),
            reveals: Default::default(),
            cache: ReplyCache::default(),
            items: Vec::new(),
            spans: Vec::new(),
            list,
            composer,
            panes,
            queue: Vec::new(),
            attachments: Vec::new(),
            files: Vec::new(),
            queued_pictures: Vec::new(),
            steering: Vec::new(),
            run: None,
            runs_started: 0,
            summarised: HashSet::new(),
            live_asked: HashMap::new(),
            live_asking: None,
            settled_waiting: Vec::new(),
            burst_pause: None,
            context_tokens,
            context_parts: Vec::new(),
            spent,
            changes: None,
            counting: None,
            count_again: false,
            unread: false,
            asking: None,
            focus_request: None,
            todo_faded: HashSet::new(),
            todo_show_done: false,
            todos_open: false,
            tasks,
            tasks_open: false,
            mcp_starting: Vec::new(),
            wakes: 0,
            wake_paused: false,
            agents_seen: agents.list().len(),
            agents,
            tabs,
            comment_drafts: canvases.drafts(),
            canvases,
            plan_comment_drafts: plans.drafts(),
            plans,
            canvas_faces: Default::default(),
            picture_originals: Default::default(),
            _canvases_watch: canvases_watch,
            _plans_watch: plans_watch,
            _tasks_watch: tasks_watch,
            _agents_watch: agents_watch,
            _browser_watch: browser_watch,
            computer: None,
            computer_icon: None,
            computer_error: None,
            _computer_watch: None,
            editing: None,
            rewind_card: None,
            resend: None,
            rewinding: false,
            rewound_words: None,
        };
        chat.conversation.agents = chat.agent_rows();
        chat.refresh_from(0);
        chat.sync_plan_pane(false, cx);
        chat.panes.sync(cx, |_, cx| cx.notify());
        chat.count_changes(cx);
        chat
    }

    /// Asks Git for the changed files again, off the UI thread, and shares the result with any
    /// visible Changes pane so one Git call feeds both the composer badge and the diff viewer.
    /// A request made while one runs runs once more after it, so the count never stays behind.
    pub fn count_changes(&mut self, cx: &mut Context<Self>) {
        if self.chat_area {
            return;
        }
        if self.counting.is_some() {
            self.count_again = true;
            return;
        }
        let folder = self.cwd.clone();
        let lookup = cx.background_spawn(async move { wack_core::git::changes(&folder) });
        self.counting = Some(cx.spawn(async move |chat, cx| {
            let result = lookup.await;
            let _ = chat.update(cx, |chat, cx| {
                chat.counting = None;
                let count = match &result {
                    Ok(wack_core::git::Changes::Repository { files, .. }) => Some(ChangeCount::of(files)),
                    _ => None,
                };
                chat.panes.apply_changes(&result, cx);
                if chat.changes != count {
                    chat.changes = count;
                    cx.notify();
                }
                if std::mem::take(&mut chat.count_again) {
                    chat.count_changes(cx);
                }
            });
        }));
    }

    /// The chat's agents by the call that started each one's latest round: what their rows read.
    /// A round the user started from the pane has no call, so its agent's rows read as saved.
    fn agent_rows(&self) -> std::collections::HashMap<String, wack_core::agents::AgentInfo> {
        self.agents
            .list()
            .into_iter()
            .filter_map(|info| {
                let call = if info.round > 1 { info.round_call_id.clone() } else { info.call_id.clone() };
                (!call.is_empty()).then_some((call, info))
            })
            .collect()
    }

    /// Brings the agents' rows up to date: those that changed, and those still working, whose
    /// times count on.
    fn sync_agents(&mut self) {
        let rows = self.agent_rows();
        let mut stale: Vec<String> = rows
            .iter()
            .filter(|(call, info)| info.status.active() || self.conversation.agents.get(*call) != Some(info))
            .map(|(call, _)| call.clone())
            .collect();
        stale.extend(self.conversation.agents.keys().filter(|call| !rows.contains_key(*call)).cloned());
        self.conversation.agents = rows;
        for call in stale {
            if let Some(index) = self.entry_holding(&call) {
                self.refresh_entry(index);
            }
        }
    }

    /// Changes the panes' layout. When anything changed, makes models for panes now on screen,
    /// refreshes a Changes pane that just came back into view, and tells the app to save.
    pub fn change_layout<R>(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Layout) -> R) -> R {
        let before = self.panes.layout.clone();
        let result = change(&mut self.panes.layout);
        if self.panes.layout != before {
            let was_visible: Vec<_> = before.visible().iter().map(|pane| pane.id).collect();
            let made = self.panes.sync(cx, |_, cx| cx.notify());
            for pane in self.panes.layout.visible() {
                if !was_visible.contains(&pane.id)
                    && !made.contains(&pane.id)
                    && pane.kind == PaneKind::Changes
                    && let Some(PaneModel::Changes(changes)) = self.panes.model(pane.id)
                {
                    changes.update(cx, |changes, cx| changes.refresh(cx));
                }
            }
            cx.emit(ChatEvent::LayoutChanged);
            cx.notify();
        }
        result
    }

    pub fn items(&self) -> &[Item] {
        &self.items
    }

    pub fn is_empty(&self) -> bool {
        self.conversation.entries.is_empty()
    }

    pub fn running(&self) -> bool {
        self.run.is_some()
    }

    pub fn background_summary(&self) -> BackgroundSummary {
        BackgroundSummary {
            running: self.running(),
            unread: self.unread,
            asking: self.asking.is_some(),
            computer_ask: self.computer.as_ref().and_then(|c| c.card()).is_some(),
        }
    }

    pub fn compacting(&self) -> bool {
        self.run.as_ref().is_some_and(|run| run.compacting)
    }

    /// Starts a run: the user's message, or a compaction. Never while a rewind writes the
    /// chat's file (the app refuses first, saying why).
    pub fn start(&mut self, setup: RunSetup, job: Job, cx: &mut Context<Self>) {
        if self.run.is_some() || self.rewinding {
            return;
        }
        // A run writes to the chat, so the rewind before it can no longer be undone, and the
        // message being edited or asked about stays as it was.
        self.conversation.forget_rewind();
        self.rewound_words = None;
        self.editing = None;
        self.rewind_card = None;
        self.resend = None;
        // What was opened under entries a rewind took away must not open what takes their place.
        let len = self.conversation.entries.len();
        self.open.retain(|key| crate::work::key_entry(key).is_none_or(|index| index < len));
        let from = match &job {
            Job::Resume => self.conversation.entries.len().saturating_sub(1),
            _ => self.conversation.entries.len(),
        };
        self.composer.update(cx, TextField::invalidate_suggestion);
        let prompts = usize::from(matches!(job, Job::Prompt(_) | Job::Command { .. } | Job::Attached { .. }));
        let compacting = matches!(job, Job::Compact(_));
        let wake = matches!(job, Job::Wake);
        let started_before = self.conversation.started.len();
        match &job {
            Job::Prompt(text) => self.conversation.send(text, now_millis()),
            Job::Command { text, command } => self.conversation.send_command(text, command.clone(), now_millis()),
            Job::Attached { text, command, images } => {
                let pictures = images.iter().map(crate::pictures::Picture::of_image).collect();
                self.conversation.send_pictures(text, command.clone(), pictures, now_millis());
                self.panes.set_chat_pictures(std::sync::Arc::new(self.conversation.pictures.clone()), cx);
            }
            Job::Compact(_) => self.conversation.begin_compaction(),
            Job::Wake => self.conversation.wake(now_millis()),
            Job::Resume => self.conversation.resume(now_millis()),
        }
        if self.conversation.started.len() != started_before {
            // The message just sent started a suggested task: its card on the earlier turn
            // reads started now (and is out of the queue, which `begin` already dropped).
            self.refresh_suggestions();
        }

        // What was done before this run folds away.
        self.todo_faded = crate::todo_panel::completed_ids(&self.conversation.todos);
        self.todo_show_done = false;
        self.conversation.plan_view = Default::default();

        self.runs_started += 1;
        let number = self.runs_started;
        // Someone is at the window to answer questions.
        let control = Control::with_user();
        let (sender, mut receiver) = mpsc::unbounded::<RunEvent>();
        let sink: Arc<dyn Fn(RunEvent) + Send + Sync> = Arc::new(move |event| {
            let _ = sender.unbounded_send(event);
        });
        let mut setup = setup;
        setup.tasks = Some(self.tasks.clone());
        setup.browser = Some(self.tabs.clone());
        setup.canvases = Some(self.canvases.clone());
        setup.plans = Some(self.plans.clone());
        // The Chat area never uses the computer, whatever it is handed.
        if !self.chat_area {
            setup.computer = self.computer.clone();
        }
        if let Some(agents) = setup.agents.as_mut() {
            agents.agents = self.agents.clone();
        }
        let run = Tokio::spawn(cx, wack_core::run(setup, job, control.clone(), sink));
        let events = cx.spawn(async move |this, cx| {
            while let Some(first) = receiver.next().await {
                let batch = drain_batch(first, &mut receiver);
                let finished = batch.iter().any(|event| matches!(event, RunEvent::Finished { .. }));
                if this.update(cx, |chat, cx| chat.apply(number, batch, cx)).is_err() {
                    return;
                }
                // Always yield back to the main queue between streaming batches: without a timer,
                // any batch that takes longer than the token arrival interval finds the channel
                // non-empty on the next poll and spins inside one GCD callback until the stream stops.
                if !finished {
                    cx.background_executor().timer(EVENT_PACE).await;
                }
            }
            // The channel closes when the run is over. A run always reports how it ended, so
            // reaching here with this run still live means its task died.
            let outcome = run.await;
            let _ = this.update(cx, |chat, cx| {
                if chat.run.as_ref().is_some_and(|run| run.number == number) {
                    let message = match outcome {
                        Err(error) if error.is_panic() => "The agent crashed. The chat is saved up to its last reply.",
                        _ => "The run ended without saying how. The chat is saved up to its last reply.",
                    };
                    chat.apply(number, vec![RunEvent::Finished { result: Err(message.into()), context_tokens: None }], cx);
                }
            });
        });
        // Dynamic run clock: 100 ms only while a live thought's tenths or retry progress bar is
        // visible; otherwise wakes once a second (or when a held work-log line is due) instead of
        // polling ten times a second throughout the whole run.
        let tick = cx.spawn(async move |this, cx| {
            let mut last_second = std::time::Instant::now();
            loop {
                let wait = match this.read_with(cx, |chat, cx| chat.next_tick_wait(last_second, cx)) {
                    Ok(Some(wait)) => wait,
                    _ => return,
                };
                cx.background_executor().timer(wait).await;
                let now = std::time::Instant::now();
                let second = now.duration_since(last_second) >= Duration::from_secs(1);
                if second {
                    last_second = now;
                }
                if this.update(cx, |chat, cx| chat.tick(second, cx)).is_err() {
                    return;
                }
            }
        });
        self.run = Some(Running { number, prompts, control, compacting, events, _tick: tick });
        // From the turn before the message, which folds now it has been answered.
        let answered = self.conversation.entries[..from.min(self.conversation.entries.len())].iter().rposition(|entry| matches!(entry, Entry::Turn(_)));
        self.refresh_from(answered.unwrap_or(from).min(from.saturating_sub(1)));
        if !wake {
            follow_tail(&self.list);
        }
        cx.notify();
    }

    /// Gives a Code chat its computer use, and redraws when its card comes or goes.
    pub fn set_computer(&mut self, computer: wack_computer::computer::ChatComputer, cx: &mut Context<Self>) {
        let (sender, mut receiver) = mpsc::unbounded::<wack_computer::computer::Signal>();
        computer.set_observer(move |signal| {
            let _ = sender.unbounded_send(signal);
        });
        self._computer_watch = Some(cx.spawn(async move |this, cx| {
            while receiver.next().await.is_some() {
                for _ in 0..MAX_EVENT_BATCH {
                    if receiver.try_recv().is_err() {
                        break;
                    }
                }
                if this.update(cx, |chat, cx| chat.computer_changed(cx)).is_err() {
                    return;
                }
                cx.background_executor().timer(Duration::from_millis(100)).await;
            }
        }));
        self.computer = Some(computer);
        self.computer_changed(cx);
    }

    fn computer_changed(&mut self, cx: &mut Context<Self>) {
        let card = self.computer.as_ref().and_then(|computer| computer.card());
        match &card {
            Some(card) if self.computer_icon.as_ref().is_none_or(|(id, _)| *id != card.id) => {
                let icon = match &card.ask {
                    wack_computer::computer::Ask::App { icon, .. } => icon.clone(),
                    wack_computer::computer::Ask::Clipboard { .. } | wack_computer::computer::Ask::Screen { .. } => None,
                };
                let picture = icon
                    .as_deref()
                    .and_then(|bytes| image::load_from_memory(bytes).ok())
                    .map(|picture| std::sync::Arc::new(crate::attachments::render_image(&picture, 64)));
                self.computer_icon = Some((card.id, picture));
            }
            Some(_) => {}
            None => {
                self.computer_icon = None;
                self.computer_error = None;
            }
        }
        cx.notify();
    }

    /// The computer-use card as the composer draws it.
    pub fn computer_card(&self) -> Option<crate::computer_card::CardData> {
        let card = self.computer.as_ref()?.card()?;
        let icon = self.computer_icon.as_ref().filter(|(id, _)| *id == card.id).and_then(|(_, icon)| icon.clone());
        let error = self.computer_error.as_ref().filter(|(id, _)| *id == card.id).map(|(_, error)| error.clone());
        Some(match &card.ask {
            wack_computer::computer::Ask::App { app, tier, launching, .. } => crate::computer_card::CardData {
                id: card.id,
                app: app.name.clone().into(),
                path: app.path.as_ref().map(|path| path.display().to_string().into()),
                look_only: *tier == wack_computer::policy::Tier::LookOnly,
                launching: *launching,
                icon,
                error,
                clipboard: None,
                screen: None,
            },
            wack_computer::computer::Ask::Clipboard { write } => crate::computer_card::CardData {
                id: card.id,
                app: "the clipboard".into(),
                path: None,
                look_only: false,
                launching: false,
                icon: None,
                error,
                clipboard: Some(*write),
                screen: None,
            },
            wack_computer::computer::Ask::Screen { reason, apps } => crate::computer_card::CardData {
                id: card.id,
                app: "your screen".into(),
                path: None,
                look_only: false,
                launching: false,
                icon: None,
                error,
                clipboard: None,
                screen: Some(crate::computer_card::ScreenAsk { reason: reason.clone().into(), apps: crate::computer_card::list(apps).into() }),
            },
        })
    }

    /// Stops the run and every sub-agent, in the foreground or the background.
    pub fn stop(&mut self, cx: &mut Context<Self>) {
        self.agents.stop_all();
        if let Some(run) = &self.run {
            run.control.stop();
            self.close_question(cx);
        }
        cx.notify();
    }

    /// Skips the current auto-retry backoff wait so the next attempt fires right away.
    pub fn retry_now(&mut self, cx: &mut Context<Self>) {
        if let Some(run) = &self.run {
            run.control.retry_now();
            if let Some(Entry::Turn(turn)) = self.conversation.entries.last_mut()
                && let Some(retry) = &mut turn.retrying
            {
                retry.wait_ms = 0;
            }
            self.refresh_from(self.conversation.entries.len().saturating_sub(1));
            cx.notify();
        }
    }

    /// Whether the latest turn ended with a failure and can be resumed in place.
    pub fn can_resume_failed(&self) -> bool {
        !self.running()
            && !self.rewinding
            && matches!(
                self.conversation.entries.last(),
                Some(Entry::Turn(turn)) if matches!(turn.end, Some(crate::conversation::TurnEnd::Failed(_)))
            )
    }

    /// Focus a new card once. Later arrivals only extend it.
    fn ask(&mut self, id: String, questions: Vec<Question>, wrap_up: bool, cx: &mut Context<Self>) {
        let mut others = Vec::new();
        let mut subscriptions = Vec::new();
        let offset = self.asking.as_ref().map_or(0, |card| card.questions.len());
        for index in offset..offset + questions.len() {
            let field = cx.new(|cx| TextField::new(Type::Ui, "Other — type a custom answer", cx).multiline(4));
            subscriptions.push(cx.subscribe(&field, move |chat, field, event: &TextFieldEvent, cx| match event {
                // Typing an answer of one's own replaces the choices.
                TextFieldEvent::Changed => {
                    if let Some(asking) = &mut chat.asking
                        && !field.read(cx).text().trim().is_empty()
                        && let Some(selected) = asking.selected.get_mut(index)
                        && !selected.is_empty()
                    {
                        selected.clear();
                    }
                    cx.notify();
                }
                TextFieldEvent::Enter => chat.next_question(cx),
                TextFieldEvent::SendNow => chat.submit_answers(cx),
                TextFieldEvent::Moved | TextFieldEvent::Menu(_) | TextFieldEvent::PastedPictures => {}
            }));
            others.push(field);
        }
        if let Some(card) = &mut self.asking {
            card.id = id;
            card.wrap_up |= wrap_up;
            card.questions.extend(questions);
            card.selected.resize_with(card.questions.len(), Vec::new);
            card.others.extend(others);
            card._subscriptions.extend(subscriptions);
            cx.notify();
            return;
        }
        let focus = cx.focus_handle();
        self.focus_request = Some(focus.clone());
        self.asking = Some(Asking {
            id,
            selected: vec![Vec::new(); questions.len()],
            questions,
            wrap_up,
            tab: 0,
            others,
            focus,
            nods: 0,
            _subscriptions: subscriptions,
        });
        cx.notify();
    }

    /// Picks option `index` of the question on show.
    pub fn pick_option(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(asking) = &mut self.asking else {
            return;
        };
        let tab = asking.tab;
        let Some(label) = asking.questions[tab].options.get(index).map(|option| option.label.clone()) else {
            return;
        };
        let mut draft = Draft { selected: asking.selected[tab].clone(), custom: asking.others[tab].read(cx).text().to_string() };
        question::pick(&asking.questions[tab], &mut draft, &label);
        asking.selected[tab] = draft.selected;
        asking.nods += 1;
        let other = asking.others[tab].clone();
        if !other.read(cx).text().is_empty() {
            other.update(cx, |other, cx| other.set_text("", cx));
        }
        cx.notify();
    }

    pub fn show_question(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(asking) = &mut self.asking
            && index < asking.questions.len()
        {
            asking.tab = index;
            self.focus_request = Some(asking.focus.clone());
            cx.notify();
        }
    }

    /// ↩ on the card: the next question once this one is answered, or Submit on the last.
    pub fn next_question(&mut self, cx: &mut Context<Self>) {
        let Some(asking) = &self.asking else {
            return;
        };
        let drafts = asking.drafts(cx);
        let tab = asking.tab;
        if tab + 1 == asking.questions.len() {
            self.submit_answers(cx);
        } else if drafts[tab].answered() {
            self.show_question(tab + 1, cx);
        }
    }

    pub fn previous_question(&mut self, cx: &mut Context<Self>) {
        if let Some(tab) = self.asking.as_ref().map(|asking| asking.tab)
            && tab > 0
        {
            self.show_question(tab - 1, cx);
        }
    }

    /// Sends the answers, once every question has one.
    pub fn submit_answers(&mut self, cx: &mut Context<Self>) {
        let Some(asking) = &self.asking else {
            return;
        };
        if let Some(answers) = question::answers(&asking.questions, &asking.drafts(cx)) {
            self.answer(Answer::Answered(answers), cx);
        }
    }

    pub fn cancel_question(&mut self, cx: &mut Context<Self>) {
        self.answer(Answer::Cancelled, cx);
    }

    /// Ultra Plan's "Write the plan now".
    pub fn wrap_up(&mut self, cx: &mut Context<Self>) {
        if self.asking.as_ref().is_some_and(|asking| asking.wrap_up) {
            self.answer(Answer::WrapUp, cx);
        }
    }

    fn answer(&mut self, answer: Answer, cx: &mut Context<Self>) {
        let Some(asking) = &self.asking else {
            return;
        };
        if let Some(run) = &self.run
            && !run.control.answer(&asking.id, answer)
        {
            // An append already advanced the card revision. Keep the drafts for its event.
            return;
        }
        self.close_question(cx);
    }

    /// Takes the card away and hands focus back to the composer.
    fn close_question(&mut self, cx: &mut Context<Self>) {
        if self.asking.take().is_some() {
            self.focus_request = Some(self.composer.read(cx).focus_handle(cx));
            cx.notify();
        }
    }

    /// Hands `text` to the running agent, which reads it at its next step.
    pub fn steer(&mut self, text: String, cx: &mut Context<Self>) {
        if let Some(run) = &self.run
            && !run.compacting
        {
            run.control.steer(text.clone());
            self.steering.push(text);
            cx.notify();
        }
    }

    /// The pictures queued with `text`, taken out of the queue's keeping.
    pub fn take_queued_pictures(&mut self, text: &str) -> Vec<crate::attachments::Attachment> {
        match self.queued_pictures.iter().position(|(queued, _)| queued == text) {
            Some(at) => self.queued_pictures.remove(at).1,
            None => Vec::new(),
        }
    }

    /// The file the chat is saved in.
    pub fn session_path(&self) -> &std::path::Path {
        &self.session_path
    }

    /// What the user's messages offer as the transcript draws them.
    pub fn prompt_view(&self) -> crate::rewind::Prompts {
        crate::rewind::Prompts {
            chat: true,
            idle: self.run.is_none() && !self.rewinding,
            count: self.conversation.prompt_count(),
            editing: self.editing.as_ref().map(|editing| (editing.number, editing.field.clone())),
            card: self.rewind_card.clone(),
            hovered: None,
        }
    }

    /// A copy of the user's `number`-th message (from 0), to send again.
    pub fn sent_prompt(&self, number: usize) -> Option<SentPrompt> {
        let Some(Entry::Prompt { text, command, pictures, files, refs, .. }) = self.conversation.prompt(number) else {
            return None;
        };
        Some(SentPrompt {
            words: command.as_ref().map_or_else(|| text.clone(), |command| command.line()),
            pictures: pictures.clone(),
            files: files.clone(),
            refs: refs.clone(),
        })
    }

    /// Redraws the user's `number`-th message, whose height changed (opened for editing, or a
    /// card under it).
    pub fn remeasure_prompt(&self, number: usize) {
        if let Some(index) = self.items.iter().position(|item| matches!(item, Item::Prompt { number: shown, .. } if *shown == number)) {
            self.list.remeasure_items(index..index + 1);
        }
    }

    /// Reads the conversation again from the chat's file, after a rewind changed it. Every item
    /// is rebuilt; what the user opened stays open where it still exists.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let (history, spent) = match wack_core::history_with_spend(&self.session_path) {
            Ok(read) => read,
            Err(message) => {
                self.show_failure(message, cx);
                return;
            }
        };
        // The file holds every call made since it was last read, so the count starts again from it.
        self.spent = spent;
        self.context_tokens = last_context(&history);
        self.context_parts.clear();
        let mut conversation = Conversation::from_history(&history);
        conversation.suggestion_view = std::mem::take(&mut self.conversation.suggestion_view);
        conversation.summaries = std::mem::take(&mut self.conversation.summaries);
        self.agents.restore_boards(conversation.boards.values().cloned().collect());
        self.panes.refresh_agents(cx);
        self.conversation = conversation;
        self.conversation.agents = self.agent_rows();
        self.panes.set_chat_pictures(std::sync::Arc::new(self.conversation.pictures.clone()), cx);
        self.comment_drafts = self.canvases.drafts();
        self.plan_comment_drafts = self.plans.drafts();
        self.panes.reload_plan(cx);
        self.canvas_faces.clear();
        self.cache = ReplyCache::default();
        self.refresh_from(0);
        self.sync_plan_pane(false, cx);
        follow_tail(&self.list);
        self.count_changes(cx);
        cx.notify();
    }

    /// Shows a problem in the transcript, such as a run that could not start.
    pub fn show_failure(&mut self, message: String, cx: &mut Context<Self>) {
        let from = self.conversation.entries.len();
        self.conversation.entries.push(Entry::Notice { text: message, failed: true });
        self.refresh_from(from);
        follow_tail(&self.list);
        cx.notify();
    }

    /// The project folder the chat works in.
    pub fn cwd(&self) -> &std::path::Path {
        &self.cwd
    }

    /// The folder the adopt-a-project offer names, when there is one to make: where the model
    /// has been writing outside the workspace. `None` once dismissed, once nothing outside is
    /// written, or for a folder too broad to adopt (the filesystem root or the home folder).
    pub fn adoption_offer(&self) -> Option<PathBuf> {
        if !self.projectless || self.adoption_dismissed {
            return None;
        }
        adoption_candidate(&self.cwd, &self.written_outside)
    }

    /// Dismisses the adopt-a-project offer for this run of the app.
    pub fn dismiss_adoption(&mut self, cx: &mut Context<Self>) {
        self.adoption_dismissed = true;
        cx.notify();
    }

    /// Moves the chat onto a new folder: it adopted its project. The panes and the change count
    /// follow; a live terminal's shell stays where it started. `commands` are the adopted
    /// project's Build and Run commands.
    pub fn set_cwd(&mut self, cwd: PathBuf, commands: (Option<String>, Option<String>), cx: &mut Context<Self>) {
        self.projectless = false;
        self.written_outside.clear();
        self.cwd = cwd.clone();
        self.panes.set_folder(cwd, cx);
        self.panes.set_commands(commands.0, commands.1, cx);
        self.count_changes(cx);
        cx.notify();
    }

    /// The suggested task a call of this chat filed, by its tool-call id.
    pub fn suggestion(&self, id: &str) -> Option<suggestions::Card> {
        self.conversation.suggestion(id)
    }

    /// Brings the cards' outside state up to date — dismissals and opened chats from the
    /// store — filling in this chat's queue.
    pub fn sync_suggestion_view(&mut self, mut view: SuggestionView, cx: &mut Context<Self>) {
        view.queued = self.queued_suggestions();
        if view != self.conversation.suggestion_view {
            self.conversation.suggestion_view = view;
            self.refresh_suggestions();
            cx.notify();
        }
    }

    /// The send queue moved: cards it holds a suggestion for read as queued.
    pub fn sync_suggestion_queue(&mut self, cx: &mut Context<Self>) {
        let queued = self.queued_suggestions();
        if queued != self.conversation.suggestion_view.queued {
            self.conversation.suggestion_view.queued = queued;
            self.refresh_suggestions();
            cx.notify();
        }
    }

    /// Suggested tasks waiting in the send queue, by id.
    fn queued_suggestions(&self) -> HashSet<String> {
        self.queue
            .iter()
            .filter_map(|text| suggestions::split(text).1.map(|started| started.id))
            .collect()
    }

    /// Rebuilds the entries whose turns hold suggestion cards.
    fn refresh_suggestions(&mut self) {
        let entries: Vec<usize> = self
            .conversation
            .entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                matches!(entry, Entry::Turn(turn) if turn.steps.iter().any(|step| matches!(step, Step::Tool(tool) if tool.name == wack_core::suggest::SUGGEST_TASK))).then_some(index)
            })
            .collect();
        for index in entries {
            self.refresh_entry(index);
        }
    }

    /// The text of the latest finished reply, for `/copy`.
    pub fn last_reply(&self) -> Option<String> {
        self.conversation.entries.iter().rev().find_map(|entry| match entry {
            Entry::Turn(turn) if !turn.reply.trim().is_empty() => Some(turn.reply.clone()),
            _ => None,
        })
    }

    /// Tells the user something about the chat that is not a failure of its run. It joins the
    /// latest turn's notices, so a turn still streaming stays the last entry; before any turn it
    /// stands on its own.
    pub fn note(&mut self, message: String, cx: &mut Context<Self>) {
        self.note_in_turn(message, false, cx);
    }

    /// Tells the user something from the start of the chat (such as an automatic title that could
    /// not be generated) above the first turn's work and reply, so it scrolls away with the top
    /// instead of staying pinned beneath streaming output; before any turn exists it stands on its own.
    pub fn note_at_start(&mut self, message: String, cx: &mut Context<Self>) {
        self.note_in_turn(message, true, cx);
    }

    fn note_in_turn(&mut self, message: String, at_start: bool, cx: &mut Context<Self>) {
        let turn_index = if at_start {
            self.conversation.entries.iter().position(|entry| matches!(entry, Entry::Turn(_)))
        } else {
            self.conversation.entries.iter().rposition(|entry| matches!(entry, Entry::Turn(_)))
        };
        match turn_index {
            Some(index) => {
                if let Some(Entry::Turn(turn)) = self.conversation.entries.get_mut(index) {
                    if at_start {
                        turn.leading_notices.push(message);
                    } else {
                        turn.notices.push(message);
                    }
                }
                self.refresh_entry(index);
            }
            None => {
                let from = self.conversation.entries.len();
                self.conversation.entries.push(Entry::Notice { text: message, failed: false });
                self.refresh_from(from);
            }
        }
        cx.notify();
    }

    /// Opens or closes a work log or one of its rows.
    pub fn toggle(&mut self, key: SharedString, cx: &mut Context<Self>) {
        let key = key.to_string();
        // A work group can show open without being in `open` (its agents are out), so it
        // flips from what it shows.
        let group = self.items.iter().find_map(|item| match item {
            Item::Work(work) if work.key.as_ref() == key => Some(work.open),
            _ => None,
        });
        match group {
            Some(shown) => crate::work::toggle_group(&mut self.open, &key, shown),
            None => {
                if !self.open.remove(&key) {
                    self.open.insert(key.clone());
                }
            }
        }
        self.toggles += 1;
        let folds = std::rc::Rc::make_mut(&mut self.folds);
        folds.retain(|_, fold| fold.at.elapsed() < crate::transcript::FOLD * 4);
        let fold = crate::transcript::Fold { at: std::time::Instant::now(), count: self.toggles };
        folds.insert(key.clone(), fold);
        if let Some(index) = self.entry_holding(&key) {
            self.refresh_entry(index);
        }
        // Opening a finished turn's work at the foot of the chat would push its line up out of
        // sight: the work reads down from it.
        if self.open.contains(&key)
            && self.list.is_following_tail()
            && let Some(line) = self.items.iter().position(|item| matches!(item, Item::Earlier { key: fold, .. } if fold.as_ref() == key))
        {
            self.list.scroll_to(gpui::ListOffset { item_ix: line, offset_in_item: px(0.) });
        }
        cx.notify();
    }

    /// Applies events from run `number`; anything from another run is ignored.
    fn apply(&mut self, number: u64, batch: Vec<RunEvent>, cx: &mut Context<Self>) {
        if self.run.as_ref().is_none_or(|run| run.number != number) {
            return;
        }
        let now = now_millis();
        let mut from = self.conversation.entries.len().saturating_sub(1);
        let (awaiting_before, plan_before) = (self.conversation.awaiting, self.conversation.plan.clone());
        let pictures_before = self.conversation.pictures.len();
        let mode_before = plan_before.mode;
        let mut finished = None;
        let mut refresh_changes = false;
        // The model is being asked again: the calls it made have all come back.
        let mut asking = false;
        for event in batch {
            match event {
                RunEvent::Agent(event) => {
                    match &event {
                        Event::Reply { usage: Some(usage) } => {
                            self.context_tokens = Some(usage.context_tokens() + usage.output);
                            self.spent += *usage;
                        }
                        Event::Compacted { usage: Some(usage), .. } => self.spent += *usage,
                        // Before every request: the popover fills in from the first message on.
                        Event::Context { parts, tokens } => {
                            self.context_parts = parts.clone();
                            self.context_tokens = Some(*tokens);
                            asking = true;
                        }
                        // Everything waiting is delivered together.
                        Event::Steered(_) => {
                            self.steering.clear();
                            if let Some(run) = &mut self.run {
                                run.prompts += 1;
                            }
                        }
                        Event::State { key, value } if key.starts_with(wack_core::agents::swarm::PREFIX) => {
                            if let Some(index) = self.conversation.entries.iter().rposition(|entry| matches!(entry, Entry::Prompt { command: Some(c), .. } if c.is_swarm())) {
                                from = from.min(index);
                                if value["members"].as_array().is_some_and(|members| members.len() > 1)
                                    && self.conversation.boards.get(&index).is_none_or(|board| board.members.len() <= 1) {
                                    self.change_layout(cx, |layout| layout.open(PaneKind::Agents));
                                    self.panes.select_agent(key, cx);
                                }
                            }
                            self.panes.refresh_agents(cx);
                        }
                        // A file written outside the workspace is where the project is taking shape.
                        Event::ToolCall { name, input, .. } if self.projectless && matches!(name.as_str(), "write" | "edit") => {
                            if let Some(raw) = input.get("path").and_then(|path| path.as_str()) {
                                let path = absolutize(&self.cwd, raw);
                                if !path.starts_with(&self.cwd) && !self.written_outside.contains(&path) {
                                    self.written_outside.push(path);
                                }
                            }
                        }
                        // Only tools that can mutate the repository need a Git refresh.
                        Event::ToolResult { name, .. } if tool_may_modify_files(name) => refresh_changes = true,
                        Event::Noted { tag, .. } if tag.starts_with(wack_core::ask::ANSWER_PREFIX) => {
                            from = from.min(work::run_start(&self.conversation.entries));
                        }
                        Event::Question { id, questions, wrap_up } => {
                            self.ask(id.clone(), questions.clone(), *wrap_up, cx);
                        }
                        _ => {}
                    }
                    self.conversation.apply(&event, now);
                }
                RunEvent::McpStarting(servers) => self.mcp_starting = servers,
                RunEvent::Context(parts) => self.context_parts = parts,
                RunEvent::Finished { result, context_tokens } => {
                    self.mcp_starting.clear();
                    if self.compacting() {
                        self.conversation.finish_compaction(&result);
                    } else {
                        self.conversation.finish(&result, now);
                    }
                    if context_tokens.is_some() {
                        self.context_tokens = context_tokens;
                    }
                    // Its event task is the caller: let it finish on its own rather than drop it
                    // mid-poll.
                    let prompts = self.run.take().map_or(0, |run| {
                        run.events.detach();
                        run.prompts
                    });
                    self.close_question(cx);
                    refresh_changes = true;
                    finished = Some((result, prompts));
                }
            }
        }
        if refresh_changes {
            self.count_changes(cx);
        }
        // A finished run folds every turn of it, back over the messages that steered it.
        if finished.is_some() {
            from = from.min(crate::work::run_start(&self.conversation.entries));
        }
        // Any change to plan state or awaiting proposal refreshes all plan cards (so statuses and
        // v1/v2 numbering stay in sync) and updates the Plan side pane.
        let plan_changed = self.conversation.awaiting != awaiting_before || self.conversation.plan != plan_before;
        let new_proposal = self.conversation.awaiting.is_some() && self.conversation.awaiting != awaiting_before;
        if plan_changed {
            if let Some(first_plan) = self
                .conversation
                .entries
                .iter()
                .position(|entry| matches!(entry, Entry::Turn(turn) if turn.proposal.is_some()))
            {
                from = from.min(first_plan);
            }
            if let Some(before) = awaiting_before {
                from = from.min(before);
            }
        }
        self.refresh_from(from);
        if self.conversation.pictures.len() != pictures_before {
            self.panes.set_chat_pictures(std::sync::Arc::new(self.conversation.pictures.clone()), cx);
        }
        if plan_changed {
            self.sync_plan_pane(new_proposal, cx);
        }
        self.find_settled(cx);
        if asking {
            self.pause_for_burst(cx);
        }
        // What the model is drawing on the canvas, for the board (cleared as the call ends).
        let writing = if self.running() { self.conversation.canvas_writing() } else { None };
        self.panes.canvas_writing(writing, cx);
        if self.conversation.plan.mode != mode_before {
            cx.emit(ChatEvent::ModeChanged(self.conversation.plan.mode));
        }
        if new_proposal {
            cx.emit(ChatEvent::PlanProposed);
        }
        if let Some((result, prompts)) = finished {
            cx.emit(ChatEvent::Finished(result, prompts));
        }
        cx.notify();
    }

    /// The field's revision also changes for invalidating events with no visible text change.
    pub fn autocomplete_revision(&self, cx: &gpui::App) -> Option<u64> {
        let field = self.composer.read(cx);
        (!self.running() && !self.rewinding && self.editing.is_none() && self.rewind_card.is_none()
            && self.queue.is_empty() && self.asking.is_none() && self.awaiting_plan().is_none()
            && self.attachments.is_empty() && self.files.is_empty()
            && self.comment_drafts.is_empty() && self.plan_comment_drafts.is_empty()
            && field.text().is_empty()).then(|| field.revision())
    }

    pub fn autocomplete_context(&self) -> Option<wack_core::autocomplete::Context> {
        self.conversation.autocomplete_context()
    }

    /// The latest turn, and the user's message it answers.
    fn latest_turn(&self) -> Option<(&crate::conversation::Turn, &str)> {
        let entries = &self.conversation.entries;
        let index = entries.iter().rposition(|entry| matches!(entry, Entry::Turn(_)))?;
        let Entry::Turn(turn) = &entries[index] else {
            return None;
        };
        let prompt = entries[..index]
            .iter()
            .rev()
            .find_map(|entry| match entry {
                Entry::Prompt { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .unwrap_or_default();
        Some((turn, prompt))
    }

    /// Tells the app of the groups in the latest turn that have settled since it last looked
    /// (`work::settled_groups`). A Chat area chat's work is drawn as chips, never named. A group
    /// whose one live summary covered all of it is named by that, with no second request.
    fn find_settled(&mut self, cx: &mut Context<Self>) {
        if self.chat_area {
            return;
        }
        let Some((turn, prompt)) = self.latest_turn() else {
            return;
        };
        let (asked, kept) = (&self.summarised, &self.conversation.summaries);
        let jobs = work::settled_groups(turn, prompt, |id| !asked.contains(id) && !kept.contains_key(id));
        if jobs.is_empty() {
            return;
        }
        self.summarised.extend(jobs.iter().map(|job| job.id.clone()));
        let mut asking = Vec::new();
        for job in jobs {
            if let Some(summary) = work::named_live(&job, self.conversation.live_summaries.get(&job.id)).map(str::to_string) {
                // Already on its line: it stays, without coming in again.
                let _ = wack_core::step_summary::save(&self.session_path, &job.id, &summary);
                self.conversation.summaries.insert(job.id, summary);
            } else if self.live_asking.as_ref().is_some_and(|(out, _)| work::named_by(&job, out)) {
                // The answer on its way names all of it.
                self.settled_waiting.push(job);
            } else {
                asking.push(job);
            }
        }
        if !asking.is_empty() {
            cx.emit(ChatEvent::Summarise(asking));
        }
    }

    /// Names the newest burst of calls once the model, asked again, has gone [`BURST_PAUSE`]
    /// without starting another call or its reply: a model going straight on is never
    /// summarised mid-way, for a line its next step would take at once.
    fn pause_for_burst(&mut self, cx: &mut Context<Self>) {
        if self.chat_area {
            return;
        }
        self.burst_pause = Some(cx.spawn(async move |chat, cx| {
            cx.background_executor().timer(BURST_PAUSE).await;
            let _ = chat.update(cx, |chat, cx| {
                chat.burst_pause = None;
                chat.find_burst(cx);
            });
        }));
    }

    /// Asks the app for a live summary of the latest turn's newest burst of calls
    /// (`work::live_burst`); one at a time, later bursts joining the next.
    fn find_burst(&mut self, cx: &mut Context<Self>) {
        // The request's own timeout, and a margin: a summary never answered frees the way.
        let waiting = wack_core::step_summary::TIMEOUT + Duration::from_secs(5);
        if self.chat_area || self.live_asking.as_ref().is_some_and(|(_, at)| at.elapsed() < waiting) {
            return;
        }
        let Some((turn, prompt)) = self.latest_turn() else {
            return;
        };
        let Some(job) = work::live_burst(turn, prompt, &self.live_asked) else {
            return;
        };
        self.live_asked.insert(job.id.clone(), job.through.clone());
        self.live_asking = Some((job.clone(), std::time::Instant::now()));
        cx.emit(ChatEvent::SummariseLive(job));
    }

    /// The step-summary model answered for a live group's burst (`None`: no usable answer, or
    /// summaries are off): its words become the line's while they cover the group's newest call.
    /// A group that settled waiting on it is named by it, or asked about itself when it brings
    /// none.
    pub fn set_live_summary(&mut self, job: &work::SummaryJob, answer: Option<String>, cx: &mut Context<Self>) {
        self.live_asking = None;
        let (waiting, others): (Vec<_>, Vec<_>) = std::mem::take(&mut self.settled_waiting).into_iter().partition(|settled| settled.id == job.id);
        self.settled_waiting = others;
        let Some(text) = answer else {
            if !waiting.is_empty() {
                cx.emit(ChatEvent::Summarise(waiting));
            }
            return;
        };
        if !waiting.is_empty() {
            self.set_summary(&job.id, text.clone(), cx);
        }
        let live = crate::conversation::LiveSummary { through: job.through.clone(), whole: job.whole, text, at: std::time::Instant::now() };
        self.conversation.live_summaries.insert(job.id.clone(), live);
        if let Some(index) = self.entry_holding(&job.through) {
            self.refresh_entry(index);
            cx.notify();
        }
    }

    /// The step-summary model named group `id`: kept beside the chat, and its line rewritten.
    pub fn set_summary(&mut self, id: &str, summary: String, cx: &mut Context<Self>) {
        // Unsaved, it still shows until the chat is read again.
        let _ = wack_core::step_summary::save(&self.session_path, id, &summary);
        self.conversation.summaries.insert(id.to_string(), summary);
        self.conversation.named.insert(id.to_string(), std::time::Instant::now());
        let holder = self.conversation.entries.iter().rposition(|entry| {
            matches!(entry, Entry::Turn(turn) if turn.steps.iter().any(|step| matches!(step, Step::Tool(tool) if tool.id == id)))
        });
        if let Some(index) = holder {
            self.refresh_entry(index);
            cx.notify();
        }
    }

    /// The text of the plan awaiting review.
    pub fn awaiting_plan(&self) -> Option<String> {
        self.conversation.awaiting_plan().map(|proposal| proposal.text.clone())
    }

    /// Looks up a plan document in this chat by id, for Save PLAN.md from the Plan pane.
    pub fn plan_doc(&self, id: crate::conversation::PlanDocId) -> Option<crate::conversation::PlanDoc> {
        self.conversation.plan_doc(id)
    }

    /// Pushes the conversation's plan documents to `ChatPanes` and any live Plan pane.
    pub fn sync_plan_pane(&mut self, select_latest: bool, cx: &mut Context<Self>) {
        let plans = self.conversation.plans();
        self.panes.set_plans(plans, select_latest, cx);
    }

    /// Puts focus back in the composer at the next frame: after the plan card is acted on.
    pub fn focus_composer(&mut self, cx: &mut Context<Self>) {
        self.focus_request = Some(self.composer.read(cx).focus_handle(cx));
    }

    /// Rebuilds the card of the plan awaiting review.
    fn refresh_plan_card(&mut self, cx: &mut Context<Self>) {
        if let Some(index) = self.conversation.awaiting {
            self.refresh_entry(index);
        }
        cx.notify();
    }

    /// Discard was pressed: the card asks first.
    pub fn ask_discard_plan(&mut self, cx: &mut Context<Self>) {
        if self.conversation.awaiting.is_some() && !self.running() {
            self.conversation.plan_view.confirming_discard = true;
            self.refresh_plan_card(cx);
        }
    }

    pub fn keep_plan(&mut self, cx: &mut Context<Self>) {
        self.conversation.plan_view.confirming_discard = false;
        self.refresh_plan_card(cx);
    }

    /// A word under the plan card's buttons (and in the Plan pane), after Copy or Save.
    pub fn plan_notice(&mut self, text: String, cx: &mut Context<Self>) {
        self.panes.plan_notice(Some(text.clone().into()), cx);
        self.conversation.plan_view.notice = Some(text);
        self.refresh_plan_card(cx);
    }

    /// A word in the Plan pane's header when saving an approved or earlier revision.
    pub fn set_plan_pane_notice(&mut self, text: String, cx: &mut Context<Self>) {
        self.panes.plan_notice(Some(text.into()), cx);
        cx.notify();
    }

    /// Abandons the plan awaiting review and returns the chat to Build. The conversation is kept,
    /// and the Plan tab closes if open (leaving other right-dock tabs untouched).
    pub fn discard_plan(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        if self.running() {
            return Err("Wait for the agent to finish first.".into());
        }
        wack_core::discard_plan(&self.session_path, Some(&self.plans))?;
        self.conversation.discard_plan();
        self.plan_comment_drafts = self.plans.drafts();
        self.panes.refresh_plan(false, cx);
        let plan_entries: Vec<usize> = self
            .conversation
            .entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| matches!(entry, Entry::Turn(turn) if turn.proposal.is_some()).then_some(index))
            .collect();
        for index in plan_entries {
            self.refresh_entry(index);
        }
        self.sync_plan_pane(false, cx);
        if let Some(pane_id) = self.panes.layout.first_of(PaneKind::Plan) {
            self.change_layout(cx, |layout| {
                layout.close(pane_id);
            });
        }
        cx.emit(ChatEvent::ModeChanged(wack_core::AgentMode::Build));
        self.focus_composer(cx);
        cx.notify();
        Ok(())
    }

    /// Shows the folded tasks.
    pub fn show_done_todos(&mut self, cx: &mut Context<Self>) {
        self.todo_show_done = true;
        cx.notify();
    }

    pub fn toggle_todos(&mut self, cx: &mut Context<Self>) {
        self.todos_open = !self.todos_open;
        cx.notify();
    }

    /// While a run is going: how long it has run ("Working for 8s", or the retry it is waiting
    /// on), or the MCP servers it is waiting for. Never what it is doing: the transcript shows
    /// that, and the owner found it noise beside the time.
    pub fn activity(&self) -> Option<SharedString> {
        // Waiting for an MCP server that has never listed its tools (or for one a tool needs).
        if !self.mcp_starting.is_empty() {
            return Some(format!("Starting {}…", self.mcp_starting.join(", ")).into());
        }
        let Entry::Turn(turn) = self.conversation.entries.last()? else {
            return None;
        };
        turn.live.then(|| crate::work::summary(turn, now_millis()).into())
    }

    /// Moves the command or the sub-agents the agent is waiting on to the background (⌘B).
    /// False when it waits on none.
    pub fn background_command(&mut self, cx: &mut Context<Self>) -> bool {
        let moved = self.tasks.background_foreground();
        let moved = self.agents.background_foreground() || moved;
        cx.notify();
        moved
    }

    /// Stops a sub-agent for the user; the agent is told, quietly.
    pub fn stop_agent(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(child) = self.agents.get(id) {
            child.stop();
        }
        cx.notify();
    }

    /// Stops a background task for the user; the agent is told.
    pub fn stop_task(&mut self, id: String, cx: &mut Context<Self>) {
        let tasks = self.tasks.clone();
        Tokio::spawn(cx, async move { tasks.stop(&id, wack_core::tasks::StoppedBy::User).await }).detach();
        cx.notify();
    }

    pub fn toggle_tasks(&mut self, cx: &mut Context<Self>) {
        self.tasks_open = !self.tasks_open;
        cx.notify();
    }

    pub fn todos(&self) -> &wack_core::todo::TodoList {
        &self.conversation.todos
    }

    /// The share of the chat's prompt tokens served from the provider's cache (`Conversation::cache_rate`).
    pub fn cache_rate(&self) -> Option<f32> {
        self.conversation.cache_rate()
    }

    /// Every token the chat has used: its own model's calls (rewound and compacted ones too) and
    /// every round of each of its sub-agents, the one still working included.
    pub fn session_tokens(&self) -> u64 {
        let agents: u64 = self.agents.list().iter().map(|info| crate::work::spent(&info.spent)).sum();
        crate::work::spent(&self.spent) + agents
    }

    /// Every token the chat's own model used since the user's latest message: its turns,
    /// wakes included, not its agents'.
    pub fn lead_tokens(&self) -> u64 {
        let entries = &self.conversation.entries;
        let start = entries.iter().rposition(|entry| matches!(entry, Entry::Prompt { steered: false, .. })).unwrap_or(0);
        entries[start..]
            .iter()
            .filter_map(|entry| match entry {
                Entry::Turn(turn) => Some(crate::work::spent(&turn.usage)),
                _ => None,
            })
            .sum()
    }

    /// How long the run clock should sleep before the next visible time or held-line update.
    fn next_tick_wait(&self, last_second: std::time::Instant, cx: &gpui::App) -> Option<Duration> {
        self.run.as_ref()?;
        if self.compacting() {
            return Some(Duration::from_secs(1));
        }
        if self.thinking_now() || (self.retrying_now() && !cx.reduce_motion()) {
            return Some(Duration::from_millis(100));
        }
        let to_second = Duration::from_secs(1).saturating_sub(last_second.elapsed());
        let to_line = self.cache.next_line_due().unwrap_or(Duration::from_secs(1));
        Some(to_second.min(to_line).max(Duration::from_millis(50)))
    }

    /// A beat of the run's clock: rebuilds the live turn only when its transcript items actually
    /// carry a ticking clock, retry countdown, or due line hold; otherwise just notifies so the
    /// composer's elapsed-time label ticks without re-measuring the transcript list.
    fn tick(&mut self, second: bool, cx: &mut Context<Self>) {
        if self.run.is_none() || self.compacting() {
            return;
        }
        let needs_rebuild = (self.retrying_now() && !cx.reduce_motion())
            || self.cache.line_due()
            || (second && (self.retrying_now() || self.live_turn_has_clock()));
        if needs_rebuild {
            self.refresh_from(self.conversation.entries.len().saturating_sub(1));
            cx.notify();
        } else if second || self.thinking_now() {
            cx.notify();
        }
    }

    /// Whether the live turn currently shows a per-second clock inside the transcript itself
    /// (such as a running shell command's elapsed timer).
    fn live_turn_has_clock(&self) -> bool {
        self.items.iter().rev().take(8).any(|item| {
            matches!(
                item,
                Item::Work(work) if work.live && (
                    matches!(work.doing, Some(crate::transcript::Doing::Step { clock: Some(_), .. }))
                    || work.rows.iter().any(|row| matches!(row.meta, crate::transcript::Meta::Clock(_)))
                )
            )
        })
    }

    /// The live turn is currently counting down an automatic retry backoff wait.
    fn retrying_now(&self) -> bool {
        matches!(self.conversation.entries.last(), Some(Entry::Turn(turn)) if turn.live && turn.retrying.is_some())
    }

    /// The model is having a thought, whose clock counts tenths.
    fn thinking_now(&self) -> bool {
        self.items.iter().rev().take(6).any(|item| matches!(item, Item::Work(work) if work.live && work.thinking))
    }

    /// Makes this a Chat area chat, drawn as a messenger's transcript. Its list tells the chat
    /// when it stops or starts being scrolled to the end, for the Jump to latest pill.
    /// Marks this a no-project chat: it collects where the model writes outside the workspace.
    pub fn set_projectless(&mut self) {
        self.projectless = true;
    }

    pub fn set_chat_area(&mut self, cx: &mut Context<Self>) {
        if self.chat_area {
            return;
        }
        self.chat_area = true;
        self.changes = None;
        self.refresh_from(0);
        // No scroll handler for the jump pill: GPUI calls one with the list's state borrowed (so it
        // can't inspect scroll status), and already redraws the view that draws the list, which is
        // the one that decides the pill.
        cx.notify();
    }

    pub fn is_chat_area(&self) -> bool {
        self.chat_area
    }

    /// Entry `index`'s items, appended to `items`.
    fn build_entry(&mut self, index: usize, now: u64, items: &mut Vec<Item>) {
        if self.chat_area {
            crate::chat_transcript::entry_items(&self.conversation, index, &self.cwd, &self.open, now, &mut self.cache, items);
        } else {
            work::entry_items(&self.conversation, index, &self.cwd, &self.open, now, &mut self.cache, items);
        }
    }

    /// When each group or row was last opened or closed (`transcript::Handlers::folds`).
    pub fn folds(&self) -> std::rc::Rc<std::collections::HashMap<String, crate::transcript::Fold>> {
        self.folds.clone()
    }

    pub fn follows(&self) -> crate::transcript::Follows {
        self.follows.clone()
    }

    pub fn rail(&self) -> std::rc::Rc<crate::rail::Memory> {
        self.rail.clone()
    }

    pub fn reveals(&self) -> crate::transcript::Reveals {
        self.reveals.clone()
    }

    /// The entry whose items show the work log or row with this key.
    fn entry_holding(&self, key: &str) -> Option<usize> {
        let mut start = 0;
        for (index, span) in self.spans.iter().enumerate() {
            let holds = self.items[start..start + span].iter().any(|item| match item {
                Item::Work(work) => {
                    work.key.as_ref() == key || work.rows.iter().any(|row| row.key.as_ref() == key)
                }
                Item::Commit(commit) => commit.key.as_ref() == key,
                Item::Earlier { key: fold, .. } => fold.as_ref() == key,
                Item::News(row) => row.key.as_ref() == key,
                Item::Prompt { command, files, .. } => {
                    command.as_ref().is_some_and(|command| command.key.as_ref() == key)
                        || files.iter().any(|file| file.key.as_ref() == key)
                }
                Item::Changes(card) => card.holds(key),
                Item::Suggestions(tray) => tray.cards.iter().any(|card| card.holds(key)),
                Item::Compacted(card) | Item::ChatTidied(card) => card.key.as_ref() == key,
                Item::ChatThought { key: thought, .. } => thought.as_ref() == key,
                Item::ChatChips(chips) => chips.iter().any(|chip| matches!(chip, crate::chat_transcript::Chip::Fold { key: fold, .. } if fold.as_ref() == key)),
                _ => false,
            });
            if holds {
                return Some(index);
            }
            start += span;
        }
        None
    }

    /// Rebuilds the items of entry `from` and every entry after it.
    fn refresh_from(&mut self, from: usize) {
        let now = now_millis();
        let from = from.min(self.spans.len());
        let start: usize = self.spans[..from].iter().sum();
        let old_end = self.items.len();
        self.items.truncate(start);
        self.spans.truncate(from);
        let mut items = std::mem::take(&mut self.items);
        for index in from..self.conversation.entries.len() {
            let before = items.len();
            self.build_entry(index, now, &mut items);
            self.spans.push(items.len() - before);
        }
        self.items = items;
        self.fill_canvas_cards(start);
        self.tell_list(start, old_end - start, self.items.len() - start);
    }

    /// The saved original answering a picture id or `img:` reference in this chat's store,
    /// looked up once and remembered (`picture_originals`); `None` when nothing answers yet,
    /// retried after a moment in case a live turn is still writing it. Never called for a
    /// reference that is not `img:`: a plain path is the picture's label, not a file to open —
    /// nothing a reply names is read from the disk.
    fn original(&mut self, id_or_reference: &str) -> Option<PictureOriginal> {
        const RETRY_AFTER: std::time::Duration = std::time::Duration::from_secs(1);
        if let Some((at, found)) = self.picture_originals.get(id_or_reference)
            && (found.is_some() || at.elapsed() < RETRY_AFTER)
        {
            return found.clone();
        }
        let store = wack_core::images::Images::for_session(&self.session_path);
        let found = store.find(id_or_reference).ok().map(|path| PictureOriginal { dimensions: wack_core::images::dimensions_of(&path), path });
        self.picture_originals.insert(id_or_reference.to_string(), (std::time::Instant::now(), found.clone()));
        found
    }

    /// Gives the canvas cards from item `from` on their artboards' names and pictures.
    fn fill_canvas_cards(&mut self, from: usize) {
        let mut items = std::mem::take(&mut self.items);
        let from = from.min(items.len());
        self.fill_faces(&mut items[from..]);
        self.items = items;
    }

    fn fill_faces(&mut self, items: &mut [Item]) {
        let live_doc_count = self
            .conversation
            .plan
            .active_plan
            .as_deref()
            .and_then(|slug| self.plans.get(slug))
            .or_else(|| self.plans.list().pop())
            .map(|folder| folder.docs.len().max(1));
        for item in items {
            match item {
                Item::Plan(card) => {
                    if let Some(count) = live_doc_count {
                        card.doc_count = count;
                    }
                }
                Item::Canvas(card) => {
                    for board in &mut card.boards {
                        let key = (card.canvas.clone(), board.id.clone());
                        if !self.canvas_faces.contains_key(&key) {
                            let face = crate::canvas_card::face(&self.canvases, &card.canvas, &board.id);
                            self.canvas_faces.insert(key.clone(), face);
                        }
                        board.wear(&self.canvas_faces[&key]);
                    }
                }
                // A reply's pictures get the path to their original (so the lightbox decodes it
                // at full size), and one nothing in the conversation answers to is sought in the
                // chat's store itself: a sub-agent's screenshots are saved there too.
                Item::Reply { images, .. } | Item::ChatBubble { images, .. } => {
                    for image in images.iter_mut() {
                        if let Some(picture) = &mut image.picture {
                            if picture.original.is_none()
                                && let Some(id) = picture.id.clone()
                                && let Some(found) = self.original(&id)
                            {
                                picture.original = Some(found.path);
                                if picture.dimensions.is_none() {
                                    picture.dimensions = found.dimensions;
                                }
                            }
                        } else if let Some(id) = image.reference.strip_prefix("img:").map(str::to_string)
                            && let Some(found) = self.original(&image.reference)
                        {
                            let label = if image.alt.is_empty() { None } else { Some(image.alt.as_str()) };
                            image.picture = Some(crate::pictures::Picture::of_file(&id, &found.path, found.dimensions, label));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Rebuilds one entry's items in place.
    fn refresh_entry(&mut self, index: usize) {
        let Some(&old_count) = self.spans.get(index) else {
            return;
        };
        let start: usize = self.spans[..index].iter().sum();
        let mut fresh = Vec::new();
        self.build_entry(index, now_millis(), &mut fresh);
        self.fill_faces(&mut fresh);
        let new_count = fresh.len();
        self.items.splice(start..start + old_count, fresh);
        self.spans[index] = new_count;
        self.tell_list(start, old_count, new_count);
    }

    /// Items `start..start + old_count` were replaced by `new_count` new ones.
    fn tell_list(&self, start: usize, old_count: usize, new_count: usize) {
        if old_count == new_count {
            // Same items, new content: keeps the reader's place if they scrolled up.
            self.list.remeasure_items(start..start + new_count);
        } else {
            self.list.splice(start..start + old_count, new_count);
        }
    }
}

/// How full the context was after the last reply in a saved chat. Unknown after a compaction,
/// until the next reply.
/// Redraws the chat as its tasks change, and tells the app when one has news. While any runs, it
/// also redraws each second, so their times keep counting; when idle, it parks with zero timers.
fn watch_tasks(tasks: &Tasks, cx: &mut Context<ChatSession>) -> Task<()> {
    let (sender, mut receiver) = mpsc::unbounded::<Signal>();
    tasks.observe(move |signal| {
        let _ = sender.unbounded_send(signal);
    });
    let initially_running = !tasks.running().is_empty();
    cx.spawn(async move |this, cx| {
        let mut active = initially_running;
        loop {
            let first = if active {
                futures::select_biased! {
                    signal = receiver.next() => match signal {
                        Some(signal) => Some(signal),
                        None => return,
                    },
                    () = futures::FutureExt::fuse(cx.background_executor().timer(Duration::from_secs(1))) => None,
                }
            } else {
                match receiver.next().await {
                    Some(signal) => Some(signal),
                    None => return,
                }
            };
            let mut news = first == Some(Signal::News);
            for _ in 0..MAX_EVENT_BATCH {
                match receiver.try_recv() {
                    Ok(signal) => news |= signal == Signal::News,
                    Err(_) => break,
                }
            }
            let kept = this.update(cx, |chat, cx| {
                let running = !chat.tasks.running().is_empty();
                if first.is_some() || running {
                    cx.notify();
                }
                if news {
                    cx.emit(ChatEvent::TasksNews);
                }
                running
            });
            let Ok(running) = kept else {
                return;
            };
            active = running;
            // Output can arrive in a flood: throttle signal bursts to 10 Hz, never 1 s clock ticks.
            if first.is_some() {
                cx.background_executor().timer(Duration::from_millis(100)).await;
            }
        }
    })
}

/// Redraws the chat as its sub-agents work, and tells the app when one in the background has
/// reported. While any works, it also redraws each second, so their times keep counting.
/// Redraws the chat as its canvases change and their pictures are drawn, and tells the app when
/// the agent starts one. Signals come in bursts (a call draws several artboards), so they are
/// taken in batches, at most ten redraws a second.
fn watch_canvases(canvases: &wack_canvas::Canvases, cx: &mut Context<ChatSession>) -> Task<()> {
    let (sender, mut receiver) = mpsc::unbounded::<wack_canvas::Signal>();
    canvases.set_observer(move |signal| {
        let _ = sender.unbounded_send(signal);
    });
    cx.spawn(async move |this, cx| {
        while let Some(first) = receiver.next().await {
            let mut started = false;
            let mut reloaded = false;
            let mut signal = Some(first);
            let mut drained = 0usize;
            while let Some(next) = signal {
                match next {
                    wack_canvas::Signal::Changed { created: true, .. } => started = true,
                    wack_canvas::Signal::Reloaded => reloaded = true,
                    _ => {}
                }
                drained += 1;
                signal = if drained < MAX_EVENT_BATCH { receiver.try_recv().ok() } else { None };
            }
            let kept = this.update(cx, |chat, cx| {
                if started && !reloaded {
                    cx.emit(ChatEvent::AgentStartedCanvas);
                }
                if reloaded {
                    chat.panes.reload_canvas(cx);
                } else {
                    chat.panes.refresh_canvas(cx);
                }
                chat.comment_drafts = chat.canvases.drafts();
                if !chat.comment_drafts.is_empty() {
                    chat.composer.update(cx, TextField::invalidate_suggestion);
                }
                chat.canvas_faces.clear();
                chat.fill_canvas_cards(0);
                cx.notify();
            });
            if kept.is_err() {
                return;
            }
            cx.background_executor().timer(Duration::from_millis(100)).await;
        }
    })
}

/// Redraws the chat and Plan pane as the chat's living plan folder changes, and tells the app
/// when the agent starts a new living plan so the Plan pane opens beside the transcript.
fn watch_plans(plans: &wack_core::plan::Plans, cx: &mut Context<ChatSession>) -> Task<()> {
    let (sender, mut receiver) = mpsc::unbounded::<wack_core::plan::PlanSignal>();
    plans.set_observer(move |signal| {
        let _ = sender.unbounded_send(signal);
    });
    cx.spawn(async move |this, cx| {
        while let Some(first) = receiver.next().await {
            let mut started = false;
            let mut updated = false;
            let mut reloaded = false;
            let mut signal = Some(first);
            let mut drained = 0usize;
            while let Some(next) = signal {
                match next {
                    wack_core::plan::PlanSignal::Changed { created: true, .. } => {
                        started = true;
                        updated = true;
                    }
                    wack_core::plan::PlanSignal::Changed { created: false, .. } => {
                        updated = true;
                    }
                    wack_core::plan::PlanSignal::Reloaded => reloaded = true,
                    wack_core::plan::PlanSignal::ExternalEdit { .. }
                    | wack_core::plan::PlanSignal::CommentsChanged { .. } => {}
                }
                drained += 1;
                signal = if drained < MAX_EVENT_BATCH { receiver.try_recv().ok() } else { None };
            }
            let kept = this.update(cx, |chat, cx| {
                if started && !reloaded {
                    cx.emit(ChatEvent::AgentStartedPlan);
                }
                if reloaded {
                    chat.panes.reload_plan(cx);
                } else {
                    chat.panes.refresh_plan(updated, cx);
                }
                chat.plan_comment_drafts = chat.plans.drafts();
                if !chat.plan_comment_drafts.is_empty() {
                    chat.composer.update(cx, TextField::invalidate_suggestion);
                }
                if updated || reloaded {
                    chat.fill_canvas_cards(0);
                }
                cx.notify();
            });
            if kept.is_err() {
                return;
            }
            cx.background_executor().timer(Duration::from_millis(100)).await;
        }
    })
}

/// Redraws the Browser pane as the chat's tabs change. A page sends many events (every request,
/// every console line), so they are taken in batches, at most ten redraws a second.
fn watch_browser(tabs: &wack_browser::ChatTabs, cx: &mut Context<ChatSession>) -> Task<()> {
    let (sender, mut receiver) = mpsc::unbounded::<wack_browser::Signal>();
    // What the chat loaded with, so the first change after it is saved.
    let restored = tabs.saved();
    tabs.set_observer(move |signal| {
        let _ = sender.unbounded_send(signal);
    });
    cx.spawn(async move |this, cx| {
        let mut saved = restored;
        while let Some(first) = receiver.next().await {
            // Read every signal in the batch: an agent's new tab is one worth acting on.
            let mut opened = vec![];
            let mut signal = Some(first);
            let mut drained = 0usize;
            while let Some(next) = signal {
                if let wack_browser::Signal::Opened(id) = next {
                    opened.push(id);
                }
                drained += 1;
                signal = if drained < MAX_EVENT_BATCH { receiver.try_recv().ok() } else { None };
            }
            let kept = this.update(cx, |chat, cx| {
                // Restored tabs were listed before this watch began, so these are new.
                if opened.iter().any(|id| chat.tabs.get(*id).is_some_and(|tab| tab.owner != wack_browser::Owner::User)) {
                    cx.emit(ChatEvent::AgentOpenedTab);
                }
                chat.panes.refresh_browser(cx);
                let now = chat.tabs.saved();
                if saved != now {
                    cx.emit(ChatEvent::BrowserTabsChanged(now.clone()));
                    saved = now;
                }
            });
            if kept.is_err() {
                return;
            }
            cx.background_executor().timer(Duration::from_millis(100)).await;
        }
    })
}

fn watch_agents(agents: &Agents, cx: &mut Context<ChatSession>) -> Task<()> {
    let (sender, mut receiver) = mpsc::unbounded::<AgentSignal>();
    agents.set_observer(move |signal| {
        let _ = sender.unbounded_send(signal);
    });
    let initially_active = !agents.active().is_empty();
    cx.spawn(async move |this, cx| {
        let mut active = initially_active;
        loop {
            let first = if active {
                futures::select_biased! {
                    signal = receiver.next() => match signal {
                        Some(signal) => Some(signal),
                        None => return,
                    },
                    () = futures::FutureExt::fuse(cx.background_executor().timer(Duration::from_secs(1))) => None,
                }
            } else {
                match receiver.next().await {
                    Some(signal) => Some(signal),
                    None => return,
                }
            };
            let mut news = first == Some(AgentSignal::News);
            for _ in 0..MAX_EVENT_BATCH {
                match receiver.try_recv() {
                    Ok(signal) => news |= signal == AgentSignal::News,
                    Err(_) => break,
                }
            }
            let kept = this.update(cx, |chat, cx| {
                let working = !chat.agents.active().is_empty();
                if first.is_some() || working {
                    chat.sync_agents();
                    chat.panes.refresh_agents(cx);
                    cx.notify();
                }
                let count = chat.agents.list().len();
                if count > chat.agents_seen {
                    chat.agents_seen = count;
                    cx.emit(ChatEvent::AgentStarted);
                }
                if news {
                    cx.emit(ChatEvent::AgentsNews);
                }
                working
            });
            let Ok(working) = kept else {
                return;
            };
            active = working;
            if first.is_some() {
                cx.background_executor().timer(Duration::from_millis(100)).await;
            }
        }
    })
}

/// Whether a completed tool call could have modified files inside the project's Git repository.
/// Skipping read-only and app-data tools avoids spawning `git status`/`git diff` after every
/// `read`, `grep`, `find`, `ls`, or planning/UI tool call.
fn tool_may_modify_files(name: &str) -> bool {
    !matches!(
        name,
        "read"
            | "grep"
            | "find"
            | "ls"
            | "todo"
            | "tool_search"
            | "web_search"
            | "web_fetch"
            | "read_image"
            | "list_images"
            | "memory_save"
            | "memory_recall"
            | "memory_forget"
            | "read_plan"
            | "plan_write"
            | "plan_edit"
            | "plan_mode_complete"
            | "ask_user_question"
            | "wait_for_user_answer"
            | "wait_for_tasks"
            | "watch"
            | "stop_task"
            | "suggest_task"
            | "read_chat"
            | "canvas"
            | "canvas_guide"
            | "canvas_look"
    ) && !name.starts_with("browser_")
        && !name.starts_with("computer_")
}

/// The agents a saved chat last listed.
fn last_agents(history: &[HistoryEntry]) -> Vec<wack_core::agents::AgentInfo> {
    history
        .iter()
        .rev()
        .find_map(|entry| match entry {
            HistoryEntry::State { key, value } if key == wack_core::agents::AGENTS_STATE => serde_json::from_value(value.clone()).ok(),
            _ => None,
        })
        .unwrap_or_default()
}

fn drain_batch<T>(first: T, receiver: &mut mpsc::UnboundedReceiver<T>) -> Vec<T> {
    let mut batch = vec![first];
    while batch.len() < MAX_EVENT_BATCH {
        match receiver.try_recv() {
            Ok(event) => batch.push(event),
            Err(_) => break,
        }
    }
    batch
}

fn last_context(history: &[HistoryEntry]) -> Option<u64> {
    for entry in history.iter().rev() {
        match entry {
            HistoryEntry::Compacted { .. } => return None,
            HistoryEntry::Message { usage: Some(usage), .. } => return Some(usage.context_tokens() + usage.output),
            HistoryEntry::Message { .. } | HistoryEntry::Note { .. } | HistoryEntry::State { .. } | HistoryEntry::Rewound { .. } => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drain_batch_caps_a_flood_and_keeps_the_rest_in_order() {
        let (sender, mut receiver) = mpsc::unbounded::<usize>();
        let total = MAX_EVENT_BATCH + 25;
        for i in 0..total {
            sender.unbounded_send(i).unwrap();
        }
        let first = receiver.try_recv().unwrap();
        let batch = drain_batch(first, &mut receiver);
        assert_eq!(batch.len(), MAX_EVENT_BATCH);
        assert_eq!(batch[0], 0);
        assert_eq!(*batch.last().unwrap(), MAX_EVENT_BATCH - 1);

        let next = receiver.try_recv().unwrap();
        let rest = drain_batch(next, &mut receiver);
        assert_eq!(rest.len(), 25);
        assert_eq!(rest[0], MAX_EVENT_BATCH);
        assert_eq!(*rest.last().unwrap(), total - 1);
    }

    #[test]
    fn the_adoption_candidate_is_where_the_writes_gather() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        let project = temp.path().join("building-my-app");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(project.join("src")).unwrap();

        // Writes under one folder offer that folder.
        let written = vec![project.join("src").join("main.rs"), project.join("Cargo.toml")];
        assert_eq!(adoption_candidate(&workspace, &written), Some(project.clone()));

        // Nothing written yet or nothing written outside the workspace offers nothing.
        assert_eq!(adoption_candidate(&workspace, &[]), None);
        let inside = vec![workspace.join("scratch.txt")];
        assert_eq!(adoption_candidate(&workspace, &inside), None);

        // Nor does a folder that does not exist.
        let ghost = vec![temp.path().join("ghost").join("a.rs")];
        assert_eq!(adoption_candidate(&workspace, &ghost), None);

        // Writes scattered at the very root never offer the whole filesystem.
        let scattered = vec![PathBuf::from("/tmp/a.rs"), PathBuf::from("/var/b.rs")];
        assert!(adoption_candidate(&workspace, &scattered).is_none_or(|shared| shared != PathBuf::from("/")));
    }

    #[test]
    fn absolutize_expands_home_and_joins_the_workspace() {
        let cwd = PathBuf::from("/work/space");
        assert_eq!(absolutize(&cwd, "/already/absolute.rs"), PathBuf::from("/already/absolute.rs"));
        assert_eq!(absolutize(&cwd, "relative.rs"), cwd.join("relative.rs"));
        if let Some(home) = std::env::var_os("HOME") {
            let home = PathBuf::from(home);
            assert_eq!(absolutize(&cwd, "~/project/main.rs"), home.join("project").join("main.rs"));
        }
    }

    #[test]
    fn follow_tail_reengages_after_scrolling_away() {
        let list = ListState::new(5, ListAlignment::Top, px(800.));
        list.set_follow_mode(FollowMode::Tail);
        assert!(list.is_following_tail());
        assert_eq!(list.logical_scroll_top().item_ix, 5);

        // Jumping to an earlier item suspends tail-following.
        list.scroll_to(gpui::ListOffset { item_ix: 1, offset_in_item: px(0.) });
        assert!(!list.is_following_tail());
        assert_eq!(list.logical_scroll_top().item_ix, 1);

        // Sending a follow-up or clicking Jump re-engages tail-following at the end.
        follow_tail(&list);
        assert!(list.is_following_tail());
        assert_eq!(list.logical_scroll_top().item_ix, 5);
    }

    #[test]
    fn tool_may_modify_files_skips_read_only_and_app_data_tools() {
        for benign in [
            "read",
            "grep",
            "find",
            "ls",
            "todo",
            "web_search",
            "web_fetch",
            "read_image",
            "memory_save",
            "plan_write",
            "canvas",
            "browser_click",
            "computer_screenshot",
        ] {
            assert!(!tool_may_modify_files(benign), "{benign} should not trigger git refresh");
        }
        for mutating in ["edit", "write", "bash", "agent", "mcp__github__push"] {
            assert!(tool_may_modify_files(mutating), "{mutating} should trigger git refresh");
        }
    }
}
