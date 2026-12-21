//! The agent: the turn loop, the tool registry (with deferred loading), prompt assembly, sessions
//! and compaction.
//!
//! This crate is the replacement for Pi. It has no UI dependency and runs headless (see `wack-cli`),
//! which is how its behaviour is tested. Features hook in through one small compiled-in trait
//! rather than a dynamic extension runtime: so far the question tool (`ask`), the todo list
//! (`todo`), Plan mode (`plan`), memory (`memory`) and skills (`skills`), assembled for a run by
//! `kit` (`chat_kit` for the Chat area), and sub-agents (`agents`). Slash commands (`commands`) expand before a run starts.

pub mod agent;
pub mod agents;
pub mod ask;
pub mod chat_kit;
pub mod coerce;
pub mod commands;
pub mod compaction;
pub mod context;
pub mod images;
pub mod kit;
pub mod memory;
pub mod plan;
pub mod prompt;
pub mod reads;
pub mod registry;
pub mod session;
pub mod shell_env;
pub mod skills;
pub mod suggest;
pub mod tasks;
pub mod todo;
pub mod tool;
pub mod usage;

pub use agent::{Agent, Control, Event, EventSink, Feature, Outcome, Profile, Settings, Verdict};
pub use agents::{AgentDef, Agents, AgentsSetup, ChildModel, Delegation};
pub use chat_kit::ChatKit;
pub use kit::Kit;
pub use memory::Memory;
pub use commands::CommandUse;
pub use plan::AgentMode;
pub use prompt::PromptOverrides;
pub use registry::{Registry, TOOL_SEARCH};
pub use session::{
    FilesUndo, HistoryEntry, Note, PromptCheckpoint, RewindUndo, Session, SessionSummary, history, history_with_spend,
    prompt_checkpoint, rewind, summarize, unrewind,
};
pub use tasks::{Tasks, SECRET_ENV};
pub use tool::{Loading, Seen, Tool, ToolContext, ToolOutput, ToolSpec, User};
pub use usage::{CallOutcome, ModelCall, Purpose, Recorder};
