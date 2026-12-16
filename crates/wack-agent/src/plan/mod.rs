//! Plan and Ultra Plan: read-only modes in which the agent explores, asks, and submits a plan
//! for the user to review. Ported from version 2 (forked there from `@narumitw/pi-plan-mode`
//! v0.58.3, MIT). Ultra Plan is the same mode under a different contract: an exhaustive
//! interview, one question at a time, instead of a few questions.
//!
//! How it holds together:
//! - **The mode is the caller's.** The app keeps each chat's mode and passes it to every run;
//!   the session only records what the model has been told. The agent can enter a planning mode
//!   itself (`plan_mode_enter`), never leave one: only the user returns a chat to Build.
//! - **The rules arrive as a contract**, a note in the conversation, sent whenever the mode in
//!   force differs from the last contract the model can still see (`Plan::notes`). The system
//!   prompt and tool list are the same in every mode, so switching never breaks the prompt cache.
//! - **The prompt explains the rules; `on_tool_call` enforces them.** While planning, a tool runs
//!   only if it is one of planning's own, changes nothing, or is a shell command the policy
//!   recognises as reading. Lifting the restrictions (`unrestricted`) skips only this check: the
//!   interview, the submission and the review stay.
//! - **A submitted plan waits for the user** under the `plan` state key. Switching modes keeps it;
//!   the user's next message consumes it: in Build mode it becomes `approved` (the active plan for
//!   implementation, kept across follow-up turns, restarts and compactions until another plan is
//!   approved), and in Plan / Ultra Plan mode it becomes `draft` (kept while revising until a new
//!   plan is submitted, discarded, or the chat returns to Build).
//! - **Plans survive compaction through `read_plan`:** `Plan::summary_sections` adds a short
//!   pointer naming the plan's title and telling the model to call `read_plan`, which reads the
//!   full plan directly from session state (so rewinds stay in lockstep with no extra files).

pub mod policy;
pub mod prompt;
pub mod proposed;

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use wack_llm::{Message, Request, Role};

use crate::{
    agent::{Feature, Verdict},
    ask::ASK_USER_QUESTION,
    session::{Note, Session},
    memory::MEMORY_TOOLS,
    tasks::{STOP_TASK, WAIT_FOR_TASKS, WATCH},
    todo::TODO,
    tool::{Loading, Tool, ToolContext, ToolOutput, ToolSpec},
};

/// The canvas tools (`wack-canvas`), which sits above this crate: they change only the chat's
/// canvases in the app's data, so planning may use them, as version 2 allowed.
pub const CANVAS_TOOLS: [&str; 3] = ["canvas_guide", "canvas", "canvas_look"];

pub const PLAN_MODE_ENTER: &str = "plan_mode_enter";
pub const PLAN_MODE_COMPLETE: &str = "plan_mode_complete";
pub const READ_PLAN: &str = "read_plan";
/// The session state key holding [`PlanState`].
pub const PLAN_STATE: &str = "plan";
pub const MAX_PLAN_CHARS: usize = 50_000;
const NOTE_PREFIX: &str = "contract:";
const ONLY_WHILE_PLANNING: &str = "plan_mode_complete is only available while Plan mode is active.";
/// The note that sends a plan written out as text back to be submitted. Not `contract:`: the
/// contract check reads the newest of those.
const FOLLOW_UP_TAG: &str = "plan-nudge:unsubmitted";

/// Whether a planning reply reads as the plan itself rather than an answer or a question: long,
/// with headings and lists, and not ending on a question.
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
            line.starts_with("- ") || line.starts_with("* ") || line.split_once(". ").is_some_and(|(number, _)| !number.is_empty() && number.chars().all(|c| c.is_ascii_digit()))
        })
        .count();
    headings >= 2 || (headings >= 1 && items >= 3)
}

/// What a chat is doing: working, or planning in one of two ways.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentMode {
    #[default]
    Build,
    Plan,
    #[serde(rename = "ultraplan")]
    UltraPlan,
}

impl AgentMode {
    /// Plan and Ultra Plan both count as planning.
    pub fn planning(self) -> bool {
        self != Self::Build
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Build => "build",
            Self::Plan => "plan",
            Self::UltraPlan => "ultraplan",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "build" => Self::Build,
            "plan" => Self::Plan,
            "ultraplan" => Self::UltraPlan,
            _ => return None,
        })
    }

    /// The name the user sees.
    pub fn label(self) -> &'static str {
        match self {
            Self::Build => "Build",
            Self::Plan => "Plan",
            Self::UltraPlan => "Ultra Plan",
        }
    }
}

