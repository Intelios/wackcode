//! Plan Mode 2.0: a unified read-only collaborative planning mode where the agent explores,
//! asks adaptive questions, and continuously maintains a living Markdown brief (`PLAN.md`) plus
//! supporting documents (`research.md`, `limitations.md`, `decisions.md`, etc.) in a per-chat
//! named plan folder (`v3/plans/<chat>/<slug>/`).
//!
//! How it holds together:
//! - **Unified mode (`Build` / `Plan`):** Ultra Plan is retired as a separate mode; legacy
//!   `"ultraplan"` values in saved state/sessions deserialize cleanly as `AgentMode::Plan`.
//! - **Prompt-cache-safe contracts:** The mode rules travel as a conversation note
//!   (`contract:plan-v2` / `contract:normal`), sent only when the active mode differs from what
//!   the model last saw. The system prompt and tool list never change between modes.
//! - **Dedicated app-data tools:** `plan_write`, `plan_edit`, `read_plan`, and
//!   `plan_mode_complete` operate solely inside `v3/plans/<chat>/`, keeping the project
//!   repository strictly read-only while planning (`on_tool_call`).
//! - **Living brief + user collaboration:** Creating `PLAN.md` emits `PlanSignal::Changed` so
//!   the Plan side pane auto-opens immediately. External edits on disk and inline comments pinned
//!   by the user reach the model as app notes before the next request (`Plan::notes`).
//! - **Review & approval:** `plan_mode_complete` finalizes the living `PLAN.md` (or accepts an
//!   inline `plan` string for compatibility), marks the folder `AwaitingReview`, and ends the run.
//!   The user's next message in Build moves it to `Approved`; in Plan mode it moves to `Revising`.

pub mod comments;
pub mod plans;
pub mod policy;
pub mod prompt;
pub mod proposed;
pub mod store;

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use wack_llm::{Message, Request, Role};

pub use comments::{CommentAnchor, CommentState, PlanComment, ResolveInput};
pub use plans::{EditOutcome, PlanSignal, Plans, TextEdit, WriteOutcome};
pub use store::{
    EMPTY_SNAPSHOT, ExternalChanges, MAIN_DOC, MAX_DOC_CHARS, MAX_DOCS_PER_PLAN, PlanDocFile, PlanFolder, PlanIndex,
    PlanStatus, PlanStore,
};

use crate::{
    agent::{Feature, Verdict},
    ask::ASK_USER_QUESTION,
    memory::MEMORY_TOOLS,
    session::{Note, Session},
    tasks::{STOP_TASK, WAIT_FOR_TASKS, WATCH},
    todo::TODO,
    tool::{Loading, Tool, ToolContext, ToolOutput, ToolSpec},
};

/// The canvas tools (`wack-canvas`), which sits above this crate: they change only the chat's
/// canvases in the app's data, so planning may use them.
pub const CANVAS_TOOLS: [&str; 3] = ["canvas_guide", "canvas", "canvas_look"];

pub const PLAN_MODE_ENTER: &str = "plan_mode_enter";
pub const PLAN_WRITE: &str = "plan_write";
pub const PLAN_EDIT: &str = "plan_edit";
pub const PLAN_MODE_COMPLETE: &str = "plan_mode_complete";
pub const READ_PLAN: &str = "read_plan";
/// The session state key holding [`PlanState`].
pub const PLAN_STATE: &str = "plan";
pub const MAX_PLAN_CHARS: usize = MAX_DOC_CHARS;
const NOTE_PREFIX: &str = "contract:";
const EXTERNAL_EDITS_TAG: &str = "plan-external-edits";
const PLAN_COMMENTS_TAG: &str = "plan-comments";
const ONLY_WHILE_PLANNING: &str = "This tool is only available while Plan mode is active.";
/// The note that sends a plan written out as text back to be submitted. Not `contract:`: the
/// contract check reads the newest of those.
const FOLLOW_UP_TAG: &str = "plan-nudge:unsubmitted";

/// Whether a planning reply reads as a finalized plan written out in prose rather than an answer
/// or a question: long, with headings and lists, and not ending on a question.
pub(crate) fn looks_like_plan(reply: &str) -> bool {
    let text = reply.trim();
    if text.chars().count() < 400 || text.ends_with('?') {
        return false;
    }
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    let headings = lines
        .iter()
        .filter(|line| line.starts_with('#') || (line.len() > 4 && line.starts_with("**") && line.trim_end_matches(':').ends_with("**")))
        .count();
    let items = lines
        .iter()
        .filter(|line| {
            line.starts_with("- ")
                || line.starts_with("* ")
                || line
                    .split_once(". ")
                    .is_some_and(|(number, _)| !number.is_empty() && number.chars().all(|c| c.is_ascii_digit()))
        })
        .count();
    headings >= 2 || (headings >= 1 && items >= 3)
}

/// What a chat is doing: building or planning. Legacy `"ultraplan"` values deserialize as `Plan`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentMode {
    #[default]
    Build,
    #[serde(alias = "ultraplan")]
    Plan,
}

impl AgentMode {
    pub fn planning(self) -> bool {
        self == Self::Plan
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Build => "build",
            Self::Plan => "plan",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Some(match text.trim().to_ascii_lowercase().as_str() {
            "build" => Self::Build,
            "plan" | "ultraplan" => Self::Plan,
            _ => return None,
        })
    }

    /// The name the user sees.
    pub fn label(self) -> &'static str {
        match self {
            Self::Build => "Build",
            Self::Plan => "Plan",
        }
    }
}

/// The rules a contract note carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Contract {
    Plan,
    /// Planning is over: the earlier restrictions no longer apply.
    Normal,
}

impl Contract {
    fn tag(self) -> &'static str {
        match self {
            Self::Plan => "contract:plan-v2",
            Self::Normal => "contract:normal",
        }
    }
}

/// Which plan is currently readable by [`READ_PLAN`], and its role in the conversation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadablePlan {
    /// Submitted and awaiting the user's review.
    AwaitingReview(String),
    /// Approved by the user and active for implementation in Build mode.
    Approved(String),
    /// Latest submitted draft currently being revised in Plan mode.
    Draft(String),
    /// An earlier approved plan from before the chat re-entered Plan mode.
    PreviousApproved(String),
}

