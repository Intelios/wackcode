//! The features every coding chat runs with, assembled for one run: the question tool, the todo
//! list, Plan mode, the skills index and, when the engine hands it a folder, memory. The app and the command line
//! both build their agent from this, so a chat behaves the same in either.
//!
//! A kit is built from the session at the start of a run and dropped at its end: what must
//! outlast the run is in the session's state lines (or the chat's `Plans` folder), and what must
//! not (Plan mode's "Finalize plan now") goes with the kit. Memory's index is read here, once per run, so the system prompt
//! stays fixed for the run while a save made during it shows from the next one. Skills work the
//! same way: the engine loads the catalogue as the run starts, and its index joins the prompt.

use std::{path::PathBuf, sync::Arc};

use crate::{
    agent::{Agent, Feature},
    agents::{AgentTool, AgentsFeature, AgentsSetup, Delegation, TeamFeature},
    ask::AskUserQuestion,
    memory::{Memory, MemoryRoot},
    plan::{AgentMode, Plan},
    session::Session,
    skills::{self, Catalog},
    suggest::Suggestions,
    tasks::{Tasks, TasksFeature},
    todo::Todo,
    tool::Tool,
};

pub struct Kit {
    pub plan: Plan,
    pub todo: Todo,
    /// What this chat has already been suggested, shared with the `suggest_task` tool.
    suggestions: Suggestions,
    /// The project's memory, and its index as it stood when the run started.
    memory: Option<(Memory, Option<String>)>,
    /// The skills index as it stood when the run started.
    skills: Option<String>,
    /// The chat's shell tasks, which outlive the run, and what the session said of them.
    tasks: Option<(Tasks, TasksFeature)>,
    /// Sub-agents, with the session file their sessions go beside, and what the session said of
    /// them.
    agents: Option<(AgentsSetup, PathBuf, AgentsFeature)>,
    /// Whether the chat's Team is on, and the note that tells the model.
    team: TeamFeature,
    swarm: Option<crate::agents::swarm::Director>,
    unrestricted: bool,
    /// The session's working folder.
    cwd: PathBuf,
}

impl Kit {
    /// `mode` is the chat's mode as its owner has it; `None` keeps the mode the session last
    /// saved. `unrestricted` lifts planning's read-only policy. `memory` is the project's memory
    /// roots — its native store, plus Claude's when sharing is on — or empty when memory is off.
    pub fn new(session: &Session, mode: Option<AgentMode>, unrestricted: bool, memory: Vec<MemoryRoot>) -> Self {
        let memory = (!memory.is_empty()).then(|| {
            let memory = Memory::new(memory);
            let index = memory.index();
            (memory, index)
        });
        Self {
            plan: Plan::new(session, mode, unrestricted),
            todo: Todo::new(session),
            suggestions: Suggestions::new(session),
            memory,
            skills: None,
            tasks: None,
            agents: None,
            team: TeamFeature::off(),
            swarm: None,
            unrestricted,
            cwd: session.cwd().to_path_buf(),
        }
    }

    /// Attaches the chat's living plan store (`v3/plans/<chat>/`).
    pub fn with_plans(mut self, plans: crate::plan::Plans) -> Self {
        self.plan = self.plan.with_plans(plans);
        self
    }

    /// Replaces the built-in Plan and Team prompts (Settings › Prompts).
    pub fn with_prompts(mut self, prompts: &crate::prompt::PromptOverrides) -> Self {
        self.plan = self.plan.with_prompt(prompts.plan.clone());
        self.team = self.team.clone().with_prompt(prompts.team.clone());
        self
    }

    /// Lists `catalog`'s skills in the system prompt, for the model to load when a task matches.
    pub fn with_skills(mut self, catalog: &Catalog) -> Self {
        self.skills = skills::index(catalog);
        self
    }

    /// Runs shell commands as tasks of the chat's registry, which outlives the run, and tells the
    /// model their news. Without it a run's commands go with the run.
    pub fn with_tasks(mut self, session: &Session, tasks: Tasks) -> Self {
        let feature = TasksFeature::new(session, tasks.clone());
        self.tasks = Some((tasks, feature));
        self
    }

    /// Lets the chat start sub-agents. Their tools come from [`Kit::agent_tools`], once the
    /// chat's other tools are assembled.
    pub fn with_agents(mut self, session: &Session, setup: AgentsSetup) -> Self {
        let feature = AgentsFeature::new(session, setup.agents.clone());
        // Team needs someone to lead: with no roles, or delegation off, there are no agent tools.
        if let Some(crew) = setup.crew.as_ref().filter(|_| setup.delegation != Delegation::Off && !setup.catalog.is_empty()) {
            self.team = self.team.clone().on(&setup.chat.settings.model, &crew.settings.model);
        }
        self.agents = Some((setup, session.path().to_path_buf(), feature));
        self
    }

