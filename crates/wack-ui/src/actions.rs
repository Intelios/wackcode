//! Everything the user can ask the app to do, as GPUI actions.
//!
//! Views dispatch these from clicks and key bindings; the shell handles them by calling
//! [`crate::app::AppState`]. A view therefore needs no handle on the app, and in a gallery scene,
//! where nothing handles them, clicks simply do nothing.

use gpui::{Action, App, KeyBinding, actions};
use wack_core::{AgentMode, CommandKind, Reasoning, WireFormat};

use crate::panes::{Dock, PaneId, Target, canvas::CANVAS_CONTEXT, dock::PANE_CONTEXT, terminal::TERMINAL_CONTEXT};

actions!(
    wackcode,
    [
        /// A new chat in the current project, or in the Chat area while it is on screen.
        NewChat,
        /// Show the Code area: projects and their coding chats (⌥⌘1).
        EnterCodeArea,
        /// Show the Chat area: chats with no project (⌥⌘2).
        EnterChatArea,
        /// Show the Chat chat on screen's scratchpad in the Finder.
        RevealScratchpad,
        /// Copy the Chat chat on screen's scratchpad path.
        CopyScratchpadPath,
        /// The sidebar's Archived view, for the area on screen: opens or closes it.
        ToggleArchived,
        /// Empties the sidebar's search (its ✕, or Esc in the field).
        ClearSearch,
        /// The Archived view's Delete all: the first click asks, the second deletes.
        DeleteAllArchived,
        /// Archives the chat on screen (File › Archive Chat).
        ArchiveCurrentChat,
        /// Pick a folder to add as a project.
        AddFolder,
        /// Start fresh after a damaged settings or credentials file refused to open, re-adopting saved sessions.
        RecoverFresh,
        /// The New Chat screen's project name, clicked: it becomes the field that finds another
        /// project, or goes back.
        ToggleProjectPicker,
        /// ⎋ or a click away: the new chat stays in its project, or the chat ⌘P left comes back.
        CloseProjectPicker,
        /// ⌘P: the same field from anywhere in Code, on the project last left. Pressed again it
        /// steps on, and letting go of ⌘ then picks.
        SwitchProject,
        /// Picks the project the field shows (↩).
        PickAimedProject,
        /// Every project's name, not only the few (`project_picker::SHOWN`).
        UnfoldProjects,
        OpenSettings,
        CloseSettings,
        /// Send the composer's text, or queue it behind the run.
        Send,
        /// Retry loading the project's file list for the `@` picker.
        RetryWorkspaceFiles,
        /// Stop the run in the current chat.
        Stop,
        /// Skip the current auto-retry backoff wait and send the next attempt immediately.
        RetryNow,
        /// Resume the latest failed turn in the current chat without rewinding completed steps.
        RetryFailedTurn,
        /// Settings › Providers: turn automatic retrying of transient errors on or off.
        ToggleAutoRetry,
        /// Move the command the agent is waiting on to the background (⌘B).
        MoveToBackground,
        /// Open or fold the list of background commands above the composer.
        ToggleTasks,
        /// Show the Tasks pane.
        ToggleTasksPane,
        /// Show the Agents pane: the chat's sub-agents and their work.
        ToggleAgentsPane,
        /// Open the Agents pane on a Team chat's overview.
        ShowTeam,
        /// Show the Browser pane: the chat's browser tabs.
        ToggleBrowserPane,
        /// Show the Canvas pane: the chat's canvases.
        ToggleCanvasPane,
        /// Show the Plan pane: the chat's proposed, approved, or revised plans (⌘⇧P).
        TogglePlanPane,
        /// Show the optional Cargo Cleaner pane (⌘⇧C, active when enabled in Settings › Tools).
        ToggleCargoCleanerPane,
        /// Settings › Tools: turns the optional Cargo Cleaner side panel on or off.
        ToggleCargoCleaner,
        /// Cargo Cleaner pane: opens a folder picker to add directories to scan.
        CargoCleanerAddFolder,
        /// Cargo Cleaner pane: adds WackCode's existing project folders to the scan list.
        CargoCleanerAddWorkspaceProjects,
        /// Cargo Cleaner pane: clears all saved scan folders.
        CargoCleanerClearFolders,
        /// Cargo Cleaner pane: rescans all saved folders.
        CargoCleanerRescan,
        /// Cargo Cleaner pane: stops an in-progress scan or clean.
        CargoCleanerStop,
        /// The Canvas pane's Comment tool, on or off.
        CanvasComment,
        /// The Canvas pane: show the whole board.
        CanvasFit,
        /// The Canvas pane: step the zoom in or out.
        CanvasZoomIn,
        CanvasZoomOut,
        /// The Canvas pane: zoom to the selected artboard.
        CanvasZoomSelection,
        /// The Canvas pane: 100%.
        CanvasActualSize,
        /// The Canvas pane: step back (close a menu, stop playing, clear the selection).
        CanvasEscape,
        /// The Canvas pane: play the selected artboard as a live page.
        CanvasPlay,
        /// The Canvas pane: show its artboards one at a time over the whole window.
        CanvasPresent,
        /// Summarise the current chat's older messages now.
        Compact,
        /// Step back: closes a menu or Settings, or stops the run.
        Back,
        /// Settings › Providers: save the connection the editor describes.
        SaveConnection,
        /// Settings › Providers: puts a saved connection's fields back as they are stored.
        DiscardConnection,
        /// Settings › Providers: show the editor for a new connection.
        OpenConnectionForm,
        ConnectChatGpt,
        ReconnectChatGpt,
        CancelChatGpt,
        EnableChatGpt,
        RefreshChatGpt,
        SignOutChatGpt,
        ChatGptUsage,
        /// Settings › Providers: back to the connections list, forgetting the editor's changes.
        CloseConnectionForm,
        /// Settings › Providers: adds a blank model row to the connection editor.
        AddModelRow,
        /// Settings › Providers: closes the model catalogue's suggestions (a click elsewhere).
        CloseModelSuggestions,
        /// Settings › Providers: reads models.dev's model list again.
        RefreshCatalog,
        /// Settings › Providers: asks the connection's provider which models it has.
        FetchModels,
        /// Settings › Providers: ticks every fetched model the connection doesn't have yet.
        TickAllFetched,
        /// Settings › Providers: adds the ticked fetched models as rows, filled from the catalogue.
        AddFetchedModels,
        /// Settings › Providers: puts the fetched list away.
        CloseFetchedModels,
        /// Settings › Providers: shows the key in the editor's key field, or hides it again.
        ToggleConnectionKey,
        OpenModelMenu,
        OpenEffortMenu,
        /// The crew half of a Team's model pill: the crew's models and effort.
        OpenCrewMenu,
        CloseMenu,
        /// Moves focus to the next or previous field of a form.
        FocusNext,
        FocusPrevious,
        ToggleSidebar,
        /// Shows the chat's Changes pane, or hides its dock when it is in front.
        ToggleChanges,
        /// Shows the chat's terminal, or hides its dock when it is in front.
        ToggleTerminal,
        NewTerminal,
        /// The side panel's "+": opens or closes its menu of panes.
        TogglePaneMenu,
        ClosePaneMenu,
        /// Hides the side panel, keeping its panes; a pane toggle brings it back.
        HideSidePanel,
        /// The chat header's panel button (⌥⌘B): hides the side panel, or shows it again.
        ToggleSidePanel,
        /// The chat header's folder pill: shows the chat's project in the Finder.
        RevealProject,
        /// Closes the pane that has focus.
        ClosePane,
        /// Closes the chat tab in front; the chat itself stays in the sidebar.
        CloseTab,
        NextTab,
        PreviousTab,
        /// Esc typed into a terminal, which goes to the shell rather than stepping back.
        TerminalEscape,
        /// ⇧Tab typed into a terminal, which goes to the shell rather than switching mode.
        TerminalBackTab,
        /// ⇧Tab: Build ↔ Plan, for the chat on screen or the new chat.
        CycleAgentMode,
        /// The question card: the next question, or Submit on the last.
        NextQuestion,
        PreviousQuestion,
        SubmitAnswers,
        /// Dismisses the question; the agent carries on without an answer.
        CancelQuestion,
        /// Settings › Computer use: the switch.
        ToggleComputerUse,
        /// Ultra Plan's "Write the plan now".
        WrapUpQuestion,
        /// The plan awaiting review: switch to Build and implement it.
        ApprovePlan,
        /// Writes the plan awaiting review to PLAN.md in the project.
        SavePlan,
        CopyPlan,
        /// Asks to discard the plan awaiting review; `ConfirmDiscardPlan` does it.
        DiscardPlan,
        ConfirmDiscardPlan,
        /// Keeps the plan after all.
        KeepPlan,
        /// Shows the todo list's folded tasks.
        ShowDoneTodos,
        /// Opens or folds the todo list from its status pill.
        ToggleTodos,
        /// Settings › Tools: turns unrestricted planning off, or asks before turning it on.
        ToggleUnrestrictedPlanning,
        ConfirmUnrestrictedPlanning,
        CancelUnrestrictedPlanning,
        /// Settings › Tools and Settings › Web: turns Web Fetch on or off.
        ToggleWebFetch,
        /// Settings › Web: the Web Search switch.
        ToggleWebSearch,
        /// Settings › Web: reading pages through the active search provider.
        ToggleRouteFetch,
        /// Settings › Web: back to the overview from a provider's editor.
        CloseSearchEditor,
        SaveSearchProvider,
        /// Settings › Web: runs the editor's draft as it stands.
        TestSearchProvider,
        AskDeleteSearchProvider,
        ConfirmDeleteSearchProvider,
        CancelDeleteSearchProvider,
        /// Settings › Web: clears the usage meter's counts.
        ResetWebUsage,
        /// Settings › MCP servers: back to the overview from the editor.
        CloseMcpEditor,
        SaveMcpServer,
        /// Settings › MCP servers: connects to the editor's draft as it stands and lists its tools.
        TestMcpDraft,
        /// Settings › MCP servers: a new variable (command) or header (URL) in the editor.
        AddMcpEntry,
        ConfirmDeleteMcpServer,
        CancelDeleteMcpServer,
        /// Settings › Integrations: turns the usage ledger's recording on or off.
        ToggleUsageRecording,
        /// Settings sidebar footer: clicks on the WackCode duck + version (5 clicks unlock Developer).
        ClickVersionFooter,
        /// Toggles the always-on-top Developer overlay (⌥⌘I, active only once Developer is unlocked).
        ToggleDevOverlay,
        /// Expands or collapses the floating Developer overlay between its compact HUD and inspector.
        ToggleDevOverlayExpanded,
        /// Cycles the floating Developer overlay through the four window corners.
        CycleDevOverlayCorner,
        /// Settings › Developer: rescans the `v3/` data folder size breakdown off-thread.
        RescanDevStorage,
        /// Settings › Developer: opens WackCode's `v3/` data folder in Finder.
        RevealDataFolder,
        /// Settings › Developer: evicts all GPU image/backdrop/ring caches.
        ClearGpuCaches,
        /// Settings › Developer & overlay: copies a redacted Markdown bug-report bundle.
        CopyDiagnosticsReport,
        /// Settings › Developer: saves a redacted JSON diagnostic report via the system save sheet.
        SaveDiagnosticsReport,
        /// Settings › Developer: hides Developer mode again and closes the overlay.
        HideDeveloperSection,
        /// Settings › Git: turns commit co-author attribution on or off.
        ToggleCommitAttribution,
        /// Settings › Browser: whether the Browser pane opens when the agent opens a tab.
        ToggleAgentOpensPane,
        /// Settings › Browser: asks to clear the browsing data (a confirm follows).
        AskClearBrowsingData,
        CancelClearBrowsingData,
        /// Settings › Browser: clears it.
        ConfirmClearBrowsingData,
        /// Adds a picture to the backdrop's library, and shows it.
        ChooseBackdrop,
        /// Settings › Appearance: turns shuffle-on-open for backdrop pictures on or off.
        ToggleBackdropShuffle,
        /// Settings › Appearance: shows or hides model provider logos beside models.
        ToggleModelLogos,
        /// Settings › Appearance: shows a different picture from the library at random.
        ShuffleBackdrop,
        /// Settings › Memory: the master switch.
        ToggleMemory,
        /// Settings › Memory: shares Claude Code's own memory with every project.
        ToggleClaudeMemory,
        /// Settings › Memory: saves the note the editor describes.
        SaveMemory,
        /// Settings › Memory: back to the list, forgetting the editor's changes.
        CloseMemoryEditor,
        /// Settings › Memory: moves the note or folder waiting for confirmation to the Trash.
        ConfirmMemoryDelete,
        CancelMemoryDelete,
        /// Settings › Commands: a new command of the user's own.
        NewSlashCommand,
        /// Settings › Commands: saves the command the editor describes.
        SaveSlashCommand,
        /// Settings › Commands: back to the list.
        CloseSlashCommand,
        /// Settings › Commands: asks before the command in the editor moves to the Trash.
        AskDeleteSlashCommand,
        ConfirmSlashCommandDelete,
        CancelSlashCommandDelete,
        /// Settings › Skills: a new skill in Your skills.
        NewSkill,
        /// Settings › Skills: saves the skill the editor describes.
        SaveSkill,
        /// Settings › Skills: back to the list from the editor or a skill on view.
        CloseSkill,
        /// Settings › Skills: asks before the skill in the editor moves to the Trash.
        AskDeleteSkill,
        ConfirmSkillDelete,
        CancelSkillDelete,
        /// Settings › Skills: adds a folder to load skills from.
        AddSkillFolder,
        /// Settings › Skills: imports skills from a folder, a .md file or a .zip.
        ImportSkills,
        /// Dismisses the Build/Run command configuration popover.
        CloseCommandEditor,
        /// Settings › Sub-agents: opens or closes the helper model list.
        ToggleHelperModels,
        /// Settings › Sub-agents: opens or closes the default crew's model list.
        ToggleTeamModels,
        /// Settings › Sub-agents: a new agent of the user's own.
        NewAgent,
        /// Settings › Sub-agents: a new agent starting as a copy of the one in the editor.
        DuplicateAgent,
        /// Settings › Sub-agents: saves the agent the editor describes.
        SaveAgent,
        /// Settings › Sub-agents: back to the list.
        CloseAgent,
        /// Settings › Sub-agents: asks before the agent in the editor moves to the Trash (for a
        /// customised built-in, before the built-in is restored).
        AskDeleteAgent,
        ConfirmAgentDelete,
        CancelAgentDelete,
        /// Settings › Sub-agents › Automatic titles: the switch.
        ToggleAutoTitles,
        /// Settings › Sub-agents › Automatic titles: opens or closes the model list.
        ToggleTitleModels,
        /// Settings › Sub-agents › Step summaries: the switch.
        ToggleStepSummaries,
        /// Settings › Sub-agents › Step summaries: opens or closes the model list.
        ToggleSummaryModels,
        ToggleAutocomplete,
        ToggleAutocompleteModels,
        TogglePersonalization,
        /// Settings › Prompts: saves the prompt in the editor.
        SavePrompt,
        /// Settings › Prompts: back to the prompts list, forgetting unsaved edits.
        ClosePrompt,
        /// Settings › Prompts: asks before restoring one customised prompt to WackCode's text.
        AskRestorePrompt,
        ConfirmRestorePrompt,
        CancelRestorePrompt,
        /// Settings › Prompts: shows or hides WackCode's built-in text beneath a customised editor.
        TogglePromptDefault,
        /// Settings › Prompts: asks before restoring every customised prompt at once.
        AskRestoreAllPrompts,
        ConfirmRestoreAllPrompts,
        CancelRestoreAllPrompts,
        /// Renames the chat on screen, in its header (File › Rename Chat…).
        RenameChat,
        /// Closes a chat's right-click menu.
        CloseChatMenu,
        /// Closes a message's right-click menu.
        ClosePromptMenu,
        /// Leaves the message being edited as it was (Esc, Cancel).
        CancelEdit,
        /// Sends the message being edited (↩, Send): the chat goes back to before it first.
        SendEdit,
        /// Closes the card under a message without rewinding.
        CancelRewind,
        /// The rewind card's tick for every changed file: all on, or all off.
        ToggleRewindFiles,
        /// Undoes the rewind just made, while nothing has run since.
        UndoRewind,
        /// Esc in a rename field: the chat keeps its name.
        CancelRename,
    ]
);