/// What the session saves under [`PLAN_STATE`], and what the app reads to draw the mode and the
/// plan awaiting review.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanState {
    pub mode: AgentMode,
    /// Slug of the active named plan folder under `v3/plans/<chat>/<slug>/`, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_plan: Option<String>,
    /// A submitted plan the user has not acted on yet (mirrors `PLAN.md` on `plan_mode_complete`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// The latest approved plan being implemented in Build mode. Survives follow-up turns,
    /// compactions and restarts until another plan is approved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved: Option<String>,
    /// The latest submitted draft while revising in Plan mode. Cleared when a new plan is
    /// submitted, approved, discarded, or when the chat returns to Build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft: Option<String>,
}

impl PlanState {
    pub fn from_value(value: &Value) -> Option<Self> {
        serde_json::from_value(value.clone()).ok()
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// The legacy session-state plan readable when no `Plans` folder holds the active plan.
    pub fn readable(&self) -> Option<ReadablePlan> {
        if let Some(plan) = &self.plan {
            return Some(ReadablePlan::AwaitingReview(plan.clone()));
        }
        if self.mode.planning() {
            if let Some(draft) = &self.draft {
                return Some(ReadablePlan::Draft(draft.clone()));
            }
            if let Some(approved) = &self.approved {
                return Some(ReadablePlan::PreviousApproved(approved.clone()));
            }
            return None;
        }
        self.approved.clone().map(ReadablePlan::Approved)
    }
}

/// Extracts a concise display title from a Markdown plan (first `#` heading in the top five lines,
/// else first non-empty non-rule line), capped to 120 characters.
pub(crate) fn plan_title(plan: &str) -> Option<String> {
    let heading = plan
        .lines()
        .map(str::trim)
        .take(5)
        .find_map(|line| line.strip_prefix('#').map(|rest| rest.trim_start_matches('#').trim()).filter(|title| !title.is_empty()));
    let raw = heading.or_else(|| {
        plan.lines()
            .map(str::trim)
            .find(|line| !line.is_empty() && !line.chars().all(|character| matches!(character, '-' | '=' | '*' | '_')))
    })?;
    let trimmed = raw.trim();
    let short: String = trimmed.chars().take(120).collect();
    Some(if short.len() < trimmed.len() { format!("{short}…") } else { short })
}

/// Checks a submitted plan string. The error is a phrase the model is shown.
pub fn normalize_plan(input: &Value) -> Result<String, String> {
    let Some(plan) = input.get("plan").and_then(Value::as_str) else {
        return Err("plan must be a string".to_string());
    };
    let plan = plan.trim();
    if plan.is_empty() {
        return Err("plan must not be empty".to_string());
    }
    if plan.chars().count() > MAX_PLAN_CHARS {
        return Err(format!("plan must not exceed {MAX_PLAN_CHARS} characters"));
    }
    Ok(plan.to_string())
}

/// Reads `plan_mode_enter`'s input: enters Plan mode; refuses `"build"`.
fn normalize_entry(input: &Value) -> Result<AgentMode, String> {
    if !input.is_object() {
        return Err("Provide an object (no arguments required) to enter Plan mode.".to_string());
    }
    match input.get("mode") {
        None | Some(Value::Null) => Ok(AgentMode::Plan),
        Some(Value::String(mode)) if matches!(mode.as_str(), "plan" | "ultraplan") => Ok(AgentMode::Plan),
        Some(_) => Err("Only Plan mode can be entered by the agent; only the user can switch back to Build.".to_string()),
    }
}

fn parse_resolve_comments(input: &Value) -> Result<Vec<ResolveInput>, String> {
    let Some(raw) = input.get("resolve_comments") else {
        return Ok(Vec::new());
    };
    if raw.is_null() {
        return Ok(Vec::new());
    }
    let Some(items) = raw.as_array() else {
        return Err("resolve_comments must be an array.".to_string());
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if let Some(id) = item.as_str() {
            let id = id.trim();
            if !id.is_empty() {
                out.push(ResolveInput { id: id.to_string(), reply: None });
            }
        } else if let Some(obj) = item.as_object() {
            let Some(id) = obj.get("id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
                return Err("Each resolve_comments object must have a non-empty string 'id'.".to_string());
            };
            let reply = obj.get("reply").and_then(Value::as_str).map(str::to_string);
            out.push(ResolveInput { id: id.to_string(), reply });
        } else {
            return Err("Each resolve_comments entry must be a comment id string or { id, reply } object.".to_string());
        }
    }
    Ok(out)
}

fn parse_edits(input: &Value) -> Result<Vec<TextEdit>, String> {
    let mut out = Vec::new();
    if let Some(raw) = input.get("edits") {
        let parsed = match raw {
            Value::String(s) => serde_json::from_str::<Value>(s).unwrap_or_else(|_| raw.clone()),
            other => other.clone(),
        };
        let list = match parsed {
            Value::Array(arr) => arr,
            Value::Object(_) => vec![parsed],
            Value::Null => Vec::new(),
            _ => return Err("edits must be an array of { old_text, new_text } objects.".to_string()),
        };
        for item in list {
            let Some(obj) = item.as_object() else {
                return Err("Each edit must be an object with old_text and new_text.".to_string());
            };
            let old = ["old_text", "oldText", "old_string"]
                .iter()
                .find_map(|k| obj.get(*k).and_then(Value::as_str))
                .ok_or("Each edit requires a string old_text.")?;
            let new = ["new_text", "newText", "new_string"]
                .iter()
                .find_map(|k| obj.get(*k).and_then(Value::as_str))
                .ok_or("Each edit requires a string new_text.")?;
            out.push(TextEdit { old_text: old.to_string(), new_text: new.to_string() });
        }
    }
    // Also support single top-level old_text / new_text for model forgiveness.
    if let Some(obj) = input.as_object() {
        let old = ["old_text", "oldText", "old_string"].iter().find_map(|k| obj.get(*k).and_then(Value::as_str));
        let new = ["new_text", "newText", "new_string"].iter().find_map(|k| obj.get(*k).and_then(Value::as_str));
        if let (Some(old), Some(new)) = (old, new) {
            out.push(TextEdit { old_text: old.to_string(), new_text: new.to_string() });
        }
    }
    Ok(out)
}

/// The plan feature and its tools, sharing one state and optional per-chat [`Plans`] folder store.
#[derive(Clone)]
pub struct Plan {
    state: Arc<Mutex<PlanState>>,
    /// What the session held when the run began, so a chat that never plans saves nothing.
    saved: bool,
    unrestricted: bool,
    cwd: PathBuf,
    plan_prompt: Option<String>,
    plans: Option<Plans>,
}

impl Plan {
    /// `mode` is the chat's mode as the app has it; `None` keeps the mode the session last saved.
    pub fn new(session: &Session, mode: Option<AgentMode>, unrestricted: bool) -> Self {
        let saved = session.state(PLAN_STATE).and_then(PlanState::from_value);
        let mut state = saved.clone().unwrap_or_default();
        if let Some(mode) = mode {
            state.mode = mode;
        }
        Self {
            state: Arc::new(Mutex::new(state)),
            saved: saved.is_some(),
            unrestricted,
            cwd: session.cwd().to_path_buf(),
            plan_prompt: None,
            plans: None,
        }
    }

