//! Running the agent for one chat: a turn, or a compaction the user asked for.
//!
//! A run opens the chat's session file itself and owns it until it ends; nothing else writes to
//! that file meanwhile, and the UI reads it only through `wack_agent::history`, which never
//! writes. A new [`wack_agent::Agent`] is built for every run, so a model picked between turns
//! simply applies to the next one.
//!
//! The provider (and so the key) is built on the caller's side by [`Store::run_setup`] and moved
//! into the run: the run never sees the store.
//!
//! The chat's mode travels the same way: the store holds it, the run is told it, and the session
//! records what the model was told (`wack_agent::plan`). The two things done to a plan between
//! runs, discarding it and saving it as a file, are here too; both need the chat to be idle.
//!
//! A Chat chat (the Chat area, `ChatKind::Chat`) is assembled by [`chat_agent`], which the app's
//! runs and `wack run --chat` both call: the Chat persona, its file tools confined to the chat's
//! scratchpad, and only the tools on `wack_agent::chat_kit`'s list (no shell, plan, todo,
//! suggestions, skills or sub-agents). Its MCP servers start in one shared empty folder, never
//! the scratchpad, so every Chat chat shares their connections and none is rooted where it could
//! see a scratchpad.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
};

use wack_agent::{
    Agent, AgentMode, ChatKit, Control, Event, Kit, Outcome, Profile, PromptOverrides, Registry, Session, Settings, Tasks,
    commands::CommandUse,
    memory::MemoryRoot,
    plan::{PLAN_STATE, PlanState},
    skills::{self, Root},
};
use wack_llm::Provider;

use crate::store::{Chat, ChatKind, Store};

/// Reports each model invocation to the usage ledger.
pub type Usage = std::sync::Arc<dyn wack_agent::Recorder>;

/// Everything a run needs, resolved before it starts.
pub struct RunSetup {
    /// Code or the Chat area: which agent the run builds.
    pub kind: ChatKind,
    /// For a Chat chat, the other chats `read_chat` may read.
    pub readable: Vec<crate::chat_refs::Readable>,
    pub provider: Arc<dyn Provider>,
    pub session_path: PathBuf,
    /// Where the project lives, or a Chat chat's scratchpad; a new session starts there.
    pub cwd: PathBuf,
    /// Where the run's MCP servers start, and what their connections are shared by: the project
    /// folder, or the Chat area's one folder.
    pub mcp_folder: PathBuf,
    pub settings: Settings,
    /// Settings › Prompts: the user's overrides for the built-in system prompts.
    pub prompts: PromptOverrides,
    /// Build or Plan, as the chat has it now.
    pub mode: AgentMode,
    /// Settings › Tools: planning may change things.
    pub unrestricted_planning: bool,
    /// The project's memory roots: its native store, plus Claude's shared memory when sharing
    /// is on (Settings › Memory). Empty when memory is off for the project. A Chat chat
    /// carries only the Chat area's one native root.
    pub memory: Vec<MemoryRoot>,
    /// The folders skills load from and the skills switched off (Settings › Skills). They are
    /// read when the run starts, off the UI thread.
    pub skill_roots: Vec<Root>,
    pub disabled_skills: HashSet<PathBuf>,
    /// The chat's shell tasks, which outlive the run. `None` gives the run its own, which go
    /// with it.
    pub tasks: Option<Tasks>,
    /// Reports the run's model calls to the usage ledger.
    pub usage: Option<Usage>,
    /// Which web tools the run offers (Settings › Web).
    pub web: wack_web::WebSetup,
    /// The MCP servers this project's runs reach (Settings › MCP servers), with their secrets.
    pub mcp_servers: Vec<wack_mcp::ServerSpec>,
    /// The connections to them, which outlive the run. `None` offers no MCP tools; the app
    /// shares its own, and `wack run` makes one for the run.
    pub mcp_hub: Option<wack_mcp::Hub>,
    /// Sub-agents (Settings › Sub-agents), or `None` when they are off. Its registry is the
    /// chat's, which the app swaps in so children outlive the run.
    pub agents: Option<wack_agent::AgentsSetup>,
    /// The chat's browser tabs, which outlive the run. `None` offers no browser; the app hands
    /// the chat's own.
    pub browser: Option<wack_browser::ChatTabs>,
    /// The chat's canvases, which outlive the run. `None` offers no canvas tools; the app hands
    /// the chat's own.
    pub canvases: Option<wack_canvas::Canvases>,
    /// The chat's living plan folders (`v3/plans/<chat>/`), which outlive the run.
    pub plans: Option<wack_agent::plan::Plans>,
    /// The chat's computer use (Settings › Computer use), which outlives the run: its grants
    /// and its access card. `None` offers no computer tools; the app hands a Code chat its own,
    /// and the Chat area and `wack run` never get one.
    pub computer: Option<wack_computer::computer::ChatComputer>,
    /// The project's Run command when the run starts, for `browser_preview`.
    pub run_command: Option<String>,
    /// The app's Build and Run commands, so `browser_preview` can start the Run command the
    /// way the Run button does. `None` offers no `browser_preview`.
    pub commands: Option<crate::preview::RunCommands>,
    /// The chat has no project: its `cwd` is its internal workspace, and the coding agent hears
    /// the no-project rules instead of the folder guide (`wack_agent::prompt::guide`).
    pub projectless: bool,
    /// The chat's checkpoint store: a run for a message of the user's snapshots `cwd` into it
    /// first, so a rewind can put the files back. `None` takes no snapshot.
    pub checkpoints: Option<crate::checkpoints::Checkpoints>,
    /// A canvas snapshot already captured before the message (e.g. before `arm_drafts` turned
    /// draft comments into sent comments). `None` takes one when the run starts if `canvases` is
    /// set.
    pub canvas_snapshot: Option<String>,
    /// A plan snapshot already captured before the message (before `arm_drafts` turned draft plan
    /// comments into sent comments). `None` takes one when the run starts if `plans` is set.
    pub plan_snapshot: Option<String>,
}

pub enum Job {
    /// Send the user's message and work until the model is done.
    Prompt(String),
    /// Send a message the user wrote as a slash command: `text` is what the model gets, already
    /// expanded, and `command` what they typed, kept for the transcript.
    Command { text: String, command: CommandUse },
    /// A message with pictures the user attached (originals, as read from their files or the
    /// clipboard): `text` as `Prompt`'s, or `Command`'s when `command` is set. The agent makes
    /// the viewing copies and saves the originals for the chat.
    Attached { text: String, command: Option<CommandUse>, images: Vec<wack_llm::Image> },
    /// Summarise the older part of the conversation now, with an optional focus (`/compact`'s).
    Compact(Option<String>),
    /// Tell the model what its background tasks reported while the chat was idle, and let it
    /// carry on. No request is sent when there is nothing to tell.
    Wake,
    /// Resume after a failed run without rewinding steps that already completed.
    Resume,
}

#[derive(Clone, Debug, PartialEq)]
pub enum RunEvent {
    Agent(Event),
    /// The run is waiting for these MCP servers to start; an empty list when it no longer is.
    McpStarting(Vec<String>),
    /// How full the model's context is now, part by part; sent just before `Finished`.
    Context(Vec<wack_agent::context::Part>),
    /// The run is over. `context_tokens` is how full the model's context now is, when the
    /// session could be read.
    Finished {
        result: Result<Outcome, String>,
        context_tokens: Option<u64>,
    },
}

impl Job {
    pub fn command(&self) -> Option<&CommandUse> {
        match self {
            Self::Command { command, .. } | Self::Attached { command: Some(command), .. } => Some(command),
            _ => None,
        }
    }
}

