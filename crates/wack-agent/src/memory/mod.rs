//! Memory: small per-project notes the agent keeps for future conversations, ported from
//! version 2 with its tool descriptions and guidelines word for word.
//!
//! - Three tools, one job each: `memory_save` writes or updates a note, `memory_recall` reads
//!   notes in full, `memory_forget` moves one to the folder's `.trash`.
//! - The system prompt carries only the index ([`store::index`]), read once when the run's kit is
//!   built. A save never rewrites the prompt mid-run, so the prompt cache holds and the run sees
//!   a stable list; the next run picks the change up.
//! - The folders are the engine's to choose (under the app's data, never the workspace) and to
//!   withhold: memory switched off means no [`Memory`] at all, so no tools and no index. A
//!   project may carry several roots — its native store plus Claude Code's memory when sharing
//!   is on — which read as one store, Claude notes spelled `claude:<name>`.
//! - New notes go to the Claude root when there is one, so what the agent learns is shared
//!   back; updates and forgets route to whichever store holds the note.
//! - Not parallel-safe: two saves in one reply would race on the same numbered name. Plan mode
//!   lets these through by name, as version 2 did.

pub mod claude;
pub mod store;

use std::{path::PathBuf, sync::Arc};

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::tool::{Loading, Tool, ToolContext, ToolOutput, ToolSpec};
use store::{Kind, MAX_BODY_CHARS, MAX_DESCRIPTION_CHARS, MAX_TITLE_CHARS, Note};

pub const MEMORY_SAVE: &str = "memory_save";
pub const MEMORY_RECALL: &str = "memory_recall";
pub const MEMORY_FORGET: &str = "memory_forget";
pub const MEMORY_TOOLS: [&str; 3] = [MEMORY_SAVE, MEMORY_RECALL, MEMORY_FORGET];
const MAX_RECALL_NAMES: usize = 8;

/// A note file's format: WackCode's own, or Claude Code's shared memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Native,
    Claude,
}

/// One folder of memory notes in one format. A chat's memory is a list of these: its native
/// store, plus Claude's shared memory when the owner switched that sharing on.
#[derive(Clone, Debug)]
pub struct MemoryRoot {
    pub path: PathBuf,
    pub format: Format,
}

impl MemoryRoot {
    pub fn native(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into(), format: Format::Native }
    }

    pub fn claude(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into(), format: Format::Claude }
    }

    fn scan(&self) -> Vec<Note> {
        match self.format {
            Format::Native => store::scan(&self.path),
            Format::Claude => claude::scan(&self.path),
        }
    }

    fn read(&self, name: &str) -> Option<Note> {
        match self.format {
            Format::Native => store::read(&self.path, name),
            Format::Claude => claude::read(&self.path, name),
        }
    }

    /// The gate a name must pass before it becomes a path in this store: strict note names
    /// natively, filesystem safety alone for Claude, whose own filenames answer to no stricter
    /// rule.
    fn gate(&self, name: &str) -> bool {
        match self.format {
            Format::Native => store::is_note_name(name),
            Format::Claude => claude::is_safe_name(name),
        }
    }

    /// Whether a note of this bare name is a file in the folder, so a `claude:`-spelled name
    /// and a collision between the stores route the same way every time.
    fn holds(&self, name: &str) -> bool {
        self.gate(name) && std::fs::symlink_metadata(self.path.join(format!("{name}.md"))).is_ok()
    }

    fn write(&self, name: &str, kind: Kind, title: &str, description: &str, body: &str) -> Result<(), String> {
        match self.format {
            Format::Native => store::write(&self.path, name, kind, title, description, body).map(|_| ()),
            Format::Claude => claude::write(&self.path, name, kind, title, description, body),
        }
    }

    fn trash(&self, name: &str) -> Result<(), String> {
        match self.format {
            Format::Native => store::trash(&self.path, name),
            Format::Claude => claude::trash(&self.path, name),
        }
    }

    fn note_name(&self, kind: Kind, title: &str) -> String {
        match self.format {
            Format::Native => store::note_name(kind, title),
            Format::Claude => claude::note_name(kind, title),
        }
    }

    fn available_name(&self, base: &str) -> String {
        match self.format {
            Format::Native => store::available_name(&self.path, base),
            Format::Claude => claude::available_name(&self.path, base),
        }
    }
}