    /// Attaches the chat's per-chat [`Plans`] folder store (`v3/plans/<chat>/`).
    pub fn with_plans(mut self, plans: Plans) -> Self {
        self.plans = Some(plans);
        self
    }

    /// Replaces the built-in Plan contract body (Settings › Prompts).
    pub fn with_prompt(mut self, plan: Option<String>) -> Self {
        self.plan_prompt = plan;
        self
    }

    pub fn state(&self) -> PlanState {
        self.state.lock().unwrap().clone()
    }

    pub fn mode(&self) -> AgentMode {
        self.state.lock().unwrap().mode
    }

    pub fn plans(&self) -> Option<&Plans> {
        self.plans.as_ref()
    }

    /// The plan this run is carrying out: the latest approved plan while in Build mode.
    pub fn implementing(&self) -> Option<String> {
        let state = self.state.lock().unwrap();
        (state.mode == AgentMode::Build).then(|| state.approved.clone()).flatten()
    }

    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        vec![
            Arc::new(Enter(self.clone())),
            Arc::new(WritePlan(self.clone())),
            Arc::new(EditPlan(self.clone())),
            Arc::new(Complete(self.clone())),
            Arc::new(ReadPlan(self.clone())),
        ]
    }

    fn expected_contract(&self, session: &Session) -> Option<Contract> {
        match self.mode() {
            AgentMode::Plan => Some(Contract::Plan),
            // A chat that never planned needs no word that planning is over.
            AgentMode::Build => session.ever_noted(NOTE_PREFIX).then_some(Contract::Normal),
        }
    }

    fn contract_text(&self, contract: Contract) -> String {
        prompt::contract_with(contract, self.plan_prompt.as_deref())
    }
}

impl Feature for Plan {
    fn on_run_start(&self) {
        let (mode, active_slug, had_submitted) = {
            let mut state = self.state.lock().unwrap();
            let submitted = state.plan.take();
            let had_submitted = submitted.is_some();
            if state.mode == AgentMode::Build {
                state.draft = None;
                if let Some(plan) = submitted {
                    state.approved = Some(plan);
                }
            } else if let Some(plan) = submitted {
                state.draft = Some(plan);
            }
            (state.mode, state.active_plan.clone(), had_submitted)
        };
        if let Some(plans) = &self.plans
            && let Some(folder) = plans.resolve(active_slug.as_deref())
        {
            let target = match (mode, folder.index.status, had_submitted) {
                (AgentMode::Build, PlanStatus::AwaitingReview, _) | (AgentMode::Build, _, true) => Some(PlanStatus::Approved),
                (AgentMode::Plan, PlanStatus::AwaitingReview, _) => Some(PlanStatus::Revising),
                _ => None,
            };
            if let Some(status) = target {
                let _ = plans.set_status(&folder.index.id, status);
            }
        }
    }

    fn notes(&self, session: &Session) -> Vec<Note> {
        let mut out = Vec::new();
        if let Some(contract) = self.expected_contract(session) {
            let expected = self.contract_text(contract);
            let unchanged = matches!(
                session.latest_note_with_text(NOTE_PREFIX),
                Some((tag, text)) if tag == contract.tag() && text == expected
            );
            if !unchanged {
                out.push(Note { tag: contract.tag().to_string(), text: expected });
            }
        }
        if let Some(plans) = &self.plans {
            let active = self.state.lock().unwrap().active_plan.clone();
            if let Some(external) = plans.take_external_edits_note(active.as_deref()) {
                out.push(Note { tag: EXTERNAL_EDITS_TAG.to_string(), text: external });
            }
            for (title, slug, told) in plans.take_untold_comments() {
                out.push(Note {
                    tag: PLAN_COMMENTS_TAG.to_string(),
                    text: comments::format_note(&title, &slug, &told),
                });
            }
        }
        out
    }

    fn before_request(&self, request: &mut Request) {
        if !(self.unrestricted && self.mode().planning()) {
            return;
        }
        let after = request
            .messages
            .iter()
            .rposition(|message| message.role == Role::User && message.text().starts_with(prompt::CONTRACT_MARKER_PREFIX))
            .map_or(0, |index| index + 1);
        request.messages.insert(after, Message::user(prompt::UNRESTRICTED_ACCESS));
    }

    fn on_tool_call(&self, tool: &ToolSpec, input: &Value) -> Verdict {
        let name = tool.name.as_str();
        if !self.mode().planning() {
            return if matches!(name, PLAN_MODE_COMPLETE | PLAN_WRITE | PLAN_EDIT) {
                Verdict::Deny(ONLY_WHILE_PLANNING.to_string())
            } else {
                Verdict::Allow
            };
        }
        // Planning's own tools write only to app data (`v3/plans/<chat>/`), never the project.
        if self.unrestricted
            || [
                ASK_USER_QUESTION,
                crate::ask::WAIT_FOR_USER_ANSWER,
                PLAN_MODE_ENTER,
                PLAN_WRITE,
                PLAN_EDIT,
                PLAN_MODE_COMPLETE,
                READ_PLAN,
                TODO,
            ]
            .contains(&name)
            || MEMORY_TOOLS.contains(&name)
            || CANVAS_TOOLS.contains(&name)
            || [STOP_TASK, WAIT_FOR_TASKS].contains(&name)
            || crate::agents::swarm::is_tool(name)
            || [crate::agents::AGENT, crate::agents::AGENT_MESSAGE].contains(&name)
        {
            return Verdict::Allow;
        }
        if name == "bash" || name == WATCH {
            let command = input["command"].as_str().unwrap_or_default();
            return match policy::blocked_segment(command, Some(&self.cwd)) {
                None => Verdict::Allow,
                Some(blocked) => Verdict::Deny(format!(
                    "Plan mode only allows read-only shell commands (inspection, status, tests).\nBlocked command: {blocked}"
                )),
            };
        }
        if tool.parallel_safe {
            return Verdict::Allow;
        }
        Verdict::Deny(format!("Plan mode blocks the mutating tool '{name}'."))
    }