/// A suggested-task card's start: in this chat (queued behind a run) or in a chat of its own.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct StartSuggestion {
    /// The `suggest_task` call id.
    pub id: String,
    pub target: SuggestionTarget,
    /// The mode the chat or new chat starts the task in.
    pub mode: AgentMode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SuggestionTarget {
    Here,
    New,
}

/// Folds a suggested task away (or brings it back) in the chat on screen.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct DismissSuggestion {
    pub id: String,
    pub dismissed: bool,
}

/// Copies a suggested task's message to the clipboard.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct CopySuggestion {
    pub id: String,
}

/// Selects a chat by id — a suggested-task card's "Opened in" link.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct OpenChat {
    pub id: String,
}

/// Settings › Providers › Automatic titles: the model that writes titles.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ChooseTitleModel {
    pub connection: String,
    pub model: String,
}

/// Settings › Sub-agents › Step summaries: the model that writes them.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ChooseSummaryModel {
    pub connection: String,
    pub model: String,
}

#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ChooseAutocompleteModel {
    pub connection: String,
    pub model: String,
}

/// Turns the user's `number`-th message (from 0) of the chat on screen into a field holding its
/// words, in place.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct EditPrompt {
    pub number: usize,
}

/// Asks to take the chat on screen back to before the user's `number`-th message (from 0).
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct RewindPrompt {
    pub number: usize,
}