impl Store {
    /// Resolves a chat's project and model into a run, building the provider that holds the key.
    /// A chat with no project works in its own workspace instead: the full coding agent, but no
    /// Run command, no project-scoped MCP servers, and the no-project guide in its prompt. Its
    /// MCP servers share the Chat area's one empty folder, so none is rooted in app data that
    /// holds conversations.
    pub fn run_setup(&self, chat: &Chat) -> Result<RunSetup, String> {
        if chat.is_chat_area() {
            return self.chat_area_setup(chat);
        }
        let projectless = chat.project.is_none();
        let cwd = if projectless {
            let workspace = self.workspace_folder(chat);
            std::fs::create_dir_all(&workspace).map_err(|error| format!("Could not make the chat's workspace: {error}"))?;
            workspace
        } else {
            chat.project
                .as_deref()
                .and_then(|id| self.project(id))
                .ok_or("This chat's project is no longer in WackCode.")?
                .path
                .clone()
        };
        let resolved = self.resolve_chat(chat)?;
        let provider = self.provider_for(&resolved.connection, Some(&resolved.model))?;
        let usage = if projectless {
            self.projectless_usage_recorder(&resolved.connection, chat)
        } else {
            self.usage_recorder(&resolved.connection, &chat.id, &cwd)
        };
        let children = self.child_model(&resolved, &chat.id, &cwd)?;
        // A Team whose crew is gone stops the send rather than run on some other model.
        let crew = match &chat.team {
            Some(crew) if self.agents_config().delegation != wack_agent::Delegation::Off => Some(self.crew_model(crew, &chat.id, &cwd)?),
            _ => None,
        };
        let prompts = self.prompts().agent_overrides();
        let mcp_folder = if projectless { self.chat_area_folder()? } else { cwd.clone() };
        Ok(RunSetup {
            kind: ChatKind::Code,
            readable: Vec::new(),
            provider: Arc::new(provider),
            session_path: self.session_path(chat),
            cwd: cwd.clone(),
            mcp_folder,
            settings: Settings {
                model: resolved.model.id.clone(),
                effort: resolved.model.effort_for(resolved.effort),
                output_limit: resolved.model.output_limit(),
                context_window: resolved.model.context_window,
                accepts_images: resolved.model.accepts_images,
                ultra: resolved.effort.is_ultra(),
                ultra_prompt: prompts.ultra.clone(),
                compaction_prompt: prompts.compaction.clone(),
                model_name: Some(resolved.model.label().to_string()),
                commit_attribution: self.git_config().commit_attribution,
                session_id: Some(chat.id.clone()),
                auto_retry: self.auto_retry(),
            },
            prompts,
            mode: chat.mode,
            unrestricted_planning: self.planning_unrestricted(),
            memory: self.memory_roots_for(&cwd),
            skill_roots: self.skill_roots(),
            disabled_skills: self.disabled_skills(),
            tasks: None,
            usage: Some(usage),
            web: self.web_setup(),
            mcp_servers: self.mcp_specs_for(ChatKind::Code, &cwd),
            mcp_hub: None,
            agents: self.agents_setup(children, crew, &chat.id, &cwd, wack_agent::Agents::new()),
            browser: None,
            canvases: None,
            plans: Some(wack_agent::plan::Plans::new(self.plans_folder(chat))),
            computer: None,
            run_command: if projectless { None } else { chat.project.as_deref().and_then(|id| self.project(id)).and_then(|project| project.command(crate::store::CommandKind::Run)).map(str::to_string) },
            commands: None,
            projectless,
            checkpoints: Some(self.checkpoints(chat)),
            canvas_snapshot: None,
            plan_snapshot: None,
        })
    }

    /// A Chat chat's run: its scratchpad as the folder (made again if it went missing), the Chat
    /// area's memory and MCP servers, and none of the coding features.
    fn chat_area_setup(&self, chat: &Chat) -> Result<RunSetup, String> {
        let resolved = self.resolve_chat(chat)?;
        let provider = self.provider_for(&resolved.connection, Some(&resolved.model))?;
        let scratch = self.scratch_folder(chat);
        std::fs::create_dir_all(&scratch).map_err(|error| format!("Could not make the chat's scratchpad: {error}"))?;
        let mcp_folder = self.chat_area_folder()?;
        let prompts = self.prompts().agent_overrides();
        Ok(RunSetup {
            kind: ChatKind::Chat,
            readable: self.readable_chats(chat),
            provider: Arc::new(provider),
            session_path: self.session_path(chat),
            cwd: scratch,
            mcp_servers: self.mcp_specs_for(ChatKind::Chat, &mcp_folder),
            mcp_folder,
            settings: Settings {
                model: resolved.model.id.clone(),
                effort: resolved.model.effort_for(resolved.effort),
                output_limit: resolved.model.output_limit(),
                context_window: resolved.model.context_window,
                accepts_images: resolved.model.accepts_images,
                ultra: resolved.effort.is_ultra(),
                ultra_prompt: prompts.ultra.clone(),
                compaction_prompt: prompts.compaction.clone(),
                model_name: None,
                commit_attribution: false,
                session_id: Some(chat.id.clone()),
                auto_retry: self.auto_retry(),
            },
            prompts,
            mode: AgentMode::Build,
            unrestricted_planning: false,
            memory: self.chat_area_memory().into_iter().map(MemoryRoot::native).collect(),
            skill_roots: Vec::new(),
            disabled_skills: HashSet::new(),
            tasks: None,
            usage: Some(self.chat_usage_recorder(&resolved.connection, chat)),
            web: self.web_setup(),
            mcp_hub: None,
            agents: None,
            browser: None,
            canvases: None,
            plans: None,
            computer: None,
            run_command: None,
            commands: None,
            projectless: false,
            checkpoints: Some(self.checkpoints(chat)),
            canvas_snapshot: None,
            plan_snapshot: None,
        })
    }
}

/// Everything a Chat chat's agent is built from. The app's runs and `wack run --chat` both build
/// it through [`chat_agent`], so a Chat chat behaves the same in either.
pub struct ChatParts {
    pub provider: Arc<dyn Provider>,
    /// The chat's session, whose folder is its scratchpad.
    pub session: Session,
    pub settings: Settings,
    /// Replaces Chat mode's built-in persona (Settings › Prompts).
    pub chat_prompt: Option<String>,
    /// The Chat area's memory folder, or `None` when memory is off for it.
    pub memory: Option<PathBuf>,
    pub web: wack_web::WebSetup,
    /// The chat's browser tabs; `None` offers no browser.
    pub browser: Option<wack_browser::ChatTabs>,
    /// The chat's canvases, confined to its own pictures (`Canvases::confined`); `None` offers
    /// no canvas tools.
    pub canvases: Option<wack_canvas::Canvases>,
    /// The MCP servers' tools, already assembled in the Chat area's folder.
    pub mcp: wack_mcp::Assembly,
    pub usage: Option<Usage>,
    /// The other chats `read_chat` may read (`Store::readable_chats`); none offers no tool.
    pub readable: Vec<crate::chat_refs::Readable>,
}