    fn follow_up(&self, reply: &str) -> Option<Note> {
        let state = self.state.lock().unwrap();
        if !state.mode.planning() || state.plan.is_some() || proposed::parse(reply) != proposed::Proposed::Absent || !looks_like_plan(reply) {
            return None;
        }
        Some(Note { tag: FOLLOW_UP_TAG.to_string(), text: prompt::UNSUBMITTED_PLAN.to_string() })
    }

    fn on_run_end(&self, reply: &str) -> Option<String> {
        let mut state = self.state.lock().unwrap();
        if !state.mode.planning() {
            return None;
        }
        match proposed::parse(reply) {
            proposed::Proposed::Valid(plan) => {
                if let Some(plans) = &self.plans
                    && let Ok(written) = plans.write_doc(state.active_plan.as_deref(), Some(MAIN_DOC), None, &plan, false, &[])
                {
                    let _ = plans.set_status(&written.plan_id, PlanStatus::AwaitingReview);
                    state.active_plan = Some(written.plan_id);
                }
                state.plan = Some(plan);
                state.draft = None;
                None
            }
            other => proposed::invalid_message(&other),
        }
    }

    fn state_to_save(&self) -> Vec<(String, Value)> {
        let state = self.state();
        if !self.saved && state == PlanState::default() {
            return Vec::new();
        }
        vec![(PLAN_STATE.to_string(), state.to_value())]
    }

    fn summary_sections(&self) -> Vec<String> {
        let state = self.state();
        if let Some(plans) = &self.plans
            && let Some(folder) = plans.resolve(state.active_plan.as_deref())
        {
            let relevant = match folder.index.status {
                PlanStatus::Approved => !state.mode.planning(),
                PlanStatus::Drafting | PlanStatus::Revising | PlanStatus::AwaitingReview => true,
                PlanStatus::Superseded | PlanStatus::Discarded => false,
            };
            if relevant {
                let supporting: Vec<&str> = folder.supporting_docs().into_iter().map(|d| d.path.as_str()).collect();
                let docs_note = if supporting.is_empty() {
                    String::new()
                } else {
                    format!(" Supporting docs: {}.", supporting.join(", "))
                };
                let open = comments::waiting(plans.store(), &folder.index.id).len();
                let comments_note = match open {
                    0 => String::new(),
                    1 => " 1 open user comment.".to_string(),
                    n => format!(" {n} open user comments."),
                };
                let heading = match folder.index.status {
                    PlanStatus::Approved => "## Active plan",
                    PlanStatus::AwaitingReview => "## Proposed plan",
                    _ => "## Living plan",
                };
                return vec![format!(
                    "{heading}\nPlan “{}” (plan: `{}`, status: {}) is stored in this chat's plan folder.{docs_note}{comments_note} Call `{READ_PLAN}` to read `PLAN.md` or any supporting document before continuing.",
                    folder.index.title,
                    folder.index.id,
                    folder.index.status.label(),
                )];
            }
        }
        // Fallback for legacy chats with session-state plans only.
        let label = |plan: &str| match plan_title(plan) {
            Some(title) => format!(" (“{title}”)"),
            None => String::new(),
        };
        let section = match state.readable() {
            Some(ReadablePlan::Approved(plan)) => format!(
                "## Active plan\nAn approved implementation plan{} is active for this chat. Call `{READ_PLAN}` to read the full plan before continuing implementation so you don't miss requirements, edge cases, or agreed decisions.",
                label(&plan)
            ),
            Some(ReadablePlan::Draft(plan)) => format!(
                "## Plan draft\nA submitted plan draft{} is being revised in Plan mode. Call `{READ_PLAN}` to read the full draft before submitting a complete replacement with `{PLAN_MODE_COMPLETE}`.",
                label(&plan)
            ),
            Some(ReadablePlan::AwaitingReview(plan)) => format!(
                "## Proposed plan\nA proposed plan{} is awaiting the user's review. Call `{READ_PLAN}` to read the full plan if needed.",
                label(&plan)
            ),
            Some(ReadablePlan::PreviousApproved(_)) | None => return Vec::new(),
        };
        vec![section]
    }
}

struct Enter(Plan);

#[async_trait]
impl Tool for Enter {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: PLAN_MODE_ENTER.into(),
            description: "Enter Plan mode to explore, ask adaptive questions, and build a living Markdown plan (`PLAN.md`) and supporting documents before implementation. Respect explicit requests to skip planning or stay in Build. Call this tool alone. Only the user can return to Build.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {}
            }),
            loading: Loading::Always,
            parallel_safe: false,
            hint: "switch this chat into Plan mode when the work needs decisions settled first".into(),
            guidelines: vec!["Plan when useful.".into()],
            ends_run: false,
            together: false,
        }
    }

    async fn run(&self, input: Value, _: &ToolContext<'_>) -> Result<ToolOutput, String> {
        let mode = normalize_entry(&input)?;
        let unchanged = {
            let mut state = self.0.state.lock().unwrap();
            let unchanged = state.mode == mode;
            state.mode = mode;
            unchanged
        };
        Ok(format!(
            "Plan mode is {} active. Continue planning under the Plan mode contract: create or update the living brief (`PLAN.md`) with `plan_write` / `plan_edit`, add supporting documents as needed, and submit with `plan_mode_complete` when decision-ready.",
            if unchanged { "already" } else { "now" }
        )
        .into())
    }
}

struct WritePlan(Plan);