/// The prefixes the index spells on a note's name, so the model can tell provenance and
/// address a note without guessing which store holds it: `claude:` always, `native:` only
/// when a collision would otherwise hide the native note behind the shared one.
pub const CLAUDE_PREFIX: &str = "claude:";
pub const NATIVE_PREFIX: &str = "native:";

/// Every note across `roots`, with names spelled for the index: Claude notes `claude:<name>`,
/// native notes bare — except a native note whose bare name a Claude note also carries, which
/// is spelled `native:<name>` since a bare request resolves to the shared store.
fn scan_all(roots: &[MemoryRoot]) -> Vec<Note> {
    let scanned: Vec<(&MemoryRoot, Vec<Note>)> = roots.iter().map(|root| (root, root.scan())).collect();
    let claude_names: Vec<String> = scanned
        .iter()
        .filter(|(root, _)| root.format == Format::Claude)
        .flat_map(|(_, notes)| notes.iter().map(|note| note.name.clone()))
        .collect();
    let mut notes = Vec::new();
    for (root, mut scanned) in scanned {
        for note in &mut scanned {
            note.name = match root.format {
                Format::Claude => format!("{CLAUDE_PREFIX}{}", note.name),
                Format::Native if claude_names.iter().any(|name| name == &note.name) => format!("{NATIVE_PREFIX}{}", note.name),
                Format::Native => note.name.clone(),
            };
        }
        notes.extend(scanned);
    }
    notes
}

/// The root a bare or prefixed name resolves to. Claude holds a bare name first: the shared
/// store is the one both agents read, so it wins the collision. A `claude:` name only ever
/// means the Claude root, a `native:` one the native store.
fn route<'a>(roots: &'a [MemoryRoot], spelled: &'a str) -> Option<(&'a MemoryRoot, &'a str)> {
    let (bare, pinned) = match (spelled.strip_prefix(CLAUDE_PREFIX), spelled.strip_prefix(NATIVE_PREFIX)) {
        (Some(bare), _) => (bare, Some(Format::Claude)),
        (None, Some(bare)) => (bare, Some(Format::Native)),
        (None, None) => (spelled, None),
    };
    let claude = roots.iter().find(|root| root.format == Format::Claude);
    let native = roots.iter().find(|root| root.format == Format::Native);
    match pinned {
        Some(Format::Claude) => claude.filter(|root| root.holds(bare)).map(|root| (root, bare)),
        Some(Format::Native) => native.filter(|root| root.holds(bare)).map(|root| (root, bare)),
        None => claude
            .filter(|root| root.holds(bare))
            .or_else(|| native.filter(|root| root.holds(bare)))
            .map(|root| (root, bare)),
    }
}

/// The name as the index spells it: `claude:` for the shared store, `native:` for a native
/// note a collision hides, bare otherwise.
fn spelled(root: &MemoryRoot, bare: &str, collides: bool) -> String {
    match root.format {
        Format::Claude => format!("{CLAUDE_PREFIX}{bare}"),
        Format::Native if collides => format!("{NATIVE_PREFIX}{bare}"),
        Format::Native => bare.to_string(),
    }
}

/// One run's memory: a project's stores, or the Chat area's one native store, which every chat
/// there shares (`chat`, worded for chats as version 2's `WORDING.chat`). Chat never gets a
/// Claude root.
#[derive(Clone, Debug)]
pub struct Memory {
    roots: Vec<MemoryRoot>,
    chat: bool,
}

impl Memory {
    /// Empty means memory off, exactly as a missing folder did: no notes, an empty index and
    /// tools that find nothing.
    pub fn new(roots: Vec<MemoryRoot>) -> Self {
        Self { roots, chat: false }
    }

    /// The Chat area's store, always a single native root.
    pub fn chat(root: impl Into<PathBuf>) -> Self {
        Self { roots: vec![MemoryRoot::native(root)], chat: true }
    }