/// Sends the user's `number`-th message (from 0) again, as it was: the chat goes back to before
/// it first.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct RetryPrompt {
    pub number: usize,
}

/// Copies the words of the user's `number`-th message (from 0).
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct CopyPrompt {
    pub number: usize,
}

/// Opens a message's right-click menu (`context_menu::prompt_entries`) at the pointer.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct OpenPromptMenu {
    pub number: usize,
    pub position: gpui::Point<gpui::Pixels>,
}

/// The rewind card's tick for one changed file.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ToggleRewindFile {
    pub path: String,
}

/// Does what the rewind card asks: with `files`, the ticked files go back as they were too.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ConfirmRewind {
    pub files: bool,
}

/// Opens a chat's right-click menu (`context_menu::chat_entries`) at the pointer.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct OpenChatMenu {
    pub chat: String,
    pub position: gpui::Point<gpui::Pixels>,
    /// Opened from its sidebar row.
    pub sidebar: bool,
}

/// What a chat's right-click menu does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatPick {
    Rename,
    Reveal,
    RevealFile,
    CopyPath,
    CloseTab,
    Archive,
    /// A no-project chat takes on the folder the AI is building in, becoming a project chat.
    Adopt,
}

/// The adoption bar's Adopt: the chat takes on the folder the model has been writing in.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct AdoptProject {
    pub chat: String,
    pub folder: String,
}