#[async_trait]
impl Tool for WritePlan {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: PLAN_WRITE.into(),
            description: "Create or replace `PLAN.md` (the canonical living plan) or a supporting Markdown document (such as `research.md`, `limitations.md`, or `decisions.md`) inside this chat's named plan folder. Only available while Plan mode is active; creating `PLAN.md` opens the Plan pane automatically. Standard Markdown image links to local files (`![alt](path/to/image.png)`), chat pictures (`![alt](img:<id>)`), or canvases (`![alt](canvas:<id>)`) render inline in the Plan pane without embedding binary data. Prefer `plan_edit` for incremental updates to an existing document.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["content"],
                "properties": {
                    "doc": {
                        "type": "string",
                        "description": "Relative Markdown filename inside the plan folder (default \"PLAN.md\"). Examples: \"PLAN.md\", \"research.md\", \"limitations.md\", \"decisions.md\"."
                    },
                    "title": {
                        "type": "string",
                        "description": "Short descriptive plan title (used to name the plan folder on creation or refine the title as the topic sharpens)."
                    },
                    "content": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MAX_DOC_CHARS,
                        "description": "The full Markdown content to write."
                    },
                    "new_plan": {
                        "type": "boolean",
                        "description": "Start a brand-new named plan folder in this chat instead of updating the current plan (default false)."
                    },
                    "resolve_comments": {
                        "type": "array",
                        "description": "Optional inline user comments addressed by this update.",
                        "items": {
                            "type": "object",
                            "required": ["id"],
                            "properties": {
                                "id": { "type": "string", "description": "Comment id (e.g. \"p1\")." },
                                "reply": { "type": "string", "description": "Optional concise note explaining how the comment was addressed." }
                            }
                        }
                    }
                }
            }),
            loading: Loading::Always,
            parallel_safe: false,
            hint: "create or replace PLAN.md or a supporting planning document while in Plan mode".into(),
            guidelines: Vec::new(),
            ends_run: false,
            together: false,
        }
    }

    async fn run(&self, input: Value, _: &ToolContext<'_>) -> Result<ToolOutput, String> {
        if !self.0.mode().planning() {
            return Err(ONLY_WHILE_PLANNING.to_string());
        }
        let Some(plans) = self.0.plans.as_ref() else {
            return Err("Plan storage is not available in this run.".to_string());
        };
        let content = input.get("content").and_then(Value::as_str).ok_or("content must be a string.")?;
        let doc = input.get("doc").and_then(Value::as_str);
        let title = input.get("title").and_then(Value::as_str);
        let new_plan = input.get("new_plan").and_then(Value::as_bool).unwrap_or(false);
        let resolutions = parse_resolve_comments(&input)?;

        let active = self.0.state.lock().unwrap().active_plan.clone();
        let outcome = plans.write_doc(active.as_deref(), doc, title, content, new_plan, &resolutions)?;
        {
            let mut state = self.0.state.lock().unwrap();
            state.active_plan = Some(outcome.plan_id.clone());
            if outcome.doc == MAIN_DOC && state.plan.is_none() {
                state.draft = Some(content.trim().to_string());
            }
        }
        let verb = if outcome.created_plan {
            format!("Created plan “{}” (`{}`)", outcome.title, outcome.plan_id)
        } else if outcome.created_doc {
            format!("Created `{}` in plan “{}” (`{}`)", outcome.doc, outcome.title, outcome.plan_id)
        } else {
            format!("Updated `{}` in plan “{}” (`{}`)", outcome.doc, outcome.title, outcome.plan_id)
        };
        let mut details = vec![format!("{verb} — {} lines, {} chars.", outcome.lines, outcome.chars)];
        if !outcome.resolved_comments.is_empty() {
            details.push(format!("Resolved comments: {}.", outcome.resolved_comments.join(", ")));
        }
        if outcome.open_comments > 0 {
            details.push(format!("{} open user comment(s) still awaiting resolution.", outcome.open_comments));
        }
        Ok(details.join(" ").into())
    }
}

struct EditPlan(Plan);

#[async_trait]
impl Tool for EditPlan {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: PLAN_EDIT.into(),
            description: "Make targeted edits to `PLAN.md` or a supporting document in the active plan folder, delete a supporting document, rename the plan title, or resolve user comments. Only available while Plan mode is active. Standard Markdown image links (`![alt](path/to/image.png)`, `![alt](img:<id>)`, `![alt](canvas:<id>)`) render inline in the Plan pane. Refuses if the document was modified externally since you last read it (call `read_plan` first to preserve user edits).".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "doc": {
                        "type": "string",
                        "description": "Relative Markdown filename to edit (default \"PLAN.md\")."
                    },
                    "edits": {
                        "type": "array",
                        "description": "Exact text replacements matched against the current document.",
                        "items": {
                            "type": "object",
                            "required": ["old_text", "new_text"],
                            "properties": {
                                "old_text": { "type": "string", "description": "Unique text span to replace." },
                                "new_text": { "type": "string", "description": "Replacement text (empty string to delete)." }
                            }
                        }
                    },
                    "title": {
                        "type": "string",
                        "description": "Optional updated display title for the plan."
                    },
                    "delete": {
                        "type": "boolean",
                        "description": "Delete this supporting document (cannot delete PLAN.md)."
                    },
                    "resolve_comments": {
                        "type": "array",
                        "description": "Optional inline user comments addressed by this call.",
                        "items": {
                            "type": "object",
                            "required": ["id"],
                            "properties": {
                                "id": { "type": "string", "description": "Comment id (e.g. \"p1\")." },
                                "reply": { "type": "string", "description": "Optional concise reply shown on the resolved comment." }
                            }
                        }
                    }
                }
            }),
            loading: Loading::Always,
            parallel_safe: false,
            hint: "surgically edit PLAN.md or supporting docs, or resolve plan comments while in Plan mode".into(),
            guidelines: Vec::new(),
            ends_run: false,
            together: false,
        }
    }

    async fn run(&self, input: Value, _: &ToolContext<'_>) -> Result<ToolOutput, String> {
        if !self.0.mode().planning() {
            return Err(ONLY_WHILE_PLANNING.to_string());
        }
        let Some(plans) = self.0.plans.as_ref() else {
            return Err("Plan storage is not available in this run.".to_string());
        };
        let doc = input.get("doc").and_then(Value::as_str);
        let title = input.get("title").and_then(Value::as_str);
        let delete = input.get("delete").and_then(Value::as_bool).unwrap_or(false);
        let edits = parse_edits(&input)?;
        let resolutions = parse_resolve_comments(&input)?;

        let active = self.0.state.lock().unwrap().active_plan.clone();
        let outcome = plans.edit_doc(active.as_deref(), doc, &edits, title, delete, &resolutions)?;
        if outcome.doc == MAIN_DOC
            && let Some(folder) = plans.get(&outcome.plan_id)
            && let Some(main) = folder.main_doc()
        {
            let mut state = self.0.state.lock().unwrap();
            state.active_plan = Some(outcome.plan_id.clone());
            if state.plan.is_none() {
                state.draft = Some(main.content.trim().to_string());
            }
        }
        let mut lines = Vec::new();
        if outcome.deleted {
            lines.push(format!("Removed `{}` from plan “{}” (`{}`).", outcome.doc, outcome.title, outcome.plan_id));
        } else if outcome.changes > 0 {
            let noun = if outcome.changes == 1 { "change" } else { "changes" };
            lines.push(format!(
                "Edited `{}` in plan “{}” ({} {noun}, +{} −{}).",
                outcome.doc, outcome.title, outcome.changes, outcome.added_lines, outcome.removed_lines
            ));
            if !outcome.diff_preview.is_empty() {
                lines.push(outcome.diff_preview);
            }
        } else {
            lines.push(format!("Updated plan “{}” (`{}`).", outcome.title, outcome.plan_id));
        }
        if !outcome.resolved_comments.is_empty() {
            lines.push(format!("Resolved comments: {}.", outcome.resolved_comments.join(", ")));
        }
        if outcome.open_comments > 0 {
            lines.push(format!("{} open user comment(s) still awaiting resolution.", outcome.open_comments));
        }
        Ok(lines.join("\n").into())
    }
}