/// The rules a contract note carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Contract {
    Plan,
    UltraPlan,
    /// Planning is over: the earlier restrictions no longer apply.
    Normal,
}

impl Contract {
    fn tag(self) -> &'static str {
        match self {
            Self::Plan => "contract:plan",
            Self::UltraPlan => "contract:ultraplan",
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
    /// Latest submitted draft currently being revised in Plan or Ultra Plan mode.
    Draft(String),
    /// An earlier approved plan from before the chat re-entered Plan mode.
    PreviousApproved(String),
}

/// What the session saves under [`PLAN_STATE`], and what the app reads to draw the mode and the
/// plan awaiting review.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanState {
    pub mode: AgentMode,
    /// A submitted plan the user has not acted on yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// The latest approved plan being implemented in Build mode. Survives follow-up turns,
    /// compactions and restarts until another plan is approved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved: Option<String>,
    /// The latest submitted draft while revising in Plan or Ultra Plan mode. Cleared when a new
    /// plan is submitted, approved, discarded, or when the chat returns to Build.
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

    /// The plan currently relevant for [`READ_PLAN`], given the active mode.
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
fn plan_title(plan: &str) -> Option<String> {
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

/// Checks a submitted plan. The error is a phrase the model is shown.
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

/// Reads `plan_mode_enter`'s input: Plan unless Ultra Plan is asked for.
fn normalize_entry(input: &Value) -> Result<AgentMode, String> {
    if !input.is_object() {
        return Err("Provide an object with an optional mode: plan or ultraplan.".to_string());
    }
    match input.get("mode") {
        None | Some(Value::Null) => Ok(AgentMode::Plan),
        Some(Value::String(mode)) if mode == "plan" => Ok(AgentMode::Plan),
        Some(Value::String(mode)) if mode == "ultraplan" => Ok(AgentMode::UltraPlan),
        Some(_) => Err("Planning mode must be plan or ultraplan; only the user can switch back to Build.".to_string()),
    }
}

/// The plan feature and its tools, sharing one state.
#[derive(Clone)]
pub struct Plan {
    state: Arc<Mutex<PlanState>>,
    /// What the session held when the run began, so a chat that never plans saves nothing.
    saved: bool,
    unrestricted: bool,
    cwd: PathBuf,
    plan_prompt: Option<String>,
    ultra_plan_prompt: Option<String>,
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
            ultra_plan_prompt: None,
        }
    }

    /// Replaces the built-in Plan or Ultra Plan contract bodies (Settings › Prompts).
    pub fn with_prompts(mut self, plan: Option<String>, ultra_plan: Option<String>) -> Self {
        self.plan_prompt = plan;
        self.ultra_plan_prompt = ultra_plan;
        self
    }

    pub fn state(&self) -> PlanState {
        self.state.lock().unwrap().clone()
    }

    pub fn mode(&self) -> AgentMode {
        self.state.lock().unwrap().mode
    }

    /// The plan this run is carrying out: the latest approved plan while in Build mode.
    pub fn implementing(&self) -> Option<String> {
        let state = self.state.lock().unwrap();
        (state.mode == AgentMode::Build).then(|| state.approved.clone()).flatten()
    }

    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        vec![Arc::new(Enter(self.clone())), Arc::new(Complete(self.clone())), Arc::new(ReadPlan(self.clone()))]
    }

    fn expected_contract(&self, session: &Session) -> Option<Contract> {
        match self.mode() {
            AgentMode::Plan => Some(Contract::Plan),
            AgentMode::UltraPlan => Some(Contract::UltraPlan),
            // A chat that never planned needs no word that planning is over.
            AgentMode::Build => session.ever_noted(NOTE_PREFIX).then_some(Contract::Normal),
        }
    }

    fn contract_text(&self, contract: Contract) -> String {
        prompt::contract_with(contract, self.plan_prompt.as_deref(), self.ultra_plan_prompt.as_deref())
    }
}