/// The adoption bar's Dismiss.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct DismissAdoption {
    pub chat: String,
}

/// A row of a chat's right-click menu.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ChatMenuPick {
    pub chat: String,
    pub pick: ChatPick,
    pub sidebar: bool,
}

/// Opens a rename field over a chat's title where it was double-clicked.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct RenameChatAt {
    pub chat: String,
    /// On its sidebar row rather than its tab.
    pub sidebar: bool,
}

/// The key context of a rename field, where Esc cancels instead of stepping back.
pub const RENAME_CONTEXT: &str = "RenameField";
/// The key context of the sidebar's search field, where Esc empties it.
pub const SEARCH_CONTEXT: &str = "SidebarSearch";

/// Starts, stops, or asks to configure a project Build/Run command.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct TriggerProjectCommand {
    pub kind: CommandKind,
}

/// Opens or toggles the command configuration popover for Build or Run.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct OpenCommandEditor {
    pub kind: CommandKind,
}

/// Saves the command editor's text, optionally starting the command immediately.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct SaveCommandEditor {
    pub run_after: bool,
}

/// Opens the output pane for Build or Run and brings it in front.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ShowCommandOutput {
    pub kind: CommandKind,
}

/// Clears a Build or Run pane's screen without stopping the process.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ClearCommandOutput {
    pub kind: CommandKind,
}

/// Requests an escalating stop on a running Build or Run command.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct StopCommand {
    pub kind: CommandKind,
}

/// Settings › Memory: switches one project's memory on or off.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct SwitchProjectMemory {
    pub key: String,
    pub on: bool,
}

/// Settings › Memory: the editor, for a new note in this memory folder. `claude` names
/// the store: a Claude-shared note answers to the project's `claude_dir` instead of `dir`.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct NewMemory {
    pub dir: std::path::PathBuf,
    pub claude: bool,
}

/// Settings › Memory: the editor, showing a saved note, in the store `claude` names.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct EditMemory {
    pub dir: std::path::PathBuf,
    pub name: String,
    pub claude: bool,
}

#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ChooseMemoryKind {
    pub kind: wack_core::memory::Kind,
}

/// Asks before a note moves to the Trash (or the shared folder's `.trash` when `claude`).
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct AskDeleteMemory {
    pub dir: std::path::PathBuf,
    pub name: String,
    pub claude: bool,
}

/// Asks before a project's whole memory folder moves to the Trash.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct AskRemoveMemoryFolder {
    pub key: String,
}

/// Shows a memory file or folder in Finder.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct RevealMemory {
    pub path: std::path::PathBuf,
}

/// Shows the usage ledger's folder in Finder (Settings › Integrations).
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct RevealUsageFolder {
    pub path: std::path::PathBuf,
}

/// Shows a picture from the library behind the window, or none, bringing back the theme it
/// remembers.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ShowPicture {
    pub file: Option<String>,
}

/// Takes a picture out of the library.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct RemovePicture {
    pub file: String,
}

#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ChooseFormat {
    pub format: WireFormat,
}

/// Shows a saved connection in the Settings editor.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct EditConnection {
    pub id: String,
}

/// Takes a model row out of the connection editor.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct RemoveModelRow {
    pub index: usize,
}

/// Settings › Providers: one model's Reasoning switch in the connection editor.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ToggleModelReasoning {
    pub index: usize,
}

/// Opens the lightbox on `pictures[index]`, with the others a step away.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct OpenPicture {
    pub pictures: std::sync::Arc<Vec<crate::pictures::Picture>>,
    pub index: usize,
}

/// Closes the lightbox.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ClosePicture;

/// The lightbox's previous (-1) or next (1) picture.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct StepPicture {
    pub by: i32,
}

/// The lightbox's zoom: in a step (1), out a step (-1) or back to fitting the window (0).
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ZoomPicture {
    pub by: i32,
}

/// The composer's attach button: choose pictures or text files to send with the message.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct AttachPictures;

/// Files dropped on the chat, to attach as pictures or text files.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct AttachFiles {
    pub paths: Vec<std::path::PathBuf>,
}