struct Complete(Plan);

#[async_trait]
impl Tool for Complete {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: PLAN_MODE_COMPLETE.into(),
            description: "Finalize the active living plan (`PLAN.md`) for user review and approval. Only call while Plan mode is active, alone as your final action. If you already maintained `PLAN.md` via `plan_write`/`plan_edit`, omit `plan` and provide a concise executive `summary`; you may also supply `plan` directly to write and submit `PLAN.md` in one step.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "summary": {
                        "type": "string",
                        "description": "Concise executive summary shown for review: what changes, why it matters, key tradeoffs, and verification."
                    },
                    "plan": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MAX_PLAN_CHARS,
                        "description": "Optional full Markdown for PLAN.md when submitting without prior plan_write calls."
                    }
                }
            }),
            loading: Loading::Always,
            parallel_safe: false,
            hint: "finalize the living plan for the user's review and approval, while Plan mode is on".into(),
            guidelines: Vec::new(),
            ends_run: true,
            together: false,
        }
    }

    async fn run(&self, input: Value, _: &ToolContext<'_>) -> Result<ToolOutput, String> {
        if !self.0.mode().planning() {
            return Err(ONLY_WHILE_PLANNING.to_string());
        }
        let explicit_plan = match input.get("plan") {
            None | Some(Value::Null) => None,
            Some(_) => Some(normalize_plan(&input)?),
        };
        let summary = input
            .get("summary")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let (final_plan, plan_slug, doc_count) = if let Some(plans) = &self.0.plans {
            let active = self.0.state.lock().unwrap().active_plan.clone();
            if let Some(plan_text) = explicit_plan {
                let written = plans.write_doc(active.as_deref(), Some(MAIN_DOC), None, &plan_text, false, &[])?;
                plans.set_status(&written.plan_id, PlanStatus::AwaitingReview)?;
                let docs = plans.get(&written.plan_id).map_or(1, |f| f.docs.len());
                (plan_text, Some(written.plan_id), docs)
            } else {
                // Sync any last-moment external edits and submit the existing living PLAN.md.
                let _ = plans.sync_from_disk(active.as_deref());
                let folder = plans
                    .resolve(active.as_deref())
                    .ok_or("No living plan exists yet. Call plan_write to draft PLAN.md (or pass `plan` to plan_mode_complete).")?;
                let main = folder
                    .main_doc()
                    .map(|d| d.content.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .ok_or("PLAN.md is empty. Update it with plan_write before calling plan_mode_complete.")?;
                plans.set_status(&folder.index.id, PlanStatus::AwaitingReview)?;
                (main, Some(folder.index.id), folder.docs.len())
            }
        } else {
            // Headless run without a Plans folder attached (e.g. unit test): require explicit `plan`.
            let plan_text = explicit_plan.ok_or("plan must be a string")?;
            (plan_text, None, 1)
        };

        {
            let mut state = self.0.state.lock().unwrap();
            if let Some(slug) = plan_slug {
                state.active_plan = Some(slug);
            }
            state.plan = Some(final_plan.clone());
            state.draft = None;
        }

        let mut out = String::from("**Proposed Plan**");
        if doc_count > 1 {
            out.push_str(&format!(" ({doc_count} documents)"));
        }
        if let Some(summary) = summary {
            out.push_str(&format!("\n\n{summary}\n\n---\n\n{final_plan}"));
        } else {
            out.push_str(&format!("\n\n{final_plan}"));
        }
        Ok(out.into())
    }
}

struct ReadPlan(Plan);