impl Feature for Plan {
    fn on_run_start(&self) {
        let mut state = self.state.lock().unwrap();
        let submitted = state.plan.take();
        if state.mode == AgentMode::Build {
            state.draft = None;
            if let Some(plan) = submitted {
                state.approved = Some(plan);
            }
        } else if let Some(plan) = submitted {
            state.draft = Some(plan);
        }
    }

    fn notes(&self, session: &Session) -> Vec<Note> {
        let Some(contract) = self.expected_contract(session) else {
            return Vec::new();
        };
        let expected = self.contract_text(contract);
        match session.latest_note_with_text(NOTE_PREFIX) {
            Some((tag, text)) if tag == contract.tag() && text == expected => Vec::new(),
            _ => vec![Note { tag: contract.tag().to_string(), text: expected }],
        }
    }

    fn before_request(&self, request: &mut Request) {
        if !(self.unrestricted && self.mode().planning()) {
            return;
        }
        // After the contract it supersedes, and before the user's request, which stays last.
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
            return if name == PLAN_MODE_COMPLETE { Verdict::Deny(ONLY_WHILE_PLANNING.to_string()) } else { Verdict::Allow };
        }
        // Planning's own tools always pass. `todo` changes only its own list and memory only its
        // notes in the app's data, never the project.
        if self.unrestricted
            || [ASK_USER_QUESTION, crate::ask::WAIT_FOR_USER_ANSWER, PLAN_MODE_ENTER, PLAN_MODE_COMPLETE, READ_PLAN, TODO].contains(&name)
            || MEMORY_TOOLS.contains(&name)
            // A canvas lives in the chat's own folder in the app's data, never the project.
            || CANVAS_TOOLS.contains(&name)
            // Stopping or waiting on a background command changes nothing in the project.
            || [STOP_TASK, WAIT_FOR_TASKS].contains(&name)
            // The sub-agent tools judge for themselves: only roles that make no edits work, gated
            // as planning.
            || crate::agents::swarm::is_tool(name)
            || [crate::agents::AGENT, crate::agents::AGENT_MESSAGE].contains(&name)
        {
            return Verdict::Allow;
        }
        // A command in the background, or a watch, passes the same read-only test as any other.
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
        // Only a plan written out as text while planning, with none submitted: a proposed-plan
        // block is taken as a submission by `on_run_end`, and a question waits for the user.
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
        let label = |plan: &str| match plan_title(plan) {
            Some(title) => format!(" (“{title}”)"),
            None => String::new(),
        };
        let section = match self.state().readable() {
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
            // Don't advertise a previously completed feature's plan while planning a brand new one.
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
            description: "Enter Plan mode and continue planning in this run under the selected mode contract, then submit a decision-ready plan with plan_mode_complete. Use your judgment when implementation decisions need working through; respect explicit requests to skip planning or stay in Build. Default to regular Plan; use ultraplan for an exhaustive interview. Do not use this tool for straightforward work, ordinary roadmaps, checklists or plan-file work. Call this tool alone. Only the user can return to Build.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "mode": {
                        "type": "string",
                        "enum": ["plan", "ultraplan"],
                        "description": "Planning variant: plan (the default), or ultraplan for an exhaustive interview."
                    }
                }
            }),
            loading: Loading::Always,
            // Runs alone, so the calls after it in the same reply are judged under the new mode.
            parallel_safe: false,
            hint: "switch this chat into Plan or Ultra Plan when the work needs decisions settled first".into(),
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
            "{} mode is {} active. Continue planning in this run under the current mode contract and execution policy. Submit the complete plan with plan_mode_complete when it is decision-ready; the user reviews it before implementation.",
            mode.label(),
            if unchanged { "already" } else { "now" }
        ).into())
    }
}

struct Complete(Plan);

#[async_trait]
impl Tool for Complete {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: PLAN_MODE_COMPLETE.into(),
            description: "Submit a decision-ready plan only while Plan mode is active, and call it alone as the final action. Never call for ordinary planning requests, roadmaps, checklists, or plan-file work.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["plan"],
                "properties": {
                    "plan": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MAX_PLAN_CHARS,
                        "description": "The complete decision-ready implementation plan in Markdown."
                    }
                }
            }),
            loading: Loading::Always,
            parallel_safe: false,
            hint: "submit the finished plan for the user's review, while Plan mode is on".into(),
            guidelines: Vec::new(),
            ends_run: true,
            together: false,
        }
    }

    async fn run(&self, input: Value, _: &ToolContext<'_>) -> Result<ToolOutput, String> {
        let mut state = self.0.state.lock().unwrap();
        if !state.mode.planning() {
            return Err(ONLY_WHILE_PLANNING.to_string());
        }
        let plan = normalize_plan(&input)?;
        state.plan = Some(plan.clone());
        state.draft = None;
        Ok(format!("**Proposed Plan**\n\n{plan}").into())
    }
}