/// Adds the terminal's current selection to the active composer draft as a text file.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct AttachTerminalSelection {
    pub pane: Option<PaneId>,
    pub text: String,
}

/// Takes one picture back off the message being written.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct RemoveAttachment {
    pub index: usize,
}

/// Settings › Providers: fills a model row from the catalogue's `index`th suggestion.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct PickModelSuggestion {
    pub index: usize,
}

/// Settings › Providers: ticks or unticks one fetched model.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ToggleFetchedModel {
    pub id: String,
}

/// Settings › Providers: opens or folds one model's row in the connection editor.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ToggleModelRow {
    pub index: usize,
}

/// Settings › Providers: one model's Vision switch (whether it is sent pictures).
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ToggleModelVision {
    pub index: usize,
}

/// Settings › Providers: ticks or unticks an effort one model's endpoint accepts.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ToggleModelEffort {
    pub index: usize,
    pub effort: Reasoning,
}

/// Settings › Providers: sets or clears one model's wire-format override (`None` inherits the
/// connection's format).
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct SetModelFormat {
    pub index: usize,
    pub format: Option<WireFormat>,
}

/// Switches a connection on or off. Off keeps its key and models, out of the model menu.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct SwitchConnection {
    pub id: String,
    pub on: bool,
}

/// Asks first.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct RemoveConnection {
    pub id: String,
}

/// The model for the current chat, or for new chats on the new-chat screen.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ChooseModel {
    pub connection: String,
    pub model: String,
}

/// Switches the Team of the composer on screen on (with the default crew) or off.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct SetTeam {
    pub on: bool,
}

/// The crew of the composer on screen's Team, which also becomes the default crew.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ChooseCrew {
    pub connection: String,
    pub model: String,
}

/// The crew's reasoning effort; `None` leaves it to the model's default.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ChooseCrewEffort {
    pub effort: Option<Reasoning>,
}

/// `None` leaves the effort to the provider.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ChooseEffort {
    pub effort: Option<Reasoning>,
}

/// The effort slider moved: like [`ChooseEffort`], but the slider stays open.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct SlideEffort {
    pub effort: Option<Reasoning>,
}

#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct SelectChat {
    pub id: String,
}

#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct NewChatIn {
    /// The project's id; `None` starts a no-project new chat.
    pub project: Option<String>,
}

/// One of the Chat area's idea chips: fills the new chat's composer (`chat_area::IDEAS`).
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct UseIdea {
    pub index: usize,
}

/// Lists or hides a project's chats in the sidebar.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ToggleProject {
    pub id: String,
}

/// A project picked on the New Chat screen: the new chat there moves to it, its words with it.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ChooseNewChatProject {
    /// The project's id; `None` is No project.
    pub project: Option<String>,
}

/// Moves along the New Chat screen's names while one is being picked.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct StepProject {
    pub by: isize,
}

/// Up or down a row of them, once they are unfolded.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ClimbProjects {
    pub by: isize,
}

/// ⌘1–9: a new chat in that project, counted as the New Chat screen lists them. ⌘0: No project.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct PickProjectNumber {
    pub number: usize,
}

#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct PinProject {
    pub id: String,
    pub pinned: bool,
}

/// Asks first; the folder itself is never touched.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct RemoveProject {
    pub id: String,
}

/// Asks first.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct DeleteChat {
    pub id: String,
}

/// A file chip under a Chat reply: shows the file in the Finder, if it is in the scratchpad of
/// the chat on screen.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct RevealScratchpadFile {
    pub path: std::path::PathBuf,
}

/// A sidebar row's Archive: the first click asks ("Archive?"), the second archives.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ArchiveChat {
    pub id: String,
}

/// Back to the list. From an Archived row it asks first; from an archived chat's own footer it
/// does it at once (`ask: false`).
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct UnarchiveChat {
    pub id: String,
    pub ask: bool,
}

/// An Archived row's Delete: the first click asks ("Delete?"), the second deletes for good.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct DeleteArchivedChat {
    pub id: String,
}

/// Settings › Skills: one skill's switch, by its key.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct SwitchSkill {
    pub key: String,
    pub on: bool,
}

/// Settings › Skills: another tool's folder switched on or off.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct SwitchSkillFolder {
    pub id: String,
    pub on: bool,
}

/// Settings › Skills: stops loading skills from a folder the user added.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct RemoveSkillFolder {
    pub id: String,
}

/// Settings › Skills: opens a skill, in the editor when it is one of the user's, else read-only.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct OpenSkill {
    pub file: std::path::PathBuf,
}

/// Settings › Skills: copies a skill from another folder into Your skills.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct CopySkill {
    pub file: std::path::PathBuf,
}

/// Settings › Skills' editor: whether the skill runs only as /name.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ChooseSkillUse {
    pub manual: bool,
}

/// Settings › Commands: one command's switch, by its key.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct SwitchSlashCommand {
    pub key: String,
    pub on: bool,
}

/// Settings › Commands: opens one of the user's commands in the editor.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct OpenSlashCommand {
    pub name: String,
}

/// Picks a row of the `/` menu.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct PickCommand {
    pub index: usize,
}

/// Stops a background command for the user.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct StopTask {
    pub id: gpui::SharedString,
}

/// Shows a background command's output in the Tasks pane.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ShowTask {
    pub id: gpui::SharedString,
}

/// Shows a sub-agent's work in the Agents pane.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ShowAgent {
    pub id: gpui::SharedString,
}

/// Opens the chat's Changes pane (never hiding it if already visible), optionally selecting `path`.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ShowChanges {
    pub path: Option<String>,
}

/// Stops one sub-agent for the user.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct StopAgent {
    pub id: gpui::SharedString,
}

/// Takes a queued message back into the composer.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct Unqueue {
    pub index: usize,
}

/// Sends a queued message to the agent now, as steering, rather than after the run.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct SteerQueued {
    pub index: usize,
}