/// A Chat chat's agent: the Chat persona and guide, the file tools confined to its scratchpad,
/// and only the tools `wack_agent::chat_kit` allows. Anything off the list is refused even if it
/// got here (`ChatGuard`).
pub fn chat_agent(parts: ChatParts) -> Result<Agent, String> {
    let kit = ChatKit::new(parts.memory);
    let mut tools = wack_tools::chat_tools();
    tools.extend(kit.tools());
    tools.extend(wack_web::tools(&parts.web)?);
    if let Some(tabs) = &parts.browser {
        // No `browser_preview`: there is no project whose Run command it could start.
        tools.extend(wack_browser::tools::tools(tabs.clone(), None));
    }
    tools.extend(parts.mcp.tools);
    if let Some(canvases) = &parts.canvases {
        tools.extend(wack_canvas::tools::tools(canvases.clone()));
    }
    if !parts.readable.is_empty() {
        tools.push(Arc::new(crate::chat_refs::ReadChat::new(parts.readable)));
    }
    tools.retain(|tool| wack_agent::chat_kit::chat_tool_allowed(&tool.spec().name));
    let registry = Arc::new(Registry::new(tools)?);
    let profile = Profile::chat_with(parts.chat_prompt.as_deref());
    let mut agent = Agent::new(parts.provider, registry, parts.session, &profile, parts.settings);
    if let Some(usage) = parts.usage {
        agent = agent.with_recorder(usage);
    }
    if let Some(feature) = parts.mcp.feature {
        agent = agent.with_feature(Box::new(feature));
    }
    if let Some(canvases) = &parts.canvases {
        agent = agent.with_feature(Box::new(wack_canvas::CanvasFeature::new(canvases.clone())));
    }
    Ok(kit.attach(agent))
}

/// Runs `job` to the end, reporting everything to `events`, the last event always being
/// [`RunEvent::Finished`].
pub async fn run(
    mut setup: RunSetup,
    job: Job,
    control: Control,
    events: Arc<dyn Fn(RunEvent) + Send + Sync>,
) {
    let finished = |result: Result<Outcome, String>, context_tokens: Option<u64>| {
        events(RunEvent::Finished {
            result,
            context_tokens,
        })
    };
    if job.command().is_some_and(CommandUse::is_swarm) {
        if setup.kind != ChatKind::Code {
            return finished(Err("/swarm needs a Code project.".into()), None);
        }
        let Some(agents) = &mut setup.agents else {
            return finished(Err(wack_agent::agents::swarm::OFF.into()), None);
        };
        // Ordinary children cap Ultra at High. A swarm uses the chosen effort for everyone.
        agents.chat.settings.effort = setup.settings.effort;
    }
    let session = if setup.session_path.exists() {
        Session::open(&setup.session_path)
    } else {
        Session::create(&setup.session_path, &setup.cwd)
    };
    let mut session = match session {
        Ok(session) => session,
        Err(message) => return finished(Err(message), None),
    };
    // MCP servers: their tools, waiting only for a server with no tool list yet. A compaction
    // calls no tools, so it starts nothing.
    let servers = async {
        let Some(hub) = setup.mcp_hub.as_ref().filter(|_| !matches!(job, Job::Compact(_))) else {
            return wack_mcp::Assembly::default();
        };
        let starting: wack_mcp::Starting = {
            let events = events.clone();
            Arc::new(move |servers| events(RunEvent::McpStarting(servers)))
        };
        wack_mcp::assemble(hub, &setup.mcp_servers, &setup.mcp_folder, &control.stop_token(), starting).await
    };
    // Where the files and canvases stand before the user's message, beside the servers starting.
    // A folder that can't be snapshotted (no Git, a home folder, too many new files) just has no
    // file snapshot; canvases still snapshot independently.
    let user_message = matches!(job, Job::Prompt(_) | Job::Command { .. } | Job::Attached { .. });
    let snapshot = async {
        let store = setup.checkpoints.clone().filter(|_| user_message)?;
        let cwd = setup.cwd.clone();
        tokio::task::spawn_blocking(move || store.snapshot(&cwd)).await.ok()?.ok()
    };
    let pre_canvas = if user_message { setup.canvas_snapshot.take() } else { None };
    let canvas_snapshot = async {
        if !user_message {
            return None;
        }
        if pre_canvas.is_some() {
            return pre_canvas;
        }
        let canvases = setup.canvases.clone()?;
        tokio::task::spawn_blocking(move || canvases.snapshot()).await.ok()?.ok()
    };
    let pre_plan = if user_message { setup.plan_snapshot.take() } else { None };
    let plan_snapshot = async {
        if !user_message {
            return None;
        }
        if pre_plan.is_some() {
            return pre_plan;
        }
        let plans = setup.plans.clone()?;
        tokio::task::spawn_blocking(move || plans.snapshot()).await.ok()?.ok()
    };
    let (mcp, tree, canvas_snap, plan_snap) = tokio::join!(servers, snapshot, canvas_snapshot, plan_snapshot);
    if (tree.is_some() || canvas_snap.is_some() || plan_snap.is_some())
        && let Err(message) = session.checkpoint(tree.as_deref(), canvas_snap.as_deref(), plan_snap.as_deref())
    {
        return finished(Err(message), None);
    }
    // `/canvas` includes the guide inline, so pre-load `canvas` and `canvas_look` on turn 1
    // (skipping `tool_search` and `canvas_guide`).
    let canvas_command = match &job {
        Job::Command { command, .. } => command.name == "canvas",
        Job::Attached { command: Some(command), .. } => command.name == "canvas",
        _ => false,
    };
    if canvas_command && setup.canvases.as_ref().is_some_and(|canvases| canvases.available()) {
        for tool in [wack_canvas::tools::CANVAS, wack_canvas::tools::CANVAS_LOOK] {
            if let Err(message) = session.load_tool(tool) {
                return finished(Err(message), None);
            }
        }
    }
    if setup.kind == ChatKind::Chat {
        let parts = ChatParts {
            provider: setup.provider,
            session,
            settings: setup.settings,
            chat_prompt: setup.prompts.chat,
            // A Chat chat never shares Claude's memory: its one root is the Chat area's.
            memory: setup.memory.first().map(|root| root.path.clone()),
            web: setup.web,
            browser: setup.browser,
            canvases: setup.canvases,
            mcp,
            usage: setup.usage,
            readable: setup.readable,
        };
        let agent = match chat_agent(parts) {
            Ok(agent) => agent,
            Err(message) => return finished(Err(message), None),
        };
        return drive(agent, job, control, events).await;
    }
    let catalog = skills::load(&setup.skill_roots, &setup.disabled_skills);
    let mut kit = Kit::new(&session, Some(setup.mode), setup.unrestricted_planning, setup.memory)
        .with_prompts(&setup.prompts)
        .with_skills(&catalog);
    if let Some(plans) = setup.plans {
        kit = kit.with_plans(plans);
    }
    if let Some(tasks) = setup.tasks {
        kit = kit.with_tasks(&session, tasks);
    }
    if let Some(agents) = setup.agents {
        // A message from the user lets sub-agents start again.
        if matches!(job, Job::Prompt(_) | Job::Command { .. } | Job::Attached { .. }) {
            agents.agents.reset_budget();
        }
        kit = kit.with_agents(&session, agents);
    }
    let mut tools = wack_tools::core_tools();
    tools.extend(kit.tools());
    match wack_web::tools(&setup.web) {
        Ok(web) => tools.extend(web),
        Err(message) => return finished(Err(message), None),
    }
    // The chat's browser: its tabs outlive the run, and sub-agents get tabs of their own.
    if let Some(tabs) = &setup.browser {
        let preview = setup.commands.clone().map(|commands| {
            Arc::new(crate::preview::RunPreview { commands, cwd: setup.cwd.clone(), command: setup.run_command.clone() }) as Arc<dyn wack_browser::tools::Preview>
        });
        tools.extend(wack_browser::tools::tools(tabs.clone(), preview));
    }
    tools.extend(mcp.tools);
    // Sub-agents last: each child gets its role's share of everything above.
    let agent_tools = match kit.delegation_tools(&session, &tools, job.command()) {
        Ok(tools) => tools,
        Err(message) => return finished(Err(message), None),
    };
    tools.extend(agent_tools);
    // Canvases after the children's share: a canvas is the chat's conversation with the user,
    // so sub-agents never draw on one.
    if let Some(canvases) = &setup.canvases {
        tools.extend(wack_canvas::tools::tools(canvases.clone()));
    }
    // Computer use after the children's share too: the user allows apps for the conversation
    // they are having, so sub-agents never reach them (copy children, which carry this whole
    // registry, are refused by name in `wack_agent::agents::child`).
    let computer = setup.computer.filter(|computer| computer.computer().enabled());
    if let Some(computer) = &computer {
        // A message from the user lets them be asked again about what they said no to.
        if matches!(job, Job::Prompt(_) | Job::Command { .. } | Job::Attached { .. }) {
            computer.clear_denials();
        }
        tools.extend(wack_computer::tools::tools(computer.clone()));
    }
    kit.coordinator_tools(&mut tools);
    let registry = match Registry::new(tools) {
        Ok(registry) => Arc::new(registry),
        Err(message) => return finished(Err(message), None),
    };
    let mut profile = Profile::code_with(setup.prompts.code.as_deref());
    if setup.projectless {
        profile = profile.projectless();
    }
    let agent = Agent::new(
        setup.provider,
        registry,
        session,
        &profile,
        setup.settings,
    );
    let agent = match setup.usage {
        Some(usage) => agent.with_recorder(usage),
        None => agent,
    };
    let agent = match mcp.feature {
        Some(feature) => agent.with_feature(Box::new(feature)),
        None => agent,
    };
    let agent = match &setup.canvases {
        Some(canvases) => agent.with_feature(Box::new(wack_canvas::CanvasFeature::new(canvases.clone()))),
        None => agent,
    };
    // Held for the run: dropping it, when the run ends or is stopped, takes the agent's cursor
    // down.
    let _computer_run = computer.as_ref().map(|computer| computer.begin_run());
    let agent = match computer {
        Some(computer) => agent.with_feature(Box::new(wack_computer::feature::ComputerFeature::new(computer))),
        None => agent,
    };
    drive(kit.attach(agent), job, control, events).await;
}

