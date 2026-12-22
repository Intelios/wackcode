//! The app's own data: where it lives, the provider connections, projects and chats.
//!
//! `state.json` describes a connection (name, address, models); its key is in `secrets.json`
//! under the connection's id. A key is read to build the provider that sends requests, and, only
//! when the user asks to see it in Settings › Providers, by `Store::reveal_connection_key`.
//!
//! ChatGPT uses a separate registration in the same private file. Only the account label and
//! status reach the provider editor. Its provider gets a handle to the renewable session.
//!
//! A Code chat can also have no project: it works in its private `workspaces/<chat>/` until the
//! user adopts the folder the model is building in, which registers it as a project and re-roots
//! the session. Like a Chat chat's scratchpad, a workspace is private app data, never the user's
//! files.
//!
//! A chat's conversation is its session file (`sessions/<file>`); `state.json` holds only what
//! the sidebar needs to list it. Every change is saved at once, written whole to a temp file,
//! fsynced, backed up as `state.json.bak`, renamed into place, and its directory fsynced, so a
//! crash or power loss leaves a valid file (or its backup), never a half-written one.

#[path = "chatgpt/mod.rs"]
pub mod chatgpt;

use std::{
    fs,
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use wack_agent::AgentMode;
use wack_llm::{Effort, HttpProvider, WireFormat};

use crate::{
    appearance::{Appearance, Backdrop},
    secrets::SecretStore,
    usage::{RunRecorder, UsageWriter, root_for},
};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Model {
    /// What requests name the model by.
    pub id: String,
    /// What the app calls it ("GLM 5.3" for `z-ai/glm-5.3`), if the user gave it a name, as
    /// version 2's Display name. Requests never see it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The model's context size in tokens, if the user gave one. It decides when chats compact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// The reasoning efforts the model's endpoint accepts (Settings › Providers, as version 2's
    /// "Supported efforts"). None listed means it does not reason, so it only has Off: models
    /// saved before the list existed load that way until the user picks theirs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub efforts: Vec<Reasoning>,
    /// The model reads pictures, so tools' screenshots are sent to it. Most current models do,
    /// so models saved before the flag existed load as accepting them; a text-only model is
    /// sent a line in each result saying its pictures were left out instead.
    #[serde(default = "on", skip_serializing_if = "is_on")]
    pub accepts_images: bool,
    /// The most the model writes in one reply, in tokens, if known (often from the model
    /// catalogue). A ceiling on what a request asks for, never asked for on its own: it keeps
    /// Anthropic's default cap within reach of a model that writes less.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output: Option<u64>,
    /// Optional per-model wire-format override for multi-API gateways (e.g. a Gemini or Claude
    /// model hosted on an OpenAI-compatible gateway). `None` inherits the connection's format.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<WireFormat>,
}

/// What switching a model's Reasoning on starts it with, as version 2 did; also what the
/// catalogue gives a model that reasons when it doesn't list the efforts.
pub const DEFAULT_EFFORTS: [Reasoning; 4] = [Reasoning::Off, Reasoning::Low, Reasoning::Medium, Reasoning::High];

impl Model {
    /// A model that does not reason, as a new model row starts.
    pub fn new(id: impl Into<String>, context_window: Option<u64>) -> Self {
        Self { id: id.into(), name: None, context_window, efforts: Vec::new(), accepts_images: true, max_output: None, format: None }
    }

    /// The wire format requests for this model speak: its own override, else the connection's.
    pub fn effective_format(&self, connection: &Connection) -> WireFormat {
        self.format.unwrap_or(connection.format)
    }

    /// What the app shows for the model: its name, or the last part of its id
    /// (`claude-sonnet-5.5` for `anthropic/claude-sonnet-5.5`).
    pub fn label(&self) -> &str {
        match self.name.as_deref().map(str::trim) {
            Some(name) if !name.is_empty() => name,
            _ => self.id.rsplit('/').next().unwrap_or(&self.id),
        }
    }

    /// The model's output ceiling for a request, when known.
    pub fn output_limit(&self) -> Option<u32> {
        self.max_output.map(|tokens| u32::try_from(tokens).unwrap_or(u32::MAX))
    }

    /// The efforts the model accepts, low to high, never Ultra. Without a list, only Off.
    pub fn levels(&self) -> Vec<Reasoning> {
        let mut levels: Vec<Reasoning> = self.efforts.iter().copied().filter(|level| !level.is_ultra()).collect();
        levels.sort();
        levels.dedup();
        if levels.is_empty() {
            levels.push(Reasoning::Off);
        }
        levels
    }

    /// It can reason at all: it lists an effort above Off.
    pub fn reasons(&self) -> bool {
        self.levels().iter().any(|level| *level != Reasoning::Off)
    }

    /// What a chat may choose for this model: its levels, then Ultra whenever it can reason.
    pub fn choices(&self) -> Vec<Reasoning> {
        let mut choices = self.levels();
        if self.reasons() {
            choices.push(Reasoning::Ultra);
        }
        choices
    }

    /// The effort a chat runs with: `wanted` when the model offers it, else Medium when it lists
    /// Medium, else its lowest level (version 2's rule).
    pub fn pick(&self, wanted: Option<Reasoning>) -> Reasoning {
        let choices = self.choices();
        match wanted {
            Some(wanted) if choices.contains(&wanted) => wanted,
            _ if choices.contains(&Reasoning::Medium) => Reasoning::Medium,
            _ => choices[0],
        }
    }

    /// What is sent to the provider for `level`. Off sends no reasoning setting at all; Ultra
    /// sends the model's highest level.
    pub fn effort_for(&self, level: Reasoning) -> Option<Effort> {
        let level = if level.is_ultra() { self.levels().last().copied().unwrap_or(Reasoning::Off) } else { level };
        level.effort()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Connection {
    /// Absent for API-key and keyless local connections.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chatgpt: Option<chatgpt::Config>,
    pub id: String,
    pub name: String,
    pub format: WireFormat,
    pub base_url: String,
    pub models: Vec<Model>,
    /// Switched on in Settings › Providers. An off connection keeps its key and models but is
    /// left out of the model menu and never resolved: a chat that chose it cannot run until
    /// another model is picked or the connection is switched back on. Files saved before the
    /// switch existed load as on.
    #[serde(default = "on", skip_serializing_if = "is_on")]
    pub enabled: bool,
}

fn on() -> bool {
    true
}

fn is_on(enabled: &bool) -> bool {
    *enabled
}

pub struct NewConnection {
    pub name: String,
    pub format: WireFormat,
    pub base_url: String,
    pub models: Vec<Model>,
}

/// Which project-level shell command is configured or running.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CommandKind {
    Build,
    Run,
}

impl CommandKind {
    pub fn name(self) -> &'static str {
        match self {
            CommandKind::Build => "build",
            CommandKind::Run => "run",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            CommandKind::Build => "Build",
            CommandKind::Run => "Run",
        }
    }
}

/// A folder the user works in.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Project {
    pub id: String,
    pub path: PathBuf,
    /// The folder's name, shown in the sidebar.
    pub name: String,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub build_command: Option<String>,
    #[serde(default)]
    pub run_command: Option<String>,
}

impl Project {
    pub fn command(&self, kind: CommandKind) -> Option<&str> {
        match kind {
            CommandKind::Build => self.build_command.as_deref(),
            CommandKind::Run => self.run_command.as_deref(),
        }
    }
}

/// How hard the model should think: one of the provider's own effort levels, or Ultra.
///
/// Off sends no reasoning setting at all. Ultra is WackCode's, never a provider's: it sends the
/// model's highest level and adds an instruction to the system prompt. It is kept out of
/// `wack_llm::Effort` so no wire format can ever send it. The order is low to high.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Reasoning {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
    Ultra,
}

impl Reasoning {
    /// Every level a model can list, low to high (Ultra is offered on top, never listed).
    pub const LEVELS: [Reasoning; 7] =
        [Self::Off, Self::Minimal, Self::Low, Self::Medium, Self::High, Self::Xhigh, Self::Max];

    /// The effort the provider is asked for; `None` for Off. Each wire format lowers it to what
    /// it supports. Ultra alone asks for Max: [`Model::effort_for`] gives the model's highest.
    pub fn effort(self) -> Option<Effort> {
        Some(match self {
            Self::Off => return None,
            Self::Minimal => Effort::Minimal,
            Self::Low => Effort::Low,
            Self::Medium => Effort::Medium,
            Self::High => Effort::High,
            Self::Xhigh => Effort::Xhigh,
            Self::Max | Self::Ultra => Effort::Max,
        })
    }

    pub fn is_ultra(self) -> bool {
        self == Self::Ultra
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Minimal => "Minimal",
            Self::Low => "Low",
            Self::Medium => "Medium",
            Self::High => "High",
            Self::Xhigh => "Xhigh",
            Self::Max => "Max",
            Self::Ultra => "Ultra",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "off" => Some(Self::Off),
            "ultra" => Some(Self::Ultra),
            _ => Some(match Effort::parse(text)? {
                Effort::Minimal => Self::Minimal,
                Effort::Low => Self::Low,
                Effort::Medium => Self::Medium,
                Effort::High => Self::High,
                Effort::Xhigh => Self::Xhigh,
                Effort::Max => Self::Max,
            }),
        }
    }
}

/// Which model a chat talks to. Any part may be missing: the defaults fill it in.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelChoice {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Reasoning>,
}

/// Which suggested task on which chat a new chat was started from. The origin chat's card
/// reads it back to say "Opened in …"; a chat the user deleted simply isn't there, which
/// re-opens the card.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SuggestionOrigin {
    /// The chat whose transcript holds the suggestion card.
    pub chat: String,
    /// The `suggest_task` tool-call id, which is the suggestion's identity.
    pub suggestion: String,
}

/// Which area a chat belongs to, fixed when it is made. A Code chat works in a project's
/// folder with the coding agent; a Chat chat has no project, only its own scratchpad
/// (`v3/scratch/<chat>/`), a general persona and a smaller set of tools (`run.rs`). Also the
/// area the window shows ([`Ui::area`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatKind {
    #[default]
    Code,
    Chat,
}

impl ChatKind {
    /// How the usage ledger spells it (`mode`), as version 2 did.
    pub fn ledger_mode(self) -> &'static str {
        match self {
            ChatKind::Code => "code",
            ChatKind::Chat => "chat",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Chat {
    pub id: String,
    /// Code or Chat. Chats saved before the Chat area load as Code.
    #[serde(default, skip_serializing_if = "is_code")]
    pub kind: ChatKind,
    /// The project's id. Never set for a Chat chat; unset for a Code chat with no project,
    /// which works in its own workspace (`Store::workspace_folder`) until it adopts a folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub title: String,
    /// The session file's name inside the sessions folder.
    pub session: String,
    /// Milliseconds since 1970.
    pub created: u64,
    pub updated: u64,
    #[serde(default)]
    pub choice: ModelChoice,
    /// Build, Plan or Ultra Plan. This is the truth between runs; the session file records only
    /// what the model has been told so far.
    #[serde(default)]
    pub mode: AgentMode,
    /// The chat's Team crew: while it is set, the chat's model leads and the crew does most of
    /// the reading and typing (`wack_agent::agents::team`). Code chats only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<ModelChoice>,
    /// Where the chat's panes are, as the UI wrote it. The engine keeps it without reading it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<serde_json::Value>,
    /// The chat's browser tabs (address, title, who opened them), as the UI wrote them. The
    /// engine keeps it without reading it. Sign-ins are not here: they live in the browser's
    /// profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_tabs: Option<serde_json::Value>,
    /// Suggested-task ids the user dismissed in this chat. Card state only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dismissed_suggestions: Vec<String>,
    /// The suggested task this chat was started from, if any (`suggestion.rs`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<SuggestionOrigin>,
    /// When the user archived the chat (milliseconds since 1970). An archived chat leaves its
    /// list for the area's Archived view and takes no new messages until it is unarchived.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived: Option<u64>,
}

fn is_code(kind: &ChatKind) -> bool {
    *kind == ChatKind::Code
}

impl Chat {
    pub fn is_chat_area(&self) -> bool {
        self.kind == ChatKind::Chat
    }

    pub fn is_archived(&self) -> bool {
        self.archived.is_some()
    }
}

/// The main window's last normal-mode geometry in logical points, relative to its display's
/// top-left corner (`wack_ui::window_state` records, restores and clamps it against live
/// monitors). Absent until the user moves or resizes the window.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowState {
    pub width: f32,
    pub height: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y: Option<f32>,
    /// Persistent UUID of the display the window was on, so a window left on a second monitor
    /// returns to that monitor even if displays are rearranged, and pulls onto a connected
    /// monitor if it was unplugged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<String>,
}

/// How the window was left. The window itself opens on a fresh new chat, as version 2 did, so
/// only what is not about a chat is kept: the sidebar's side, the project that new chat is in,
/// the area, and the window's size and position.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Ui {
    #[serde(default)]
    pub sidebar_hidden: bool,
    /// The project the user was last in, so the new chat on launch is in it. Opening Settings
    /// leaves it as it was; a project that no longer exists falls back to the first one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_project: Option<String>,
    /// The area the window was left in (Code or Chat); launch opens in it.
    #[serde(default, skip_serializing_if = "is_code")]
    pub area: ChatKind,
    /// The window's last normal-mode geometry, restored on launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowState>,
}

#[derive(Default, Serialize, Deserialize)]
struct State {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    chatgpt_host: Option<String>,
    #[serde(default)]
    connections: Vec<Connection>,
    #[serde(default)]
    projects: Vec<Project>,
    #[serde(default)]
    chats: Vec<Chat>,
    /// The last model the user picked; new chats start with it.
    #[serde(default)]
    defaults: ModelChoice,
    /// The last model the user picked in the Chat area. Until there is one, Chat starts from
    /// Code's choice, as version 2 did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    chat_defaults: Option<ModelChoice>,
    #[serde(default)]
    ui: Ui,
    #[serde(default)]
    appearance: Appearance,
    /// Settings › Tools: Plan and Ultra Plan may change things. Off unless the user lifts it.
    #[serde(default)]
    planning_unrestricted: bool,
    /// Settings › Providers: automatically retry transient errors (gateway timeouts, rate limits,
    /// dropped connections) with progressive backoff. On by default.
    #[serde(default)]
    retries: RetryConfig,
    /// Settings › Memory's switches.
    #[serde(default)]
    pub(crate) memory: crate::memory::MemoryConfig,
    /// Settings › Providers › Automatic titles.
    #[serde(default)]
    auto_title: crate::title::AutoTitleConfig,
    /// Settings › Sub-agents › Step summaries.
    #[serde(default)]
    step_summary: crate::step_summary::StepSummaryConfig,
    #[serde(default)]
    autocomplete: crate::autocomplete::Config,
    /// Settings › Skills' and Settings › Commands' switches.
    #[serde(default)]
    skills: crate::skills::SkillsConfig,
    /// Settings › Integrations: TokenTrail's ledger. Recording is the default, and files saved
    /// before the switch existed load as on.
    #[serde(default = "recording_on")]
    record_usage: bool,
    /// Settings › Web.
    #[serde(default)]
    web: crate::web::WebConfig,
    /// Settings › MCP servers.
    #[serde(default)]
    mcp: crate::mcp::McpConfig,
    /// Settings › Sub-agents.
    #[serde(default)]
    agents: crate::agents::AgentsConfig,
    /// Settings › Git.
    #[serde(default)]
    git: crate::git::GitConfig,
    /// Settings › Prompts.
    #[serde(default, skip_serializing_if = "crate::prompts::PromptConfig::is_empty")]
    pub(crate) prompts: crate::prompts::PromptConfig,
    /// Settings › Browser.
    #[serde(default)]
    browser: BrowserConfig,
    /// Settings › Computer use.
    #[serde(default)]
    computer: crate::computer::ComputerConfig,
    /// Hidden Settings › Developer & floating overlay preferences.
    #[serde(default, skip_serializing_if = "crate::diagnostics::DeveloperConfig::is_default")]
    developer: crate::diagnostics::DeveloperConfig,
    /// Settings › Tools: optional Cargo Cleaner side panel and its saved scan folders.
    #[serde(default, skip_serializing_if = "crate::cargo_cleaner::CargoCleanerConfig::is_default")]
    cargo_cleaner: crate::cargo_cleaner::CargoCleanerConfig,
}

/// Settings › Browser.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowserConfig {
    /// The Browser pane opens when the agent (or a sub-agent) opens a tab.
    pub agent_opens_pane: bool,
    /// The size new tabs open at. Tabs already open keep theirs. Desktop by default, a
    /// landscape page scaled into the pane (the owner's call, 2026-11-27): "Fit the pane" laid a
    /// narrow pane's page out as a phone's. Saved under a new key so settings written while Fit
    /// was the default take the new one.
    #[serde(rename = "new_tab_size")]
    pub default_viewport: wack_browser::Viewport,
}

impl Default for BrowserConfig {
    fn default() -> Self {
        Self { agent_opens_pane: true, default_viewport: wack_browser::Viewport::Desktop }
    }
}

/// Settings › Providers: automatic retry policy for transient provider/gateway failures.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct RetryConfig {
    #[serde(default = "on")]
    auto_retry: bool,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self { auto_retry: true }
    }
}

fn recording_on() -> bool {
    true
}

/// Shown wherever the user tries to make a chat whose model is gone do model work.
pub const MODEL_MISSING_MESSAGE: &str =
    "This chat's model is no longer configured. Pick another to continue.";

/// A connection and model resolved from a [`ModelChoice`], ready to build a run.
#[derive(Clone, Debug, PartialEq)]
pub struct Resolved {
    pub connection: Connection,
    pub model: Model,
    /// Always one of the model's choices ([`Model::pick`]).
    pub effort: Reasoning,
}

impl Resolved {
    /// The concrete choice this resolution names, so a chat keeps the exact connection, model
    /// and effort it started with even if defaults change later.
    pub fn choice(&self) -> ModelChoice {
        ModelChoice {
            connection: Some(self.connection.id.clone()),
            model: Some(self.model.id.clone()),
            effort: Some(self.effort),
        }
    }
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|time| time.as_millis() as u64)
        .unwrap_or(0)
}

/// An id that sorts by creation time and never repeats within one process, even for two ids
/// made in the same nanosecond.
pub(crate) fn new_id(prefix: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static LAST: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|time| time.as_nanos() as u64)
        .unwrap_or(0);
    let previous = LAST
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |last| {
            Some(stamp.max(last + 1))
        })
        .unwrap_or(0);
    format!("{prefix}-{:x}", stamp.max(previous + 1))
}

/// A chat's title from its first message: the first line, cut at a word near 60 characters.
pub fn title_from(prompt: &str) -> String {
    let line = prompt
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("New chat");
    if line.chars().count() <= 60 {
        return line.to_string();
    }
    let cut: String = line.chars().take(60).collect();
    let at = cut.rfind(' ').filter(|at| *at > 30).unwrap_or(cut.len());
    format!("{}…", cut[..at].trim_end_matches([',', '.', ':', ';', ' ']))
}