/// Drops a queued message unsent.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct RemoveQueued {
    pub index: usize,
}

/// Puts a pasted file's text into the composer's field instead.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct InsertFile {
    pub index: usize,
}

/// Drops an attached text file from the message.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct RemoveFile {
    pub index: usize,
}

/// A new chat's tab clicked: it comes back on screen with what was written in it.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct SelectDraft {
    pub key: u64,
}

/// A new chat's tab closed: what was written in it goes.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct CloseDraft {
    pub key: u64,
}

#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct CloseChatTab {
    pub id: String,
}

/// Brings a pane to the front of its stack.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ActivatePane {
    pub pane: PaneId,
}

#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ClosePaneId {
    pub pane: PaneId,
}

/// The side panel's "+" menu: shows a pane of this kind (a new one, for a terminal).
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct OpenPaneKind {
    pub kind: crate::panes::PaneKind,
}

/// A dragged tab was dropped.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct MovePane {
    pub pane: PaneId,
    pub target: Target,
}

/// A new terminal as a tab beside this pane.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct NewTerminalWith {
    pub pane: PaneId,
}

/// Back to the dock's size before the user dragged it.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ResetDockSize {
    pub dock: Dock,
}

/// Gives the two stacks either side of a divider equal shares again.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct EqualizeSplit {
    pub dock: Dock,
    pub path: Vec<usize>,
    pub index: usize,
}

/// Settings › Web: makes a search provider the active one.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ChooseSearchProvider {
    pub id: String,
}

/// Settings › Web: the editor for a new provider of this kind.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct AddSearchProvider {
    pub kind: wack_core::web::search::SearchKind,
}

/// Settings › Web: the editor for a saved provider.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct EditSearchProvider {
    pub id: String,
}

/// Settings › Web: where the edited provider's key comes from: its own, or a connection's.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ChooseSearchKey {
    pub connection: Option<String>,
}

/// Settings › Browser: the size new tabs open at.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ChooseDefaultViewport {
    pub viewport: wack_browser::Viewport,
}

/// Settings › Web: a Custom provider's request method.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ChooseSearchMethod {
    pub method: wack_core::web::search::HttpMethod,
}

/// Settings › MCP servers: the editor for a new server of this type.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct AddMcpServer {
    pub transport: wack_core::mcp::McpTransport,
}

/// Settings › MCP servers: the editor for a saved server.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct EditMcpServer {
    pub id: String,
}

/// Settings › MCP servers: a server's switch.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ToggleMcpServer {
    pub id: String,
}

/// Settings › MCP servers: one tool's switch, by the server's own name for it.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ToggleMcpTool {
    pub id: String,
    pub tool: String,
}

/// Settings › MCP servers: opens or folds a server's row.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ExpandMcpServer {
    pub id: String,
}

/// Settings › MCP servers: connects to a saved server and lists its tools.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct TestMcpServer {
    pub id: String,
}

/// Settings › MCP servers: asks before deleting a server.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct AskDeleteMcpServer {
    pub id: String,
}

/// Settings › MCP servers: removes the editor's variable or header at `index`.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct RemoveMcpEntry {
    pub index: usize,
}

/// Settings › MCP servers: the edited server's type.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ChooseMcpTransport {
    pub transport: wack_core::mcp::McpTransport,
}

/// Settings › MCP servers: which areas a server runs in (Everywhere, Code only, Chat only).
/// `server: None` targets the open editor; `Some(id)` edits a saved server inline.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ChooseMcpArea {
    pub server: Option<String>,
    pub area: wack_core::mcp::AreaScope,
}

/// Settings › MCP servers: how Code projects are filtered (All, Only chosen, Except chosen).
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ChooseMcpProjectFilter {
    pub server: Option<String>,
    pub filter: wack_core::mcp::ProjectFilter,
}

/// Settings › MCP servers: adds or removes a project from a server's Only or Except list.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ToggleMcpProject {
    pub server: Option<String>,
    pub id: String,
}

#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct OpenSettingsSection {
    pub section: crate::settings::Section,
}

/// Settings › Computer use: an always-allowed app (by its saved path) asks again next time.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct AskComputerAgain {
    pub path: String,
}

/// Settings › Computer use: a never-allowed app may be asked about again.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ForgetNeverAllowed {
    pub bundle_id: String,
}

/// Settings › Computer use › Allow…: Screen Recording, or Accessibility.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct RequestComputerPermission {
    pub screen: bool,
}

/// Answers the computer-use card `id` (the one shown) in the chat on screen.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct AnswerComputerCard {
    pub id: u64,
    pub answer: wack_computer::computer::Answer,
}

/// Picks the question card's option at `index` (0-based; keys 1–4).
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct PickOption {
    pub index: usize,
}

/// Shows the question card's question at `index`.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ShowQuestion {
    pub index: usize,
}

/// Build, Plan or Ultra Plan, for the chat on screen or the new chat. Ignored while it works.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct SetAgentMode {
    pub mode: wack_core::AgentMode,
}

/// Light or dark appearance.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ChooseMode {
    pub mode: wack_core::Mode,
}

/// One of the fixed themes (Settings › Appearance), remembered on the picture showing.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ChooseTheme {
    pub theme: wack_core::ThemeName,
}

/// How much the backdrop is dimmed, in percent.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ChooseDim {
    pub dim: u8,
}

/// How much the backdrop is blurred, in points.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ChooseBlur {
    pub blur: u8,
}

/// How the backdrop is drawn on the new-chat screen.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ChooseTexture {
    pub texture: wack_core::Texture,
}

/// The backdrop moved in Settings › Appearance's position editor, shown at once but not saved
/// until the drag ends ([`CommitCrop`]): its focus, 0–1 across and down.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct PreviewCrop {
    pub across: f32,
    pub down: f32,
}

/// Saves the position the drag left the backdrop in.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct CommitCrop;