/// Does `job` with `agent` and reports the end.
async fn drive(mut agent: Agent, job: Job, control: Control, events: Arc<dyn Fn(RunEvent) + Send + Sync>) {
    let sink = |event: Event| events(RunEvent::Agent(event));
    let result = match job {
        Job::Prompt(prompt) => agent.run(&prompt, &control, &sink).await,
        Job::Command { text, command } => agent.run_as(&text, Some(command), &control, &sink).await,
        Job::Attached { text, command, images } => agent.run_with(&text, images, command, &control, &sink).await,
        Job::Wake => agent.wake(&control, &sink).await,
        Job::Resume => agent.resume(&control, &sink).await,
        Job::Compact(focus) => agent
            .compact(focus.as_deref().filter(|focus| !focus.trim().is_empty()), false, &control, &sink)
            .await
            .map(|()| Outcome::Done),
    };
    let parts = agent.context();
    let context_tokens = if agent.session().counted() {
        agent.session().context_tokens()
    } else if agent.session().messages().is_empty() {
        0
    } else {
        parts.iter().map(|part| part.tokens).sum()
    };
    events(RunEvent::Context(parts));
    events(RunEvent::Finished { result, context_tokens: Some(context_tokens) });
}

/// Abandons the plan awaiting review (and any in-revision draft) and returns the chat's session
/// to Build, keeping any previously approved plan intact. Call it only while the chat is idle: a
/// run owns the session file while it works.
pub fn discard_plan(session_path: &Path, plans: Option<&wack_agent::plan::Plans>) -> Result<(), String> {
    let mut session = Session::open(session_path)?;
    let mut state = session.state(PLAN_STATE).and_then(PlanState::from_value).unwrap_or_default();
    if let Some(plans) = plans
        && let Some(folder) = plans.resolve(state.active_plan.as_deref())
    {
        let _ = plans.set_status(&folder.index.id, wack_agent::plan::PlanStatus::Discarded);
    }
    state.mode = AgentMode::Build;
    state.plan = None;
    state.draft = None;
    session.set_state(PLAN_STATE, state.to_value()).map(|_| ())
}

/// Writes a plan to `PLAN.md` in the project folder and returns where. An existing file is
/// never replaced.
pub fn save_plan(project: &Path, plan: &str) -> Result<PathBuf, String> {
    let path = project.join("PLAN.md");
    if path.exists() {
        return Err("PLAN.md already exists in this project. Rename or remove it first.".to_string());
    }
    std::fs::write(&path, format!("{}\n", plan.trim_end())).map_err(|error| format!("Could not write PLAN.md: {error}"))?;
    Ok(path)
}