#[async_trait]
impl Tool for ReadPlan {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: READ_PLAN.into(),
            description: "Read the chat's current living or approved plan (`PLAN.md`) or a supporting document (`research.md`, `limitations.md`, etc.) from the plan folder. Omitting `doc` reads `PLAN.md` along with the manifest of supporting documents and any open user comments. Available in both Plan and Build modes (and to read-only sub-agents).".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "doc": {
                        "type": "string",
                        "description": "Optional relative filename to read (default \"PLAN.md\")."
                    },
                    "plan": {
                        "type": "string",
                        "description": "Optional plan folder slug when referencing an earlier plan in this chat."
                    }
                }
            }),
            loading: Loading::Always,
            parallel_safe: true,
            hint: "read PLAN.md or a supporting document from the chat's plan folder".into(),
            guidelines: Vec::new(),
            ends_run: false,
            together: false,
        }
    }

    async fn run(&self, input: Value, _: &ToolContext<'_>) -> Result<ToolOutput, String> {
        let doc = input.get("doc").and_then(Value::as_str);
        let plan_arg = input.get("plan").and_then(Value::as_str);
        if let Some(plans) = &self.0.plans {
            let active = self.0.state.lock().unwrap().active_plan.clone();
            let slug = plan_arg.or(active.as_deref());
            if let Some(text) = plans.read_doc(slug, doc)? {
                return Ok(text.into());
            }
        }
        let text = match self.0.state().readable() {
            Some(ReadablePlan::Approved(plan)) => format!("**Approved Plan**\n\n{plan}"),
            Some(ReadablePlan::Draft(plan)) => format!("**Latest Submitted Plan Draft (revising in Plan mode)**\n\n{plan}"),
            Some(ReadablePlan::AwaitingReview(plan)) => format!("**Proposed Plan (awaiting user review)**\n\n{plan}"),
            Some(ReadablePlan::PreviousApproved(plan)) => {
                format!("**Previously Approved Plan** (from before re-entering Plan mode)\n\n{plan}")
            }
            None => "There is no saved plan in this chat yet.".to_string(),
        };
        Ok(text.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> (tempfile::TempDir, Session) {
        let folder = tempfile::tempdir().unwrap();
        let session = Session::create(&folder.path().join("chat.jsonl"), folder.path()).unwrap();
        (folder, session)
    }

    fn spec(name: &str, parallel_safe: bool) -> ToolSpec {
        ToolSpec {
            name: name.into(),
            description: String::new(),
            input_schema: json!({}),
            loading: Loading::Always,
            parallel_safe,
            hint: String::new(),
            guidelines: Vec::new(),
            ends_run: false,
            together: false,
        }
    }

    fn verdict(plan: &Plan, name: &str, parallel_safe: bool, input: Value) -> Option<String> {
        match plan.on_tool_call(&spec(name, parallel_safe), &input) {
            Verdict::Allow => None,
            Verdict::Deny(reason) => Some(reason),
        }
    }

    #[test]
    fn legacy_ultraplan_deserializes_as_plan() {
        let mode: AgentMode = serde_json::from_str("\"ultraplan\"").unwrap();
        assert_eq!(mode, AgentMode::Plan);
        assert_eq!(AgentMode::parse("ultraplan"), Some(AgentMode::Plan));
        assert_eq!(serde_json::to_string(&AgentMode::Plan).unwrap(), "\"plan\"");
    }

    #[test]
    fn a_plan_written_as_text_is_sent_back_once_to_be_submitted() {
        let (_folder, session) = session();
        let plan = Plan::new(&session, Some(AgentMode::Plan), false);
        let written = "# Compare tab: start blank\n\n## Summary\nThe page opens with no models chosen.\n\n## Changes\n- Drop the saved-pair fallback in `loadCatalog()`.\n- Drop the most-used fallback.\n- Compare only once both sides are chosen and differ.\n\n## Tests\n- A URL with a hidden model clears to blank with a notice.\n- A sync while blank fires nothing.\n- A pair of the same model is not a matchup.\n\n## Assumptions\n- The URL stays the only record of a matchup.";
        let note = plan.follow_up(written).expect("a written plan is sent back");
        assert!(note.text.contains("plan_mode_complete"));
        assert!(!note.tag.starts_with(NOTE_PREFIX), "never read as a contract");
        assert!(plan.follow_up("Should the URL win over the saved pair, or the other way round?").is_none());
        assert!(plan.follow_up("Done reading; one question left.").is_none());
        assert!(plan.follow_up(&format!("<proposed_plan>\n{written}\n</proposed_plan>")).is_none());
        let build = Plan::new(&session, Some(AgentMode::Build), false);
        assert!(build.follow_up(written).is_none());
    }

    #[test]
    fn planning_allows_reading_and_plan_doc_tools_and_blocks_project_mutations() {
        let (_folder, session) = session();
        let plan = Plan::new(&session, Some(AgentMode::Plan), false);
        for (name, safe) in [
            ("read", true),
            ("grep", true),
            (ASK_USER_QUESTION, false),
            (TODO, false),
            (PLAN_WRITE, false),
            (PLAN_EDIT, false),
            (PLAN_MODE_COMPLETE, false),
            (READ_PLAN, true),
        ] {
            assert_eq!(verdict(&plan, name, safe, json!({})), None, "{name}");
        }
        for name in MEMORY_TOOLS {
            assert_eq!(verdict(&plan, name, false, json!({})), None, "{name}");
        }
        assert_eq!(verdict(&plan, "edit", false, json!({})).unwrap(), "Plan mode blocks the mutating tool 'edit'.");
        assert!(verdict(&plan, "deploy", false, json!({})).is_some());
        assert_eq!(verdict(&plan, "bash", false, json!({ "command": "git status" })), None);
        let refused = verdict(&plan, "bash", false, json!({ "command": "ls && rm -rf x" })).unwrap();
        assert_eq!(refused, "Plan mode only allows read-only shell commands (inspection, status, tests).\nBlocked command: rm -rf x");

        let free = Plan::new(&session, Some(AgentMode::Plan), true);
        assert_eq!(verdict(&free, "edit", false, json!({})), None);

        let build = Plan::new(&session, Some(AgentMode::Build), false);
        assert_eq!(verdict(&build, "edit", false, json!({})), None);
        assert_eq!(verdict(&build, READ_PLAN, true, json!({})), None);
        assert_eq!(verdict(&build, PLAN_WRITE, false, json!({})).unwrap(), ONLY_WHILE_PLANNING);
        assert_eq!(verdict(&build, PLAN_EDIT, false, json!({})).unwrap(), ONLY_WHILE_PLANNING);
        assert_eq!(verdict(&build, PLAN_MODE_COMPLETE, false, json!({})).unwrap(), ONLY_WHILE_PLANNING);
    }

    #[test]
    fn a_contract_is_owed_only_when_the_model_has_not_seen_the_current_one() {
        let (_folder, mut session) = session();
        let build = Plan::new(&session, Some(AgentMode::Build), false);
        assert!(build.notes(&session).is_empty(), "a chat that never planned is told nothing");

        let plan = Plan::new(&session, Some(AgentMode::Plan), false);
        let notes = plan.notes(&session);
        assert_eq!(notes[0].tag, "contract:plan-v2");
        assert_eq!(notes[0].text, prompt::contract(Contract::Plan));
        session.push_note(notes[0].clone()).unwrap();
        assert!(plan.notes(&session).is_empty());

        let build = Plan::new(&session, Some(AgentMode::Build), false);
        let notes = build.notes(&session);
        assert_eq!(notes[0].text, prompt::contract(Contract::Normal));
        session.push_note(notes[0].clone()).unwrap();
        assert!(build.notes(&session).is_empty());

        let custom = Plan::new(&session, Some(AgentMode::Plan), false).with_prompt(Some("Custom plan rules.".into()));
        let notes = custom.notes(&session);
        assert_eq!(notes[0].tag, "contract:plan-v2");
        assert_eq!(notes[0].text, "[WACKCODE PLAN MODE CONTRACT v2: PLAN]\nCustom plan rules.");
        session.push_note(notes[0].clone()).unwrap();
        assert!(custom.notes(&session).is_empty());
    }

    #[tokio::test]
    async fn living_plan_workflow_supports_docs_comments_external_edits_and_approval() {
        let (folder, mut session) = session();
        let plans = Plans::new(folder.path().join("plans"));
        let context = ToolContext::detached("/tmp");

        let plan = Plan::new(&session, Some(AgentMode::Plan), false).with_plans(plans.clone());
        let tools = plan.tools();
        let write_tool = tools.iter().find(|t| t.spec().name == PLAN_WRITE).unwrap();
        let edit_tool = tools.iter().find(|t| t.spec().name == PLAN_EDIT).unwrap();
        let complete_tool = tools.iter().find(|t| t.spec().name == PLAN_MODE_COMPLETE).unwrap();
        let read_tool = tools.iter().find(|t| t.spec().name == READ_PLAN).unwrap();

        // Turn 1: create initial living PLAN.md + research.md.
        let r1 = write_tool
            .run(json!({ "title": "Auth Refactor", "content": "# Auth Refactor\n\n## Open questions\n- OAuth or JWT?" }), &context)
            .await
            .unwrap()
            .text;
        assert!(r1.contains("Created plan “Auth Refactor” (`auth-refactor`)"));

        write_tool
            .run(json!({ "doc": "research.md", "content": "# Research\n\nExisting sessions use cookies." }), &context)
            .await
            .unwrap();

        // User leaves an inline comment and arms it on send.
        plans
            .add_comment(
                "auth-refactor",
                CommentAnchor { doc: MAIN_DOC.into(), section: Some("Open questions".into()), block_index: 2, excerpt: "OAuth or JWT?".into() },
                "Prefer OAuth with PKCE.",
            )
            .unwrap();
        plans.arm_drafts();

        // Notes deliver the comment once to the model.
        let notes = plan.notes(&session);
        assert!(notes.iter().any(|n| n.tag == PLAN_COMMENTS_TAG && n.text.contains("Prefer OAuth with PKCE.")));

        // Turn 2: model edits PLAN.md and resolves the comment in one call.
        let r2 = edit_tool
            .run(
                json!({
                    "edits": [{ "old_text": "## Open questions\n- OAuth or JWT?", "new_text": "## Decisions\n- Use OAuth with PKCE." }],
                    "resolve_comments": [{ "id": "p1", "reply": "Recorded OAuth with PKCE." }]
                }),
                &context,
            )
            .await
            .unwrap()
            .text;
        assert!(r2.contains("Resolved comments: p1"));

        // Finalize without repeating the plan body.
        let done = complete_tool
            .run(json!({ "summary": "Migrates auth to OAuth with PKCE." }), &context)
            .await
            .unwrap()
            .text;
        assert!(done.contains("2 documents") && done.contains("Migrates auth to OAuth") && done.contains("Use OAuth with PKCE."));
        assert_eq!(plans.get("auth-refactor").unwrap().index.status, PlanStatus::AwaitingReview);

        for (key, value) in plan.state_to_save() {
            session.set_state(&key, value).unwrap();
        }

        // Approve in Build mode: status flips to Approved, read_plan reads both PLAN.md and research.md.
        let build = Plan::new(&session, Some(AgentMode::Build), false).with_plans(plans.clone());
        build.on_run_start();
        assert_eq!(plans.get("auth-refactor").unwrap().index.status, PlanStatus::Approved);
        assert!(build.summary_sections()[0].contains("research.md"));

        let main_read = read_tool.run(json!({}), &context).await.unwrap().text;
        assert!(main_read.contains("Use OAuth with PKCE.") && main_read.contains("research.md"));
        let res_read = read_tool.run(json!({ "doc": "research.md" }), &context).await.unwrap().text;
        assert!(res_read.contains("Existing sessions use cookies."));
    }

    #[tokio::test]
    async fn the_agent_can_enter_planning_but_not_leave_it() {
        let (_folder, session) = session();
        let plan = Plan::new(&session, Some(AgentMode::Build), false);
        let context = ToolContext::detached("/tmp");
        let enter = &plan.tools()[0];
        assert!(enter.run(json!({}), &context).await.unwrap().text.starts_with("Plan mode is now active."));
        assert_eq!(plan.mode(), AgentMode::Plan);
        assert!(enter.run(json!({ "mode": "ultraplan" }), &context).await.unwrap().text.starts_with("Plan mode is already active."));
        assert!(enter.run(json!({ "mode": "build" }), &context).await.is_err());
        assert_eq!(plan.mode(), AgentMode::Plan);
    }

    #[test]
    fn lifted_restrictions_are_explained_after_the_contract_and_never_last() {
        let (_folder, session) = session();
        let plan = Plan::new(&session, Some(AgentMode::Plan), true);
        let mut request = Request {
            model: "m".into(),
            system: Vec::new(),
            messages: vec![Message::user("earlier"), Message::user(prompt::contract(Contract::Plan)), Message::user("Plan the fix")],
            tools: Vec::new(),
            max_output_tokens: None,
            output_limit: None,
            effort: None,
            session_id: None,
        };
        plan.before_request(&mut request);
        let texts: Vec<String> = request.messages.iter().map(Message::text).collect();
        assert_eq!(texts[2], prompt::UNRESTRICTED_ACCESS);
        assert_eq!(texts[3], "Plan the fix");
    }
}