/// The backdrop's zoom, in steps of 10% over 100%, keeping the middle in place.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ChooseZoom {
    pub steps: u8,
}

/// The backdrop back in the middle, not magnified.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ResetCrop;

/// The Canvas pane: move the selection to the next artboard that way.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct CanvasMove {
    pub dx: i32,
    pub dy: i32,
}

/// Puts words in the current chat's composer, after what is there, and gives it the keyboard:
/// a canvas's "Ask to fix", say. The user sends them.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct WriteInComposer {
    pub text: String,
}

/// Opens the Canvas pane on a canvas, gliding to some of its artboards (all when empty): what a
/// transcript card's click does.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ShowCanvas {
    pub canvas: String,
    pub artboards: Vec<String>,
}

/// Opens the Plan pane in the right dock and selects a specific plan revision.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ShowPlan {
    pub id: crate::conversation::PlanDocId,
}

/// Opens the Plan pane in the right dock directly to a specific living plan folder and document.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ShowPlanDoc {
    pub plan: String,
    pub doc: String,
}

/// Reveals a living plan folder (`v3/plans/<chat>/<slug>/`) in Finder.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct RevealPlanFolder {
    pub plan: String,
}

/// Exports a full multi-document plan folder to `<project>/plans/<slug>/`.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ExportPlanFolder {
    pub plan: String,
}

/// Writes a specific plan revision (from the Plan pane header) to `PLAN.md` in the project folder.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct SavePlanDoc {
    pub id: crate::conversation::PlanDocId,
}

const CONTEXT: &str = "Shell";
/// The key context of a form whose fields Tab moves between.
pub const FORM_CONTEXT: &str = "Form";

pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("cmd-n", NewChat, Some(CONTEXT)),
        KeyBinding::new("alt-cmd-1", EnterCodeArea, Some(CONTEXT)),
        KeyBinding::new("alt-cmd-2", EnterChatArea, Some(CONTEXT)),
        KeyBinding::new("cmd-o", AddFolder, Some(CONTEXT)),
        KeyBinding::new("cmd-,", OpenSettings, Some(CONTEXT)),
        KeyBinding::new("alt-cmd-i", ToggleDevOverlay, Some(CONTEXT)),
        KeyBinding::new("cmd-c", crate::text_field::Copy, Some(CONTEXT)),
        KeyBinding::new("escape", Back, Some(CONTEXT)),
        KeyBinding::new("escape", CancelRename, Some(RENAME_CONTEXT)),
        KeyBinding::new("escape", CancelEdit, Some(crate::rewind::EDIT_CONTEXT)),
        KeyBinding::new("escape", ClearSearch, Some(SEARCH_CONTEXT)),
        KeyBinding::new("tab", FocusNext, Some(FORM_CONTEXT)),
        KeyBinding::new("shift-tab", FocusPrevious, Some(FORM_CONTEXT)),
        KeyBinding::new("ctrl-cmd-s", ToggleSidebar, Some(CONTEXT)),
        KeyBinding::new("cmd-shift-g", ToggleChanges, Some(CONTEXT)),
        KeyBinding::new("cmd-alt-b", ToggleSidePanel, Some(CONTEXT)),
        KeyBinding::new("cmd-b", MoveToBackground, Some(CONTEXT)),
        KeyBinding::new("cmd-shift-a", ToggleAgentsPane, Some(CONTEXT)),
        KeyBinding::new("cmd-shift-b", ToggleBrowserPane, Some(CONTEXT)),
        KeyBinding::new("cmd-shift-k", ToggleCanvasPane, Some(CONTEXT)),
        KeyBinding::new("cmd-shift-p", TogglePlanPane, Some(CONTEXT)),
        KeyBinding::new("cmd-shift-c", ToggleCargoCleanerPane, Some(CONTEXT)),
        KeyBinding::new("shift-1", CanvasFit, Some(CANVAS_CONTEXT)),
        KeyBinding::new("shift-!", CanvasFit, Some(CANVAS_CONTEXT)),
        KeyBinding::new("shift-2", CanvasZoomSelection, Some(CANVAS_CONTEXT)),
        KeyBinding::new("shift-@", CanvasZoomSelection, Some(CANVAS_CONTEXT)),
        KeyBinding::new("cmd-0", CanvasActualSize, Some(CANVAS_CONTEXT)),
        KeyBinding::new("cmd-=", CanvasZoomIn, Some(CANVAS_CONTEXT)),
        KeyBinding::new("cmd-+", CanvasZoomIn, Some(CANVAS_CONTEXT)),
        KeyBinding::new("cmd--", CanvasZoomOut, Some(CANVAS_CONTEXT)),
        KeyBinding::new("escape", CanvasEscape, Some(CANVAS_CONTEXT)),
        KeyBinding::new("enter", CanvasPlay, Some(CANVAS_CONTEXT)),
        KeyBinding::new("cmd-enter", CanvasPresent, Some(CANVAS_CONTEXT)),
        KeyBinding::new("c", CanvasComment, Some(CANVAS_CONTEXT)),
        KeyBinding::new("space", CanvasMove { dx: 1, dy: 0 }, Some(CANVAS_CONTEXT)),
        KeyBinding::new("left", CanvasMove { dx: -1, dy: 0 }, Some(CANVAS_CONTEXT)),
        KeyBinding::new("right", CanvasMove { dx: 1, dy: 0 }, Some(CANVAS_CONTEXT)),
        KeyBinding::new("up", CanvasMove { dx: 0, dy: -1 }, Some(CANVAS_CONTEXT)),
        KeyBinding::new("down", CanvasMove { dx: 0, dy: 1 }, Some(CANVAS_CONTEXT)),
        KeyBinding::new("ctrl-`", ToggleTerminal, Some(CONTEXT)),
        // macOS may report ⌃⇧` as either.
        KeyBinding::new("ctrl-shift-`", NewTerminal, Some(CONTEXT)),
        KeyBinding::new("ctrl-~", NewTerminal, Some(CONTEXT)),
        KeyBinding::new("cmd-w", CloseTab, Some(CONTEXT)),
        KeyBinding::new("cmd-w", ClosePane, Some(PANE_CONTEXT)),
        KeyBinding::new("cmd-}", NextTab, Some(CONTEXT)),
        KeyBinding::new("cmd-{", PreviousTab, Some(CONTEXT)),
        KeyBinding::new("ctrl-tab", NextTab, Some(CONTEXT)),
        KeyBinding::new("ctrl-shift-tab", PreviousTab, Some(CONTEXT)),
        KeyBinding::new("escape", TerminalEscape, Some(TERMINAL_CONTEXT)),
        KeyBinding::new("left", StepPicture { by: -1 }, Some(crate::pictures::LIGHTBOX_CONTEXT)),
        KeyBinding::new("right", StepPicture { by: 1 }, Some(crate::pictures::LIGHTBOX_CONTEXT)),
        KeyBinding::new("cmd-=", ZoomPicture { by: 1 }, Some(crate::pictures::LIGHTBOX_CONTEXT)),
        KeyBinding::new("cmd-+", ZoomPicture { by: 1 }, Some(crate::pictures::LIGHTBOX_CONTEXT)),
        KeyBinding::new("=", ZoomPicture { by: 1 }, Some(crate::pictures::LIGHTBOX_CONTEXT)),
        KeyBinding::new("+", ZoomPicture { by: 1 }, Some(crate::pictures::LIGHTBOX_CONTEXT)),
        KeyBinding::new("cmd--", ZoomPicture { by: -1 }, Some(crate::pictures::LIGHTBOX_CONTEXT)),
        KeyBinding::new("-", ZoomPicture { by: -1 }, Some(crate::pictures::LIGHTBOX_CONTEXT)),
        KeyBinding::new("cmd-0", ZoomPicture { by: 0 }, Some(crate::pictures::LIGHTBOX_CONTEXT)),
        KeyBinding::new("0", ZoomPicture { by: 0 }, Some(crate::pictures::LIGHTBOX_CONTEXT)),
        KeyBinding::new("shift-tab", CycleAgentMode, Some(CONTEXT)),
        KeyBinding::new("shift-tab", TerminalBackTab, Some(TERMINAL_CONTEXT)),
        KeyBinding::new("cmd-p", SwitchProject, Some(CONTEXT)),
    ]);
    // A canvas and an open picture have ⌘0s of their own, in deeper contexts, which win there.
    cx.bind_keys((0..=9).map(|number| KeyBinding::new(&format!("cmd-{number}"), PickProjectNumber { number }, Some(CONTEXT))));
    // Added after the text field's own keys, at the same depth, so these win inside the name.
    let picking = format!("{} > TextField", crate::project_picker::CONTEXT);
    let picking = Some(picking.as_str());
    cx.bind_keys([
        KeyBinding::new("right", StepProject { by: 1 }, picking),
        KeyBinding::new("left", StepProject { by: -1 }, picking),
        KeyBinding::new("tab", StepProject { by: 1 }, picking),
        KeyBinding::new("shift-tab", StepProject { by: -1 }, picking),
        KeyBinding::new("ctrl-n", StepProject { by: 1 }, picking),
        KeyBinding::new("ctrl-p", StepProject { by: -1 }, picking),
        KeyBinding::new("down", ClimbProjects { by: 1 }, picking),
        KeyBinding::new("up", ClimbProjects { by: -1 }, picking),
        KeyBinding::new("enter", PickAimedProject, picking),
        KeyBinding::new("escape", CloseProjectPicker, picking),
    ]);
}