struct ReadPlan(Plan);

#[async_trait]
impl Tool for ReadPlan {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: READ_PLAN.into(),
            description: "Read the current saved plan for this chat in full (the approved implementation plan in Build mode, or the latest submitted plan draft while revising in Plan mode). Call this after compaction or whenever you need to verify requirements, decisions, or remaining steps from the plan.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {}
            }),
            loading: Loading::Always,
            parallel_safe: true,
            hint: "read the chat's current approved or draft plan in full".into(),
            guidelines: Vec::new(),
            ends_run: false,
            together: false,
        }
    }

    async fn run(&self, _: Value, _: &ToolContext<'_>) -> Result<ToolOutput, String> {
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

    #[test]
    fn a_plan_written_as_text_is_sent_back_once_to_be_submitted() {
        let (_folder, session) = session();
        let plan = Plan::new(&session, Some(AgentMode::Plan), false);
        let written = "# Compare tab: start blank\n\n## Summary\nThe page opens with no models chosen.\n\n## Changes\n- Drop the saved-pair fallback in `loadCatalog()`.\n- Drop the most-used fallback.\n- Compare only once both sides are chosen and differ.\n\n## Tests\n- A URL with a hidden model clears to blank with a notice.\n- A sync while blank fires nothing.\n- A pair of the same model is not a matchup.\n\n## Assumptions\n- The URL stays the only record of a matchup.";
        let note = plan.follow_up(written).expect("a written plan is sent back");
        assert!(note.text.contains("plan_mode_complete"));
        assert!(!note.tag.starts_with(NOTE_PREFIX), "never read as a contract");
        // A question, a short answer, or a proposed-plan block are left alone.
        assert!(plan.follow_up("Should the URL win over the saved pair, or the other way round?").is_none());
        assert!(plan.follow_up("Done reading; one question left.").is_none());
        assert!(plan.follow_up(&format!("<proposed_plan>\n{written}\n</proposed_plan>")).is_none());
        // Outside planning, nothing.
        let build = Plan::new(&session, Some(AgentMode::Build), false);
        assert!(build.follow_up(written).is_none());
    }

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
    fn planning_allows_reading_and_its_own_tools_and_nothing_else() {
        let (_folder, session) = session();
        let plan = Plan::new(&session, Some(AgentMode::Plan), false);
        for (name, safe) in [("read", true), ("grep", true), (ASK_USER_QUESTION, false), (TODO, false), (PLAN_MODE_COMPLETE, false), (READ_PLAN, true)] {
            assert_eq!(verdict(&plan, name, safe, json!({})), None, "{name}");
        }
        for name in MEMORY_TOOLS {
            assert_eq!(verdict(&plan, name, false, json!({})), None, "{name}");
        }
        assert_eq!(verdict(&plan, "edit", false, json!({})).unwrap(), "Plan mode blocks the mutating tool 'edit'.");
        // A tool nobody vouched for is refused, whatever it is.
        assert!(verdict(&plan, "deploy", false, json!({})).is_some());
        assert_eq!(verdict(&plan, "bash", false, json!({ "command": "git status" })), None);
        let refused = verdict(&plan, "bash", false, json!({ "command": "ls && rm -rf x" })).unwrap();
        assert_eq!(refused, "Plan mode only allows read-only shell commands (inspection, status, tests).\nBlocked command: rm -rf x");

        // Commands in the background pass the same test; stopping and waiting on them change
        // nothing in the project.
        assert_eq!(verdict(&plan, "bash", false, json!({ "command": "cargo test", "run_in_background": true })), None);
        assert!(verdict(&plan, WATCH, false, json!({ "command": "touch x" })).is_some());
        assert_eq!(verdict(&plan, WATCH, false, json!({ "command": "git log" })), None);
        assert_eq!(verdict(&plan, STOP_TASK, false, json!({ "id": "x" })), None);
        assert_eq!(verdict(&plan, WAIT_FOR_TASKS, false, json!({})), None);

        // Lifting the restrictions lifts only this check.
        let free = Plan::new(&session, Some(AgentMode::UltraPlan), true);
        assert_eq!(verdict(&free, "edit", false, json!({})), None);

        let build = Plan::new(&session, Some(AgentMode::Build), false);
        assert_eq!(verdict(&build, "edit", false, json!({})), None);
        assert_eq!(verdict(&build, READ_PLAN, true, json!({})), None);
        assert_eq!(verdict(&build, PLAN_MODE_COMPLETE, false, json!({})).unwrap(), ONLY_WHILE_PLANNING);
    }

    #[test]
    fn a_contract_is_owed_only_when_the_model_has_not_seen_the_current_one() {
        let (_folder, mut session) = session();
        let build = Plan::new(&session, Some(AgentMode::Build), false);
        assert!(build.notes(&session).is_empty(), "a chat that never planned is told nothing");

        let plan = Plan::new(&session, Some(AgentMode::Plan), false);
        let notes = plan.notes(&session);
        assert_eq!(notes[0].tag, "contract:plan");
        assert_eq!(notes[0].text, prompt::contract(Contract::Plan));
        session.push_note(notes[0].clone()).unwrap();
        assert!(plan.notes(&session).is_empty());

        // Plan to Ultra Plan, then back to Build.
        let ultra = Plan::new(&session, Some(AgentMode::UltraPlan), false);
        let notes = ultra.notes(&session);
        assert_eq!(notes[0].tag, "contract:ultraplan");
        session.push_note(notes[0].clone()).unwrap();
        let build = Plan::new(&session, Some(AgentMode::Build), false);
        let notes = build.notes(&session);
        assert_eq!(notes[0].text, prompt::contract(Contract::Normal));
        session.push_note(notes[0].clone()).unwrap();
        assert!(build.notes(&session).is_empty());

        // Editing the Plan prompt while a chat is already planning owes the updated contract once.
        let custom = Plan::new(&session, Some(AgentMode::Plan), false).with_prompts(Some("Custom plan rules.".into()), None);
        let notes = custom.notes(&session);
        assert_eq!(notes[0].tag, "contract:plan");
        assert_eq!(notes[0].text, "[WACKCODE PLAN MODE CONTRACT v1: PLAN]\nCustom plan rules.");
        session.push_note(notes[0].clone()).unwrap();
        assert!(custom.notes(&session).is_empty(), "unchanged custom contract is not re-sent");
        let revised = Plan::new(&session, Some(AgentMode::Plan), false).with_prompts(Some("Updated plan rules.".into()), None);
        let notes = revised.notes(&session);
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].text, "[WACKCODE PLAN MODE CONTRACT v1: PLAN]\nUpdated plan rules.");
    }

    #[tokio::test]
    async fn a_plan_is_submitted_kept_across_a_mode_switch_and_consumed_by_the_next_message() {
        let (_folder, mut session) = session();
        let plan = Plan::new(&session, Some(AgentMode::Plan), false);
        let context = ToolContext::detached("/tmp");
        let tools = plan.tools();
        let complete = &tools[1];

        assert_eq!(complete.run(json!({ "plan": "  " }), &context).await.unwrap_err(), "plan must not be empty");
        assert_eq!(complete.run(json!({}), &context).await.unwrap_err(), "plan must be a string");
        let result = complete.run(json!({ "plan": " # Fix it\n\n1. Do it " }), &context).await.unwrap().text;
        assert_eq!(result, "**Proposed Plan**\n\n# Fix it\n\n1. Do it");
        for (key, value) in plan.state_to_save() {
            session.set_state(&key, value).unwrap();
        }

        // The user switches to Build: the proposal is still there to approve.
        let build = Plan::new(&session, Some(AgentMode::Build), false);
        assert_eq!(
            build.state(),
            PlanState { mode: AgentMode::Build, plan: Some("# Fix it\n\n1. Do it".into()), ..PlanState::default() }
        );
        // Their next message approves it: `plan` moves to `approved` and survives follow-up turns.
        build.on_run_start();
        assert_eq!(build.state().plan, None);
        assert_eq!(build.state().approved.as_deref(), Some("# Fix it\n\n1. Do it"));
        assert_eq!(build.implementing().as_deref(), Some("# Fix it\n\n1. Do it"));
        assert_eq!(build.state_to_save()[0].1, json!({ "mode": "build", "approved": "# Fix it\n\n1. Do it" }));
        for (key, value) in build.state_to_save() {
            session.set_state(&key, value).unwrap();
        }

        // A follow-up Build run still sees the approved plan via `implementing`, `read_plan`, and `summary_sections`.
        let followup = Plan::new(&session, Some(AgentMode::Build), false);
        followup.on_run_start();
        assert_eq!(followup.implementing().as_deref(), Some("# Fix it\n\n1. Do it"));
        let read = &followup.tools()[2];
        assert_eq!(read.spec().name, READ_PLAN);
        assert_eq!(read.run(json!({}), &context).await.unwrap().text, "**Approved Plan**\n\n# Fix it\n\n1. Do it");
        let sections = followup.summary_sections();
        assert_eq!(sections.len(), 1);
        assert!(sections[0].starts_with("## Active plan\n"));
        assert!(sections[0].contains("“Fix it”"));
        assert!(sections[0].contains("`read_plan`"));

        let untouched = Plan::new(&Session::create(&_folder.path().join("other.jsonl"), _folder.path()).unwrap(), None, false);
        assert!(untouched.state_to_save().is_empty(), "a chat that never plans saves nothing");
        assert!(untouched.summary_sections().is_empty());
        assert_eq!(untouched.tools()[2].run(json!({}), &context).await.unwrap().text, "There is no saved plan in this chat yet.");
    }

    #[tokio::test]
    async fn plan_revisions_and_re_entering_plan_mode_keep_the_right_plan_readable() {
        let (_folder, mut session) = session();
        let context = ToolContext::detached("/tmp");

        // Submit Plan v1 in Plan mode.
        let plan = Plan::new(&session, Some(AgentMode::Plan), false);
        plan.tools()[1].run(json!({ "plan": "# Auth refactor\n\n1. Draft one" }), &context).await.unwrap();
        for (key, value) in plan.state_to_save() {
            session.set_state(&key, value).unwrap();
        }
        // While awaiting review, summary_sections advertises it as a proposed plan.
        assert!(plan.summary_sections()[0].starts_with("## Proposed plan\n"));
        assert!(plan.tools()[2].run(json!({}), &context).await.unwrap().text.starts_with("**Proposed Plan (awaiting user review)**"));

        // User sends feedback in Plan mode -> moves into `draft` and stays readable across multi-turn revision.
        let revise = Plan::new(&session, Some(AgentMode::Plan), false);
        revise.on_run_start();
        assert_eq!(revise.state().plan, None);
        assert_eq!(revise.state().draft.as_deref(), Some("# Auth refactor\n\n1. Draft one"));
        assert!(revise.summary_sections()[0].starts_with("## Plan draft\n"));
        assert!(revise.summary_sections()[0].contains("“Auth refactor”"));
        assert_eq!(
            revise.tools()[2].run(json!({}), &context).await.unwrap().text,
            "**Latest Submitted Plan Draft (revising in Plan mode)**\n\n# Auth refactor\n\n1. Draft one"
        );
        for (key, value) in revise.state_to_save() {
            session.set_state(&key, value).unwrap();
        }

        // Another turn in Plan mode (e.g. answering a question) preserves the draft.
        let revise_turn2 = Plan::new(&session, Some(AgentMode::Plan), false);
        revise_turn2.on_run_start();
        assert_eq!(revise_turn2.state().draft.as_deref(), Some("# Auth refactor\n\n1. Draft one"));

        // Submitting Plan v2 supersedes the draft; approving moves v2 to `approved`.
        revise_turn2.tools()[1].run(json!({ "plan": "# Auth refactor v2\n\n1. Final" }), &context).await.unwrap();
        assert_eq!(revise_turn2.state().draft, None);
        for (key, value) in revise_turn2.state_to_save() {
            session.set_state(&key, value).unwrap();
        }
        let approve = Plan::new(&session, Some(AgentMode::Build), false);
        approve.on_run_start();
        assert_eq!(approve.state().approved.as_deref(), Some("# Auth refactor v2\n\n1. Final"));
        for (key, value) in approve.state_to_save() {
            session.set_state(&key, value).unwrap();
        }

        // Later re-entering Plan mode for a new feature does not advertise the old approved plan
        // in compaction summaries, while explicit `read_plan` labels it as previously approved.
        let new_plan = Plan::new(&session, Some(AgentMode::Plan), false);
        new_plan.on_run_start();
        assert_eq!(new_plan.implementing(), None);
        assert!(new_plan.summary_sections().is_empty());
        assert_eq!(
            new_plan.tools()[2].run(json!({}), &context).await.unwrap().text,
            "**Previously Approved Plan** (from before re-entering Plan mode)\n\n# Auth refactor v2\n\n1. Final"
        );
    }

    #[test]
    fn plan_title_reads_heading_or_first_line_and_caps_length() {
        assert_eq!(plan_title("# Add read_plan\n\nDetails").as_deref(), Some("Add read_plan"));
        assert_eq!(plan_title("\n\n## Second heading\nBody").as_deref(), Some("Second heading"));
        assert_eq!(plan_title("---\nPlain opening line\nMore").as_deref(), Some("Plain opening line"));
        assert_eq!(plan_title("   \n---\n").as_deref(), None);
        let long = format!("# {}", "a".repeat(150));
        let title = plan_title(&long).unwrap();
        assert!(title.ends_with('…'));
        assert_eq!(title.chars().count(), 121);
    }

    #[tokio::test]
    async fn the_agent_can_enter_planning_but_not_leave_it() {
        let (_folder, session) = session();
        let plan = Plan::new(&session, Some(AgentMode::Build), false);
        let context = ToolContext::detached("/tmp");
        let tools = plan.tools();
        let enter = &tools[0];
        assert!(enter.run(json!({}), &context).await.unwrap().text.starts_with("Plan mode is now active."));
        assert_eq!(plan.mode(), AgentMode::Plan);
        assert!(enter.run(json!({ "mode": "ultraplan" }), &context).await.unwrap().text.starts_with("Ultra Plan mode is now active."));
        assert!(enter.run(json!({ "mode": "ultraplan" }), &context).await.unwrap().text.starts_with("Ultra Plan mode is already active."));
        let refused = enter.run(json!({ "mode": "build" }), &context).await.unwrap_err();
        assert_eq!(refused, "Planning mode must be plan or ultraplan; only the user can switch back to Build.");
        assert_eq!(plan.mode(), AgentMode::UltraPlan);
    }

    #[test]
    fn a_prose_plan_is_accepted_and_a_broken_one_reported() {
        let (_folder, session) = session();
        let plan = Plan::new(&session, Some(AgentMode::Plan), false);
        assert_eq!(plan.on_run_end("<proposed_plan>\nDo it\n</proposed_plan>"), None);
        assert_eq!(plan.state().plan.as_deref(), Some("Do it"));
        assert!(plan.on_run_end("<proposed_plan>\nnever closed").unwrap().contains("closing tag"));
        let build = Plan::new(&session, Some(AgentMode::Build), false);
        assert_eq!(build.on_run_end("<proposed_plan>\nDo it\n</proposed_plan>"), None);
        assert_eq!(build.state().plan, None);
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

        let restricted = Plan::new(&session, Some(AgentMode::Plan), false);
        let before = request.clone();
        restricted.before_request(&mut request);
        assert_eq!(request, before);

        // Unrestricted access also sits right after a user-customised Plan contract.
        let custom = Plan::new(&session, Some(AgentMode::Plan), true).with_prompts(Some("Custom plan rules.".into()), None);
        let mut custom_request = Request {
            model: "m".into(),
            system: Vec::new(),
            messages: vec![
                Message::user("earlier"),
                Message::user("[WACKCODE PLAN MODE CONTRACT v1: PLAN]\nCustom plan rules."),
                Message::user("Plan the fix"),
            ],
            tools: Vec::new(),
            max_output_tokens: None,
            output_limit: None,
            effort: None,
            session_id: None,
        };
        custom.before_request(&mut custom_request);
        let custom_texts: Vec<String> = custom_request.messages.iter().map(Message::text).collect();
        assert_eq!(custom_texts[2], prompt::UNRESTRICTED_ACCESS);
        assert_eq!(custom_texts[3], "Plan the fix");
    }
}