/// `folder`'s `app.lock`, flocked with `kind` without waiting: `None` when someone else holds a
/// lock that conflicts. The lock lasts as long as the returned file is open.
fn lock_file(folder: &Path, kind: libc::c_int) -> Result<Option<fs::File>, std::io::Error> {
    use std::os::fd::AsRawFd;
    let file = fs::OpenOptions::new().create(true).truncate(false).write(true).open(folder.join("app.lock"))?;
    // SAFETY: `file` owns the descriptor for the whole call.
    if unsafe { libc::flock(file.as_raw_fd(), kind | libc::LOCK_NB) } == 0 {
        return Ok(Some(file));
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::EWOULDBLOCK) { Ok(None) } else { Err(error) }
}

/// Writes `bytes` to a sibling temp file, fsyncs it, optionally keeps the existing file as
/// `<name>.bak`, atomically renames the temp file into place, and fsyncs the parent directory.
pub(crate) fn write_durable(path: &Path, bytes: &[u8], mode: Option<u32>, keep_backup: bool) -> std::io::Result<()> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing file name"))?;
    let temporary = path.with_file_name(format!("{name}.tmp"));
    let _ = fs::remove_file(&temporary);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    if let Some(mode) = mode {
        options.mode(mode);
    }
    let write_result = options.open(&temporary).and_then(|mut file| {
        file.write_all(bytes)?;
        file.sync_all()
    });
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    if keep_backup && path.exists() {
        let backup = path.with_file_name(format!("{name}.bak"));
        let backup_tmp = path.with_file_name(format!("{name}.bak.tmp"));
        let _ = fs::remove_file(&backup_tmp);
        if fs::hard_link(path, &backup_tmp).is_err() {
            let previous = fs::read(path)?;
            let mut bak_options = fs::OpenOptions::new();
            bak_options.write(true).create_new(true);
            if let Some(mode) = mode {
                bak_options.mode(mode);
            }
            let copy_result = bak_options.open(&backup_tmp).and_then(|mut file| {
                file.write_all(&previous)?;
                file.sync_all()
            });
            if let Err(error) = copy_result {
                let _ = fs::remove_file(&backup_tmp);
                let _ = fs::remove_file(&temporary);
                return Err(error);
            }
        }
        if let Err(error) = fs::rename(&backup_tmp, &backup) {
            let _ = fs::remove_file(&backup_tmp);
            let _ = fs::remove_file(&temporary);
            return Err(error);
        }
        if let Some(mode) = mode {
            let _ = fs::set_permissions(&backup, fs::Permissions::from_mode(mode));
        }
    }
    if let Err(error) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    if let Some(parent) = path.parent() {
        sync_dir(parent)?;
    }
    Ok(())
}

pub(crate) fn sync_dir(dir: &Path) -> std::io::Result<()> {
    fs::File::open(dir)?.sync_all()
}

/// Moves a damaged file aside to `<name>.damaged-<stamp>`, preserving permissions if requested.
pub(crate) fn quarantine_file(path: &Path, stamp: u64, mode: Option<u32>) -> std::io::Result<PathBuf> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing file name"))?;
    let mut dest = path.with_file_name(format!("{name}.damaged-{stamp}"));
    let mut suffix = 1u32;
    while dest.exists() {
        dest = path.with_file_name(format!("{name}.damaged-{stamp}-{suffix}"));
        suffix += 1;
    }
    if let Some(mode) = mode {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
    }
    fs::rename(path, &dest)?;
    if let Some(mode) = mode {
        let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(mode));
    }
    Ok(dest)
}

/// What failed to parse when [`Store::open`] refused a data folder, and how many saved chat
/// sessions on disk can be re-adopted by [`Store::recover_fresh`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StoreDamage {
    pub state: bool,
    pub secrets: bool,
    pub sessions: usize,
}

/// What [`Store::recover_fresh`] reset and re-adopted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecoverySummary {
    pub state_reset: bool,
    pub secrets_reset: bool,
    pub chats: usize,
    pub projects: usize,
}

/// What [`Store::add_projects`] made of the picked folders: the project each openable folder
/// came to (new or already listed), in pick order, and a sentence for each folder that could not
/// be opened.
#[derive(Clone, Debug, PartialEq)]
pub struct AddProjectsSummary {
    pub projects: Vec<Project>,
    pub failures: Vec<String>,
}

enum StateRead {
    Ok(Box<State>, Vec<u8>),
    ParseError(String),
    IoError(String),
}

fn read_state_file(path: &Path) -> StateRead {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) => return StateRead::IoError(format!("Could not read WackCode's settings: {error}")),
    };
    match serde_json::from_slice::<State>(&bytes) {
        Ok(state) => StateRead::Ok(Box::new(state), bytes),
        Err(error) => StateRead::ParseError(format!("WackCode's settings file is damaged: {error}")),
    }
}

fn load_state_with_backup(folder: &Path) -> Result<State, String> {
    let path = folder.join("state.json");
    let backup = folder.join("state.json.bak");
    if path.exists() {
        match read_state_file(&path) {
            StateRead::Ok(state, _) => Ok(*state),
            StateRead::IoError(error) => Err(error),
            StateRead::ParseError(error) => {
                if backup.exists() {
                    match read_state_file(&backup) {
                        StateRead::Ok(state, raw) => {
                            // Heal the primary file without overwriting the valid backup.
                            let _ = write_durable(&path, &raw, None, false);
                            Ok(*state)
                        }
                        StateRead::IoError(bak_error) => Err(bak_error),
                        StateRead::ParseError(_) => Err(error),
                    }
                } else {
                    Err(error)
                }
            }
        }
    } else if backup.exists() {
        match read_state_file(&backup) {
            StateRead::Ok(state, raw) => {
                let _ = write_durable(&path, &raw, None, false);
                Ok(*state)
            }
            StateRead::IoError(error) => Err(error),
            StateRead::ParseError(error) => Err(error),
        }
    } else {
        Ok(State::default())
    }
}

fn is_state_damaged(folder: &Path) -> bool {
    let path = folder.join("state.json");
    let backup = folder.join("state.json.bak");
    if path.exists() {
        match read_state_file(&path) {
            StateRead::Ok(_, _) | StateRead::IoError(_) => false,
            StateRead::ParseError(_) => {
                !backup.exists() || matches!(read_state_file(&backup), StateRead::ParseError(_))
            }
        }
    } else if backup.exists() {
        matches!(read_state_file(&backup), StateRead::ParseError(_))
    } else {
        false
    }
}

fn session_files(folder: &Path) -> Vec<(String, String, PathBuf)> {
    let sessions_dir = folder.join("sessions");
    let Ok(entries) = fs::read_dir(&sessions_dir) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
            continue;
        }
        let (Some(stem), Some(file_name)) = (
            path.file_stem().and_then(|s| s.to_str()),
            path.file_name().and_then(|s| s.to_str()),
        ) else {
            continue;
        };
        if stem.is_empty() {
            continue;
        }
        found.push((stem.to_string(), file_name.to_string(), path));
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
}

fn is_in_scratch(folder: &Path, cwd: &Path) -> bool {
    is_under(folder, cwd, "scratch")
}

/// Whether `cwd` is inside the data folder's `scratch` or `workspaces` area, with macOS's
/// `/var` vs `/private/var` prefixes and a possibly-removed leaf accounted for.
fn is_under(folder: &Path, cwd: &Path, area: &str) -> bool {
    let root = folder.join(area);
    if cwd.starts_with(&root) {
        return true;
    }
    if let (Ok(canon_root), Ok(canon_cwd)) = (root.canonicalize(), cwd.canonicalize())
        && canon_cwd.starts_with(&canon_root)
    {
        return true;
    }
    // If the area's folder was removed, canonicalizing `folder` still catches macOS
    // `/var` vs `/private/var` prefixes.
    if let Ok(canon_folder) = folder.canonicalize()
        && cwd.starts_with(canon_folder.join(area))
    {
        return true;
    }
    false
}