/// Exports a full multi-document plan folder to `<project>/plans/<slug>/`, preserving relative
/// links across `PLAN.md` and supporting documents. Never overwrites an existing folder.
pub fn export_plan_folder(project: &Path, plan: &wack_agent::plan::PlanFolder) -> Result<PathBuf, String> {
    let dest = project.join("plans").join(&plan.index.id);
    if dest.exists() {
        return Err(format!("plans/{} already exists in this project. Rename or remove it first.", plan.index.id));
    }
    std::fs::create_dir_all(&dest).map_err(|error| format!("Could not create export folder: {error}"))?;
    for doc in &plan.docs {
        let valid = wack_agent::plan::store::validate_doc_path(&doc.path)?;
        let target = dest.join(&valid);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|error| format!("Could not create export subfolder: {error}"))?;
        }
        std::fs::write(&target, &doc.content).map_err(|error| format!("Could not write {}: {error}", doc.path))?;
    }
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use wack_agent::{HistoryEntry, history};
    use wack_llm::testing::{ScriptedProvider, say};

    use super::*;

    type Sink = Arc<dyn Fn(RunEvent) + Send + Sync>;

    fn setup(provider: ScriptedProvider, folder: &std::path::Path) -> RunSetup {
        RunSetup {
            kind: ChatKind::Code,
            readable: Vec::new(),
            provider: Arc::new(provider),
            session_path: folder.join("sessions/chat.jsonl"),
            cwd: folder.to_path_buf(),
            mcp_folder: folder.to_path_buf(),
            settings: Settings {
                model: "m".into(),
                effort: None,
                output_limit: None,
                context_window: None,
                accepts_images: true,
                ultra: false,
                ultra_prompt: None,
                compaction_prompt: None,
                model_name: None,
                commit_attribution: false,
                session_id: None,
                auto_retry: true,
            },
            prompts: PromptOverrides::default(),
            mode: AgentMode::Build,
            unrestricted_planning: false,
            memory: Vec::new(),
            skill_roots: Vec::new(),
            disabled_skills: HashSet::new(),
            tasks: None,
            usage: None,
            web: wack_web::WebSetup::default(),
            mcp_servers: Vec::new(),
            mcp_hub: None,
            agents: None,
            browser: None,
            canvases: None,
            plans: None,
            computer: None,
            run_command: None,
            commands: None,
            projectless: false,
            checkpoints: None,
            canvas_snapshot: None,
            plan_snapshot: None,
        }
    }

    fn collect() -> (Arc<Mutex<Vec<RunEvent>>>, Sink) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = {
            let seen = seen.clone();
            Arc::new(move |event| seen.lock().unwrap().push(event))
                as Sink
        };
        (seen, sink)
    }

    #[tokio::test]
    async fn a_second_run_continues_the_same_chat() {
        let folder = tempfile::tempdir().unwrap();
        let provider = ScriptedProvider::new([say("hello"), say("again")]);

        let (seen, sink) = collect();
        run(
            setup(provider.clone(), folder.path()),
            Job::Prompt("hi".into()),
            Control::new(),
            sink.clone(),
        )
        .await;
        run(
            setup(provider.clone(), folder.path()),
            Job::Prompt("more".into()),
            Control::new(),
            sink,
        )
        .await;

        let finished: Vec<_> = seen
            .lock()
            .unwrap()
            .iter()
            .filter_map(|event| match event {
                RunEvent::Finished {
                    result,
                    context_tokens,
                } => Some((result.clone(), context_tokens.is_some())),
                _ => None,
            })
            .collect();
        assert_eq!(
            finished,
            [(Ok(Outcome::Done), true), (Ok(Outcome::Done), true)]
        );
        // The second request carried the whole conversation.
        assert_eq!(provider.requests()[1].messages.len(), 3);
        assert_eq!(
            history(&folder.path().join("sessions/chat.jsonl"))
                .unwrap()
                .len(),
            4
        );
    }

    #[tokio::test]
    async fn a_message_snapshots_the_files_before_it_and_a_wake_does_not() {
        let folder = tempfile::tempdir().unwrap();
        let project = folder.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("app.rs"), "fn main() {}\n").unwrap();
        let store = crate::checkpoints::Checkpoints::new(folder.path().join("data/v3/checkpoints/chat"), folder.path().join("data"));
        let provider = ScriptedProvider::new([say("hello")]);
        let with_store = |provider: ScriptedProvider| {
            let mut setup = setup(provider, folder.path());
            setup.cwd = project.clone();
            setup.checkpoints = Some(store.clone());
            setup
        };
        let (_, sink) = collect();
        run(with_store(provider.clone()), Job::Prompt("hi".into()), Control::new(), sink.clone()).await;
        // A wake sends nothing of the user's, so it takes no snapshot.
        run(with_store(provider), Job::Wake, Control::new(), sink).await;

        let session = folder.path().join("sessions/chat.jsonl");
        let checkpoint = wack_agent::prompt_checkpoint(&session, 0).unwrap().expect("a snapshot before the message");
        std::fs::write(project.join("app.rs"), "fn main() { changed(); }\n").unwrap();
        let changes = store.changes(&project, checkpoint.tree.as_deref().unwrap()).unwrap();
        assert_eq!(changes.iter().map(|change| change.path.as_str()).collect::<Vec<_>>(), ["app.rs"]);
        let lines = std::fs::read_to_string(&session).unwrap();
        assert_eq!(lines.matches("\"type\":\"checkpoint\"").count(), 1);
    }

    struct StubBackend;

    impl wack_browser::Backend for StubBackend {
        fn create(&self, _tab: Arc<wack_browser::Tab>, _url: String) -> wack_browser::tabs::BoxFuture<Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn close(&self, _id: wack_browser::TabId) {}
        fn navigate(&self, _id: wack_browser::TabId, _nav: wack_browser::Nav) -> wack_browser::tabs::BoxFuture<Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn cdp(&self, _id: wack_browser::TabId, _method: String, _params: serde_json::Value) -> wack_browser::tabs::BoxFuture<Result<serde_json::Value, String>> {
            Box::pin(async { Ok(serde_json::Value::Null) })
        }
        fn answer_dialog(&self, _id: wack_browser::TabId, _accept: bool, _text: Option<String>) -> wack_browser::tabs::BoxFuture<Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn canvas_command_preloads_canvas_tools_and_records_canvas_snapshot() {
        for kind in [ChatKind::Code, ChatKind::Chat] {
            let folder = tempfile::tempdir().unwrap();
            let provider = ScriptedProvider::new([say("drawn")]);
            let mut s = if kind == ChatKind::Chat { chat_setup(provider.clone(), folder.path()) } else { setup(provider.clone(), folder.path()) };
            let canvases = wack_canvas::Canvases::new(folder.path().join("canvases"), Some(Arc::new(StubBackend)));
            s.canvases = Some(canvases);
            let session_path = s.session_path.clone();
            let command = CommandUse { name: "canvas".into(), args: "Settings".into(), kind: wack_agent::commands::Kind::Builtin };
            let (_, sink) = collect();
            run(s, Job::Command { text: crate::skills::canvas_prompt("Settings", kind == ChatKind::Code), command }, Control::new(), sink).await;

            let requests = provider.requests();
            let tools: Vec<&str> = requests[0].tools.iter().map(|tool| tool.name.as_str()).collect();
            assert!(tools.contains(&wack_canvas::tools::CANVAS), "{kind:?}: {tools:?}");
            assert!(tools.contains(&wack_canvas::tools::CANVAS_LOOK), "{kind:?}: {tools:?}");
            assert!(!tools.contains(&wack_canvas::tools::CANVAS_GUIDE), "guide is already inline");

            let cp = wack_agent::prompt_checkpoint(&session_path, 0).unwrap().expect("canvas checkpoint recorded");
            assert_eq!(cp.canvas.as_deref(), Some(wack_canvas::store::EMPTY_SNAPSHOT));
        }
    }

    #[tokio::test]
    async fn a_command_keeps_what_the_user_typed_and_skills_reach_the_prompt() {
        let folder = tempfile::tempdir().unwrap();
        let skills = folder.path().join("skills/pdf");
        std::fs::create_dir_all(&skills).unwrap();
        std::fs::write(skills.join("SKILL.md"), "---\nname: pdf\ndescription: Fill PDF forms\n---\nBody").unwrap();
        let provider = ScriptedProvider::new([say("done")]);
        let mut setup = setup(provider.clone(), folder.path());
        setup.skill_roots = vec![Root { path: folder.path().join("skills"), label: "Your skills".into() }];
        let command = CommandUse { name: "review".into(), args: "main.rs".into(), kind: wack_agent::commands::Kind::Template };
        let (_, sink) = collect();
        run(setup, Job::Command { text: "Review main.rs.".into(), command: command.clone() }, Control::new(), sink).await;

        let request = &provider.requests()[0];
        assert!(request.system.iter().any(|part| part.text.contains("<name>pdf</name>")));
        assert_eq!(request.messages[0].text(), "Review main.rs.");
        let entries = history(&folder.path().join("sessions/chat.jsonl")).unwrap();
        assert!(matches!(&entries[0], HistoryEntry::Message { command: Some(used), .. } if *used == command));
    }

    #[tokio::test]
    async fn a_failure_still_finishes() {
        let folder = tempfile::tempdir().unwrap();
        // Nothing to compact in an empty chat: the run reports why rather than hanging.
        let (seen, sink) = collect();
        run(
            setup(ScriptedProvider::new([]), folder.path()),
            Job::Compact(None),
            Control::new(),
            sink,
        )
        .await;
        let events = seen.lock().unwrap();
        assert!(
            matches!(events.last(), Some(RunEvent::Finished { result: Err(message), .. }) if message.contains("nothing to compact"))
        );
    }

    #[tokio::test]
    async fn a_plan_is_submitted_then_discarded_or_saved() {
        use wack_agent::{HistoryEntry, plan::PLAN_MODE_COMPLETE};
        use wack_llm::testing::call;

        let folder = tempfile::tempdir().unwrap();
        let plan = serde_json::json!({ "plan": "# Fix\n\n1. Do it" });
        let provider = ScriptedProvider::new([call(&[("a", PLAN_MODE_COMPLETE, plan)])]);
        let mut planning = setup(provider.clone(), folder.path());
        planning.mode = AgentMode::Plan;
        let session_path = planning.session_path.clone();
        let (seen, sink) = collect();
        run(planning, Job::Prompt("Plan it".into()), Control::new(), sink).await;

        // The run ended on the submission, and the app was told the plan is waiting.
        let waiting = PlanState { mode: AgentMode::Plan, plan: Some("# Fix\n\n1. Do it".into()), ..PlanState::default() };
        assert!(seen.lock().unwrap().contains(&RunEvent::Agent(Event::State { key: PLAN_STATE.into(), value: waiting.to_value() })));
        assert_eq!(provider.requests().len(), 1);
        let names: Vec<String> = provider.requests()[0].tools.iter().map(|tool| tool.name.clone()).collect();
        // The picture tools are deferred, so tool_search closes the list.
        assert_eq!(names[10..], ["ask_user_question", "wait_for_user_answer", "todo", "plan_mode_enter", "plan_write", "plan_edit", "plan_mode_complete", "read_plan", "suggest_task", "tool_search"]);
        assert!(!names.iter().any(|name| name == "read_image"));

        let saved = save_plan(folder.path(), waiting.plan.as_deref().unwrap()).unwrap();
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), "# Fix\n\n1. Do it\n");
        assert!(save_plan(folder.path(), "again").unwrap_err().contains("already exists"));

        discard_plan(&session_path, None).unwrap();
        let last = history(&session_path).unwrap().into_iter().rev().find_map(|entry| match entry {
            HistoryEntry::State { key, value } if key == PLAN_STATE => PlanState::from_value(&value),
            _ => None,
        });
        assert_eq!(last, Some(PlanState::default()));

        // Approving a plan, then submitting and discarding a second proposal keeps the earlier
        // approved plan intact while returning to Build.
        let provider = ScriptedProvider::new([
            call(&[("p1", PLAN_MODE_COMPLETE, serde_json::json!({ "plan": "# Plan 1\n\nStep 1" }))]),
            say("implemented"),
            call(&[("p2", PLAN_MODE_COMPLETE, serde_json::json!({ "plan": "# Plan 2\n\nStep 2" }))]),
        ]);
        let mut s1 = setup(provider.clone(), folder.path());
        s1.mode = AgentMode::Plan;
        let (_, sink) = collect();
        run(s1, Job::Prompt("Plan 1".into()), Control::new(), sink.clone()).await;
        let s2 = setup(provider.clone(), folder.path());
        run(s2, Job::Prompt("Implement the plan.".into()), Control::new(), sink.clone()).await;
        let mut s3 = setup(provider.clone(), folder.path());
        s3.mode = AgentMode::Plan;
        run(s3, Job::Prompt("Plan 2".into()), Control::new(), sink).await;
        discard_plan(&session_path, None).unwrap();
        let last = history(&session_path).unwrap().into_iter().rev().find_map(|entry| match entry {
            HistoryEntry::State { key, value } if key == PLAN_STATE => PlanState::from_value(&value),
            _ => None,
        });
        assert_eq!(
            last,
            Some(PlanState { mode: AgentMode::Build, active_plan: None, plan: None, approved: Some("# Plan 1\n\nStep 1".into()), draft: None })
        );

        // With Web Fetch on, the tool waits behind tool_search, after everything always loaded.
        let provider = ScriptedProvider::new([say("ok")]);
        let mut fetching = setup(provider.clone(), folder.path());
        fetching.session_path = folder.path().join("sessions/web.jsonl");
        fetching.web.fetch = true;
        let (_, sink) = collect();
        run(fetching, Job::Prompt("hi".into()), Control::new(), sink).await;
        let names: Vec<String> = provider.requests()[0].tools.iter().map(|tool| tool.name.clone()).collect();
        assert_eq!(names.last().map(String::as_str), Some(wack_agent::TOOL_SEARCH));
        assert!(!names.iter().any(|name| name == wack_web::WEB_FETCH));
    }

    /// The prompt of a run with `computer` handed over: computer tools are named in it only when
    /// they are offered.
    async fn prompt_with_computer(kind: ChatKind, enabled: bool) -> String {
        let folder = tempfile::tempdir().unwrap();
        let provider = ScriptedProvider::new([say("ok")]);
        let mut setup = if kind == ChatKind::Chat { chat_setup(provider.clone(), folder.path()) } else { setup(provider.clone(), folder.path()) };
        let desktop = Arc::new(wack_computer::backend::fake::FakeDesktop::new());
        let computer = wack_computer::computer::Computer::new(desktop, wack_computer::computer::Settings { enabled, ..Default::default() });
        setup.computer = Some(computer.chat());
        let (_, sink) = collect();
        run(setup, Job::Prompt("hi".into()), Control::new(), sink).await;
        provider.requests()[0].system.iter().map(|part| part.text.clone()).collect::<Vec<_>>().join("\n")
    }

    #[tokio::test]
    async fn computer_use_reaches_code_chats_only_while_it_is_on() {
        assert!(prompt_with_computer(ChatKind::Code, true).await.contains("computer_snapshot"));
        assert!(!prompt_with_computer(ChatKind::Code, false).await.contains("computer_"));
        assert!(!prompt_with_computer(ChatKind::Chat, true).await.contains("computer_"));
    }

    /// A Chat chat's run in `folder`: a scratchpad beside its session, everything else off.
    fn chat_setup(provider: ScriptedProvider, folder: &std::path::Path) -> RunSetup {
        let scratch = folder.join("scratch/chat");
        std::fs::create_dir_all(&scratch).unwrap();
        let mut setup = setup(provider, folder);
        setup.kind = ChatKind::Chat;
        setup.cwd = scratch;
        setup
    }

    #[tokio::test]
    async fn a_chat_area_run_offers_only_its_allowlist_and_the_chat_prompt() {
        let folder = tempfile::tempdir().unwrap();
        // An instruction file above the scratchpad must not reach a Chat chat's prompt.
        std::fs::write(folder.path().join("AGENTS.md"), "Secret project rules").unwrap();
        let provider = ScriptedProvider::new([say("hi")]);
        let mut chat = chat_setup(provider.clone(), folder.path());
        chat.memory = vec![MemoryRoot::native(folder.path().join("memory"))];
        chat.web.fetch = true;
        // Even if the engine hands a Chat run the coding features, they never reach it.
        chat.mode = AgentMode::Plan;
        chat.tasks = Some(Tasks::new(folder.path().join("tasks")));
        let (_, sink) = collect();
        run(chat, Job::Prompt("hello".into()), Control::new(), sink).await;
        let request = &provider.requests()[0];
        let names: Vec<&str> = request.tools.iter().map(|tool| tool.name.as_str()).collect();
        assert_eq!(names, ["read", "write", "edit", "grep", "find", "ls", "ask_user_question", "wait_for_user_answer", "memory_save", "memory_recall", "memory_forget", "tool_search"]);
        let system: String = request.system.iter().map(|part| part.text.as_str()).collect::<Vec<_>>().join("\n");
        assert!(system.starts_with(wack_agent::prompt::CHAT_PROMPT));
        assert!(system.contains("private scratchpad folder"));
        assert!(!system.contains("Secret project rules"), "no instruction files in Chat");
        assert!(!system.contains("Git repository"));
        assert!(!system.contains("coding agent"));
        assert!(!request.messages.iter().any(|message| message.text().contains("Plan mode")), "no mode contract");
    }

    #[tokio::test]
    async fn a_chat_area_runs_file_tools_stay_in_its_scratchpad() {
        use wack_llm::testing::call;

        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("outside.txt"), "secret").unwrap();
        let provider = ScriptedProvider::new([
            call(&[
                ("a", "write", serde_json::json!({ "path": "notes.md", "content": "inside" })),
                ("b", "read", serde_json::json!({ "path": "../../outside.txt" })),
                ("c", "bash", serde_json::json!({ "command": "cat ../../outside.txt" })),
            ]),
            say("done"),
        ]);
        let chat = chat_setup(provider.clone(), folder.path());
        let scratch = chat.cwd.clone();
        let (_, sink) = collect();
        run(chat, Job::Prompt("go".into()), Control::new(), sink).await;
        assert_eq!(std::fs::read_to_string(scratch.join("notes.md")).unwrap(), "inside");
        let results: Vec<(String, bool)> = provider.requests()[1]
            .messages
            .iter()
            .flat_map(|message| message.content.iter())
            .filter_map(|block| match block {
                wack_llm::Block::ToolResult { content, is_error, .. } => Some((content.clone(), *is_error)),
                _ => None,
            })
            .collect();
        assert_eq!(results.len(), 3, "{results:?}");
        assert!(!results[0].1);
        assert!(results[1].1 && results[1].0.contains("outside it"), "{:?}", results[1]);
        assert!(results[2].1 && !results[2].0.contains("secret"), "{:?}", results[2]);
    }

    #[test]
    fn a_chat_chats_setup_has_its_scratchpad_and_none_of_the_coding_features() {
        let folder = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        store
            .add_connection(
                crate::NewConnection {
                    name: "Testing".into(),
                    format: wack_llm::WireFormat::OpenaiChat,
                    base_url: "https://example.invalid/v1".into(),
                    models: vec![crate::Model::new("m", None)],
                },
                "k",
            )
            .unwrap();
        let chat = store.create_area_chat("Hello", crate::ModelChoice::default()).unwrap();
        let setup = store.run_setup(&chat).unwrap();
        assert_eq!(setup.kind, ChatKind::Chat);
        assert_eq!(setup.cwd, store.scratch_folder(&chat));
        assert!(setup.cwd.is_dir());
        assert_ne!(setup.mcp_folder, setup.cwd, "MCP servers never start in a scratchpad");
        assert_eq!(setup.mode, AgentMode::Build);
        assert!(!setup.settings.commit_attribution);
        assert!(setup.agents.is_none() && setup.skill_roots.is_empty() && setup.run_command.is_none());
        assert_eq!(setup.memory.first().map(|root| root.path.as_path()), store.chat_area_memory().as_deref());
    }

    #[test]
    fn a_projectless_chats_setup_uses_its_workspace_and_the_no_project_shape() {
        let folder = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        store
            .add_connection(
                crate::NewConnection {
                    name: "Testing".into(),
                    format: wack_llm::WireFormat::OpenaiChat,
                    base_url: "https://example.invalid/v1".into(),
                    models: vec![crate::Model::new("m", None)],
                },
                "k",
            )
            .unwrap();
        let chat = store.create_projectless_chat("Snake", crate::ModelChoice::default(), AgentMode::Build, None).unwrap();
        let setup = store.run_setup(&chat).unwrap();
        assert!(setup.projectless);
        assert_eq!(setup.kind, ChatKind::Code);
        assert_eq!(setup.cwd, store.workspace_folder(&chat));
        assert!(setup.cwd.is_dir(), "the workspace is made again if it went missing");
        assert_eq!(setup.mcp_folder, store.chat_area_folder().unwrap(), "MCP servers share the neutral folder");
        assert!(setup.run_command.is_none());
        assert!(setup.agents.is_some(), "the full coding agent: sub-agents on");
        assert!(setup.checkpoints.is_some());

        // Adoption gives the chat the ordinary project shape on its next run.
        let target = tempfile::tempdir().unwrap();
        let adopted = store.adopt_project_folder(&chat.id, target.path()).unwrap();
        let setup = store.run_setup(&adopted).unwrap();
        assert!(!setup.projectless);
        assert_eq!(setup.cwd, target.path().canonicalize().unwrap());
        assert_eq!(setup.mcp_folder, setup.cwd, "MCP servers start in the project");
    }

    #[tokio::test]
    async fn a_projectless_run_carries_the_no_project_rules_and_full_tools() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("AGENTS.md"), "Home rules").unwrap();
        let workspace = folder.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let provider = ScriptedProvider::new([say("ok")]);
        let mut s = setup(provider.clone(), folder.path());
        s.cwd = workspace;
        s.projectless = true;
        let (_, sink) = collect();
        run(s, Job::Prompt("build a snake game".into()), Control::new(), sink).await;
        let request = &provider.requests()[0];
        let system: String = request.system.iter().map(|part| part.text.as_str()).collect::<Vec<_>>().join("\n");
        assert!(system.contains("This chat has no project"), "{system}");
        assert!(system.contains("private scratch workspace"));
        assert!(!system.contains("Home rules"), "no instruction files above the workspace");
        let names: Vec<&str> = request.tools.iter().map(|tool| tool.name.as_str()).collect();
        assert!(names.contains(&"bash"), "the full coding tools, shell included");
    }

    #[test]
    fn run_setup_propagates_commit_attribution() {
        let folder = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        store
            .add_connection(
                crate::NewConnection {
                    name: "Testing".into(),
                    format: wack_llm::WireFormat::OpenaiChat,
                    base_url: "https://example.invalid/v1".into(),
                    models: vec![crate::Model { name: Some("GLM 5.3 Flash".into()), ..crate::Model::new("zai-org/GLM-5.3-Flash", None) }],
                },
                "k",
            )
            .unwrap();
        let project = store.add_project(work.path()).unwrap();
        let chat = store
            .create_chat(&project.id, "Commit", crate::ModelChoice::default(), AgentMode::Build, None)
            .unwrap();

        let setup = store.run_setup(&chat).unwrap();
        assert!(setup.settings.commit_attribution);
        assert_eq!(setup.settings.model_name.as_deref(), Some("GLM 5.3 Flash"), "commits credit the model's display name");
        store.set_git_config(crate::GitConfig { commit_attribution: false }).unwrap();
        assert!(!store.run_setup(&chat).unwrap().settings.commit_attribution);
    }

    #[tokio::test]
    async fn custom_prompts_replace_cores_and_contracts_while_keeping_guides_and_wrappers() {
        let folder = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        std::fs::write(work.path().join("AGENTS.md"), "Workspace rule.").unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        store.set_home_override(folder.path().join("home"));
        let connection = store
            .add_connection(
                crate::NewConnection {
                    name: "Testing".into(),
                    format: wack_llm::WireFormat::OpenaiChat,
                    base_url: "https://example.invalid/v1".into(),
                    models: vec![crate::Model {
                        id: "zai-org/GLM-5.3-Flash".into(),
                        name: None,
                        context_window: Some(128_000),
                        efforts: vec![crate::Reasoning::Off, crate::Reasoning::High],
                        accepts_images: true,
                        max_output: None,
                        format: None,
                    }],
                },
                "k",
            )
            .unwrap();
        store.set_prompt(crate::PromptId::Code, Some("Custom coding core.")).unwrap();
        store.set_prompt(crate::PromptId::Chat, Some("Custom chat persona.")).unwrap();
        store.set_prompt(crate::PromptId::Plan, Some("Custom plan contract.")).unwrap();
        store.set_prompt(crate::PromptId::Ultra, Some("Custom ultra instruction.")).unwrap();
        store.set_prompt(crate::PromptId::Compaction, Some("Custom compaction headings.")).unwrap();
        store.set_prompt(crate::PromptId::Subagent, Some("Custom sub-agent core.")).unwrap();
        let skills_folder = folder.path().join("home/.agents/skills/sample");
        std::fs::create_dir_all(&skills_folder).unwrap();
        std::fs::write(skills_folder.join("SKILL.md"), "---\nname: sample\ndescription: Sample skill\n---\nBody").unwrap();

        let project = store.add_project(work.path()).unwrap();
        let choice = crate::ModelChoice {
            connection: Some(connection.id),
            model: Some("zai-org/GLM-5.3-Flash".into()),
            effort: Some(crate::Reasoning::Ultra),
        };
        let code_chat = store.create_chat(&project.id, "Plan", choice.clone(), AgentMode::Plan, None).unwrap();
        let mut code_setup = store.run_setup(&code_chat).unwrap();
        assert_eq!(code_setup.agents.as_ref().unwrap().child_prompt.as_deref(), Some("Custom sub-agent core."));
        assert_eq!(code_setup.settings.compaction_prompt.as_deref(), Some("Custom compaction headings."));

        let code_provider = ScriptedProvider::new([say("planned")]);
        code_setup.provider = Arc::new(code_provider.clone());
        let (_, sink) = collect();
        run(code_setup, Job::Prompt("Design it".into()), Control::new(), sink).await;
        let req = &code_provider.requests()[0];
        assert_eq!(req.system[0].text, "Custom coding core.");
        assert!(req.system[1].text.starts_with("# This chat") && req.system[1].text.contains("Untrusted content:"));
        assert!(req.system[1].text.contains("Co-authored-by: GLM-5.3-Flash (WackCode)"));
        assert!(req.system[2].text.contains("Workspace rule."));
        assert!(req.system[3].text.starts_with("# Skills"));
        assert_eq!(req.system.last().unwrap().text, "Custom ultra instruction.");
        assert_eq!(req.messages[0].text(), "[WACKCODE PLAN MODE CONTRACT v2: PLAN]\nCustom plan contract.");

        let area_chat = store.create_area_chat("Hello", choice).unwrap();
        let mut chat_setup = store.run_setup(&area_chat).unwrap();
        let chat_provider = ScriptedProvider::new([say("hello")]);
        chat_setup.provider = Arc::new(chat_provider.clone());
        let (_, sink) = collect();
        run(chat_setup, Job::Prompt("Hi".into()), Control::new(), sink).await;
        let chat_req = &chat_provider.requests()[0];
        assert_eq!(chat_req.system[0].text, "Custom chat persona.");
        assert!(chat_req.system[1].text.starts_with("# This chat") && chat_req.system[1].text.contains("private scratchpad folder"));
        assert_eq!(chat_req.system.last().unwrap().text, "Custom ultra instruction.");
    }

    #[test]
    fn run_setup_refuses_code_and_chat_area_chats_whose_model_is_missing() {
        let folder = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        let first = store
            .add_connection(
                crate::NewConnection {
                    name: "First".into(),
                    format: wack_llm::WireFormat::OpenaiChat,
                    base_url: "https://example.invalid/v1".into(),
                    models: vec![crate::Model::new("gone-model", None), crate::Model::new("other-model", None)],
                },
                "k1",
            )
            .unwrap();
        let second = store
            .add_connection(
                crate::NewConnection {
                    name: "Second".into(),
                    format: wack_llm::WireFormat::OpenaiChat,
                    base_url: "https://second.invalid/v1".into(),
                    models: vec![crate::Model::new("fallback-model", None)],
                },
                "k2",
            )
            .unwrap();
        let project = store.add_project(work.path()).unwrap();
        let choice = crate::ModelChoice {
            connection: Some(first.id.clone()),
            model: Some("gone-model".into()),
            effort: None,
        };
        let code = store.create_chat(&project.id, "Code", choice.clone(), AgentMode::Build, None).unwrap();
        let area = store.create_area_chat("Chat", choice).unwrap();

        // Removing the model from its connection refuses both chats instead of falling back to
        // `other-model` or `second`.
        store
            .update_connection(
                &first.id,
                crate::NewConnection {
                    name: "First".into(),
                    format: wack_llm::WireFormat::OpenaiChat,
                    base_url: "https://example.invalid/v1".into(),
                    models: vec![crate::Model::new("other-model", None)],
                },
                None,
            )
            .unwrap();
        assert_eq!(store.run_setup(&code).err().as_deref(), Some(crate::MODEL_MISSING_MESSAGE));
        assert_eq!(store.run_setup(&area).err().as_deref(), Some(crate::MODEL_MISSING_MESSAGE));

        // Picking another model repairs the chat.
        store
            .set_choice(
                ChatKind::Code,
                Some(&code.id),
                crate::ModelChoice { connection: Some(second.id.clone()), model: Some("fallback-model".into()), effort: None },
            )
            .unwrap();
        let repaired = store.chat(&code.id).unwrap().clone();
        assert!(store.run_setup(&repaired).is_ok());

        // Switching the repaired chat's connection off refuses it again.
        store.set_connection_enabled(&second.id, false).unwrap();
        assert_eq!(store.run_setup(&repaired).err().as_deref(), Some(crate::MODEL_MISSING_MESSAGE));
    }

    #[test]
    fn run_setup_filters_mcp_servers_by_area_and_project() {
        use crate::mcp::{McpDraft, McpScope, McpTransport, Projects};

        let folder = tempfile::tempdir().unwrap();
        let game_dir = tempfile::tempdir().unwrap();
        let app_dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(folder.path()).unwrap();
        store
            .add_connection(
                crate::NewConnection {
                    name: "Testing".into(),
                    format: wack_llm::WireFormat::OpenaiChat,
                    base_url: "https://example.invalid/v1".into(),
                    models: vec![crate::Model::new("m", None)],
                },
                "k",
            )
            .unwrap();
        let game = store.add_project(game_dir.path()).unwrap();
        let app = store.add_project(app_dir.path()).unwrap();

        let add = |store: &mut Store, name: &str, scope: McpScope| {
            let mut draft = McpDraft::new(McpTransport::Stdio);
            draft.name = name.into();
            draft.command = "true".into();
            draft.scope = scope;
            store.save_mcp_server(&draft).unwrap();
        };
        add(&mut store, "Everywhere", McpScope::default());
        add(&mut store, "CodeOnly", McpScope::Code { projects: Projects::All });
        add(&mut store, "ChatOnly", McpScope::Chat);
        add(&mut store, "Blender", McpScope::Code { projects: Projects::Only(vec![game.id.clone()]) });
        add(&mut store, "ExceptApp", McpScope::All { projects: Projects::Except(vec![app.id.clone()]) });

        let game_chat = store.create_chat(&game.id, "Game", crate::ModelChoice::default(), AgentMode::Build, None).unwrap();
        let app_chat = store.create_chat(&app.id, "App", crate::ModelChoice::default(), AgentMode::Build, None).unwrap();
        let area_chat = store.create_area_chat("Chat", crate::ModelChoice::default()).unwrap();

        let names = |setup: RunSetup| setup.mcp_servers.into_iter().map(|spec| spec.name).collect::<Vec<_>>();
        assert_eq!(names(store.run_setup(&game_chat).unwrap()), ["Everywhere", "CodeOnly", "Blender", "ExceptApp"]);
        assert_eq!(names(store.run_setup(&app_chat).unwrap()), ["Everywhere", "CodeOnly"]);
        assert_eq!(names(store.run_setup(&area_chat).unwrap()), ["Everywhere", "ChatOnly", "ExceptApp"]);

        // A no-project chat is an unregistered folder: the broad scopes, never an Only server's;
        // an exclusion names a project, and the workspace is not it.
        let projectless = store.create_projectless_chat("Scratch", crate::ModelChoice::default(), AgentMode::Build, None).unwrap();
        assert_eq!(names(store.run_setup(&projectless).unwrap()), ["Everywhere", "CodeOnly", "ExceptApp"]);
    }
}