    /// The index section for the system prompt, as the folders stand now; `None` with no notes.
    pub fn index(&self) -> Option<String> {
        store::index_for(&scan_all(&self.roots), self.chat)
    }

    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        vec![
            Arc::new(Save(self.roots.clone(), self.chat)),
            Arc::new(Recall(self.roots.clone())),
            Arc::new(Forget(self.roots.clone())),
        ]
    }
}

struct Save(Vec<MemoryRoot>, bool);
struct Recall(Vec<MemoryRoot>);
struct Forget(Vec<MemoryRoot>);

fn one_line(value: &str, max: usize) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(max).collect()
}

fn text<'a>(input: &'a Value, key: &str) -> &'a str {
    input.get(key).and_then(Value::as_str).unwrap_or("")
}

#[async_trait]
impl Tool for Save {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: MEMORY_SAVE.into(),
            description: if self.1 {
                "Save or update a small note for future chats. Four kinds: user (who the user is and their lasting preferences), feedback (corrections and approaches the user confirmed), project (something ongoing the user is working on, with its decisions and dates), reference (where a piece of information lives).".into()
            } else {
                "Save or update a small note for future conversations in this project. Four kinds: user (the user's role and lasting preferences), feedback (corrections and confirmed approaches), project (ongoing work, decisions, deadlines not derivable from the code or git history), reference (where information lives outside the project).".into()
            },
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["type", "title", "description", "body"],
                "properties": {
                    "type": { "type": "string", "enum": ["user", "feedback", "project", "reference"], "description": "user, feedback, project or reference." },
                    "title": { "type": "string", "description": "Short name for the note, shown in the memory index every session." },
                    "description": { "type": "string", "description": "One line saying when the note matters, shown next to the title in the index." },
                    "body": { "type": "string", "description": "The note itself. Keep it as small as it can be and still be useful." },
                    "name": { "type": "string", "description": "The existing note to update, as the index spells it. Omit to create a new one." }
                }
            }),
            loading: Loading::Always,
            parallel_safe: false,
            hint: "keep a small note for future conversations".into(),
            guidelines: {
                let mut guidelines = if self.1 {
                    vec![
                        "Save a memory only when it would help a future chat, not every conversation. Never save what this conversation already shows, or anything true only of the current request.".into(),
                        "Updating beats accumulating: pass the existing note's name to rewrite it, and retire notes that no longer hold with memory_forget.".into(),
                    ]
                } else {
                    vec![
                        "Memory (memory_save, memory_recall, memory_forget): keep lasting preferences, explained corrections and project facts absent from code. Update existing notes; verify recalled paths and flags.".into(),
                        "Save a memory only when it would help a future conversation, not every session. Never save what the codebase, AGENTS.md files or the transcript already show, or anything true only of the current task.".into(),
                        "Updating beats accumulating: pass the existing note's name to rewrite it, and retire notes that no longer hold with memory_forget.".into(),
                    ]
                };
                if self.0.iter().any(|root| root.format == Format::Claude) {
                    guidelines.push("New memories are saved into the memory shared with Claude Code; notes marked claude: in the index live there and are updated in place.".into());
                }
                guidelines
            },
            ends_run: false,
            together: false,
        }
    }

    async fn run(&self, input: Value, _: &ToolContext<'_>) -> Result<ToolOutput, String> {
        let kind = Kind::parse(text(&input, "type")).ok_or("type must be one of user, feedback, project, reference.")?;
        let title = one_line(text(&input, "title"), MAX_TITLE_CHARS);
        let description = one_line(text(&input, "description"), MAX_DESCRIPTION_CHARS);
        let body: String = text(&input, "body").trim().chars().take(MAX_BODY_CHARS).collect();
        if title.is_empty() {
            return Err("Give the memory a title.".into());
        }
        if body.is_empty() {
            return Err("Give the memory a body.".into());
        }
        let requested = Some(text(&input, "name").trim()).filter(|name| !name.is_empty());
        let bare = requested.map(|name| {
            let unpinned = name.strip_prefix(CLAUDE_PREFIX).unwrap_or(name);
            unpinned.strip_prefix(NATIVE_PREFIX).unwrap_or(unpinned)
        });
        let existing = requested.and_then(|name| route(&self.0, name));
        // A name that couldn't be written new is only acceptable because it addresses a note
        // already there (a long or capitalized filename of Claude's own making).
        if bare.is_some_and(|bare| !store::is_note_name(bare)) && existing.is_none() {
            return Err("Names use only lowercase letters, numbers, hyphens and underscores, like feedback_run-tests.".into());
        }
        // Where a new note goes: the shared Claude memory when the chat has one, since the
        // point of sharing is that both agents learn it; otherwise the native store.
        let fresh = || self.0.iter().find(|root| root.format == Format::Claude).or_else(|| self.0.iter().find(|root| root.format == Format::Native));
        let Some(default) = fresh() else { return Err("Memory is not available in this chat.".into()) };
        let (root, name) = match (requested, existing) {
            (Some(_), Some((root, bare))) => (root, bare.to_string()),
            (Some(requested), None) => {
                // A new note under a pinned name goes to the pinned store when there is one.
                let pin = if requested.starts_with(CLAUDE_PREFIX) {
                    Some(Format::Claude)
                } else if requested.starts_with(NATIVE_PREFIX) {
                    Some(Format::Native)
                } else {
                    None
                };
                let root = pin
                    .and_then(|format| self.0.iter().find(|root| root.format == format))
                    .unwrap_or(default);
                (root, bare.expect("a requested name has its bare form").to_string())
            }
            (None, _) => {
                let root = default;
                let name = root.available_name(&root.note_name(kind, &title));
                (root, name)
            }
        };
        let existed = root.holds(&name);
        root.write(&name, kind, &title, &description, &body)?;
        let collides = root.format == Format::Native && self.0.iter().any(|other| other.format == Format::Claude && other.holds(&name));
        let name = spelled(root, &name, collides);
        Ok(format!("{} {name}: {title}", if existed { "Updated" } else { "Saved" }).into())
    }
}