/// The key context the shell's root sets, so the bindings above apply anywhere in the window.
pub fn context() -> &'static str {
    CONTEXT
}

/// Settings › Sub-agents: how freely the agent delegates.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ChooseDelegation {
    pub delegation: wack_core::agents::Delegation,
}

/// Settings › Sub-agents: the helper model, or `None` for the chat's own.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ChooseHelperModel {
    pub connection: Option<String>,
    pub model: Option<String>,
}

/// Settings › Sub-agents: one agent's switch.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct SwitchAgent {
    pub name: String,
    pub on: bool,
}

/// Settings › Sub-agents: opens an agent in the editor.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct OpenAgent {
    pub name: String,
}

/// Settings › Sub-agents' editor: the model the agent runs on.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ChooseAgentModel {
    pub helper: bool,
}

/// Settings › Sub-agents' editor: where the agent runs while a chat's Team is on.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ChooseAgentTeam {
    pub lead: bool,
}

/// Settings › Sub-agents: the crew new Teams start with, or `None` for the first model there is.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct ChooseTeamDefault {
    pub connection: Option<String>,
    pub model: Option<String>,
}

/// Settings › Sub-agents: another tool's agent folder, on or off.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct SwitchAgentFolder {
    pub id: String,
    pub on: bool,
}

/// Settings › Prompts: opens one built-in prompt's page to read or customise it.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct OpenPrompt {
    pub id: wack_core::PromptId,
}

/// Settings › Developer & overlay: docks the floating overlay to one corner.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct SetDevOverlayCorner {
    pub corner: wack_core::OverlayCorner,
}

/// Floating Developer overlay: switches the expanded inspector tab.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct SetDevOverlayTab {
    pub tab: wack_core::OverlayTab,
}

/// Settings › Developer: changes the live sampling interval in milliseconds (500, 1000, 2000).
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct SetDevSampleInterval {
    pub ms: u32,
}

/// Cargo Cleaner pane: removes one saved root folder from the scan list.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct CargoCleanerRemoveFolder {
    pub path: std::path::PathBuf,
}

/// Cargo Cleaner pane: reveals a project's `target/` folder in Finder.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = wackcode, no_json)]
pub struct CargoCleanerRevealTarget {
    pub path: std::path::PathBuf,
}