fn readopt_sessions(folder: &Path, state: &mut State) -> (usize, usize) {
    let mut adopted = Vec::new();
    for (id, file_name, path) in session_files(folder) {
        let Ok(summary) = wack_agent::session::summarize(&path) else {
            continue;
        };
        let (kind, project) = if is_in_scratch(folder, &summary.cwd) {
            (ChatKind::Chat, None)
        } else if is_under(folder, &summary.cwd, "workspaces") {
            // A no-project chat's session names its workspace; adoption re-roots it, so anything
            // still in a workspace never had a project.
            (ChatKind::Code, None)
        } else {
            let project_path = summary.cwd.canonicalize().unwrap_or_else(|_| summary.cwd.clone());
            let project_id = match state.projects.iter().find(|project| project.path == project_path) {
                Some(existing) => existing.id.clone(),
                None => {
                    let name = project_path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .filter(|name| !name.is_empty())
                        .unwrap_or_else(|| project_path.display().to_string());
                    let project = Project {
                        id: new_id("project"),
                        path: project_path,
                        name,
                        pinned: false,
                        build_command: None,
                        run_command: None,
                    };
                    let id = project.id.clone();
                    state.projects.push(project);
                    id
                }
            };
            (ChatKind::Code, Some(project_id))
        };
        let title = summary
            .first_prompt
            .as_deref()
            .map(title_from)
            .unwrap_or_else(|| "Recovered chat".to_string());
        let created = if summary.created_ms > 0 { summary.created_ms } else { now_millis() };
        let updated = summary.updated_ms.max(created);
        adopted.push(Chat {
            id,
            kind,
            project,
            title,
            session: file_name,
            created,
            updated,
            choice: ModelChoice::default(),
            mode: AgentMode::Build,
            team: None,
            layout: None,
            browser_tabs: None,
            dismissed_suggestions: Vec::new(),
            origin: None,
            archived: None,
        });
    }
    adopted.sort_by(|a, b| a.created.cmp(&b.created).then_with(|| a.id.cmp(&b.id)));
    let chats = adopted.len();
    state.chats = adopted;
    // Order projects by their most recently updated chat, then name, so the sidebar is predictable.
    state.projects.sort_by(|a, b| {
        let a_latest = state.chats.iter().filter(|c| c.project.as_deref() == Some(&a.id)).map(|c| c.updated).max().unwrap_or(0);
        let b_latest = state.chats.iter().filter(|c| c.project.as_deref() == Some(&b.id)).map(|c| c.updated).max().unwrap_or(0);
        b_latest.cmp(&a_latest).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    let projects = state.projects.len();
    if let Some(first) = state.projects.first() {
        state.ui.last_project = Some(first.id.clone());
    } else if state.chats.iter().any(|chat| chat.is_chat_area()) {
        state.ui.area = ChatKind::Chat;
    }
    (chats, projects)
}

pub struct Store {
    folder: PathBuf,
    state: State,
    secrets: SecretStore,
    web_usage: std::sync::Arc<crate::web_usage::WebUsage>,
    /// The usage ledger's writer, shared by every run and the title requests.
    usage: std::sync::Arc<UsageWriter>,
    /// Stands in for `$HOME` where skill folders are looked for, in tests.
    home: Option<PathBuf>,
    /// The app's hold on `app.lock` while it has this folder open ([`Store::claim_for_app`]).
    app_lock: Option<fs::File>,
}

impl Store {
    /// Version 3's folder inside the app's data folder. A debug build uses the dev app's folder,
    /// so nothing under development can touch the data of the installed app.
    pub fn default_folder() -> Result<PathBuf, String> {
        let home = std::env::var_os("HOME").ok_or("Could not find your home folder.")?;
        let app = if cfg!(debug_assertions) {
            "com.wackcode.desktop.dev"
        } else {
            "com.wackcode.desktop"
        };
        Ok(Path::new(&home)
            .join("Library/Application Support")
            .join(app)
            .join("v3"))
    }

    pub fn open(folder: &Path) -> Result<Self, String> {
        crate::diagnostics::install_session_io_observer();
        fs::create_dir_all(folder)
            .map_err(|error| format!("Could not create WackCode's data folder: {error}"))?;
        let _ = fs::set_permissions(folder, fs::Permissions::from_mode(0o700));
        let state = load_state_with_backup(folder)?;
        let mut store = Self {
            folder: folder.to_path_buf(),
            usage: std::sync::Arc::new(UsageWriter::new(&root_for(folder), state.record_usage)),
            state,
            secrets: SecretStore::load(folder)?,
            web_usage: std::sync::Arc::new(crate::web_usage::WebUsage::load(folder)),
            home: None,
            app_lock: None,
        };
        store.load_chatgpt();
        store.tend_pictures();
        Ok(store)
    }

    /// Reports whether `folder` failed to open because `state.json` and/or `secrets.json` (and
    /// their backups) could not be parsed, along with how many `sessions/*.jsonl` files can be
    /// re-adopted if `state.json` is reset. Returns `None` when neither file has a parse error.
    pub fn inspect_damage(folder: &Path) -> Option<StoreDamage> {
        let state = is_state_damaged(folder);
        let secrets = SecretStore::is_damaged(folder);
        if !state && !secrets {
            return None;
        }
        let sessions = if state {
            session_files(folder)
                .into_iter()
                .filter(|(_, _, path)| wack_agent::session::summarize(path).is_ok())
                .count()
        } else {
            0
        };
        Some(StoreDamage { state, secrets, sessions })
    }

    /// Recovers a data folder whose `state.json` and/or `secrets.json` could not be parsed:
    /// moves the damaged file(s) aside as `*.damaged-<timestamp>`, keeps any intact file as-is,
    /// re-adopts every valid `sessions/*.jsonl` when `state.json` is reset, and saves durably.
    pub fn recover_fresh(folder: &Path) -> Result<(Self, RecoverySummary), String> {
        crate::diagnostics::install_session_io_observer();
        fs::create_dir_all(folder)
            .map_err(|error| format!("Could not create WackCode's data folder: {error}"))?;
        let _ = fs::set_permissions(folder, fs::Permissions::from_mode(0o700));
        let state_reset = is_state_damaged(folder);
        let secrets_reset = SecretStore::is_damaged(folder);
        let stamp = now_millis();

        let (state, chats, projects) = if state_reset {
            let failed = |error: std::io::Error| format!("Could not reset WackCode's settings: {error}");
            let path = folder.join("state.json");
            let backup = folder.join("state.json.bak");
            if path.exists() {
                quarantine_file(&path, stamp, None).map_err(failed)?;
            }
            if backup.exists() {
                quarantine_file(&backup, stamp, None).map_err(failed)?;
            }
            sync_dir(folder).map_err(failed)?;
            let mut fresh = State::default();
            let (chats, projects) = readopt_sessions(folder, &mut fresh);
            (fresh, chats, projects)
        } else {
            (load_state_with_backup(folder)?, 0, 0)
        };

        let secrets = if secrets_reset {
            SecretStore::quarantine_and_reset(folder, stamp)?
        } else {
            SecretStore::load(folder)?
        };

        let mut store = Self {
            folder: folder.to_path_buf(),
            usage: std::sync::Arc::new(UsageWriter::new(&root_for(folder), state.record_usage)),
            state,
            secrets,
            web_usage: std::sync::Arc::new(crate::web_usage::WebUsage::load(folder)),
            home: None,
            app_lock: None,
        };
        if state_reset {
            store.save()?;
        }
        store.load_chatgpt();
        store.tend_pictures();
        Ok((store, RecoverySummary { state_reset, secrets_reset, chats, projects }))
    }

    /// Pictures whose copy has gone are let go of; one imported before thumbnails were made gets
    /// one; and one imported before pictures were measured is measured once, now. A picture that cannot be read stays unmeasured, and the theme then
    /// allows for anything behind the text.
    fn tend_pictures(&mut self) {
        let before = self.state.appearance.clone();
        let gone: Vec<String> = before
            .pictures
            .iter()
            .filter(|picture| !self.backdrop_path(picture).exists())
            .map(|picture| picture.file.clone())
            .collect();
        for file in gone {
            self.state.appearance.remove(&file);
        }
        for picture in &self.state.appearance.pictures {
            if !self.backdrop_thumb_path(picture).exists() {
                let _ = crate::appearance::thumbnail(&self.backdrop_path(picture));
            }
        }
        let unmeasured: Vec<(usize, Result<[u8; 2], String>)> = self
            .state
            .appearance
            .pictures
            .iter()
            .enumerate()
            .filter(|(_, picture)| picture.shade.is_none())
            .map(|(index, picture)| {
                let soft = self.backdrop_soft_path(picture);
                (index, crate::appearance::measure(&soft).or_else(|_| crate::appearance::measure(&self.backdrop_path(picture))))
            })
            .collect();
        for (index, shade) in unmeasured {
            if let Ok(shade) = shade {
                self.state.appearance.pictures[index].shade = Some(shade);
            }
        }
        if self.state.appearance != before {
            let _ = self.save();
        }
    }

    /// Marks this folder as open in the app until the store is dropped (or the app ends, however
    /// it ends): the app keeps `state.json` and `secrets.json` in memory and writes them whole, so
    /// `wack` must not change them underneath it ([`Store::app_has_open`]). A second app on the
    /// same folder is not stopped; it simply holds no mark.
    pub fn claim_for_app(&mut self) {
        self.app_lock = lock_file(&self.folder, libc::LOCK_EX).ok().flatten();
    }

    /// Whether the app has `folder` open now, so a change written here would be lost when it
    /// next saves.
    pub fn app_has_open(folder: &Path) -> bool {
        matches!(lock_file(folder, libc::LOCK_SH), Ok(None))
    }

    fn save(&self) -> Result<(), String> {
        let started = std::time::Instant::now();
        let failed = |error: std::io::Error| format!("Could not save WackCode's settings: {error}");
        let path = self.folder.join("state.json");
        let json = serde_json::to_vec_pretty(&self.state).map_err(|error| {
            crate::diagnostics::record_disk_call(crate::diagnostics::DiskCategory::StateSave, "state.json", 0, started.elapsed(), false);
            format!("Could not save WackCode's settings: {error}")
        })?;
        let result = write_durable(&path, &json, None, true).map_err(failed);
        crate::diagnostics::record_disk_call(
            crate::diagnostics::DiskCategory::StateSave,
            "state.json",
            json.len() as u64,
            started.elapsed(),
            result.is_ok(),
        );
        result
    }

    /// The `v3/` data folder on disk (for Developer › Reveal folder and storage scans).
    pub fn data_folder(&self) -> &Path {
        &self.folder
    }

    /// Total saved chats (Code + Chat, including archived), for Developer diagnostics.
    pub fn chat_count(&self) -> usize {
        self.state.chats.len()
    }

    pub(crate) fn folder(&self) -> &Path {
        &self.folder
    }

    pub(crate) fn save_state(&self) -> Result<(), String> {
        self.save()
    }

    pub(crate) fn web_state(&self) -> &crate::web::WebConfig {
        &self.state.web
    }

    pub(crate) fn web_state_mut(&mut self) -> &mut crate::web::WebConfig {
        &mut self.state.web
    }

    pub(crate) fn agents_state(&self) -> &crate::agents::AgentsConfig {
        &self.state.agents
    }

    pub(crate) fn agents_state_mut(&mut self) -> &mut crate::agents::AgentsConfig {
        &mut self.state.agents
    }

    pub(crate) fn prompts_state(&self) -> &crate::prompts::PromptConfig {
        &self.state.prompts
    }

    pub(crate) fn prompts_state_mut(&mut self) -> &mut crate::prompts::PromptConfig {
        &mut self.state.prompts
    }

    pub(crate) fn mcp_state(&self) -> &crate::mcp::McpConfig {
        &self.state.mcp
    }

    pub(crate) fn mcp_state_mut(&mut self) -> &mut crate::mcp::McpConfig {
        &mut self.state.mcp
    }

    /// A stored secret, for the engine's own clients to hold (`web.rs`). Never handed out.
    pub(crate) fn secret(&self, id: &str) -> Option<&str> {
        self.secrets.get(id)
    }

    pub(crate) fn set_secret(&mut self, id: &str, value: &str) -> Result<(), String> {
        self.secrets.set(id, value)
    }

    pub(crate) fn remove_secret(&mut self, id: &str) -> Result<(), String> {
        self.secrets.remove(id)
    }

    pub(crate) fn web_usage_meter(&self) -> &std::sync::Arc<crate::web_usage::WebUsage> {
        &self.web_usage
    }

    pub(crate) fn memory_config_mut(&mut self) -> &mut crate::memory::MemoryConfig {
        &mut self.state.memory
    }

    pub(crate) fn memory_config(&self) -> &crate::memory::MemoryConfig {
        &self.state.memory
    }

    pub(crate) fn skills_config_mut(&mut self) -> &mut crate::skills::SkillsConfig {
        &mut self.state.skills
    }

    pub(crate) fn skills_config(&self) -> &crate::skills::SkillsConfig {
        &self.state.skills
    }

    pub(crate) fn home_override(&self) -> Option<&PathBuf> {
        self.home.as_ref()
    }

    /// Looks for skill folders under `home` instead of `$HOME`. For tests and scenes.
    pub fn set_home_override(&mut self, home: PathBuf) {
        self.home = Some(home);
    }

    pub fn sessions_folder(&self) -> PathBuf {
        self.folder.join("sessions")
    }

    pub fn connections(&self) -> &[Connection] {
        &self.state.connections
    }

    /// A connection by its name (any letter case) or id.
    pub fn connection(&self, name: &str) -> Option<&Connection> {
        self.state
            .connections
            .iter()
            .find(|connection| connection.id == name || connection.name.eq_ignore_ascii_case(name))
    }

    pub fn add_connection(&mut self, new: NewConnection, key: &str) -> Result<Connection, String> {
        let key = key.trim();
        let format = new.format;
        let (name, base_url, models) = self.clean_connection(None, new)?;
        if key.is_empty() && !wack_llm::url::is_local_url(&base_url) {
            return Err("Enter the API key.".to_string());
        }
        let connection = Connection {
            chatgpt: None,
            id: new_id("connection"),
            name,
            format,
            base_url,
            models,
            enabled: true,
        };
        // The key first: a connection listed without its key would fail on first use.
        // Loopback servers may be saved without a key; never write an empty secret.
        if !key.is_empty() {
            self.secrets.set(&connection.id, key)?;
        }
        self.state.connections.push(connection.clone());
        self.save()?;
        Ok(connection)
    }

    /// Changes a saved connection in place, keeping its id (so chats that chose it keep it) and
    /// whether it is switched on. A new key replaces the saved one; with none, the saved key
    /// stays, and is never read to compare with anything.
    pub fn update_connection(
        &mut self,
        id: &str,
        new: NewConnection,
        key: Option<&str>,
    ) -> Result<Connection, String> {
        let index = self
            .state
            .connections
            .iter()
            .position(|connection| connection.id == id)
            .ok_or("That connection is no longer there.")?;
        let format = new.format;
        let (name, base_url, models) = self.clean_connection(Some(id), new)?;
        let current = &self.state.connections[index];
        if let Some(mut plan) = current.chatgpt.clone() {
            if key.is_some() || base_url != wack_llm::CHATGPT_API || format != WireFormat::OpenaiResponses {
                return Err("ChatGPT connections have a fixed address and sign-in method.".into());
            }
            plan.update(&current.models, &models)?;
            let updated = Connection { name, models, chatgpt: Some(plan), ..current.clone() };
            self.state.connections[index] = updated.clone();
            self.save()?;
            return Ok(updated);
        }
        let new_key = key.map(str::trim).filter(|key| !key.is_empty());
        if !wack_llm::url::is_local_url(&base_url) && new_key.is_none() && !self.has_key(id) {
            return Err("Enter the API key.".to_string());
        }
        if let Some(key) = new_key {
            self.secrets.set(id, key)?;
        }
        let connection = &mut self.state.connections[index];
        connection.name = name;
        connection.format = format;
        connection.base_url = base_url;
        connection.models = models;
        let saved = connection.clone();
        self.save()?;
        Ok(saved)
    }

    /// A connection's fields as they are saved: trimmed, canonicalised for its format, and
    /// at least one model. `except` is the connection being edited, which may keep its name.
    fn clean_connection(
        &self,
        except: Option<&str>,
        new: NewConnection,
    ) -> Result<(String, String, Vec<Model>), String> {
        let name = new.name.trim().to_string();
        if name.is_empty() {
            return Err("Give the connection a name.".to_string());
        }
        if self.state.connections.iter().any(|connection| {
            Some(connection.id.as_str()) != except
                && (connection.id == name || connection.name.eq_ignore_ascii_case(&name))
        }) {
            return Err(format!("There is already a connection named {name}."));
        }
        let base_url = wack_llm::url::validate_base_url(&new.base_url, new.format)?;
        let models: Vec<Model> = new
            .models
            .into_iter()
            .map(|model| Model {
                id: model.id.trim().to_string(),
                name: model.name.map(|name| name.trim().to_string()).filter(|name| !name.is_empty()),
                format: model.format.filter(|format| *format != new.format),
                ..model
            })
            .filter(|model| !model.id.is_empty())
            .collect();
        if models.is_empty() {
            return Err("Add at least one model.".to_string());
        }
        for model in &models {
            let model_format = model.format.unwrap_or(new.format);
            wack_llm::url::resolve_base_url(&base_url, new.format, model_format)?;
        }
        Ok((name, base_url, models))
    }

    /// Switches a connection on or off. Its key, its models and every chat's choice of it stay as
    /// they are, so switching it back on restores them.
    pub fn set_connection_enabled(&mut self, id: &str, enabled: bool) -> Result<(), String> {
        let connection = self
            .state
            .connections
            .iter_mut()
            .find(|connection| connection.id == id)
            .ok_or("That connection is no longer there.")?;
        connection.enabled = enabled;
        self.save()
    }

    /// The connections switched on: the ones a chat may use.
    pub fn enabled_connections(&self) -> impl Iterator<Item = &Connection> {
        self.state.connections.iter().filter(|connection| connection.usable())
    }

    /// Whether a key is kept for the connection. The key itself is not handed out here.
    pub fn has_key(&self, id: &str) -> bool {
        self.secrets.get(id).is_some()
    }

    /// A connection's saved key, for the eye in Settings › Providers: the one deliberate way
    /// a key leaves the store to be read. The page shows it until the field is masked again,
    /// and only a connection's own key can be asked for; search providers have no such path.
    pub fn reveal_connection_key(&self, id: &str) -> Result<String, String> {
        let connection = self
            .state
            .connections
            .iter()
            .find(|connection| connection.id == id)
            .ok_or("That connection is no longer there.")?;
        self.secrets
            .get(&connection.id)
            .map(str::to_string)
            .ok_or_else(|| format!("No key is saved for {}.", connection.name))
    }

    pub fn remove_connection(&mut self, id: &str) -> Result<(), String> {
        if self.connection(id).is_some_and(|c| c.chatgpt.is_some()) {
            return Err("Remove ChatGPT connections from Settings › Providers.".into());
        }
        let borrowing = self.search_providers_borrowing(id);
        if !borrowing.is_empty() {
            return Err(format!(
                "{} uses this connection's key for web search. Give it its own key in Settings › Web first.",
                borrowing.join(", ")
            ));
        }
        self.state
            .connections
            .retain(|connection| connection.id != id);
        self.save()?;
        self.secrets.remove(id)
    }

    pub fn projects(&self) -> &[Project] {
        &self.state.projects
    }

    pub fn project(&self, id: &str) -> Option<&Project> {
        self.state.projects.iter().find(|project| project.id == id)
    }

    /// Adds a folder as a project, or returns the project it already is.
    pub fn add_project(&mut self, path: &Path) -> Result<Project, String> {
        let (project, new) = self.resolve_project(path)?;
        if new {
            self.save()?;
        }
        Ok(project)
    }

    /// Adds every folder in one go and saves once. A folder that cannot be opened lands in the
    /// summary's failures and never stops the rest; `Err` is the save refusing to write.
    pub fn add_projects(&mut self, paths: &[PathBuf]) -> Result<AddProjectsSummary, String> {
        let mut summary = AddProjectsSummary { projects: Vec::new(), failures: Vec::new() };
        let mut changed = false;
        for path in paths {
            match self.resolve_project(path) {
                Ok((project, new)) => {
                    changed |= new;
                    summary.projects.push(project);
                }
                Err(message) => summary.failures.push(message),
            }
        }
        if changed {
            self.save()?;
        }
        Ok(summary)
    }

    /// Canonicalizes and checks one folder and takes on its project, new or already listed.
    /// Nothing is saved; the flag tells whether the list grew.
    fn resolve_project(&mut self, path: &Path) -> Result<(Project, bool), String> {
        let path = path
            .canonicalize()
            .map_err(|error| format!("Could not open {}: {error}", path.display()))?;
        if !path.is_dir() {
            return Err(format!("{} is not a folder.", path.display()));
        }
        if let Some(existing) = self
            .state
            .projects
            .iter()
            .find(|project| project.path == path)
        {
            return Ok((existing.clone(), false));
        }
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let project = Project {
            id: new_id("project"),
            path,
            name,
            pinned: false,
            build_command: None,
            run_command: None,
        };
        self.state.projects.push(project.clone());
        Ok((project, true))
    }

    /// Takes a project and its chats off the list. Their session files stay on disk.
    pub fn remove_project(&mut self, id: &str) -> Result<(), String> {
        self.state.projects.retain(|project| project.id != id);
        self.state.chats.retain(|chat| chat.project.as_deref() != Some(id));
        self.prune_mcp_project(id);
        self.save()
    }

    pub fn set_pinned(&mut self, id: &str, pinned: bool) -> Result<(), String> {
        let project = self
            .state
            .projects
            .iter_mut()
            .find(|project| project.id == id)
            .ok_or("That project is gone.")?;
        project.pinned = pinned;
        self.save()
    }

    /// Saves or clears a project's Build or Run command. Trims whitespace and rejects null bytes.
    pub fn set_project_command(
        &mut self,
        id: &str,
        kind: CommandKind,
        command: Option<&str>,
    ) -> Result<Project, String> {
        let cleaned = match command {
            Some(raw) => {
                if raw.contains('\0') {
                    return Err("The command cannot contain null characters.".into());
                }
                let trimmed = raw.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            }
            None => None,
        };
        let updated = {
            let project = self
                .state
                .projects
                .iter_mut()
                .find(|project| project.id == id)
                .ok_or("That project is gone.")?;
            match kind {
                CommandKind::Build => project.build_command = cleaned,
                CommandKind::Run => project.run_command = cleaned,
            }
            project.clone()
        };
        self.save()?;
        Ok(updated)
    }

    /// A project's chats, most recently used first. Archived chats are left out.
    pub fn chats(&self, project: &str) -> Vec<&Chat> {
        let mut chats: Vec<&Chat> = self
            .state
            .chats
            .iter()
            .filter(|chat| chat.project.as_deref() == Some(project) && !chat.is_archived())
            .collect();
        chats.sort_by_key(|chat| std::cmp::Reverse(chat.updated));
        chats
    }

    /// The Chat area's chats, most recently active first (`updated` moves only when a run
    /// starts or ends). Archived chats are left out.
    pub fn chat_area_chats(&self) -> Vec<&Chat> {
        let mut chats: Vec<&Chat> =
            self.state.chats.iter().filter(|chat| chat.is_chat_area() && !chat.is_archived()).collect();
        chats.sort_by_key(|chat| std::cmp::Reverse(chat.updated));
        chats
    }

    /// An area's archived chats, most recently archived first. A Code chat whose project is
    /// gone is not listed (its project took it off the list).
    pub fn archived_chats(&self, area: ChatKind) -> Vec<&Chat> {
        let mut chats: Vec<&Chat> = self
            .state
            .chats
            .iter()
            .filter(|chat| chat.kind == area && chat.is_archived())
            .filter(|chat| chat.project.as_deref().is_none_or(|project| self.project(project).is_some()))
            .collect();
        chats.sort_by_key(|chat| std::cmp::Reverse(chat.archived));
        chats
    }

    /// Archives a chat, or unarchives it. Its files stay as they are.
    pub fn set_archived(&mut self, id: &str, archived: bool) -> Result<(), String> {
        // Each archive is stamped after the last, so the Archived view's order is the order they
        // were archived in, even two in the same millisecond.
        let latest = self.state.chats.iter().filter_map(|chat| chat.archived).max().unwrap_or(0);
        let chat = self.state.chats.iter_mut().find(|chat| chat.id == id).ok_or("That chat is gone.")?;
        if chat.is_archived() == archived {
            return Ok(());
        }
        chat.archived = archived.then(|| now_millis().max(latest + 1));
        self.save()
    }

    /// Every chat, in either area, archived or not, in the order they were made.
    pub fn all_chats(&self) -> impl Iterator<Item = &Chat> {
        self.state.chats.iter()
    }

    pub fn chat(&self, id: &str) -> Option<&Chat> {
        self.state.chats.iter().find(|chat| chat.id == id)
    }

    /// The project of the chat used most recently: where a fresh launch opens its new chat
    /// when nothing else remembers a project.
    pub fn last_used_project(&self) -> Option<&Project> {
        self.state
            .chats
            .iter()
            .filter_map(|chat| Some((chat.updated, self.project(chat.project.as_deref()?)?)))
            .max_by_key(|(updated, _)| *updated)
            .map(|(_, project)| project)
    }

    /// Lists a new chat. Its session file is created by its first run. `origin` records the
    /// suggested task it was started from, for the card that sent it here. An unset choice pins
    /// the area's current default so the chat keeps the model it started on if defaults or
    /// connections change later.
    pub fn create_chat(
        &mut self,
        project: &str,
        title: &str,
        choice: ModelChoice,
        mode: AgentMode,
        origin: Option<SuggestionOrigin>,
    ) -> Result<Chat, String> {
        if self.project(project).is_none() {
            return Err("That project is gone.".to_string());
        }
        let choice = self.pin_choice(ChatKind::Code, choice);
        let chat = Self::new_chat(ChatKind::Code, Some(project), title, choice, mode, origin);
        self.state.chats.push(chat.clone());
        self.save()?;
        Ok(chat)
    }

    /// Lists a new Code chat with no project and makes its workspace, before any run can freeze
    /// the session's folder. The chat builds its project wherever the user says; when one exists,
    /// [`Store::adopt_project_folder`] turns the chat into an ordinary project chat.
    pub fn create_projectless_chat(
        &mut self,
        title: &str,
        choice: ModelChoice,
        mode: AgentMode,
        origin: Option<SuggestionOrigin>,
    ) -> Result<Chat, String> {
        let choice = self.pin_choice(ChatKind::Code, choice);
        let chat = Self::new_chat(ChatKind::Code, None, title, choice, mode, origin);
        let workspace = self.workspace_folder(&chat);
        fs::create_dir_all(&workspace).map_err(|error| format!("Could not make the chat's workspace: {error}"))?;
        for folder in [workspace.parent().unwrap_or(&workspace), workspace.as_path()] {
            let _ = fs::set_permissions(folder, fs::Permissions::from_mode(0o700));
        }
        self.state.chats.push(chat.clone());
        self.save()?;
        Ok(chat)
    }

    /// Registers `path` as a project when it is not one yet and links `chat` to it: a no-project
    /// chat becomes an ordinary project chat. The chat's session is re-rooted onto the folder (its
    /// Meta line is rewritten in place, everything else byte-identical), so every later open — a
    /// run, a rewind, disaster recovery — works in the project. The checkpoint store starts over:
    /// the snapshots it holds are of the chat's workspace, and restoring them onto the project
    /// would be wrong, so rewinds before this point become conversation-only. Call it only while
    /// the chat is idle.
    pub fn adopt_project_folder(&mut self, id: &str, path: &Path) -> Result<Chat, String> {
        let chat = self.chat(id).cloned().ok_or("That chat is gone.")?;
        if chat.is_chat_area() {
            return Err("A Chat chat has no project to adopt.".to_string());
        }
        if chat.project.is_some() {
            return Err("This chat already has a project.".to_string());
        }
        let (project, added) = self.resolve_project(path)?;
        let session = self.session_path(&chat);
        if session.exists() && let Err(message) = wack_agent::Session::re_root(&session, &project.path) {
            if added {
                self.state.projects.retain(|listed| listed.id != project.id);
            }
            return Err(message);
        }
        let _ = fs::remove_dir_all(self.folder.join("checkpoints").join(&chat.id));
        let project_id = project.id.clone();
        let chat = self.state.chats.iter_mut().find(|listed| listed.id == id).ok_or("That chat is gone.")?;
        chat.project = Some(project_id);
        let adopted = chat.clone();
        self.save()?;
        Ok(adopted)
    }

    /// A no-project Code chat's internal workspace (`v3/workspaces/<chat>/`, 0700): its working
    /// directory until it adopts a project. Scratch only, never the project itself; removed with
    /// the chat.
    pub fn workspace_folder(&self, chat: &Chat) -> PathBuf {
        self.folder.join("workspaces").join(&chat.id)
    }

    /// The Code area's chats with no project, most recently used first. Archived chats are left
    /// out.
    pub fn unprojected_code_chats(&self) -> Vec<&Chat> {
        let mut chats: Vec<&Chat> = self
            .state
            .chats
            .iter()
            .filter(|chat| chat.kind == ChatKind::Code && chat.project.is_none() && !chat.is_archived())
            .collect();
        chats.sort_by_key(|chat| std::cmp::Reverse(chat.updated));
        chats
    }

    /// Lists a new chat in the Chat area and makes its scratchpad, before any run can freeze
    /// the session's folder. A Chat chat is always in Build: it has no plan tools.
    pub fn create_area_chat(&mut self, title: &str, choice: ModelChoice) -> Result<Chat, String> {
        let choice = self.pin_choice(ChatKind::Chat, choice);
        let chat = Self::new_chat(ChatKind::Chat, None, title, choice, AgentMode::Build, None);
        let scratch = self.scratch_folder(&chat);
        fs::create_dir_all(&scratch).map_err(|error| format!("Could not make the chat's scratchpad: {error}"))?;
        for folder in [scratch.parent().unwrap_or(&scratch), scratch.as_path()] {
            let _ = fs::set_permissions(folder, fs::Permissions::from_mode(0o700));
        }
        self.state.chats.push(chat.clone());
        self.save()?;
        Ok(chat)
    }

    /// Pins an unset choice (`connection: None, model: None`) to `area`'s current default when
    /// one resolves, keeping any requested effort.
    fn pin_choice(&self, area: ChatKind, choice: ModelChoice) -> ModelChoice {
        if choice.connection.is_some() || choice.model.is_some() {
            return choice;
        }
        let Some(resolved) = self.resolve_default(area) else {
            return choice;
        };
        ModelChoice {
            connection: Some(resolved.connection.id),
            effort: Some(choice.effort.map_or(resolved.effort, |wanted| resolved.model.pick(Some(wanted)))),
            model: Some(resolved.model.id),
        }
    }

    fn new_chat(
        kind: ChatKind,
        project: Option<&str>,
        title: &str,
        choice: ModelChoice,
        mode: AgentMode,
        origin: Option<SuggestionOrigin>,
    ) -> Chat {
        let id = new_id("chat");
        let now = now_millis();
        Chat {
            session: format!("{id}.jsonl"),
            id,
            kind,
            project: project.map(str::to_string),
            title: title.to_string(),
            created: now,
            updated: now,
            choice,
            mode,
            team: None,
            layout: None,
            browser_tabs: None,
            dismissed_suggestions: Vec::new(),
            origin,
            archived: None,
        }
    }

    /// A Chat chat's private folder (`v3/scratch/<chat>/`, 0700): its working directory, and
    /// the only place its file tools reach. Removed with the chat.
    pub fn scratch_folder(&self, chat: &Chat) -> PathBuf {
        self.folder.join("scratch").join(&chat.id)
    }

    /// Where a chat keeps the originals of its pictures (beside its sub-agents' sessions).
    pub fn pictures_folder(&self, chat: &Chat) -> PathBuf {
        wack_agent::images::Images::for_session(&self.session_path(chat)).folder().map(Path::to_path_buf).unwrap_or_default()
    }

    /// The path of the Chat area's shared MCP working folder (without creating it).
    pub fn chat_area_folder_path(&self) -> PathBuf {
        self.folder.join("chat-area")
    }

    /// The one empty folder every Chat chat's MCP servers start in, so the chats share their
    /// connections (the hub keys them by folder) and no server is rooted where it could see a
    /// scratchpad.
    pub fn chat_area_folder(&self) -> Result<PathBuf, String> {
        let folder = self.chat_area_folder_path();
        fs::create_dir_all(&folder).map_err(|error| format!("Could not make the Chat area's folder: {error}"))?;
        let _ = fs::set_permissions(&folder, fs::Permissions::from_mode(0o700));
        Ok(folder)
    }

    /// The folder a chat works in: its project's, its scratchpad, or a no-project chat's
    /// workspace. `None` only for a Code chat whose project reference is broken.
    pub fn chat_folder(&self, chat: &Chat) -> Option<PathBuf> {
        match chat.kind {
            ChatKind::Code => match chat.project.as_deref() {
                Some(id) => self.project(id).map(|project| project.path.clone()),
                None => Some(self.workspace_folder(chat)),
            },
            ChatKind::Chat => Some(self.scratch_folder(chat)),
        }
    }

    /// Dismisses a suggested task in `chat` (or restores it): card state, saved with the chat.
    pub fn set_suggestion_dismissed(&mut self, id: &str, suggestion: &str, dismissed: bool) -> Result<(), String> {
        let chat = self.state.chats.iter_mut().find(|chat| chat.id == id).ok_or("That chat is gone.")?;
        let listed = chat.dismissed_suggestions.iter().any(|listed| listed == suggestion);
        match (dismissed, listed) {
            (true, false) => chat.dismissed_suggestions.push(suggestion.to_string()),
            (false, true) => chat.dismissed_suggestions.retain(|listed| listed != suggestion),
            _ => return Ok(()),
        }
        self.save()
    }

    pub fn session_path(&self, chat: &Chat) -> PathBuf {
        self.sessions_folder().join(&chat.session)
    }

    /// Where a chat's background commands write their output (`v3/tasks/<chat>/`).
    /// The browser's folder: its profile (the user's site sign-ins) and its log. Private (0700).
    pub fn browser_folder(&self) -> PathBuf {
        self.folder.join("browser")
    }

    pub fn tasks_folder(&self, chat: &Chat) -> PathBuf {
        self.folder.join("tasks").join(&chat.id)
    }

    /// A chat's checkpoint store (`v3/checkpoints/<chat>/`): snapshots of its folder before
    /// each of the user's messages, which no folder holding WackCode's data may be.
    pub fn checkpoints(&self, chat: &Chat) -> crate::checkpoints::Checkpoints {
        let data = self.folder.parent().unwrap_or(&self.folder).to_path_buf();
        crate::checkpoints::Checkpoints::new(self.folder.join("checkpoints").join(&chat.id), data)
    }

    /// Where a chat's canvases live (`v3/canvases/<chat>/`), removed with the chat.
    pub fn canvases_folder(&self, chat: &Chat) -> PathBuf {
        self.folder.join("canvases").join(&chat.id)
    }

    /// Where a chat's living plans live (`v3/plans/<chat>/`), removed with the chat.
    pub fn plans_folder(&self, chat: &Chat) -> PathBuf {
        self.folder.join("plans").join(&chat.id)
    }

    /// Marks a chat as just used, so it moves to the top of its project.
    pub fn touch_chat(&mut self, id: &str) -> Result<(), String> {
        if let Some(chat) = self.state.chats.iter_mut().find(|chat| chat.id == id) {
            chat.updated = now_millis();
            self.save()?;
        }
        Ok(())
    }

    pub fn rename_chat(&mut self, id: &str, title: &str) -> Result<(), String> {
        let title = title.trim();
        if title.is_empty() {
            return Err("Give the chat a name.".to_string());
        }
        let chat = self
            .state
            .chats
            .iter_mut()
            .find(|chat| chat.id == id)
            .ok_or("That chat is gone.")?;
        chat.title = title.to_string();
        self.save()
    }

    /// Switches a chat between Build, Plan and Ultra Plan. It applies from the chat's next run.
    /// A Chat chat has no plan tools, so it stays in Build whatever it is asked.
    pub fn set_mode(&mut self, id: &str, mode: AgentMode) -> Result<(), String> {
        let chat = self.state.chats.iter_mut().find(|chat| chat.id == id).ok_or("That chat is gone.")?;
        let mode = if chat.is_chat_area() { AgentMode::Build } else { mode };
        if chat.mode == mode {
            return Ok(());
        }
        chat.mode = mode;
        self.save()
    }

    /// Switches a Code chat's Team on with `crew`, or off with `None`. A crew must name a model
    /// of a connection that is on; a Chat chat never has a Team.
    pub fn set_team(&mut self, id: &str, crew: Option<ModelChoice>) -> Result<(), String> {
        if let Some(crew) = &crew
            && self.resolve_crew(crew).is_none()
        {
            return Err("That crew model is no longer available. Choose another.".into());
        }
        let chat = self.state.chats.iter_mut().find(|chat| chat.id == id).ok_or("That chat is gone.")?;
        let crew = if chat.is_chat_area() { None } else { crew };
        if chat.team == crew {
            return Ok(());
        }
        chat.team = crew;
        self.save()
    }

    /// Whether Plan and Ultra Plan may change things (Settings › Tools).
    pub fn planning_unrestricted(&self) -> bool {
        self.state.planning_unrestricted
    }

    pub fn set_planning_unrestricted(&mut self, unrestricted: bool) -> Result<(), String> {
        if self.state.planning_unrestricted == unrestricted {
            return Ok(());
        }
        self.state.planning_unrestricted = unrestricted;
        self.save()
    }

    /// Whether transient provider errors (gateway timeouts, rate limits, dropped streams) are
    /// automatically retried with progressive backoff (Settings › Providers). On by default.
    pub fn auto_retry(&self) -> bool {
        self.state.retries.auto_retry
    }

    pub fn set_auto_retry(&mut self, enabled: bool) -> Result<(), String> {
        if self.state.retries.auto_retry == enabled {
            return Ok(());
        }
        self.state.retries.auto_retry = enabled;
        self.save()
    }

    /// Settings › Providers › Automatic titles, as saved.
    pub fn auto_title(&self) -> &crate::title::AutoTitleConfig {
        &self.state.auto_title
    }

    /// Saves the automatic-title setting. Switching titles on needs a model that can be used now;
    /// switching them off, or picking a model while off, always works.
    pub fn set_auto_title(&mut self, config: crate::title::AutoTitleConfig) -> Result<(), String> {
        if config.enabled {
            self.helper_model(&config, "automatic titles")?;
        }
        if self.state.auto_title == config {
            return Ok(());
        }
        self.state.auto_title = config;
        self.save()
    }

    /// The connection and model a small helper's setting (titles, step summaries) names, if both
    /// still exist and the connection is on. `what` names the helper in the error.
    fn helper_model(&self, config: &crate::title::AutoTitleConfig, what: &str) -> Result<(Connection, Model), String> {
        let (Some(connection), Some(model)) = (config.connection.as_deref(), config.model.as_deref()) else {
            return Err(format!("Choose a model for {what}."));
        };
        let connection = self
            .connections()
            .iter()
            .find(|listed| listed.id == connection)
            .ok_or("That model's connection is gone. Choose another model.")?;
        if !connection.usable() {
            return Err(format!("Switch on {} before using it for {what}.", connection.name));
        }
        let listed = connection
            .models
            .iter()
            .find(|listed| listed.id == model)
            .ok_or_else(|| format!("{} no longer lists {model}. Choose another model.", connection.name))?;
        Ok((connection.clone(), listed.clone()))
    }

    /// What a small helper's request needs: `None` while it is off, an error when its model can
    /// no longer be used, else the provider, the connection (whose id and name the ledger
    /// records) and the model to ask.
    fn helper_setup(&self, config: &crate::title::AutoTitleConfig, what: &str) -> Option<Result<(HttpProvider, Connection, Model), String>> {
        if !config.enabled {
            return None;
        }
        Some(self.helper_model(config, what).and_then(|(connection, model)| Ok((self.provider_for(&connection, Some(&model))?, connection, model))))
    }

    /// What a new chat's title request needs ([`Self::helper_setup`]).
    pub fn title_setup(&self) -> Option<Result<(HttpProvider, Connection, Model), String>> {
        self.helper_setup(&self.state.auto_title, "automatic titles")
    }

    pub fn autocomplete(&self) -> &crate::autocomplete::Config {
        &self.state.autocomplete
    }

    pub fn set_autocomplete(&mut self, config: crate::autocomplete::Config) -> Result<(), String> {
        if config.helper.enabled && config.helper != self.state.autocomplete.helper {
            self.helper_model(&config.helper, "autocomplete")?;
        }
        let old = std::mem::replace(&mut self.state.autocomplete, config);
        if let Err(error) = self.save() {
            self.state.autocomplete = old;
            return Err(error);
        }
        Ok(())
    }

    pub fn autocomplete_setup(&self) -> Option<Result<(HttpProvider, Connection, Model), String>> {
        self.helper_setup(&self.state.autocomplete.helper, "autocomplete")
    }

    /// Settings › Sub-agents › Step summaries, as saved.
    pub fn step_summary(&self) -> &crate::step_summary::StepSummaryConfig {
        &self.state.step_summary
    }

    /// Saves the step-summary setting, on the same terms as [`Self::set_auto_title`].
    pub fn set_step_summary(&mut self, config: crate::step_summary::StepSummaryConfig) -> Result<(), String> {
        if config.enabled {
            self.helper_model(&config, "step summaries")?;
        }
        if self.state.step_summary == config {
            return Ok(());
        }
        self.state.step_summary = config;
        self.save()
    }

    /// What a step summary's request needs ([`Self::helper_setup`]).
    pub fn summary_setup(&self) -> Option<Result<(HttpProvider, Connection, Model), String>> {
        self.helper_setup(&self.state.step_summary, "step summaries")
    }

    /// Settings › Integrations: whether TokenTrail's ledger is being recorded.
    pub fn usage_recording(&self) -> bool {
        self.state.record_usage
    }

    /// Settings › Git.
    pub fn git_config(&self) -> &crate::git::GitConfig {
        &self.state.git
    }

    /// Saves Settings › Git. Applies from each chat's next run.
    pub fn set_git_config(&mut self, config: crate::git::GitConfig) -> Result<(), String> {
        if self.state.git == config {
            return Ok(());
        }
        self.state.git = config;
        self.save()
    }

    /// Settings › Browser.
    pub fn browser_config(&self) -> &BrowserConfig {
        &self.state.browser
    }

    /// Settings › Developer & floating overlay preferences.
    pub fn developer_config(&self) -> &crate::diagnostics::DeveloperConfig {
        &self.state.developer
    }

    /// Saves Settings › Developer preferences.
    pub fn set_developer_config(&mut self, config: crate::diagnostics::DeveloperConfig) -> Result<(), String> {
        if self.state.developer == config {
            return Ok(());
        }
        self.state.developer = config;
        self.save()
    }

    /// Settings › Tools: optional Cargo Cleaner side panel and saved scan folders.
    pub fn cargo_cleaner(&self) -> &crate::cargo_cleaner::CargoCleanerConfig {
        &self.state.cargo_cleaner
    }

    /// Turns the optional Cargo Cleaner side panel on or off, preserving saved folders.
    pub fn set_cargo_cleaner_enabled(&mut self, enabled: bool) -> Result<(), String> {
        if self.state.cargo_cleaner.enabled == enabled {
            return Ok(());
        }
        self.state.cargo_cleaner.enabled = enabled;
        self.save()
    }

    /// Saves the Cargo Cleaner's list of root folders to scan.
    pub fn set_cargo_cleaner_folders(&mut self, folders: Vec<PathBuf>) -> Result<(), String> {
        let normalized = crate::cargo_cleaner::normalize_folders(folders);
        if self.state.cargo_cleaner.folders == normalized {
            return Ok(());
        }
        self.state.cargo_cleaner.folders = normalized;
        self.save()
    }

    /// Saves Settings › Browser.
    pub fn set_browser_config(&mut self, config: BrowserConfig) -> Result<(), String> {
        if self.state.browser == config {
            return Ok(());
        }
        self.state.browser = config;
        self.save()
    }

    /// Settings › Computer use.
    pub fn computer_config(&self) -> &crate::computer::ComputerConfig {
        &self.state.computer
    }

    /// Turns computer use on or off.
    pub fn set_computer_enabled(&mut self, enabled: bool) -> Result<(), String> {
        if self.state.computer.enabled == enabled {
            return Ok(());
        }
        self.state.computer.enabled = enabled;
        self.save()
    }

    /// Saves an app as always allowed. Only the answer to a live access card calls this
    /// (`crate::computer`'s invariant).
    pub fn always_allow_app(&mut self, app: wack_computer::computer::SavedApp) -> Result<(), String> {
        let mut config = self.state.computer.clone();
        config.always_allow(app)?;
        self.state.computer = config;
        self.save()
    }

    /// Takes back an Always allow (Settings › Computer use › Ask again).
    pub fn forget_always_allowed(&mut self, path: &str) -> Result<(), String> {
        let before = self.state.computer.always.len();
        self.state.computer.always.retain(|app| app.path != path);
        if self.state.computer.always.len() == before {
            return Ok(());
        }
        self.save()
    }

    /// Never allows the app with `bundle_id` again, and takes back any approval of it.
    pub fn never_allow_app(&mut self, bundle_id: &str) -> Result<(), String> {
        let mut config = self.state.computer.clone();
        config.never_allow(bundle_id)?;
        self.state.computer = config;
        self.save()
    }

    /// Lets an app the user never allowed be asked about again.
    pub fn forget_never_allowed(&mut self, bundle_id: &str) -> Result<(), String> {
        let before = self.state.computer.never.len();
        self.state.computer.never.retain(|id| !id.eq_ignore_ascii_case(bundle_id));
        if self.state.computer.never.len() == before {
            return Ok(());
        }
        self.save()
    }

    /// The ledger's writer.
    pub fn usage(&self) -> &std::sync::Arc<UsageWriter> {
        &self.usage
    }

    /// Turns recording on or off. Off gives up on everything still queued, counting it.
    pub fn set_usage_recording(&mut self, enabled: bool) -> Result<(), String> {
        if self.state.record_usage == enabled {
            return Ok(());
        }
        self.state.record_usage = enabled;
        self.usage.set_enabled(enabled);
        self.save()
    }

    /// The ledger's recorder for a run of `session` (a chat, or a CLI session's stem) working
    /// in `workspace` on `connection`. The project is the workspace's repository root, so
    /// worktrees of one repository land in the same project.
    pub fn usage_recorder(&self, connection: &Connection, session: &str, workspace: &Path) -> std::sync::Arc<RunRecorder> {
        let project = crate::git::common_root(workspace).unwrap_or_else(|| workspace.to_path_buf());
        std::sync::Arc::new(RunRecorder::new(&self.usage, connection, session, Some(&project), workspace, ChatKind::Code))
    }

    /// The ledger's recorder for a Chat chat's run: no project, its scratchpad as the workspace,
    /// and `mode: "chat"`.
    pub fn chat_usage_recorder(&self, connection: &Connection, chat: &Chat) -> std::sync::Arc<RunRecorder> {
        std::sync::Arc::new(RunRecorder::new(&self.usage, connection, &chat.id, None, &self.scratch_folder(chat), ChatKind::Chat))
    }

    /// The ledger's recorder for a no-project Code chat's run: `mode: "code"` with no project,
    /// its internal workspace as the workspace.
    pub fn projectless_usage_recorder(&self, connection: &Connection, chat: &Chat) -> std::sync::Arc<RunRecorder> {
        std::sync::Arc::new(RunRecorder::new(&self.usage, connection, &chat.id, None, &self.workspace_folder(chat), ChatKind::Code))
    }

    /// The recorder for any chat's model calls outside a run (its title), by its kind. `None`
    /// for a Code chat whose project reference is broken.
    pub fn chat_recorder(&self, connection: &Connection, chat: &Chat) -> Option<std::sync::Arc<RunRecorder>> {
        match chat.kind {
            ChatKind::Chat => Some(self.chat_usage_recorder(connection, chat)),
            ChatKind::Code => match chat.project.as_deref() {
                Some(id) => {
                    let project = self.project(id)?;
                    Some(self.usage_recorder(connection, &chat.id, &project.path))
                }
                None => Some(self.projectless_usage_recorder(connection, chat)),
            },
        }
    }

    pub fn set_layout(&mut self, id: &str, layout: Option<serde_json::Value>) -> Result<(), String> {
        let chat = self.state.chats.iter_mut().find(|chat| chat.id == id).ok_or("That chat is gone.")?;
        if chat.layout == layout {
            return Ok(());
        }
        chat.layout = layout;
        self.save()
    }

    pub fn set_browser_tabs(&mut self, id: &str, tabs: Option<serde_json::Value>) -> Result<(), String> {
        let chat = self.state.chats.iter_mut().find(|chat| chat.id == id).ok_or("That chat is gone.")?;
        if chat.browser_tabs == tabs {
            return Ok(());
        }
        chat.browser_tabs = tabs;
        self.save()
    }

    pub fn appearance(&self) -> &Appearance {
        &self.state.appearance
    }

    /// Changes how the app looks. Every picture must be one
    /// [`crate::appearance::import_backdrop`] wrote into [`Store::backgrounds_folder`]. Copies no
    /// picture in the library uses are deleted.
    pub fn set_appearance(&mut self, appearance: Appearance) -> Result<(), String> {
        let appearance = appearance.checked()?;
        if appearance.pictures.iter().any(|picture| !self.backdrop_path(picture).exists()) {
            return Err("A backdrop’s picture is missing. Choose it again.".into());
        }
        if self.state.appearance == appearance {
            return Ok(());
        }
        self.state.appearance = appearance;
        self.save()?;
        let keep: Vec<&str> = self.state.appearance.pictures.iter().map(|picture| picture.file.as_str()).collect();
        crate::appearance::tidy_backgrounds(&self.backgrounds_folder(), &keep);
        Ok(())
    }

    /// Shuffle-on-open for the desktop app: rotates to another saved picture (and its remembered
    /// theme) only when shuffle is on, a picture is showing, and the library has another one.
    /// Returns whether the shown picture changed; writes nothing when it did not.
    pub fn shuffle_backdrop_on_open(&mut self) -> Result<bool, String> {
        let mut appearance = self.state.appearance.clone();
        if !appearance.shuffle_on_open() {
            return Ok(false);
        }
        self.set_appearance(appearance)?;
        Ok(true)
    }

    /// The small sharp copy Settings shows a picture as.
    pub fn backdrop_thumb_path(&self, backdrop: &Backdrop) -> PathBuf {
        self.backgrounds_folder().join(crate::appearance::thumb_name(&backdrop.file))
    }

    pub fn backgrounds_folder(&self) -> PathBuf {
        self.folder.join("backgrounds")
    }

    pub fn backdrop_path(&self, backdrop: &Backdrop) -> PathBuf {
        self.backgrounds_folder().join(&backdrop.file)
    }

    /// The softened copy drawn behind a conversation ([`crate::appearance::soften`]).
    pub fn backdrop_soft_path(&self, backdrop: &Backdrop) -> PathBuf {
        self.backgrounds_folder().join(crate::appearance::soft_name(&backdrop.file))
    }

    pub fn ui(&self) -> &Ui {
        &self.state.ui
    }

    pub fn set_ui(&mut self, ui: Ui) -> Result<(), String> {
        if self.state.ui == ui {
            return Ok(());
        }
        self.state.ui = ui;
        self.save()
    }

    pub fn set_window(&mut self, window: WindowState) -> Result<(), String> {
        if self.state.ui.window.as_ref() == Some(&window) {
            return Ok(());
        }
        self.state.ui.window = Some(window);
        self.save()
    }

    /// Deletes a chat, its conversation file, its sub-agents' sessions, its canvases and its
    /// checkpoints.
    pub fn delete_chat(&mut self, id: &str) -> Result<(), String> {
        let Some(chat) = self.chat(id).cloned() else {
            return Ok(());
        };
        self.state.chats.retain(|listed| listed.id != id);
        self.save()?;
        let _ = fs::remove_dir_all(self.tasks_folder(&chat));
        let _ = fs::remove_dir_all(self.canvases_folder(&chat));
        let _ = fs::remove_dir_all(self.plans_folder(&chat));
        let _ = fs::remove_dir_all(self.folder.join("checkpoints").join(&chat.id));
        let _ = fs::remove_dir_all(wack_agent::agents::children_folder(&self.session_path(&chat)));
        if chat.is_chat_area() {
            let _ = fs::remove_dir_all(self.scratch_folder(&chat));
        }
        if chat.kind == ChatKind::Code && chat.project.is_none() {
            let _ = fs::remove_dir_all(self.workspace_folder(&chat));
        }
        match fs::remove_file(self.session_path(&chat)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                Err(format!("Could not delete the chat's file: {error}"))
            }
            _ => Ok(()),
        }
    }

    /// Sets a chat's model, or the default for `area`'s new chats when `chat` is `None`. Picking
    /// a model for a chat also makes it its area's default, since it is the user's latest choice
    /// there.
    pub fn set_choice(&mut self, area: ChatKind, chat: Option<&str>, choice: ModelChoice) -> Result<(), String> {
        let mut area = area;
        if let Some(id) = chat
            && let Some(listed) = self.state.chats.iter_mut().find(|listed| listed.id == id)
        {
            listed.choice = choice.clone();
            area = listed.kind;
        }
        match area {
            ChatKind::Code => self.state.defaults = choice,
            ChatKind::Chat => self.state.chat_defaults = Some(choice),
        }
        self.save()
    }

    /// The Code area's default model, for new chats.
    pub fn defaults(&self) -> &ModelChoice {
        &self.state.defaults
    }

    /// What an area's new chats start with: the Chat area's own last pick, or Code's until it
    /// has one.
    pub fn defaults_for(&self, area: ChatKind) -> &ModelChoice {
        match area {
            ChatKind::Chat => self.state.chat_defaults.as_ref().unwrap_or(&self.state.defaults),
            ChatKind::Code => &self.state.defaults,
        }
    }

    /// The connection and model a new chat in `area` starts with today: the area's remembered
    /// choice if it is still configured on an enabled connection, else Code's default (for the
    /// Chat area), else that connection's first model, else the first enabled connection's first
    /// model. With every connection off there is nothing to use.
    pub fn resolve_default(&self, area: ChatKind) -> Option<Resolved> {
        let preferred = self.defaults_for(area);
        if let Some(resolved) = self.resolve_configured(preferred) {
            return Some(resolved);
        }
        if area == ChatKind::Chat
            && self.state.chat_defaults.is_some()
            && let Some(resolved) = self.resolve_configured(&self.state.defaults)
        {
            return Some(resolved);
        }
        if let Some(id) = preferred.connection.as_deref()
            && let Some(connection) = self.enabled_connections().find(|connection| connection.id == id)
            && let Some(model) = connection.models.first()
        {
            return Some(Resolved {
                connection: connection.clone(),
                effort: model.pick(None),
                model: model.clone(),
            });
        }
        let connection = self.enabled_connections().find(|connection| !connection.models.is_empty())?;
        let model = connection.models.first()?;
        let effort = if preferred.connection.is_none() && preferred.model.is_none() {
            preferred.effort
        } else {
            None
        };
        Some(Resolved {
            connection: connection.clone(),
            effort: model.pick(effort),
            model: model.clone(),
        })
    }

    /// Matches `choice` only when both its connection (switched on) and model exist.
    fn resolve_configured(&self, choice: &ModelChoice) -> Option<Resolved> {
        let connection_id = choice.connection.as_deref()?;
        let model_id = choice.model.as_deref()?;
        let connection = self.enabled_connections().find(|connection| connection.id == connection_id)?;
        let model = connection.models.iter().find(|model| model.id == model_id)?;
        Some(Resolved {
            connection: connection.clone(),
            effort: model.pick(choice.effort),
            model: model.clone(),
        })
    }

    /// The connection and model a choice names today. When a choice names a connection or model,
    /// only that enabled connection and model resolve: a removed or switched-off connection or
    /// removed model returns `None` rather than silently falling back to another. An unset choice
    /// (`connection: None, model: None`, as in a chat saved before concrete choices were
    /// recorded) resolves through [`Self::resolve_default`].
    pub fn resolve(&self, choice: &ModelChoice) -> Option<Resolved> {
        if choice.connection.is_none() && choice.model.is_none() {
            let resolved = self.resolve_default(ChatKind::Code)?;
            return Some(Resolved {
                effort: choice.effort.map_or(resolved.effort, |wanted| resolved.model.pick(Some(wanted))),
                ..resolved
            });
        }
        let connection = match choice.connection.as_deref() {
            Some(id) => self.enabled_connections().find(|connection| connection.id == id)?,
            None => self
                .state
                .defaults
                .connection
                .as_deref()
                .and_then(|id| self.enabled_connections().find(|connection| connection.id == id))?,
        };
        let model = match choice.model.as_deref() {
            Some(id) => connection.models.iter().find(|model| model.id == id)?,
            None => connection.models.first()?,
        };
        Some(Resolved {
            connection: connection.clone(),
            effort: model.pick(choice.effort),
            model: model.clone(),
        })
    }

    /// Why an existing chat's model cannot run right now, or `None` when it resolves.
    pub fn chat_model_problem(&self, chat: &Chat) -> Option<&'static str> {
        if self.resolve(&chat.choice).is_some() {
            return None;
        }
        if let Some(plan) = chat.choice.connection.as_deref().and_then(|id| self.connection(id)).and_then(|c| c.chatgpt.as_ref()) {
            match plan.status {
                chatgpt::Status::SignedOut => return Some("Sign in to ChatGPT again in Settings › Providers."),
                chatgpt::Status::Permission | chatgpt::Status::Confirm => return Some("Enable ChatGPT plan usage in Settings › Providers."),
                _ => {}
            }
        }
        if chat.choice.connection.is_some() || chat.choice.model.is_some() || !self.state.connections.is_empty() {
            Some(MODEL_MISSING_MESSAGE)
        } else {
            Some("Add a connection in Settings › Providers to start chatting.")
        }
    }

    /// Resolves an existing chat's own model, or refuses with a user-facing reason when it is no
    /// longer configured.
    pub fn resolve_chat(&self, chat: &Chat) -> Result<Resolved, String> {
        self.resolve(&chat.choice)
            .ok_or_else(|| self.chat_model_problem(chat).unwrap_or(MODEL_MISSING_MESSAGE).to_string())
    }

    /// The provider that sends this connection's requests. A key comes out of the secret store
    /// here and goes straight into the provider that needs it; `reveal_connection_key` is the
    /// only way it comes out to be read.
    pub fn provider(&self, connection: &Connection) -> Result<HttpProvider, String> {
        self.provider_for(connection, None)
    }

    /// The provider for a specific model on `connection`, honouring any per-model wire-format
    /// override and deriving the endpoint base URL that format expects. Loopback servers without
    /// a saved key send no auth header instead of failing.
    pub fn provider_for(&self, connection: &Connection, model: Option<&Model>) -> Result<HttpProvider, String> {
        if connection.chatgpt.is_some() {
            return self.chatgpt_provider(&connection.id, model);
        }
        let format = model.and_then(|model| model.format).unwrap_or(connection.format);
        let base_url = wack_llm::url::resolve_base_url(&connection.base_url, connection.format, format)?;
        let key = match self.secrets.get(&connection.id) {
            Some(key) => key,
            None if wack_llm::url::is_local_url(&base_url) => "",
            None => {
                return Err(format!(
                    "The connection {} has no API key. Add it again.",
                    connection.name
                ));
            }
        };
        HttpProvider::new(crate::identity::app(), format, &base_url, key)
    }

    /// Where the refreshed model catalogue is kept (`catalog`).
    pub fn catalog_path(&self) -> PathBuf {
        self.folder.join(crate::catalog::FILE)
    }

    /// A provider for the connection Settings › Providers is editing, to list its models (Fetch
    /// models) before or without saving. A key typed into the form is used as it is. Otherwise
    /// the saved connection's own key, through [`Self::provider`], and only while the address is
    /// still at the saved one's origin, so a key never goes to an address it wasn't saved for. A
    /// new connection with no key sends none, for a server on this Mac.
    pub fn draft_provider(
        &self,
        editing: Option<&str>,
        format: WireFormat,
        base_url: &str,
        typed_key: Option<&str>,
    ) -> Result<HttpProvider, String> {
        let trimmed = base_url.trim();
        if trimmed.is_empty() {
            return Err("Enter the address of the API first, starting with https:// or http://.".to_string());
        }
        let base_url = wack_llm::url::validate_base_url(trimmed, format)?;
        let address = url::Url::parse(&base_url)
            .ok()
            .filter(|address| matches!(address.scheme(), "http" | "https") && address.host_str().is_some())
            .ok_or("Enter the address of the API first, starting with https:// or http://.")?;
        if let Some(key) = typed_key.map(str::trim).filter(|key| !key.is_empty()) {
            return HttpProvider::new(crate::identity::app(), format, &base_url, key);
        }
        let Some(saved) = editing.and_then(|id| self.state.connections.iter().find(|connection| connection.id == id)) else {
            return HttpProvider::new(crate::identity::app(), format, &base_url, "");
        };
        if saved.chatgpt.is_some() { return Err("Use Refresh models on the ChatGPT connection.".into()); }
        if !self.has_key(&saved.id) && wack_llm::url::is_local_url(&base_url) {
            return HttpProvider::new(crate::identity::app(), format, &base_url, "");
        }
        if !url::Url::parse(&saved.base_url).is_ok_and(|saved| saved.origin() == address.origin()) {
            return Err("Type the API key to fetch models from a new address, or save the connection first.".to_string());
        }
        self.provider(&Connection { format, base_url, ..saved.clone() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new(name: &str) -> NewConnection {
        NewConnection {
            name: name.into(),
            format: WireFormat::OpenaiChat,
            base_url: "https://llm.example/v1/".into(),
            models: vec![
                Model::new(" big-model ", Some(200_000)),
                Model::new("", None),
            ],
        }
    }

    #[test]
    fn models_accept_images_unless_saved_otherwise() {
        let saved: Model = serde_json::from_str(r#"{"id":"m"}"#).unwrap();
        assert!(saved.accepts_images, "models saved before the flag existed accept images");
        assert_eq!(serde_json::to_string(&Model::new("m", None)).unwrap(), r#"{"id":"m"}"#);
        let text_only = Model { accepts_images: false, ..Model::new("m", None) };
        let written = serde_json::to_string(&text_only).unwrap();
        assert_eq!(written, r#"{"id":"m","accepts_images":false}"#);
        assert_eq!(serde_json::from_str::<Model>(&written).unwrap(), text_only);
    }

    #[test]
    fn a_model_shows_its_name_and_falls_back_to_its_id() {
        let plain = Model::new("z-ai/glm-5.3", None);
        assert_eq!(plain.label(), "glm-5.3");
        let named = Model { name: Some("GLM 5.3".into()), ..plain.clone() };
        assert_eq!(named.label(), "GLM 5.3");
        assert_eq!(Model { name: Some("  ".into()), ..plain }.label(), "glm-5.3", "a blank name is no name");
        let written = serde_json::to_string(&named).unwrap();
        assert_eq!(written, r#"{"id":"z-ai/glm-5.3","name":"GLM 5.3"}"#);
        assert_eq!(serde_json::from_str::<Model>(&written).unwrap(), named);
    }

    #[test]
    fn the_app_marks_its_folder_open_until_it_lets_go() {
        let folder = tempfile::tempdir().unwrap();
        let mut app = Store::open(folder.path()).unwrap();
        assert!(!Store::app_has_open(folder.path()));
        let cli = Store::open(folder.path()).unwrap();
        assert!(!Store::app_has_open(folder.path()), "a store the app has not claimed marks nothing");
        app.claim_for_app();
        assert!(Store::app_has_open(folder.path()));
        drop(cli);
        drop(app);
        assert!(!Store::app_has_open(folder.path()), "the mark goes with the app, crash or quit");
    }

    /// Answers one connection with a model list, and reports the request it was sent.
    async fn model_list_server() -> (String, tokio::sync::oneshot::Receiver<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let (sent, seen) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = [0u8; 4096];
            let read = socket.read(&mut buffer).await.unwrap();
            let _ = sent.send(String::from_utf8_lossy(&buffer[..read]).to_lowercase());
            let body = r#"{"data":[{"id":"m"}]}"#;
            let reply = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
            let _ = socket.write_all(reply.as_bytes()).await;
        });
        (address, seen)
    }

    #[tokio::test]
    async fn fetching_models_uses_a_saved_key_only_at_its_own_origin() {
        let folder = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        let (address, seen) = model_list_server().await;
        let saved = store.add_connection(NewConnection { base_url: format!("{address}/v1"), ..new("Local") }, "sk-saved").unwrap();
        let provider = store.draft_provider(Some(&saved.id), WireFormat::OpenaiChat, &format!("{address}/v2/"), None).unwrap();
        assert_eq!(provider.list_models().await.unwrap(), ["m"]);
        assert!(seen.await.unwrap().contains("authorization: bearer sk-saved"), "the saved key, at its own origin");
        let moved = store.draft_provider(Some(&saved.id), WireFormat::OpenaiChat, "https://elsewhere.example/v1", None);
        assert!(moved.err().unwrap().starts_with("Type the API key"), "never the saved key at another address");
        assert!(store.draft_provider(Some(&saved.id), WireFormat::OpenaiChat, "https://elsewhere.example/v1", Some("sk-typed")).is_ok());
        assert!(store.draft_provider(None, WireFormat::OpenaiChat, "ftp://files.example", None).is_err());
        assert!(store.draft_provider(None, WireFormat::OpenaiChat, "", None).is_err());
    }

    #[tokio::test]
    async fn a_new_connection_without_a_key_sends_none() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(folder.path()).unwrap();
        let (address, seen) = model_list_server().await;
        let provider = store.draft_provider(None, WireFormat::OpenaiChat, &address, None).unwrap();
        assert_eq!(provider.list_models().await.unwrap(), ["m"]);
        assert!(!seen.await.unwrap().contains("authorization:"));
        assert_eq!(store.catalog_path(), folder.path().join(crate::catalog::FILE));
    }

    #[test]
    fn a_models_max_output_is_optional_and_caps_requests() {
        let saved: Model = serde_json::from_str(r#"{"id":"m","context_window":200000}"#).unwrap();
        assert_eq!(saved.max_output, None, "models saved before the field existed have no limit");
        assert_eq!(saved.output_limit(), None);
        let limited = Model { max_output: Some(64_000), ..Model::new("m", None) };
        let written = serde_json::to_string(&limited).unwrap();
        assert_eq!(written, r#"{"id":"m","max_output":64000}"#);
        assert_eq!(serde_json::from_str::<Model>(&written).unwrap(), limited);
        assert_eq!(limited.output_limit(), Some(64_000));
        assert_eq!(Model { max_output: Some(u64::MAX), ..limited }.output_limit(), Some(u32::MAX));
    }

    #[test]
    fn a_connection_is_saved_with_its_key_kept_apart() {
        let folder = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        let added = store
            .add_connection(new("Testing"), " sk-secret-value \n")
            .unwrap();
        assert_eq!(added.base_url, "https://llm.example/v1");
        assert_eq!(
            added.models,
            [Model::new("big-model", Some(200_000))]
        );

        let state = fs::read_to_string(folder.path().join("state.json")).unwrap();
        assert!(state.contains("Testing") && state.contains("openai-chat"));
        assert!(
            !state.contains("sk-secret-value"),
            "the key must never reach state.json"
        );

        let reopened = Store::open(folder.path()).unwrap();
        let found = reopened.connection("testing").unwrap();
        assert_eq!(*found, added);
        assert!(reopened.provider(found).is_ok());
    }

    #[test]
    fn projects_are_added_once_pinned_and_removed_with_their_chats() {
        let folder = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        let project = store.add_project(work.path()).unwrap();
        assert_eq!(
            store.add_project(&work.path().join(".")).unwrap().id,
            project.id,
            "the same folder is one project"
        );
        assert!(store.add_project(&work.path().join("missing")).is_err());

        store.set_pinned(&project.id, true).unwrap();
        let first = store
            .create_chat(&project.id, "First", ModelChoice::default(), AgentMode::Build, None)
            .unwrap();
        let second = store
            .create_chat(&project.id, "Second", ModelChoice::default(), AgentMode::Build, None)
            .unwrap();
        assert_ne!(first.id, second.id);
        store.touch_chat(&first.id).unwrap();
        let titles: Vec<&str> = store
            .chats(&project.id)
            .iter()
            .map(|chat| chat.title.as_str())
            .collect();
        assert_eq!(
            titles,
            ["First", "Second"],
            "the chat used last comes first"
        );

        let reopened = Store::open(folder.path()).unwrap();
        assert!(reopened.project(&project.id).unwrap().pinned);
        assert_eq!(reopened.chats(&project.id).len(), 2);
        assert_eq!(store.last_used_project().map(|project| project.id.as_str()), Some(project.id.as_str()));

        store.remove_project(&project.id).unwrap();
        assert!(store.projects().is_empty());
        assert!(store.chat(&first.id).is_none());
    }

    #[test]
    fn folders_picked_together_are_added_and_persisted() {
        let folder = tempfile::tempdir().unwrap();
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let third = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        let picked = [first.path(), second.path(), third.path()].map(PathBuf::from);

        let summary = store.add_projects(&picked).unwrap();
        assert!(summary.failures.is_empty());
        assert_eq!(
            summary.projects.iter().map(|project| project.path.clone()).collect::<Vec<_>>(),
            picked.iter().map(|path| path.canonicalize().unwrap()).collect::<Vec<_>>(),
            "one project per folder, in pick order"
        );
        assert_eq!(store.projects().len(), 3);

        let reopened = Store::open(folder.path()).unwrap();
        assert_eq!(reopened.projects().len(), 3, "the batch is saved");
    }

    #[test]
    fn a_batch_adds_a_folder_it_already_has_only_once() {
        let folder = tempfile::tempdir().unwrap();
        let known = tempfile::tempdir().unwrap();
        let fresh = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        let existing = store.add_project(known.path()).unwrap();

        let summary = store
            .add_projects(&[known.path().into(), fresh.path().into(), fresh.path().join(".")])
            .unwrap();
        assert!(summary.failures.is_empty());
        assert_eq!(summary.projects.len(), 3, "one entry per picked folder");
        assert_eq!(summary.projects[0].id, existing.id, "the known folder keeps its project");
        assert_eq!(summary.projects[1].id, summary.projects[2].id, "both spellings are one project");
        assert_eq!(store.projects().len(), 2, "only the fresh folder is new");

        let reopened = Store::open(folder.path()).unwrap();
        assert_eq!(reopened.projects().len(), 2);
    }

    #[test]
    fn one_bad_folder_does_not_spoil_the_batch() {
        let folder = tempfile::tempdir().unwrap();
        let good = tempfile::tempdir().unwrap();
        let file = tempfile::tempdir().unwrap();
        let plain = file.path().join("plain.txt");
        fs::write(&plain, "not a folder").unwrap();
        let mut store = Store::open(folder.path()).unwrap();

        let summary = store
            .add_projects(&[good.path().into(), file.path().join("missing"), plain])
            .unwrap();
        assert_eq!(summary.projects.len(), 1, "the good folder is added all the same");
        assert_eq!(summary.projects[0].path, good.path().canonicalize().unwrap());
        assert_eq!(summary.failures.len(), 2, "both bad folders are named");
        assert!(summary.failures[0].contains("Could not open"), "{}", summary.failures[0]);
        assert!(summary.failures[1].contains("is not a folder"), "{}", summary.failures[1]);

        let reopened = Store::open(folder.path()).unwrap();
        assert_eq!(reopened.projects().len(), 1, "the good folder is saved");
    }

    #[test]
    fn a_batch_of_only_bad_folders_reports_them_without_failing() {
        let folder = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();

        let summary = store
            .add_projects(&[folder.path().join("missing-a"), folder.path().join("missing-b")])
            .unwrap();
        assert!(summary.projects.is_empty());
        assert_eq!(summary.failures.len(), 2, "each bad folder is named");

        let reopened = Store::open(folder.path()).unwrap();
        assert!(reopened.projects().is_empty(), "nothing new, nothing saved");
    }

    #[test]
    fn the_chat_area_needs_no_project() {
        let folder = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        assert!(store.projects().is_empty());
        let chat = store.create_area_chat("Hello", ModelChoice::default()).unwrap();
        assert_eq!(store.chat_folder(&chat), Some(store.scratch_folder(&chat)));
        assert_eq!(store.chat_area_chats().len(), 1);
        assert!(store.projects().is_empty(), "no project is made to hold it");
    }

    #[test]
    fn a_chat_area_chat_has_no_project_and_its_own_scratchpad() {
        let folder = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        let project = store.add_project(work.path()).unwrap();
        let code = store.create_chat(&project.id, "Code", ModelChoice::default(), AgentMode::Build, None).unwrap();
        let chat = store.create_area_chat("Hello", ModelChoice::default()).unwrap();
        assert_eq!((chat.kind, chat.project.as_deref(), chat.mode), (ChatKind::Chat, None, AgentMode::Build));
        let scratch = store.scratch_folder(&chat);
        assert!(scratch.is_dir(), "made before any run can freeze the session's folder");
        assert_eq!(fs::metadata(&scratch).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(store.chat_folder(&chat), Some(scratch.clone()));
        assert_eq!(store.chat_folder(&code), Some(project.path.clone()));

        // Each area lists its own; a Chat chat is never a project's.
        assert_eq!(store.chat_area_chats().iter().map(|listed| listed.id.as_str()).collect::<Vec<_>>(), [chat.id.as_str()]);
        assert_eq!(store.chats(&project.id).len(), 1);
        store.set_mode(&chat.id, AgentMode::Plan).unwrap();
        assert_eq!(store.chat(&chat.id).unwrap().mode, AgentMode::Build, "a Chat chat stays in Build");

        // Chats saved before the Chat area load as Code chats of their project.
        let old: Chat = serde_json::from_str(r#"{"id":"c","project":"p","title":"t","session":"c.jsonl","created":1,"updated":1}"#).unwrap();
        assert_eq!((old.kind, old.project.as_deref()), (ChatKind::Code, Some("p")));
        let saved = serde_json::to_value(&old).unwrap();
        assert!(saved.get("kind").is_none() && saved.get("archived").is_none(), "a Code chat is written as before");

        let reopened = Store::open(folder.path()).unwrap();
        assert_eq!(reopened.chat(&chat.id).unwrap().kind, ChatKind::Chat);
        store.delete_chat(&chat.id).unwrap();
        assert!(!scratch.exists(), "the scratchpad goes with the chat");
    }

    #[test]
    fn a_projectless_chat_has_its_own_workspace_and_lists_apart() {
        let folder = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        let chat = store.create_projectless_chat("Snake game", ModelChoice::default(), AgentMode::Build, None).unwrap();
        assert_eq!((chat.kind, chat.project.as_deref()), (ChatKind::Code, None));
        let workspace = store.workspace_folder(&chat);
        assert!(workspace.is_dir(), "made before any run can freeze the session's folder");
        assert_eq!(fs::metadata(&workspace).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(store.chat_folder(&chat), Some(workspace.clone()));
        assert_eq!(store.unprojected_code_chats().iter().map(|listed| listed.id.as_str()).collect::<Vec<_>>(), [chat.id.as_str()]);
        assert!(store.chat_area_chats().is_empty() && store.projects().is_empty());
        // Plan and Ultra are a Code chat's to use, project or not.
        store.set_mode(&chat.id, AgentMode::Plan).unwrap();
        assert_eq!(store.chat(&chat.id).unwrap().mode, AgentMode::Plan);

        store.delete_chat(&chat.id).unwrap();
        assert!(!workspace.exists(), "the workspace goes with the chat");
        assert!(store.unprojected_code_chats().is_empty());
    }

    #[test]
    fn adopting_a_folder_turns_a_projectless_chat_into_a_project_chat() {
        let folder = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        let target = tempfile::tempdir().unwrap();
        let chat = store.create_projectless_chat("Snake game", ModelChoice::default(), AgentMode::Build, None).unwrap();
        let workspace = store.workspace_folder(&chat);
        // A chat that has run: its session lives in the workspace.
        let session_path = store.session_path(&chat);
        let mut session = wack_agent::Session::create(&session_path, &workspace).unwrap();
        session.push(wack_llm::Message::user("build it"), None).unwrap();
        drop(session);

        let adopted = store.adopt_project_folder(&chat.id, target.path()).unwrap();
        let project = store.projects()[0].clone();
        assert_eq!(adopted.project.as_deref(), Some(project.id.as_str()));
        assert_eq!(project.path, target.path().canonicalize().unwrap());
        assert!(store.unprojected_code_chats().is_empty());
        assert_eq!(store.chats(&project.id).len(), 1);
        assert_eq!(store.chat_folder(&adopted), Some(project.path.clone()));
        // The session moved with it; the conversation is intact.
        let reopened = wack_agent::Session::open(&session_path).unwrap();
        assert_eq!(reopened.cwd(), project.path);
        assert_eq!(reopened.messages().len(), 1);
        // A second adoption, or a Chat chat, is refused.
        assert!(store.adopt_project_folder(&chat.id, target.path()).is_err());
        let area = store.create_area_chat("Hi", ModelChoice::default()).unwrap();
        assert!(store.adopt_project_folder(&area.id, target.path()).is_err());

        // Adopting a folder that is already a project links to it rather than duplicating it.
        let other = store.create_projectless_chat("Chess", ModelChoice::default(), AgentMode::Build, None).unwrap();
        store.adopt_project_folder(&other.id, target.path()).unwrap();
        assert_eq!(store.projects().len(), 1, "no duplicate project");
        assert_eq!(store.chat(&other.id).unwrap().project.as_deref(), Some(project.id.as_str()));

        // Disaster recovery: a session in a workspace becomes a no-project chat, not a project.
        let mut state = State::default();
        let (chats, projects) = readopt_sessions(folder.path(), &mut state);
        assert!(projects <= 1);
        let recovered = state.chats.iter().find(|listed| listed.session == chat.session).unwrap();
        // The adopted chat's session names the project, so it recovers as a project chat.
        assert_eq!(recovered.kind, ChatKind::Code);
        let _ = chats;
    }

    #[test]
    fn recovery_reads_workspace_sessions_as_projectless() {
        let folder = tempfile::tempdir().unwrap();
        let workspaces = folder.path().join("workspaces/chat-xyz");
        fs::create_dir_all(&workspaces).unwrap();
        fs::create_dir_all(folder.path().join("sessions")).unwrap();
        let path = folder.path().join("sessions/chat-xyz.jsonl");
        let mut session = wack_agent::Session::create(&path, &workspaces).unwrap();
        session.push(wack_llm::Message::user("hello"), None).unwrap();
        drop(session);

        let mut state = State::default();
        let (_, projects) = readopt_sessions(folder.path(), &mut state);
        assert_eq!(projects, 0, "no project is invented for a workspace");
        assert_eq!(state.chats.len(), 1);
        assert_eq!((state.chats[0].kind, state.chats[0].project.as_deref()), (ChatKind::Code, None));
    }

    #[test]
    fn archiving_moves_a_chat_to_its_areas_archive_and_back() {
        let folder = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        let first = store.create_area_chat("First", ModelChoice::default()).unwrap();
        let second = store.create_area_chat("Second", ModelChoice::default()).unwrap();
        store.set_archived(&first.id, true).unwrap();
        assert_eq!(store.chat_area_chats().len(), 1);
        assert_eq!(store.archived_chats(ChatKind::Chat)[0].id, first.id);
        assert!(store.archived_chats(ChatKind::Code).is_empty());
        // In the same millisecond or not, the order is the archiving's.
        store.set_archived(&second.id, true).unwrap();
        let order: Vec<&str> = store.archived_chats(ChatKind::Chat).iter().map(|chat| chat.title.as_str()).collect();
        assert_eq!(order, ["Second", "First"], "the latest archived first");
        let reopened = Store::open(folder.path()).unwrap();
        assert!(reopened.chat(&first.id).unwrap().is_archived());
        store.set_archived(&first.id, false).unwrap();
        assert!(!store.chat(&first.id).unwrap().is_archived());
        assert_eq!(store.chat_area_chats().len(), 1);
    }

    #[test]
    fn each_area_remembers_its_own_last_model() {
        let folder = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        let code = ModelChoice { model: Some("code-model".into()), ..ModelChoice::default() };
        store.set_choice(ChatKind::Code, None, code.clone()).unwrap();
        assert_eq!(store.defaults_for(ChatKind::Chat), &code, "Chat starts from Code's until it has its own");
        let chat_pick = ModelChoice { model: Some("chat-model".into()), ..ModelChoice::default() };
        let chat = store.create_area_chat("Hi", ModelChoice::default()).unwrap();
        // Picking for a Chat chat sets the Chat area's default, whatever area is named.
        store.set_choice(ChatKind::Code, Some(&chat.id), chat_pick.clone()).unwrap();
        assert_eq!(store.defaults_for(ChatKind::Chat), &chat_pick);
        assert_eq!(store.defaults_for(ChatKind::Code), &code);
        assert_eq!(Store::open(folder.path()).unwrap().defaults_for(ChatKind::Chat), &chat_pick);
    }

    #[test]
    fn deleting_a_chat_deletes_its_file() {
        let folder = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        let project = store.add_project(work.path()).unwrap();
        let chat = store
            .create_chat(&project.id, "Doomed", ModelChoice::default(), AgentMode::Build, None)
            .unwrap();
        let path = store.session_path(&chat);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "{}\n").unwrap();
        store.delete_chat(&chat.id).unwrap();
        assert!(!path.exists());
        assert!(store.chat(&chat.id).is_none());
    }

    #[test]
    fn a_chat_records_dismissed_suggestions_and_its_origin() {
        let folder = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        let project = store.add_project(work.path()).unwrap();
        let origin = store
            .create_chat(&project.id, "Origin", ModelChoice::default(), AgentMode::Build, None)
            .unwrap();
        let started = store
            .create_chat(
                &project.id,
                "Fix the flash",
                ModelChoice::default(),
                AgentMode::Plan,
                Some(SuggestionOrigin { chat: origin.id.clone(), suggestion: "sug-1".into() }),
            )
            .unwrap();
        assert_eq!(started.origin.as_ref().unwrap().chat, origin.id);
        assert_eq!(started.origin.as_ref().unwrap().suggestion, "sug-1");

        store.set_suggestion_dismissed(&origin.id, "sug-2", true).unwrap();
        store.set_suggestion_dismissed(&origin.id, "sug-3", true).unwrap();
        store.set_suggestion_dismissed(&origin.id, "sug-3", false).unwrap();

        let reopened = Store::open(folder.path()).unwrap();
        let origin = reopened.chat(&origin.id).unwrap();
        assert_eq!(origin.dismissed_suggestions, ["sug-2"], "restored suggestions do not stay dismissed");
        let started = reopened.chat(&started.id).unwrap();
        assert_eq!(started.origin.as_ref().unwrap().suggestion, "sug-1");
    }

    #[test]
    fn a_choice_resolves_through_the_defaults() {
        let folder = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        assert_eq!(
            store.resolve(&ModelChoice::default()),
            None,
            "nothing to talk to yet"
        );
        let first = store.add_connection(new("First"), "k1").unwrap();
        let mut two_models = new("Second");
        two_models.models = vec![
            Model::new("a", None),
            Model { efforts: vec![Reasoning::Off, Reasoning::Medium, Reasoning::High], ..Model::new("b", Some(64_000)) },
        ];
        let second = store.add_connection(two_models, "k2").unwrap();

        let resolved = store.resolve(&ModelChoice::default()).unwrap();
        assert_eq!(
            resolved.connection.id, first.id,
            "with no default, the first connection"
        );

        let picked = ModelChoice {
            connection: Some(second.id.clone()),
            model: Some("b".into()),
            effort: Some(Reasoning::High),
        };
        store.set_choice(ChatKind::Code, None, picked).unwrap();
        let resolved = store.resolve(&ModelChoice::default()).unwrap();
        assert_eq!(
            (
                resolved.model.id.as_str(),
                resolved.model.context_window,
                resolved.effort
            ),
            ("b", Some(64_000), Reasoning::High)
        );

        let gone = ModelChoice {
            connection: Some("connection-gone".into()),
            model: Some("zzz".into()),
            effort: None,
        };
        assert_eq!(
            store.resolve(&gone),
            None,
            "a removed connection never silently falls back to the default"
        );
        let removed_model = ModelChoice {
            connection: Some(second.id.clone()),
            model: Some("zzz".into()),
            effort: None,
        };
        assert_eq!(
            store.resolve(&removed_model),
            None,
            "a removed model never silently falls back to another model on the same connection"
        );

        // New chats' defaults do fall back when the remembered default is gone.
        store.set_choice(ChatKind::Code, None, gone).unwrap();
        let resolved = store.resolve_default(ChatKind::Code).unwrap();
        assert_eq!(resolved.connection.id, first.id, "a new chat falls back to the first enabled connection");
        assert_eq!(resolved.model.id, "big-model");
    }

    #[test]
    fn a_connection_switched_off_is_skipped_and_kept() {
        let folder = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        let first = store.add_connection(new("First"), "k1").unwrap();
        let second = store.add_connection(new("Second"), "k2").unwrap();
        let project = tempfile::tempdir().unwrap();
        let project = store.add_project(project.path()).unwrap();
        let picked = ModelChoice {
            connection: Some(first.id.clone()),
            model: Some("big-model".into()),
            effort: None,
        };
        let chat = store
            .create_chat(&project.id, "Uses first", picked.clone(), AgentMode::Build, None)
            .unwrap();

        store.set_connection_enabled(&first.id, false).unwrap();
        assert_eq!(store.resolve(&picked), None, "an off connection never silently falls back to another");
        assert_eq!(store.chat_model_problem(&chat), Some(MODEL_MISSING_MESSAGE));
        assert_eq!(store.resolve_chat(&chat).unwrap_err(), MODEL_MISSING_MESSAGE);
        assert_eq!(
            store.resolve_default(ChatKind::Code).unwrap().connection.id,
            second.id,
            "a new chat falls back to an enabled connection"
        );
        assert_eq!(store.enabled_connections().count(), 1);
        assert!(store.has_key(&first.id), "off keeps the key");
        assert_eq!(store.chat(&chat.id).unwrap().choice, picked, "the chat's choice is kept");

        let reopened = Store::open(folder.path()).unwrap();
        assert!(!reopened.connection("first").unwrap().enabled, "off is saved");

        store.set_connection_enabled(&second.id, false).unwrap();
        assert_eq!(store.resolve(&picked), None, "with every connection off, nothing to use");
        assert_eq!(store.resolve_default(ChatKind::Code), None);

        store.set_connection_enabled(&first.id, true).unwrap();
        assert_eq!(store.resolve(&picked).unwrap().connection.id, first.id, "on again, chosen again");
        assert_eq!(store.chat_model_problem(&chat), None);
    }

    #[test]
    fn creating_a_chat_with_unset_choice_pins_its_resolved_model() {
        let folder = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        let first = store.add_connection(new("First"), "k1").unwrap();
        let second = store.add_connection(new("Second"), "k2").unwrap();
        let project = store.add_project(work.path()).unwrap();

        let chat = store
            .create_chat(&project.id, "Pinned", ModelChoice::default(), AgentMode::Build, None)
            .unwrap();
        assert_eq!(chat.choice.connection.as_deref(), Some(first.id.as_str()));
        assert_eq!(chat.choice.model.as_deref(), Some("big-model"));

        // Changing the default or removing the first connection never silently moves this chat.
        store
            .set_choice(
                ChatKind::Code,
                None,
                ModelChoice { connection: Some(second.id.clone()), model: Some("big-model".into()), effort: None },
            )
            .unwrap();
        assert_eq!(store.resolve_chat(&chat).unwrap().connection.id, first.id);

        store.remove_connection(&first.id).unwrap();
        assert_eq!(store.resolve_chat(&chat).unwrap_err(), MODEL_MISSING_MESSAGE);
        assert_eq!(store.chat_model_problem(&chat), Some(MODEL_MISSING_MESSAGE));
    }

    #[test]
    fn a_connection_saved_before_the_switch_loads_as_on() {
        let saved = r#"{"id":"c","name":"Old","format":"openai-chat","base_url":"https://x","models":[]}"#;
        let connection: Connection = serde_json::from_str(saved).unwrap();
        assert!(connection.enabled);
        assert!(!serde_json::to_string(&connection).unwrap().contains("enabled"), "on is the default, not written");
    }

    #[test]
    fn mode_reasoning_and_the_planning_setting_are_saved() {
        let folder = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        let project = store.add_project(work.path()).unwrap();
        let choice = ModelChoice { effort: Some(Reasoning::Ultra), ..ModelChoice::default() };
        let chat = store.create_chat(&project.id, "Plan it", choice, AgentMode::Build, None).unwrap();
        store.set_mode(&chat.id, AgentMode::Plan).unwrap();
        store.set_planning_unrestricted(true).unwrap();

        let store = Store::open(folder.path()).unwrap();
        let chat = store.chat(&chat.id).unwrap();
        assert_eq!(chat.mode, AgentMode::Plan);
        assert_eq!(chat.choice.effort, Some(Reasoning::Ultra));
        assert!(store.planning_unrestricted());
        // Legacy "ultraplan" saved in state.json migrates cleanly to Plan.
        let legacy_ultra: Chat = serde_json::from_str(r#"{"id":"u","project":"p","title":"t","session":"u.jsonl","created":1,"updated":1,"mode":"ultraplan"}"#).unwrap();
        assert_eq!(legacy_ultra.mode, AgentMode::Plan);

        // Ultra is the top effort plus an instruction; the provider never hears the word.
        assert_eq!(Reasoning::Ultra.effort(), Some(Effort::Max));
        assert_eq!(Reasoning::Off.effort(), None);
        assert_eq!(Reasoning::parse("off"), Some(Reasoning::Off));
        assert_eq!(Reasoning::parse("minimal"), Some(Reasoning::Minimal));
        assert_eq!(Reasoning::parse("ultra"), Some(Reasoning::Ultra));
        assert_eq!(Reasoning::parse("xhigh"), Some(Reasoning::Xhigh));
        assert_eq!(serde_json::to_string(&Reasoning::Xhigh).unwrap(), "\"xhigh\"");
        // A chat saved before modes existed is a Build chat.
        let old: Chat = serde_json::from_str(r#"{"id":"c","project":"p","title":"t","session":"c.jsonl","created":1,"updated":1,"choice":{"effort":"high"}}"#).unwrap();
        assert_eq!((old.mode, old.choice.effort), (AgentMode::Build, Some(Reasoning::High)));
    }

    #[test]
    fn titles_come_from_the_first_line() {
        assert_eq!(
            title_from("\n  Fix the decoder\nand more"),
            "Fix the decoder"
        );
        let long =
            "Make retries honour Retry-After when the server sends it, in seconds or as a date";
        let title = title_from(long);
        assert!(
            title.ends_with('…') && title.chars().count() <= 61,
            "{title}"
        );
        assert_eq!(title_from("   "), "New chat");
    }

    #[test]
    fn bad_connections_are_refused_and_removal_forgets_the_key() {
        let folder = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        assert!(store.add_connection(new("Testing"), "").is_err());
        assert!(
            store
                .add_connection(
                    NewConnection {
                        base_url: "llm.example".into(),
                        ..new("A")
                    },
                    "k"
                )
                .is_err()
        );
        assert!(
            store
                .add_connection(
                    NewConnection {
                        models: vec![],
                        ..new("B")
                    },
                    "k"
                )
                .is_err()
        );
        assert!(store.connections().is_empty());

        let added = store
            .add_connection(new("Testing"), "sk-secret-value")
            .unwrap();
        assert!(
            store
                .add_connection(new("TESTING"), "k")
                .unwrap_err()
                .contains("already")
        );
        store.remove_connection(&added.id).unwrap();
        assert!(store.connections().is_empty());
        assert!(
            !fs::read_to_string(folder.path().join("secrets.json"))
                .unwrap()
                .contains("sk-secret-value")
        );
    }

    #[test]
    fn a_connection_is_updated_in_place_and_keeps_its_key() {
        let folder = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        let added = store.add_connection(new("Testing"), "sk-first").unwrap();
        store.set_connection_enabled(&added.id, false).unwrap();

        let updated = store
            .update_connection(
                &added.id,
                NewConnection {
                    name: "Testing renamed".into(),
                    format: WireFormat::AnthropicMessages,
                    base_url: "https://other.example/v1/".into(),
                    models: vec![Model::new(" new-model ", Some(64_000))],
                },
                None,
            )
            .unwrap();
        assert_eq!(updated.id, added.id, "the id is what chats chose");
        assert!(!updated.enabled, "the switch is left as it was");
        assert_eq!(updated.name, "Testing renamed");
        assert_eq!(updated.base_url, "https://other.example", "Anthropic canonicalisation strips /v1");
        assert_eq!(updated.models[0].id, "new-model");
        assert!(store.has_key(&added.id), "no key given keeps the saved one");
        assert!(store.provider(&updated).is_ok());

        let second = store.add_connection(new("Second"), "sk-second").unwrap();
        assert!(
            store
                .update_connection(
                    &second.id,
                    NewConnection {
                        name: "TESTING RENAMED".into(),
                        ..new("Ignored")
                    },
                    None
                )
                .unwrap_err()
                .contains("already")
        );
        assert!(store.update_connection("missing", new("X"), None).is_err());

        let with_new_key = store
            .update_connection(&added.id, new("Testing"), Some(" sk-new "))
            .unwrap();
        assert!(store.provider(&with_new_key).is_ok());
        let secrets = fs::read_to_string(folder.path().join("secrets.json")).unwrap();
        assert!(secrets.contains("sk-new") && !secrets.contains("sk-first"));
    }

    #[test]
    fn a_connection_key_is_revealed_only_when_asked_for() {
        let folder = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        let added = store.add_connection(new("Testing"), "sk-reveal-me").unwrap();
        assert_eq!(store.reveal_connection_key(&added.id).unwrap(), "sk-reveal-me");
        assert_eq!(store.reveal_connection_key("missing").unwrap_err(), "That connection is no longer there.");

        // A connection switched off keeps its key, so the eye still has something to show.
        store.set_connection_enabled(&added.id, false).unwrap();
        assert_eq!(store.reveal_connection_key(&added.id).unwrap(), "sk-reveal-me");

        // Removing the connection forgets the key with it.
        store.remove_connection(&added.id).unwrap();
        assert!(store.reveal_connection_key(&added.id).is_err());

        // A search provider's key is never reachable this way, whatever id it is given.
        use crate::web::{SearchDraft, search::SearchKind};
        let search = store.save_search_provider(&SearchDraft::new(SearchKind::Brave), Some("bk-search-key")).unwrap();
        assert!(store.reveal_connection_key(&search).is_err());
    }

    #[test]
    fn appearance_is_kept_and_unused_pictures_are_deleted() {
        let folder = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        let import = |name: &str, colour: [u8; 3], store: &Store| {
            let picture = folder.path().join(name);
            image::RgbImage::from_pixel(40, 20, image::Rgb(colour)).save(&picture).unwrap();
            crate::appearance::import_backdrop(&picture, &store.backgrounds_folder()).unwrap()
        };
        let first = import("sky.png", [30, 90, 200], &store);
        let second = import("sand.png", [200, 170, 90], &store);
        let mut appearance = Appearance { mode: crate::Mode::Dark, theme: crate::ThemeName::Rose, ..Appearance::default() };
        appearance.add(first.clone());
        appearance.add(second.clone());
        store.set_appearance(appearance).unwrap();

        let reopened = Store::open(folder.path()).unwrap();
        assert_eq!(reopened.appearance().backdrop().map(|picture| picture.file.as_str()), Some(second.file.as_str()));
        assert_eq!(reopened.appearance().theme, crate::ThemeName::Rose);
        let mut hidden = store.appearance().clone();
        hidden.show(None);
        store.set_appearance(hidden).unwrap();
        assert!(store.backdrop_path(&first).exists() && store.backdrop_path(&second).exists(), "a picture not shown is kept");

        let mut fewer = store.appearance().clone();
        fewer.remove(&first.file);
        store.set_appearance(fewer).unwrap();
        assert!(!store.backdrop_path(&first).exists(), "the copy goes with the picture");
        assert!(!store.backgrounds_folder().join(crate::appearance::soft_name(&first.file)).exists());
        assert!(!store.backdrop_thumb_path(&first).exists());
        let mut missing = Appearance::default();
        missing.add(first);
        assert!(store.set_appearance(missing).is_err(), "a picture that is gone is refused");

        // A copy deleted behind WackCode's back is let go of when the store opens.
        std::fs::remove_file(store.backdrop_path(&second)).unwrap();
        assert!(Store::open(folder.path()).unwrap().appearance().pictures.is_empty());
    }

    #[test]
    fn a_picture_imported_before_measuring_is_measured_on_open() {
        let folder = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        let picture = folder.path().join("grey.png");
        image::RgbImage::from_pixel(40, 20, image::Rgb([119, 119, 119])).save(&picture).unwrap();
        let backdrop = crate::appearance::import_backdrop(&picture, &store.backgrounds_folder()).unwrap();
        let unmeasured = Backdrop { shade: None, ..backdrop.clone() };
        let mut appearance = Appearance::default();
        appearance.add(unmeasured);
        store.set_appearance(appearance).unwrap();

        std::fs::remove_file(store.backdrop_thumb_path(&backdrop)).unwrap();
        let reopened = Store::open(folder.path()).unwrap();
        assert!(reopened.backdrop_thumb_path(&backdrop).exists(), "a picture from before thumbnails gets one on open");
        let [dark, light] = reopened.appearance().backdrop().unwrap().shade.expect("measured on open");
        assert!(dark.abs_diff(119) <= 2 && light.abs_diff(119) <= 2, "{dark} to {light}");
        let again = Store::open(folder.path()).unwrap();
        assert!(again.appearance().backdrop().unwrap().shade.is_some(), "and the measure is saved");
    }

    #[test]
    fn shuffle_backdrop_on_open_persists_rotation_and_theme() {
        let folder = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        let import = |name: &str, rgb: [u8; 3]| {
            let source = folder.path().join(name);
            image::RgbImage::from_pixel(40, 20, image::Rgb(rgb)).save(&source).unwrap();
            crate::appearance::import_backdrop(&source, &store.backgrounds_folder()).unwrap()
        };
        let first = import("first.png", [40, 80, 120]);
        let second = import("second.png", [120, 40, 80]);
        let third = import("third.png", [80, 120, 40]);

        let mut appearance = Appearance::default();
        appearance.add(first.clone());
        appearance.choose_theme(crate::ThemeName::Lagoon);
        appearance.add(second.clone());
        appearance.choose_theme(crate::ThemeName::Solar);
        appearance.add(third.clone());
        appearance.choose_theme(crate::ThemeName::Rose);
        appearance.show(Some(&first.file));
        store.set_appearance(appearance).unwrap();

        // Off: nothing rotates.
        assert!(!store.shuffle_backdrop_on_open().unwrap());
        assert_eq!(store.appearance().shown.as_deref(), Some(first.file.as_str()));

        // On, but no picture showing: nothing rotates.
        let mut hidden = store.appearance().clone();
        hidden.shuffle = true;
        hidden.show(None);
        store.set_appearance(hidden).unwrap();
        assert!(!store.shuffle_backdrop_on_open().unwrap());
        assert_eq!(store.appearance().shown, None);

        // On with a picture showing: rotates to another picture, brings back its theme, and saves.
        let mut shown = store.appearance().clone();
        shown.show(Some(&first.file));
        store.set_appearance(shown).unwrap();
        assert!(store.shuffle_backdrop_on_open().unwrap());
        let picked = store.appearance().shown.as_deref().unwrap().to_string();
        assert!(picked == second.file || picked == third.file, "got {picked}");
        let expected = if picked == second.file { crate::ThemeName::Solar } else { crate::ThemeName::Rose };
        assert_eq!(store.appearance().theme, expected);

        let reopened = Store::open(folder.path()).unwrap();
        assert_eq!(reopened.appearance().shown.as_deref(), Some(picked.as_str()));
        assert_eq!(reopened.appearance().theme, expected);
        assert!(reopened.appearance().shuffle);

        // Down to one picture: nothing to switch to.
        let mut one = store.appearance().clone();
        one.remove(&second.file);
        one.remove(&third.file);
        one.show(Some(&first.file));
        store.set_appearance(one).unwrap();
        assert!(!store.shuffle_backdrop_on_open().unwrap());
        assert_eq!(store.appearance().shown.as_deref(), Some(first.file.as_str()));
    }

    #[test]
    fn project_commands_are_trimmed_validated_and_persisted() {
        let folder = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        let project = store.add_project(work.path()).unwrap();
        assert_eq!(project.build_command, None);
        assert_eq!(project.run_command, None);

        let updated = store
            .set_project_command(&project.id, CommandKind::Build, Some("  cargo test --workspace  "))
            .unwrap();
        assert_eq!(updated.command(CommandKind::Build), Some("cargo test --workspace"));
        assert_eq!(updated.command(CommandKind::Run), None);

        let updated = store
            .set_project_command(&project.id, CommandKind::Run, Some("cargo run\n"))
            .unwrap();
        assert_eq!(updated.command(CommandKind::Run), Some("cargo run"));

        assert!(
            store
                .set_project_command(&project.id, CommandKind::Build, Some("bad\0cmd"))
                .is_err()
        );

        let cleared = store
            .set_project_command(&project.id, CommandKind::Build, Some("   "))
            .unwrap();
        assert_eq!(cleared.command(CommandKind::Build), None);

        let reopened = Store::open(folder.path()).unwrap();
        let persisted = reopened.project(&project.id).unwrap();
        assert_eq!(persisted.command(CommandKind::Build), None);
        assert_eq!(persisted.command(CommandKind::Run), Some("cargo run"));
    }

    #[test]
    fn automatic_titles_are_off_until_a_usable_model_is_chosen() {
        use crate::title::AutoTitleConfig;
        let folder = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        assert_eq!(store.auto_title(), &AutoTitleConfig::default());
        assert!(store.title_setup().is_none(), "off: no request");

        let on_without_model = AutoTitleConfig { enabled: true, ..AutoTitleConfig::default() };
        assert_eq!(store.set_auto_title(on_without_model).unwrap_err(), "Choose a model for automatic titles.");

        let connection = store.add_connection(new("Small"), "key").unwrap();
        let model = connection.models[0].id.clone();
        let wrong = AutoTitleConfig { enabled: true, connection: Some(connection.id.clone()), model: Some("missing".into()) };
        assert!(store.set_auto_title(wrong).is_err());

        let chosen = AutoTitleConfig { enabled: true, connection: Some(connection.id.clone()), model: Some(model.clone()) };
        store.set_auto_title(chosen.clone()).unwrap();
        let (_, _, asked) = store.title_setup().unwrap().unwrap();
        assert_eq!(asked.id, model);
        let reopened = Store::open(folder.path()).unwrap();
        assert_eq!(reopened.auto_title(), &chosen, "saved");

        store.set_connection_enabled(&connection.id, false).unwrap();
        assert!(store.title_setup().unwrap().is_err(), "an off connection can't title");
        store.set_connection_enabled(&connection.id, true).unwrap();
        store.remove_connection(&connection.id).unwrap();
        assert!(store.title_setup().unwrap().is_err(), "a removed connection can't either");

        let off = AutoTitleConfig { enabled: false, ..chosen };
        store.set_auto_title(off).unwrap();
        assert!(store.title_setup().is_none());
    }

    #[test]
    fn autocomplete_requires_its_own_model_and_remembers_both_switches() {
        let folder = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        let mut config = store.autocomplete().clone();
        assert!(config.personalize && !config.profiles_enabled());
        assert!(store.autocomplete_setup().is_none());
        config.helper.enabled = true;
        assert!(store.set_autocomplete(config.clone()).is_err());
        let connection = store.add_connection(new("Small"), "key").unwrap();
        config.helper.connection = Some(connection.id.clone());
        config.helper.model = Some(connection.models[0].id.clone());
        config.personalize = false;
        store.set_autocomplete(config.clone()).unwrap();
        assert!(store.autocomplete_setup().unwrap().is_ok());
        assert!(store.summary_setup().is_none() && store.title_setup().is_none());
        assert_eq!(Store::open(folder.path()).unwrap().autocomplete(), &config);
        store.set_connection_enabled(&connection.id, false).unwrap();
        assert!(store.autocomplete_setup().unwrap().is_err());
        config.helper.enabled = false;
        store.set_autocomplete(config).unwrap();
        assert!(store.autocomplete_setup().is_none());
    }

    #[test]
    fn step_summaries_are_off_until_a_usable_model_is_chosen_and_apart_from_titles() {
        use crate::step_summary::StepSummaryConfig;
        let folder = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        assert_eq!(store.step_summary(), &StepSummaryConfig::default());
        assert!(store.summary_setup().is_none(), "off: no request");

        let on_without_model = StepSummaryConfig { enabled: true, ..StepSummaryConfig::default() };
        assert_eq!(store.set_step_summary(on_without_model).unwrap_err(), "Choose a model for step summaries.");

        let connection = store.add_connection(new("Small"), "key").unwrap();
        let model = connection.models[0].id.clone();
        let chosen = StepSummaryConfig { enabled: true, connection: Some(connection.id.clone()), model: Some(model.clone()) };
        store.set_step_summary(chosen.clone()).unwrap();
        let (_, _, asked) = store.summary_setup().unwrap().unwrap();
        assert_eq!(asked.id, model);
        assert!(store.title_setup().is_none(), "titles keep their own setting");
        assert_eq!(Store::open(folder.path()).unwrap().step_summary(), &chosen, "saved");

        store.set_connection_enabled(&connection.id, false).unwrap();
        assert_eq!(
            store.summary_setup().unwrap().err().as_deref(),
            Some("Switch on Small before using it for step summaries.")
        );
    }

    #[test]
    fn a_model_offers_only_the_efforts_it_lists() {
        let plain = Model::new("plain", None);
        assert_eq!(plain.choices(), vec![Reasoning::Off], "listing nothing, it does not reason");
        assert_eq!(plain.pick(Some(Reasoning::High)), Reasoning::Off);
        assert_eq!(plain.effort_for(Reasoning::Off), None);

        let thinking = Model { efforts: vec![Reasoning::High, Reasoning::Off, Reasoning::Low, Reasoning::Ultra], ..Model::new("t", None) };
        assert_eq!(thinking.levels(), vec![Reasoning::Off, Reasoning::Low, Reasoning::High], "sorted, never Ultra");
        assert_eq!(thinking.choices().last(), Some(&Reasoning::Ultra), "Ultra sits on top of a model that reasons");
        assert_eq!(thinking.pick(Some(Reasoning::Low)), Reasoning::Low);
        assert_eq!(thinking.pick(Some(Reasoning::Max)), Reasoning::Off, "no Medium: its lowest");
        assert_eq!(thinking.effort_for(Reasoning::Ultra), Some(Effort::High), "Ultra sends its highest level");

        let medium = Model { efforts: vec![Reasoning::Low, Reasoning::Medium], ..Model::new("m", None) };
        assert_eq!(medium.pick(None), Reasoning::Medium, "Medium when it lists it");

        // Saved before the list existed: no reasoning.
        let old: Model = serde_json::from_str(r#"{"id":"old"}"#).unwrap();
        assert_eq!(old.choices(), vec![Reasoning::Off]);
        assert_eq!(serde_json::to_string(&old).unwrap(), r#"{"id":"old"}"#);
    }

    #[test]
    fn browser_settings_default_and_round_trip() {
        let folder = tempfile::tempdir().unwrap();
        fs::write(folder.path().join("state.json"), r#"{"browser":{"new_tab_size":"phone"}}"#).unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        assert!(store.browser_config().agent_opens_pane, "a missing field keeps its default");
        assert_eq!(store.browser_config().default_viewport, wack_browser::Viewport::Phone);
        // Written while Fit was the default: new tabs now open landscape.
        fs::write(folder.path().join("state.json"), r#"{"browser":{"default_viewport":"fit"}}"#).unwrap();
        assert_eq!(Store::open(folder.path()).unwrap().browser_config().default_viewport, wack_browser::Viewport::Desktop);
        fs::write(folder.path().join("state.json"), r#"{"browser":{"new_tab_size":"phone"}}"#).unwrap();
        store.set_browser_config(BrowserConfig { agent_opens_pane: false, default_viewport: wack_browser::Viewport::Tablet }).unwrap();
        let reopened = Store::open(folder.path()).unwrap();
        assert_eq!(reopened.browser_config(), &BrowserConfig { agent_opens_pane: false, default_viewport: wack_browser::Viewport::Tablet });
    }

    #[test]
    fn commit_attribution_defaults_on_and_round_trips_off() {
        let folder = tempfile::tempdir().unwrap();
        // A state.json saved before Settings › Git existed loads with attribution on.
        fs::write(folder.path().join("state.json"), "{}").unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        assert!(store.git_config().commit_attribution);

        // An empty `git` object also defaults to on.
        fs::write(folder.path().join("state.json"), r#"{"git":{}}"#).unwrap();
        let store_empty = Store::open(folder.path()).unwrap();
        assert!(store_empty.git_config().commit_attribution);

        store.set_git_config(crate::GitConfig { commit_attribution: false }).unwrap();
        let reopened = Store::open(folder.path()).unwrap();
        assert!(!reopened.git_config().commit_attribution);
    }

    #[test]
    fn window_state_defaults_absent_and_round_trips() {
        let folder = tempfile::tempdir().unwrap();
        fs::write(folder.path().join("state.json"), r#"{"ui":{"sidebar_hidden":true}}"#).unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        assert_eq!(store.ui().window, None);
        assert!(store.ui().sidebar_hidden);

        let geometry = WindowState {
            width: 1420.,
            height: 880.,
            x: Some(120.),
            y: Some(64.),
            display: Some("11111111-2222-3333-4444-555555555555".into()),
        };
        store.set_window(geometry.clone()).unwrap();

        let reopened = Store::open(folder.path()).unwrap();
        assert_eq!(reopened.ui().window, Some(geometry));
        assert!(reopened.ui().sidebar_hidden);
    }

    #[test]
    fn keyless_local_connections_work_while_remote_ones_still_need_a_key() {
        let folder = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        let local = store
            .add_connection(
                NewConnection {
                    name: "Ollama".into(),
                    format: WireFormat::OpenaiChat,
                    base_url: "http://localhost:11434/v1/".into(),
                    models: vec![Model::new("qwen3", Some(65_536))],
                },
                "",
            )
            .unwrap();
        assert_eq!(local.base_url, "http://localhost:11434/v1");
        assert!(!store.has_key(&local.id));
        assert!(store.provider(&local).is_ok());
        assert!(store.draft_provider(Some(&local.id), WireFormat::OpenaiChat, "http://localhost:11434/v1", None).is_ok());

        // Moving a keyless local connection to a remote host requires a key.
        assert!(
            store
                .update_connection(
                    &local.id,
                    NewConnection { base_url: "https://remote.example/v1".into(), ..new("Ollama") },
                    None,
                )
                .is_err()
        );
        // Keeping it local still works with no key.
        let updated = store
            .update_connection(
                &local.id,
                NewConnection {
                    name: "Ollama".into(),
                    format: WireFormat::OpenaiChat,
                    base_url: "http://127.0.0.1:11434/v1".into(),
                    models: vec![Model::new("qwen3", Some(65_536))],
                },
                None,
            )
            .unwrap();
        assert!(store.provider(&updated).is_ok());
    }

    #[test]
    fn per_model_wire_formats_collapse_redundant_overrides_and_derive_urls() {
        let folder = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        let added = store
            .add_connection(
                NewConnection {
                    name: "OpenCode Go".into(),
                    format: WireFormat::OpenaiChat,
                    base_url: "https://opencode.ai/zen/go/v1/chat/completions".into(),
                    models: vec![
                        Model { format: Some(WireFormat::OpenaiChat), ..Model::new("kimi-k2.5", None) },
                        Model { format: Some(WireFormat::AnthropicMessages), ..Model::new("minimax-m2.5", None) },
                        Model { format: Some(WireFormat::GoogleGenerativeAi), ..Model::new("gemini-3-pro", None) },
                        Model { format: Some(WireFormat::MistralConversations), ..Model::new("mistral-large", None) },
                    ],
                },
                "sk-go",
            )
            .unwrap();
        assert_eq!(added.base_url, "https://opencode.ai/zen/go/v1");
        assert_eq!(added.models[0].format, None, "override matching connection format collapses to None");
        assert_eq!(added.models[1].format, Some(WireFormat::AnthropicMessages));
        assert_eq!(added.models[2].format, Some(WireFormat::GoogleGenerativeAi));
        assert_eq!(added.models[3].format, Some(WireFormat::MistralConversations));

        let reopened = Store::open(folder.path()).unwrap();
        let saved = reopened.connection(&added.id).unwrap();
        let chat = reopened.provider_for(saved, Some(&saved.models[0])).unwrap();
        assert_eq!(chat.format(), WireFormat::OpenaiChat);
        assert_eq!(chat.base_url(), "https://opencode.ai/zen/go/v1");

        let anthropic = reopened.provider_for(saved, Some(&saved.models[1])).unwrap();
        assert_eq!(anthropic.format(), WireFormat::AnthropicMessages);
        assert_eq!(anthropic.base_url(), "https://opencode.ai/zen/go");

        let google = reopened.provider_for(saved, Some(&saved.models[2])).unwrap();
        assert_eq!(google.format(), WireFormat::GoogleGenerativeAi);
        assert_eq!(google.base_url(), "https://opencode.ai/inference/go/v1");

        let mistral = reopened.provider_for(saved, Some(&saved.models[3])).unwrap();
        assert_eq!(mistral.format(), WireFormat::MistralConversations);
        assert_eq!(mistral.base_url(), "https://opencode.ai/zen/go");
    }

    #[test]
    fn damaged_state_falls_back_to_backup_without_clobbering_it() {
        let folder = tempfile::tempdir().unwrap();
        let proj = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        let project = store.add_project(proj.path()).unwrap();
        let _chat = store.create_chat(&project.id, "First chat", ModelChoice::default(), AgentMode::Build, None).unwrap();
        // A second save rotates the first state into state.json.bak.
        assert!(folder.path().join("state.json.bak").exists());

        // Simulate power loss leaving state.json empty.
        fs::write(folder.path().join("state.json"), "").unwrap();

        let reopened = Store::open(folder.path()).unwrap();
        assert_eq!(reopened.projects().len(), 1);
        assert_eq!(reopened.projects()[0].id, project.id);
        // Primary state.json was healed on disk, and backup stayed valid JSON.
        assert!(serde_json::from_str::<serde_json::Value>(&fs::read_to_string(folder.path().join("state.json")).unwrap()).is_ok());
        assert!(serde_json::from_str::<serde_json::Value>(&fs::read_to_string(folder.path().join("state.json.bak")).unwrap()).is_ok());
    }

    #[test]
    fn recover_fresh_quarantines_damaged_state_and_readopts_code_and_chat_sessions() {
        let folder = tempfile::tempdir().unwrap();
        let repo_a = tempfile::tempdir().unwrap();
        let repo_b = tempfile::tempdir().unwrap();

        let mut store = Store::open(folder.path()).unwrap();
        let project_a = store.add_project(repo_a.path()).unwrap();
        let project_b = store.add_project(repo_b.path()).unwrap();
        let chat_a = store.create_chat(&project_a.id, "Original title", ModelChoice::default(), AgentMode::Build, None).unwrap();
        let chat_b = store.create_chat(&project_b.id, "Second title", ModelChoice::default(), AgentMode::Build, None).unwrap();
        let area_chat = store.create_area_chat("Area chat", ModelChoice::default()).unwrap();
        store
            .add_connection(
                NewConnection {
                    name: "KeepKey".into(),
                    format: WireFormat::OpenaiChat,
                    base_url: "https://api.example.com/v1".into(),
                    models: vec![Model::new("m1", None)],
                },
                "sk-intact",
            )
            .unwrap();

        // Write real session JSONL files for all three chats, plus one corrupt file to ignore.
        let mut s_a = wack_agent::Session::create(&store.session_path(&chat_a), &project_a.path).unwrap();
        s_a.push(wack_llm::Message::user("Fix the parser bug in alpha"), None).unwrap();
        drop(s_a);

        let mut s_b = wack_agent::Session::create(&store.session_path(&chat_b), &project_b.path).unwrap();
        s_b.push(wack_llm::Message::user("Add dark mode support"), None).unwrap();
        drop(s_b);

        let scratch = store.scratch_folder(&area_chat);
        let mut s_area = wack_agent::Session::create(&store.session_path(&area_chat), &scratch).unwrap();
        s_area.push(wack_llm::Message::user("Brainstorm weekend trips"), None).unwrap();
        drop(s_area);

        fs::write(store.sessions_folder().join("broken.jsonl"), "not valid json\n").unwrap();
        drop(store);

        // Corrupt both state.json and state.json.bak so automatic backup fallback cannot help.
        fs::write(folder.path().join("state.json"), "{truncated").unwrap();
        fs::write(folder.path().join("state.json.bak"), "{also broken").unwrap();

        assert!(Store::open(folder.path()).is_err());
        let damage = Store::inspect_damage(folder.path()).unwrap();
        assert_eq!(damage, StoreDamage { state: true, secrets: false, sessions: 3 });

        let (recovered, summary) = Store::recover_fresh(folder.path()).unwrap();
        assert_eq!(summary, RecoverySummary { state_reset: true, secrets_reset: false, chats: 3, projects: 2 });
        assert_eq!(recovered.projects().len(), 2);
        assert_eq!(recovered.all_chats().count(), 3);

        // Code chats are grouped under their original project paths with titles from their first prompts.
        let recovered_a = recovered.chat(&chat_a.id).unwrap();
        assert_eq!(recovered_a.kind, ChatKind::Code);
        assert_eq!(recovered_a.title, "Fix the parser bug in alpha");
        assert_eq!(recovered.chat_folder(recovered_a).unwrap(), repo_a.path().canonicalize().unwrap());

        let recovered_b = recovered.chat(&chat_b.id).unwrap();
        assert_eq!(recovered_b.kind, ChatKind::Code);
        assert_eq!(recovered_b.title, "Add dark mode support");
        assert_eq!(recovered.chat_folder(recovered_b).unwrap(), repo_b.path().canonicalize().unwrap());

        // Chat-area session is recognized from its scratchpad cwd.
        let recovered_area = recovered.chat(&area_chat.id).unwrap();
        assert_eq!(recovered_area.kind, ChatKind::Chat);
        assert_eq!(recovered_area.project, None);
        assert_eq!(recovered_area.title, "Brainstorm weekend trips");

        // The damaged files were moved aside, and the fresh state reopens cleanly.
        let quarantined: Vec<_> = fs::read_dir(folder.path())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains(".damaged-"))
            .collect();
        assert_eq!(quarantined.len(), 2);
        assert!(Store::open(folder.path()).is_ok());
        assert!(Store::inspect_damage(folder.path()).is_none());
    }

    #[test]
    fn recover_fresh_preserves_intact_state_when_only_secrets_is_damaged() {
        let folder = tempfile::tempdir().unwrap();
        let proj = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        let project = store.add_project(proj.path()).unwrap();
        let chat = store.create_chat(&project.id, "Keep me", ModelChoice::default(), AgentMode::Build, None).unwrap();
        drop(store);

        // Corrupt secrets.json (with no valid backup).
        fs::write(folder.path().join("secrets.json"), "{\"conn\": \"sk-secret").unwrap();
        assert!(Store::open(folder.path()).is_err());

        let damage = Store::inspect_damage(folder.path()).unwrap();
        assert_eq!(damage, StoreDamage { state: false, secrets: true, sessions: 0 });

        let (recovered, summary) = Store::recover_fresh(folder.path()).unwrap();
        assert_eq!(summary, RecoverySummary { state_reset: false, secrets_reset: true, chats: 0, projects: 0 });
        assert_eq!(recovered.projects().len(), 1);
        assert_eq!(recovered.chat(&chat.id).unwrap().title, "Keep me");

        // Quarantined secrets file kept private mode 0600.
        let quarantined = fs::read_dir(folder.path())
            .unwrap()
            .flatten()
            .find(|entry| entry.file_name().to_string_lossy().starts_with("secrets.json.damaged-"))
            .unwrap();
        assert_eq!(fs::metadata(quarantined.path()).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(Store::open(folder.path()).is_ok());
    }

    #[test]
    fn developer_config_defaults_are_omitted_and_changes_persist() {
        let folder = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        assert_eq!(*store.developer_config(), crate::diagnostics::DeveloperConfig::default());

        // Saving unrelated state omits the default `developer` key cleanly.
        store.save().unwrap();
        let raw = fs::read_to_string(folder.path().join("state.json")).unwrap();
        assert!(!raw.contains("\"developer\""), "default developer config should be omitted");

        // Unlocking and enabling the overlay persists across reload.
        let mut config = store.developer_config().clone();
        config.unlocked = true;
        config.overlay_visible = true;
        config.overlay_corner = crate::diagnostics::OverlayCorner::BottomLeft;
        config.sample_ms = 500;
        store.set_developer_config(config.clone()).unwrap();
        drop(store);

        let mut reopened = Store::open(folder.path()).unwrap();
        assert_eq!(*reopened.developer_config(), config);

        // Re-hiding returns to default cleanly.
        reopened.set_developer_config(crate::diagnostics::DeveloperConfig::default()).unwrap();
        let raw_after = fs::read_to_string(folder.path().join("state.json")).unwrap();
        assert!(!raw_after.contains("\"developer\""));
    }

    #[test]
    fn cargo_cleaner_config_defaults_off_and_persists_folders() {
        let folder = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        assert_eq!(*store.cargo_cleaner(), crate::cargo_cleaner::CargoCleanerConfig::default());

        // Saving unrelated state omits the default `cargo_cleaner` key cleanly.
        store.save().unwrap();
        let raw = fs::read_to_string(folder.path().join("state.json")).unwrap();
        assert!(!raw.contains("\"cargo_cleaner\""), "default cargo_cleaner config should be omitted");

        store.set_cargo_cleaner_enabled(true).unwrap();
        store
            .set_cargo_cleaner_folders(vec![PathBuf::from("/tmp/rust-a"), PathBuf::from("/tmp/rust-b"), PathBuf::from("/tmp/rust-a")])
            .unwrap();
        drop(store);

        let mut reopened = Store::open(folder.path()).unwrap();
        assert!(reopened.cargo_cleaner().enabled);
        assert_eq!(reopened.cargo_cleaner().folders, vec![PathBuf::from("/tmp/rust-a"), PathBuf::from("/tmp/rust-b")]);

        // Disabling preserves saved folders so re-enabling does not lose them.
        reopened.set_cargo_cleaner_enabled(false).unwrap();
        assert!(!reopened.cargo_cleaner().enabled);
        assert_eq!(reopened.cargo_cleaner().folders.len(), 2);
    }
}