#[async_trait]
impl Tool for Recall {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: MEMORY_RECALL.into(),
            description: "Read saved memory notes in full. The memory index in the system prompt lists every note's name; call this with the names that look relevant to the current request.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["names"],
                "properties": {
                    "names": { "type": "array", "items": { "type": "string" }, "minItems": 1, "maxItems": MAX_RECALL_NAMES, "description": "Note names from the memory index." }
                }
            }),
            loading: Loading::Always,
            parallel_safe: false,
            hint: "read a saved memory note in full".into(),
            guidelines: vec![
                "Recall a note when its index line looks relevant to the request; the title and description are only a summary of the body.".into(),
            ],
            ends_run: false,
            together: false,
        }
    }

    async fn run(&self, input: Value, _: &ToolContext<'_>) -> Result<ToolOutput, String> {
        let names: Vec<String> = input
            .get("names")
            .and_then(Value::as_array)
            .map(|names| {
                names
                    .iter()
                    .map(|name| match name {
                        Value::String(name) => name.trim().to_string(),
                        other => other.to_string(),
                    })
                    .filter(|name| !name.is_empty())
                    .take(MAX_RECALL_NAMES)
                    .collect()
            })
            .unwrap_or_default();
        if names.is_empty() {
            return Err("Give memory_recall at least one note name.".into());
        }
        let parts: Vec<String> = names
            .iter()
            .map(|name| match route(&self.0, name).and_then(|(root, bare)| root.read(bare)) {
                Some(note) => {
                    let when = note.modified.map(|modified| format!("\nSaved {modified}")).unwrap_or_default();
                    format!("# {} ({}){when}\n{}", note.title, note.kind.as_str(), note.body)
                }
                None => format!("No memory named '{name}'."),
            })
            .collect();
        Ok(parts.join("\n\n").into())
    }
}