    /// Select the command's orchestration before constructing the immutable tool registry.
    pub fn delegation_tools(&mut self, session: &Session, pool: &[Arc<dyn Tool>], command: Option<&crate::CommandUse>) -> Result<Vec<Arc<dyn Tool>>, String> {
        let Some(command) = command.filter(|c| c.is_swarm()) else { return Ok(self.agent_tools(pool)) };
        let (setup, _, _) = self.agents.as_ref().ok_or(crate::agents::swarm::OFF)?;
        let swarm = crate::agents::swarm::Director::new(setup.clone(), pool, session, self.skills.clone(), self.plan.mode().planning(), &command.args)?;
        let tools = swarm.tools();
        self.team = TeamFeature::off();
        self.swarm = Some(swarm);
        Ok(tools)
    }

    /// Workers receive the full role-filtered pool first. The coordinator only delegates,
    /// asks questions and submits plans. In particular wait_for_tasks cannot wait on a board.
    pub fn coordinator_tools(&self, tools: &mut Vec<Arc<dyn Tool>>) {
        if self.swarm.is_some() {
            tools.retain(|tool| {
                let spec = tool.spec();
                crate::agents::swarm::is_tool(&spec.name)
                    || matches!(
                        spec.name.as_str(),
                        crate::ask::ASK_USER_QUESTION
                            | crate::ask::WAIT_FOR_USER_ANSWER
                            | crate::plan::PLAN_WRITE
                            | crate::plan::PLAN_EDIT
                            | crate::plan::PLAN_MODE_COMPLETE
                            | crate::plan::READ_PLAN
                            | crate::todo::TODO
                    )
            });
        }
    }

    /// The sub-agent tools, given every other tool the chat has (children get their share of
    /// those). Nothing when sub-agents are off or no role is switched on.
    pub fn agent_tools(&self, pool: &[Arc<dyn Tool>]) -> Vec<Arc<dyn Tool>> {
        let Some((setup, session, _)) = &self.agents else { return Vec::new() };
        if setup.delegation == Delegation::Off || setup.catalog.is_empty() {
            return Vec::new();
        }
        let agent = AgentTool::new(setup.clone(), pool.to_vec(), self.plan.clone(), self.todo.clone(), self.unrestricted, self.skills.clone(), session.clone());
        let messages = Arc::new(agent.messages());
        setup.agents.set_messenger(messages.clone(), self.cwd.clone());
        vec![Arc::new(agent), messages]
    }

    /// The tools these features add to a chat's own, in the order the model is shown them.
    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        let plan = self.plan.clone();
        let interviewing = Arc::new(move || plan.mode().planning());
        let mut tools: Vec<Arc<dyn Tool>> = vec![Arc::new(AskUserQuestion::new(interviewing)), Arc::new(crate::ask::WaitForUserAnswer), self.todo.tool()];
        tools.extend(self.plan.tools());
        if let Some((memory, _)) = &self.memory {
            tools.extend(memory.tools());
        }
        // Task suggestions ride along in every chat: recording only, never a surface of its own.
        tools.push(self.suggestions.tool());
        // The way back to a picture a request elided.
        tools.extend(crate::images::tools::tools());
        tools
    }

    fn features(&self) -> Vec<Box<dyn Feature>> {
        // Team's note always has its place, so switching Team off can still be said.
        let mut features: Vec<Box<dyn Feature>> =
            vec![Box::new(self.plan.clone()), Box::new(self.team.clone()), Box::new(self.todo.clone()), Box::new(self.suggestions.clone())];
        if let Some((_, feature)) = &self.tasks {
            features.push(Box::new(feature.clone()));
        }
        if let Some((_, _, feature)) = &self.agents {
            features.push(Box::new(feature.clone()));
        }
        features
    }

    /// Hooks the features into an agent whose registry holds [`Kit::tools`].
    pub fn attach(&self, mut agent: Agent) -> Agent {
        if let Some((_, Some(index))) = &self.memory {
            agent = agent.with_system_part(index.clone());
        }
        if let Some(index) = &self.skills {
            agent = agent.with_system_part(index.clone());
        }
        if let Some((tasks, _)) = &self.tasks {
            agent = agent.with_tasks(tasks.clone());
        }
        if let Some((setup, _, _)) = &self.agents {
            agent = agent.with_agents(setup.agents.clone());
        }
        if let Some(swarm) = &self.swarm {
            agent = agent.with_swarm(swarm.clone());
        }
        self.features().into_iter().fold(agent, Agent::with_feature)
    }
}