#[async_trait]
impl Tool for Forget {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: MEMORY_FORGET.into(),
            description: "Retire a saved memory note that no longer holds. It moves to the memory folder's .trash, out of the index.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["name"],
                "properties": {
                    "name": { "type": "string", "description": "The note to retire, as the index spells it." }
                }
            }),
            loading: Loading::Always,
            parallel_safe: false,
            hint: "retire a saved memory note".into(),
            guidelines: Vec::new(),
            ends_run: false,
            together: false,
        }
    }

    async fn run(&self, input: Value, _: &ToolContext<'_>) -> Result<ToolOutput, String> {
        let name = text(&input, "name").trim();
        if name.is_empty() {
            return Err("Give memory_forget the note's name.".into());
        }
        // A name that could not be a note file (a path, a dot file) is simply not found.
        let Some((root, bare)) = route(&self.0, name).filter(|(root, bare)| root.read(bare).is_some()) else {
            return Err(format!("No memory named '{name}'."));
        };
        root.trash(bare)?;
        Ok(format!("Forgot {name}.").into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn call(memory: &Memory, name: &str, input: Value) -> Result<String, String> {
        let tool = memory.tools().into_iter().find(|tool| tool.spec().name == name).unwrap();
        tool.run(input, &ToolContext::detached("/tmp")).await.map(|output| output.text)
    }

    #[tokio::test]
    async fn save_index_recall_and_forget() {
        let folder = tempfile::tempdir().unwrap();
        let memory = Memory::new(vec![MemoryRoot::native(folder.path())]);
        assert!(memory.index().is_none());

        let saved = call(&memory, MEMORY_SAVE, json!({
            "type": "feedback", "title": "Run   the tests\nfirst", "description": "Before review", "body": "  cargo test --workspace  "
        }))
        .await
        .unwrap();
        assert_eq!(saved, "Saved feedback_run-the-tests-first: Run the tests first");
        let index = memory.index().unwrap();
        assert!(index.contains("- [feedback] Run the tests first — Before review (name: feedback_run-the-tests-first)"));

        let recalled = call(&memory, MEMORY_RECALL, json!({ "names": ["feedback_run-the-tests-first", "user_nope", "../escape"] })).await.unwrap();
        let mut parts = recalled.split("\n\n");
        let first = parts.next().unwrap();
        assert!(first.starts_with("# Run the tests first (feedback)\nSaved "));
        assert!(first.ends_with("\ncargo test --workspace"));
        assert_eq!(parts.next(), Some("No memory named 'user_nope'."));
        assert_eq!(parts.next(), Some("No memory named '../escape'."));

        assert_eq!(call(&memory, MEMORY_FORGET, json!({ "name": "feedback_run-the-tests-first" })).await.unwrap(), "Forgot feedback_run-the-tests-first.");
        assert!(memory.index().is_none());
        assert!(folder.path().join(".trash/feedback_run-the-tests-first.md").exists());
        assert_eq!(call(&memory, MEMORY_FORGET, json!({ "name": "feedback_run-the-tests-first" })).await.unwrap_err(), "No memory named 'feedback_run-the-tests-first'.");
    }

    #[tokio::test]
    async fn saves_update_by_name_and_number_collisions() {
        let folder = tempfile::tempdir().unwrap();
        let memory = Memory::new(vec![MemoryRoot::native(folder.path())]);
        let input = json!({ "type": "user", "title": "Tabs", "description": "", "body": "Prefers tabs" });
        assert_eq!(call(&memory, MEMORY_SAVE, input.clone()).await.unwrap(), "Saved user_tabs: Tabs");
        assert_eq!(call(&memory, MEMORY_SAVE, input).await.unwrap(), "Saved user_tabs-2: Tabs");
        let update = json!({ "type": "user", "title": "Tabs", "description": "", "body": "Width 4", "name": "user_tabs" });
        assert_eq!(call(&memory, MEMORY_SAVE, update).await.unwrap(), "Updated user_tabs: Tabs");
        assert_eq!(store::read(folder.path(), "user_tabs").unwrap().body, "Width 4");
        assert_eq!(store::scan(folder.path()).len(), 2);
    }

    #[tokio::test]
    async fn bad_input_is_refused() {
        let folder = tempfile::tempdir().unwrap();
        let memory = Memory::new(vec![MemoryRoot::native(folder.path())]);
        let base = |extra: Value| {
            let mut input = json!({ "type": "user", "title": "T", "description": "", "body": "b" });
            input.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            input
        };
        assert!(call(&memory, MEMORY_SAVE, base(json!({ "type": "diary" }))).await.unwrap_err().starts_with("type must be one of"));
        assert_eq!(call(&memory, MEMORY_SAVE, base(json!({ "title": " " }))).await.unwrap_err(), "Give the memory a title.");
        assert_eq!(call(&memory, MEMORY_SAVE, base(json!({ "body": "" }))).await.unwrap_err(), "Give the memory a body.");
        for bad in ["../escape", "a/b", ".hidden", "Has Space", "UPPER"] {
            assert!(call(&memory, MEMORY_SAVE, base(json!({ "name": bad }))).await.unwrap_err().starts_with("Names use only"), "{bad}");
        }
        assert_eq!(call(&memory, MEMORY_RECALL, json!({ "names": [] })).await.unwrap_err(), "Give memory_recall at least one note name.");
        assert_eq!(call(&memory, MEMORY_FORGET, json!({})).await.unwrap_err(), "Give memory_forget the note's name.");
        assert!(std::fs::read_dir(folder.path()).unwrap().next().is_none(), "nothing was written");
    }

    /// A native store and a Claude store side by side, each with one note in it.
    fn shared() -> (tempfile::TempDir, tempfile::TempDir, Memory) {
        let native = tempfile::tempdir().unwrap();
        let claude = tempfile::tempdir().unwrap();
        store::write(native.path(), "user_tabs", Kind::User, "Native tabs", "indentation", "Tabs, width 4").unwrap();
        crate::memory::claude::write(claude.path(), "feedback-run-tests", Kind::Feedback, "Claude tests", "wire breaks", "cargo test always").unwrap();
        let memory = Memory::new(vec![MemoryRoot::native(native.path()), MemoryRoot::claude(claude.path())]);
        (native, claude, memory)
    }

    #[tokio::test]
    async fn the_union_index_spells_claude_notes_with_a_prefix() {
        let (_native, _claude, memory) = shared();
        let index = memory.index().unwrap();
        assert!(index.contains("- [user] Native tabs — indentation (name: user_tabs)"), "{index}");
        assert!(index.contains("- [feedback] Claude tests — wire breaks (name: claude:feedback-run-tests)"), "{index}");
    }

    #[tokio::test]
    async fn recall_and_forget_route_by_prefix_and_both_save_directions() {
        let (native, claude, memory) = shared();
        let recalled = call(&memory, MEMORY_RECALL, json!({ "names": ["user_tabs", "claude:feedback-run-tests", "claude:user_tabs"] })).await.unwrap();
        let mut parts = recalled.split("\n\n");
        assert!(parts.next().unwrap().starts_with("# Native tabs (user)"));
        assert!(parts.next().unwrap().starts_with("# Claude tests (feedback)"));
        assert_eq!(parts.next(), Some("No memory named 'claude:user_tabs'."), "claude: only ever means the shared store");

        // A bare name that names a Claude note updates the shared store; a prefixed one too.
        let update = json!({ "type": "feedback", "title": "Claude tests", "description": "wire breaks", "body": "cargo test, then clippy", "name": "feedback-run-tests" });
        assert_eq!(call(&memory, MEMORY_SAVE, update).await.unwrap(), "Updated claude:feedback-run-tests: Claude tests");
        assert_eq!(crate::memory::claude::read(claude.path(), "feedback-run-tests").unwrap().body, "cargo test, then clippy");
        assert_eq!(store::read(native.path(), "feedback-run-tests"), None, "nothing landed natively");

        // A bare name that names a native note updates the native store.
        let update = json!({ "type": "user", "title": "Native tabs", "description": "indentation", "body": "Tabs, width 2", "name": "user_tabs" });
        assert_eq!(call(&memory, MEMORY_SAVE, update).await.unwrap(), "Updated user_tabs: Native tabs");
        assert_eq!(store::read(native.path(), "user_tabs").unwrap().body, "Tabs, width 2");

        assert_eq!(call(&memory, MEMORY_FORGET, json!({ "name": "claude:feedback-run-tests" })).await.unwrap(), "Forgot claude:feedback-run-tests.");
        assert!(claude.path().join(".trash/feedback-run-tests.md").exists());
        assert!(!std::fs::read_to_string(claude.path().join("MEMORY.md")).unwrap().contains("feedback-run-tests"), "MEMORY.md no longer lists it");
    }

    #[tokio::test]
    async fn a_bare_name_collision_reads_the_claude_note() {
        let (native, claude, memory) = shared();
        crate::memory::claude::write(claude.path(), "user_tabs", Kind::User, "Shared tabs", "", "Spaces actually").unwrap();
        let recalled = call(&memory, MEMORY_RECALL, json!({ "names": ["user_tabs"] })).await.unwrap();
        assert!(recalled.starts_with("# Shared tabs (user)"), "the Claude note wins the collision: {recalled}");
        assert_eq!(store::read(native.path(), "user_tabs").unwrap().body, "Tabs, width 4", "the native note is untouched");
    }

    #[tokio::test]
    async fn a_collision_spells_the_native_note_and_both_pins_resolve() {
        let (native, claude, memory) = shared();
        crate::memory::claude::write(claude.path(), "user_tabs", Kind::User, "Shared tabs", "shared hook", "Spaces actually").unwrap();
        let index = memory.index().unwrap();
        assert!(index.contains("(name: claude:user_tabs)"), "{index}");
        assert!(index.contains("(name: native:user_tabs)"), "the shadowed native note is spelled out: {index}");
        assert!(!index.contains("(name: user_tabs)"), "nothing bare remains ambiguous: {index}");

        let recalled = call(&memory, MEMORY_RECALL, json!({ "names": ["native:user_tabs", "claude:user_tabs", "user_tabs"] })).await.unwrap();
        let mut parts = recalled.split("\n\n");
        assert!(parts.next().unwrap().starts_with("# Native tabs (user)"), "native: pins to the native store");
        assert!(parts.next().unwrap().starts_with("# Shared tabs (user)"));
        assert!(parts.next().unwrap().starts_with("# Shared tabs (user)"), "bare still resolves to the shared note");

        // Updates pin the same way.
        let update = json!({ "type": "user", "title": "Native tabs", "description": "", "body": "Width 8", "name": "native:user_tabs" });
        assert_eq!(call(&memory, MEMORY_SAVE, update).await.unwrap(), "Updated native:user_tabs: Native tabs");
        assert_eq!(store::read(native.path(), "user_tabs").unwrap().body, "Width 8");
        assert_eq!(crate::memory::claude::read(claude.path(), "user_tabs").unwrap().body, "Spaces actually", "the shared note untouched");

        assert_eq!(call(&memory, MEMORY_FORGET, json!({ "name": "native:user_tabs" })).await.unwrap(), "Forgot native:user_tabs.");
        assert!(native.path().join(".trash/user_tabs.md").exists());
        assert!(crate::memory::claude::read(claude.path(), "user_tabs").is_some());
    }

    #[tokio::test]
    async fn the_saved_or_updated_verb_follows_existence() {
        let (_native, _claude, memory) = shared();
        // A claude:-pinned name that exists nowhere yet is a creation, not an update.
        let create = json!({ "type": "project", "title": "Pinned", "description": "", "body": "new", "name": "claude:project-pinned" });
        assert_eq!(call(&memory, MEMORY_SAVE, create).await.unwrap(), "Saved claude:project-pinned: Pinned");
        let update = json!({ "type": "project", "title": "Pinned", "description": "", "body": "again", "name": "claude:project-pinned" });
        assert_eq!(call(&memory, MEMORY_SAVE, update).await.unwrap(), "Updated claude:project-pinned: Pinned");
        // Same for a bare name that matches nothing.
        let create = json!({ "type": "user", "title": "Bare", "description": "", "body": "new", "name": "user_bare" });
        assert_eq!(call(&memory, MEMORY_SAVE, create).await.unwrap(), "Saved claude:user_bare: Bare", "bare creates land in the shared store when there is one");
    }

    #[tokio::test]
    async fn non_strict_names_only_pass_for_existing_notes() {
        let (native, claude, memory) = shared();
        let long = "Feedback-The-VERY-long-note-name-that-Claude-wrote-itself-with-mixed-CASE-and-plenty-of-chars";
        crate::memory::claude::write(claude.path(), long, Kind::Feedback, "Long", "", "body").unwrap_err();
        // write refuses creating it — but a hand-placed file scans and updates fine.
        std::fs::write(claude.path().join(format!("{long}.md")), "---\nmetadata:\n  type: feedback\n---\nClaude wrote this itself.\n").unwrap();
        let index = memory.index().unwrap();
        assert!(index.contains(&format!("(name: claude:{long})")), "{index}");
        let recalled = call(&memory, MEMORY_RECALL, json!({ "names": [format!("claude:{long}")] })).await.unwrap();
        assert!(recalled.contains("Claude wrote this itself."), "{recalled}");
        let update = json!({ "type": "feedback", "title": "Long", "description": "", "body": "updated", "name": format!("claude:{long}") });
        assert_eq!(call(&memory, MEMORY_SAVE, update).await.unwrap(), format!("Updated claude:{long}: Long"));
        assert!(call(&memory, MEMORY_FORGET, json!({ "name": format!("claude:{long}") })).await.is_ok());

        // A non-strict name that exists nowhere is still refused.
        let bad = json!({ "type": "user", "title": "T", "description": "", "body": "b", "name": "Has Space" });
        assert!(call(&memory, MEMORY_SAVE, bad).await.unwrap_err().starts_with("Names use only"));
        // The reserved stem is refused even though it is strict-shaped.
        let reserved = json!({ "type": "user", "title": "T", "description": "", "body": "b", "name": "claude:memory" });
        assert_eq!(call(&memory, MEMORY_SAVE, reserved).await.unwrap_err(), crate::memory::claude::RESERVED_ERROR);
        let _ = &native;
    }

    #[tokio::test]
    async fn new_notes_land_in_the_claude_store_when_shared() {
        let (native, claude, memory) = shared();
        let saved = call(&memory, MEMORY_SAVE, json!({ "type": "project", "title": "Release plan", "description": "dates", "body": "Ship in March" })).await.unwrap();
        assert_eq!(saved, "Saved claude:project-release-plan: Release plan");
        assert!(claude.path().join("project-release-plan.md").exists(), "hyphenated, in the shared store");
        assert!(!std::fs::symlink_metadata(native.path().join("project-release-plan.md")).is_ok());

        // Without a Claude root the same save goes native, underscored as before.
        let native_only = Memory::new(vec![MemoryRoot::native(native.path())]);
        let saved = call(&native_only, MEMORY_SAVE, json!({ "type": "project", "title": "Release plan", "description": "dates", "body": "Ship in March" })).await.unwrap();
        assert_eq!(saved, "Saved project_release-plan: Release plan");
        assert!(native.path().join("project_release-plan.md").exists());
    }

    #[tokio::test]
    async fn the_claude_guideline_only_appears_when_sharing() {
        let (native, _, memory) = shared();
        let guidelines = memory.tools().into_iter().find(|tool| tool.spec().name == MEMORY_SAVE).unwrap().spec().guidelines;
        assert!(guidelines.iter().any(|line| line.contains("shared with Claude Code")), "{guidelines:?}");
        let native_only = Memory::new(vec![MemoryRoot::native(native.path())]);
        let guidelines = native_only.tools().into_iter().find(|tool| tool.spec().name == MEMORY_SAVE).unwrap().spec().guidelines;
        assert!(!guidelines.iter().any(|line| line.contains("Claude")), "{guidelines:?}");
    }

    #[tokio::test]
    async fn empty_roots_mean_no_memory() {
        let memory = Memory::new(Vec::new());
        assert!(memory.index().is_none());
        let err = call(&memory, MEMORY_SAVE, json!({ "type": "user", "title": "T", "description": "", "body": "b" })).await.unwrap_err();
        assert_eq!(err, "Memory is not available in this chat.");
        let recalled = call(&memory, MEMORY_RECALL, json!({ "names": ["user_x"] })).await.unwrap();
        assert_eq!(recalled, "No memory named 'user_x'.");
    }
}

