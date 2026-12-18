//! Where each project's memory lives, whether it is switched on, and what Settings › Memory lists.
//! The note format and every file operation are `wack_agent::memory::store`'s, re-exported here.
//!
//! - One project maps to `<data>/memory/<label>-<key>/`. The key hashes the repository's common
//!   root (every worktree and subfolder of a repository shares it) or, outside Git, the folder.
//!   The label is only for people reading the folder; the key is what is matched.
//! - An `origin.json` beside the notes records which folder it belongs to, so Settings can name a
//!   folder whose project was removed.
//! - Notes are machine-local, under the app's data and never in the workspace: no note enters a
//!   repository or the network except as the index in a run's system prompt.
//! - Version 2's notes are never read: version 3 starts with an empty memory.
//! - An opt-in switch shares Claude Code's own memory for the same repository
//!   (`~/.claude/projects/<encoded>/memory/`, keyed on the git common root exactly as above):
//!   the project's roots then read as one store, and new notes land in the shared folder. Off
//!   means never even looking at `~/.claude`.

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

pub use wack_agent::memory::{
    MEMORY_FORGET, MEMORY_RECALL, MEMORY_SAVE, MEMORY_TOOLS,
    claude,
    store::{Draft, Kind, MAX_DESCRIPTION_CHARS, MAX_NAME_CHARS, MAX_TITLE_CHARS, Note, draft_issue, note_name, now_iso, read, save_draft, slugify},
};
use wack_agent::memory::MemoryRoot;

use crate::store::Store;

const KEY_HEX: usize = 12;
/// The index caps itself far below this; past it something is wrong with the folder.
const MAX_NOTES_PER_PROJECT: usize = 500;

/// Settings › Memory's switches. Memory is on unless the user turns it off.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryConfig {
    #[serde(default = "on")]
    pub enabled: bool,
    /// Keys of projects whose memory is off.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_projects: Vec<String>,
    /// Sharing Claude Code's memory, off unless the user turns it on.
    #[serde(default)]
    pub claude: ClaudeMemoryConfig,
}

/// The Claude Code sharing switch. Sharing is opt-in: existing state files load with it off.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeMemoryConfig {
    #[serde(default)]
    pub enabled: bool,
}

fn on() -> bool {
    true
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self { enabled: true, disabled_projects: Vec::new(), claude: ClaudeMemoryConfig::default() }
    }
}

/// One project's memory folder as Settings shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct MemoryProject {
    pub key: String,
    /// The project's name in WackCode, else the folder's name.
    pub name: String,
    /// The folder the memory belongs to.
    pub path: String,
    /// The memory folder itself. For a WackCode project this is always its native folder
    /// (possibly not created yet, when the project only ever shared Claude's); for a
    /// `claude_only` card, which has no native folder at all, the shared folder itself.
    pub dir: PathBuf,
    /// By name.
    pub notes: Vec<Note>,
    pub enabled: bool,
    /// Notes in the Claude Code memory shared with this project, empty when none or the switch
    /// is off.
    pub claude_notes: Vec<Note>,
    /// The shared folder itself, when this project has one. It may not exist yet: sharing
    /// creates it on the first save.
    pub claude_dir: Option<PathBuf>,
    /// True when this card exists only because Claude has memory for the path: no WackCode
    /// memory folder, and possibly no WackCode project at all.
    pub claude_only: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MemoryOverview {
    pub enabled: bool,
    /// By name, ignoring case.
    pub projects: Vec<MemoryProject>,
}

impl MemoryOverview {
    pub fn notes(&self) -> usize {
        self.projects.iter().map(|project| project.notes.len()).sum()
    }
}

/// FNV-1a over the path, kept to 48 bits: short enough to read in a folder name, long enough that
/// two projects never share it.
fn short_hash(value: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in value.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{:0width$x}", hash & 0xffff_ffff_ffff, width = KEY_HEX)
}

/// The label half of a folder name: ASCII, at most 24 characters, `project` when nothing is left.
fn label_slug(text: &str) -> String {
    let mut slug = String::new();
    let mut dash = false;
    for character in text.chars() {
        let lower = character.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            slug.push(lower);
            dash = false;
        } else if !dash && !slug.is_empty() {
            slug.push('-');
            dash = true;
        }
        if slug.len() >= 24 {
            break;
        }
    }
    let slug = slug.trim_matches('-');
    if slug.is_empty() { "project".into() } else { slug.to_string() }
}

/// What a folder's memory is keyed on: its repository's common root, else the folder itself.
fn anchor(folder: &Path) -> PathBuf {
    crate::git::common_root(folder)
        .or_else(|| folder.canonicalize().ok())
        .unwrap_or_else(|| folder.to_path_buf())
}

/// How Claude Code encodes a project path for its `~/.claude/projects/` folder: every
/// character outside ASCII `[A-Za-z0-9]` becomes `-`, so `/Users/jack/App` reads
/// `-Users-jack-App`. Non-ASCII characters collapse to `-` the same way.
pub fn claude_encode(path: &Path) -> String {
    path.to_string_lossy().chars().map(|character| if character.is_ascii_alphanumeric() { character } else { '-' }).collect()
}

/// The key of the Chat area's one memory store, which every Chat chat shares (version 2's).
pub const CHAT_MEMORY_KEY: &str = "c4a7c4a7c4a7";
/// How Settings › Memory names the Chat area's store and says whose it is.
const CHAT_MEMORY_NAME: &str = "Chat";
const CHAT_MEMORY_ORIGIN: &str = "Every Chat chat";

/// The memory key of a folder.
pub fn key(folder: &Path) -> String {
    short_hash(&anchor(folder).to_string_lossy())
}

/// The key a memory folder was made under, from its `<label>-<key>` name.
fn key_of_dir(name: &str) -> Option<String> {
    let (_, key) = name.rsplit_once('-')?;
    (key.len() == KEY_HEX && key.bytes().all(|byte| byte.is_ascii_hexdigit())).then(|| key.to_lowercase())
}

fn dir_name(folder: &Path) -> String {
    let anchor = anchor(folder);
    let label = anchor.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    format!("{}-{}", label_slug(&label), short_hash(&anchor.to_string_lossy()))
}

#[derive(Deserialize)]
struct Origin {
    root: String,
}

/// A note folder's notes, by name, capped.
fn notes_in(dir: &Path) -> Vec<Note> {
    let mut notes = wack_agent::memory::store::scan(dir);
    notes.truncate(MAX_NOTES_PER_PROJECT);
    notes
}

impl Store {
    pub fn memory_folder(&self) -> PathBuf {
        self.folder().join("memory")
    }

    /// `folder`'s memory folder, made (with its `origin.json`) on first use.
    pub fn memory_project_folder(&self, folder: &Path) -> Result<PathBuf, String> {
        let root = self.memory_folder().join(dir_name(folder));
        let origin = root.join("origin.json");
        if !origin.exists() {
            fs::create_dir_all(&root).map_err(|error| format!("Could not create the memory folder: {error}"))?;
            let path = folder.canonicalize().unwrap_or_else(|_| folder.to_path_buf());
            let json = serde_json::json!({ "root": path.to_string_lossy() }).to_string();
            // A missing origin only costs Settings its label, never the memory.
            let _ = fs::write(&origin, json);
        }
        Ok(root)
    }

    /// The memory folder a run in `folder` uses, or `None` when memory is off for it (or its
    /// folder cannot be made, which a run treats the same way).
    pub fn memory_for(&self, folder: &Path) -> Option<PathBuf> {
        let config = self.memory_config();
        if !config.enabled || config.disabled_projects.contains(&key(folder)) {
            return None;
        }
        self.memory_project_folder(folder).ok()
    }

    /// The Claude memory folder for an anchor, under `~/.claude/projects/<encoded>/memory/`.
    fn claude_dir_for(&self, anchor: &Path) -> PathBuf {
        self.home().join(".claude/projects").join(claude_encode(anchor)).join("memory")
    }

    /// The Claude Code memory a run in `folder` shares, or `None` when sharing is off. The
    /// folder is named whether or not it exists yet: the shared store is made on the first
    /// save, so a fresh project's first memory already lands where Claude reads it.
    pub fn claude_memory_dir(&self, folder: &Path) -> Option<PathBuf> {
        self.memory_config().claude.enabled.then(|| self.claude_dir_for(&anchor(folder)))
    }

    /// The memory roots a run in `folder` carries: its native store, then Claude's shared
    /// memory when sharing is on. Empty when memory is off for the folder, exactly as
    /// [`Store::memory_for`] returning `None`.
    pub fn memory_roots_for(&self, folder: &Path) -> Vec<MemoryRoot> {
        let config = self.memory_config();
        if !config.enabled || config.disabled_projects.contains(&key(folder)) {
            return Vec::new();
        }
        let mut roots: Vec<MemoryRoot> = self.memory_project_folder(folder).map(MemoryRoot::native).into_iter().collect();
        if let Some(dir) = self.claude_memory_dir(folder) {
            roots.push(MemoryRoot::claude(dir));
        }
        roots
    }

    /// The Chat area's memory folder (`memory/chat-<key>/`), or `None` when memory is off for
    /// it. Its switch is a project's: its key in `disabled_projects`.
    pub fn chat_area_memory(&self) -> Option<PathBuf> {
        let config = self.memory_config();
        if !config.enabled || config.disabled_projects.iter().any(|key| key == CHAT_MEMORY_KEY) {
            return None;
        }
        let root = self.memory_folder().join(format!("chat-{CHAT_MEMORY_KEY}"));
        if !root.join("origin.json").exists() {
            fs::create_dir_all(&root).ok()?;
            let _ = fs::write(root.join("origin.json"), serde_json::json!({ "root": CHAT_MEMORY_ORIGIN }).to_string());
        }
        Some(root)
    }

    pub fn memory_enabled(&self) -> bool {
        self.memory_config().enabled
    }

    /// The master switch. It applies from each chat's next message.
    pub fn set_memory_enabled(&mut self, enabled: bool) -> Result<(), String> {
        if self.memory_config().enabled == enabled {
            return Ok(());
        }
        self.memory_config_mut().enabled = enabled;
        self.save_state()
    }

    pub fn claude_memory_enabled(&self) -> bool {
        self.memory_config().claude.enabled
    }

    /// The Claude sharing switch. It applies from each chat's next message, like the others.
    pub fn set_claude_memory_enabled(&mut self, enabled: bool) -> Result<(), String> {
        if self.memory_config().claude.enabled == enabled {
            return Ok(());
        }
        self.memory_config_mut().claude.enabled = enabled;
        self.save_state()
    }

    /// One project's switch, by the key Settings listed it under.
    pub fn set_project_memory_enabled(&mut self, key: &str, enabled: bool) -> Result<(), String> {
        if key_of_dir(&format!("project-{key}")).as_deref() != Some(key) {
            return Err("That memory key is not recognised.".into());
        }
        let config = self.memory_config_mut();
        let before = config.disabled_projects.clone();
        config.disabled_projects.retain(|entry| entry != key);
        if !enabled {
            config.disabled_projects.push(key.to_string());
        }
        if config.disabled_projects == before {
            return Ok(());
        }
        self.save_state()
    }

    /// Forgets a project's switch once its folder is gone, so the key does not linger.
    pub fn forget_memory_project(&mut self, key: &str) -> Result<(), String> {
        let config = self.memory_config_mut();
        let before = config.disabled_projects.len();
        config.disabled_projects.retain(|entry| entry != key);
        if config.disabled_projects.len() == before {
            return Ok(());
        }
        self.save_state()
    }

    /// Settings' list: every project memory folder, named by its project when one is known (its
    /// key matches), else by the folder `origin.json` names. With Claude sharing on, each card
    /// also carries what Claude keeps for the same repository, and Claude memories WackCode has
    /// no folder for become cards of their own. Reads the disk: call it off the UI thread when
    /// it matters. Sharing off means `~/.claude` is never even looked at.
    pub fn memory_overview(&self) -> MemoryOverview {
        let config = self.memory_config().clone();
        let known: Vec<(String, String)> = self.projects().iter().map(|project| (key(&project.path), project.name.clone())).collect();
        let claude_on = config.claude.enabled;
        // Claude project dirs already accounted for (merged into a card or empty), and memory
        // keys that already have a card, so nothing lists twice.
        let mut matched: HashSet<String> = HashSet::new();
        let mut keyed: HashSet<String> = HashSet::new();
        // The Claude folder `path`'s repository shares, when the path is still there to key.
        let claude_dir_at = |path: &Path| -> Option<(String, PathBuf)> {
            if !claude_on || !path.exists() {
                return None;
            }
            let anchor = anchor(path);
            Some((claude_encode(&anchor), self.claude_dir_for(&anchor)))
        };
        let mut projects = Vec::new();
        if let Ok(entries) = fs::read_dir(self.memory_folder()) {
            for entry in entries.filter_map(|entry| entry.ok()) {
                let name = entry.file_name().to_string_lossy().into_owned();
                let dir = entry.path();
                let Some(key) = key_of_dir(&name).filter(|_| !name.starts_with('.') && dir.is_dir()) else { continue };
                // A folder born through Settings' editor has no origin.json (only
                // `memory_project_folder` writes one): fall back to the known project's path,
                // which also keeps its Claude memory merging into this one card.
                let dir_key = key.clone();
                let origin = fs::read_to_string(dir.join("origin.json"))
                    .ok()
                    .and_then(|text| serde_json::from_str::<Origin>(&text).ok())
                    .map(|origin| origin.root)
                    .or_else(|| {
                        self.projects()
                            .iter()
                            .find(|project| self::key(&project.path) == dir_key)
                            .map(|project| project.path.to_string_lossy().into_owned())
                    })
                    .unwrap_or_else(|| name.clone());
                let fallback = Path::new(&origin).file_name().map(|label| label.to_string_lossy().into_owned()).unwrap_or_else(|| origin.clone());
                let fallback = if key == CHAT_MEMORY_KEY { CHAT_MEMORY_NAME.to_string() } else { fallback };
                keyed.insert(key.clone());
                // The Chat area is no folder and shares nothing; a real project's Claude memory
                // merges into its card.
                let (claude_dir, claude_notes) = match claude_dir_at(Path::new(&origin)) {
                    Some((encoded, dir)) => {
                        matched.insert(encoded);
                        (Some(dir.clone()), claude::scan(&dir))
                    }
                    None => (None, Vec::new()),
                };
                projects.push(MemoryProject {
                    name: known.iter().find(|(candidate, _)| *candidate == key).map(|(_, name)| name.clone()).unwrap_or(fallback),
                    enabled: config.enabled && !config.disabled_projects.contains(&key),
                    key,
                    path: origin,
                    notes: notes_in(&dir),
                    dir,
                    claude_notes,
                    claude_dir,
                    claude_only: false,
                });
            }
        }
        if claude_on {
            // Projects WackCode knows that never made a native folder still share Claude's
            // memory: they get a card whose native part is empty and whose `dir` is only where
            // native notes would go (the folder is created if one is ever saved).
            for project in self.projects() {
                if keyed.contains(&key(&project.path)) {
                    continue;
                }
                let Some((encoded, dir)) = claude_dir_at(&project.path) else { continue };
                let notes = claude::scan(&dir);
                if notes.is_empty() {
                    continue;
                }
                matched.insert(encoded);
                keyed.insert(key(&project.path));
                projects.push(MemoryProject {
                    key: key(&project.path),
                    name: project.name.clone(),
                    path: project.path.to_string_lossy().into_owned(),
                    dir: self.memory_folder().join(dir_name(&project.path)),
                    notes: Vec::new(),
                    enabled: config.enabled && !config.disabled_projects.contains(&key(&project.path)),
                    claude_notes: notes,
                    claude_dir: Some(dir),
                    claude_only: false,
                });
            }
            // Claude memories matched to nothing yet. `.claude.json`'s launch paths reverse-map
            // an encoded dir to a real one; without a match the encoded name is all there is.
            let launchers = self.claude_project_paths();
            let projects_root = self.home().join(".claude/projects");
            if let Ok(entries) = fs::read_dir(&projects_root) {
                for entry in entries.filter_map(|entry| entry.ok()) {
                    let encoded = entry.file_name().to_string_lossy().into_owned();
                    let dir = entry.path().join("memory");
                    if encoded.starts_with('.') || matched.contains(&encoded) || !entry.path().is_dir() {
                        continue;
                    }
                    let notes = claude::scan(&dir);
                    if notes.is_empty() {
                        continue;
                    }
                    let real = launchers.iter().find_map(|(candidate, path)| (*candidate == encoded).then(|| path.clone()));
                    let (path, name) = match &real {
                        Some(real) => {
                            let label = real.file_name().map(|label| label.to_string_lossy().into_owned()).unwrap_or_else(|| real.to_string_lossy().into_owned());
                            (real.to_string_lossy().into_owned(), label)
                        }
                        None => (encoded.clone(), encoded.rsplit('-').next().filter(|last| !last.is_empty()).unwrap_or(&encoded).to_string()),
                    };
                    let key = real.as_deref().filter(|path| path.exists()).map(key).unwrap_or_else(|| format!("claude-{encoded}"));
                    if let Some(existing) = projects.iter_mut().find(|existing| existing.key == key) {
                        if existing.claude_notes.is_empty() && existing.claude_dir.is_none() {
                            existing.claude_notes = notes;
                            existing.claude_dir = Some(dir);
                        }
                        continue;
                    }
                    projects.push(MemoryProject {
                        key,
                        name,
                        path,
                        dir: dir.clone(),
                        notes: Vec::new(),
                        enabled: config.enabled,
                        claude_notes: notes,
                        claude_dir: Some(dir),
                        claude_only: true,
                    });
                }
            }
        }
        projects.sort_by_key(|project| project.name.to_lowercase());
        MemoryOverview { enabled: config.enabled, projects }
    }

    /// `~/.claude.json`'s launch folders paired with how each encodes: the folder itself, and
    /// its repository's common root when it is in one, since Claude keys memory on the root it
    /// was launched anywhere in. Missing or corrupt JSON is simply no mapping.
    fn claude_project_paths(&self) -> Vec<(String, PathBuf)> {
        let Ok(text) = fs::read_to_string(self.home().join(".claude.json")) else { return Vec::new() };
        let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else { return Vec::new() };
        let mut paths = Vec::new();
        let Some(keys) = json.get("projects").and_then(serde_json::Value::as_object) else { return paths };
        for raw in keys.keys() {
            let path = PathBuf::from(raw);
            paths.push((claude_encode(&path), path.clone()));
            if path.exists() && let Some(root) = crate::git::common_root(&path) {
                paths.push((claude_encode(&root), root));
            }
        }
        paths
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    fn git(folder: &Path, args: &[&str]) {
        let status = Command::new("git").arg("-C").arg(folder).args(args).output().unwrap().status;
        assert!(status.success(), "git {args:?} failed");
    }

    #[test]
    fn keys_are_short_stable_and_path_based() {
        assert_eq!(short_hash("/a"), short_hash("/a"));
        assert_ne!(short_hash("/a"), short_hash("/b"));
        assert_eq!(short_hash("/a").len(), KEY_HEX);
        assert_eq!(key_of_dir(&format!("wackcode-{}", short_hash("/a"))), Some(short_hash("/a")));
        assert_eq!(key_of_dir("wackcode-xyz"), None);
        assert_eq!(label_slug("My Project!"), "my-project");
        assert_eq!(label_slug("———"), "project");
        assert!(label_slug(&"a".repeat(40)).len() <= 24);
    }

    #[test]
    fn a_repository_its_subfolders_and_worktrees_share_one_memory() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        fs::create_dir_all(repo.join("src")).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "start"]);
        assert_eq!(key(&repo.join("src")), key(&repo));
        let worktree = temp.path().join("worktree");
        git(&repo, &["worktree", "add", "-q", worktree.to_str().unwrap(), "-b", "wt"]);
        assert_eq!(key(&worktree), key(&repo));
        assert_eq!(dir_name(&worktree), dir_name(&repo));
        assert!(dir_name(&repo).starts_with("repo-"));

        let plain = temp.path().join("plain");
        fs::create_dir_all(&plain).unwrap();
        assert_ne!(key(&plain), key(&repo));
    }

    #[test]
    fn memory_is_on_by_default_and_switches_per_project() {
        let data = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let config: MemoryConfig = serde_json::from_str("{}").unwrap();
        assert!(config.enabled, "a missing switch means on");

        let mut store = Store::open(data.path()).unwrap();
        assert!(store.memory_enabled());
        let root = store.memory_for(project.path()).unwrap();
        assert!(root.join("origin.json").exists());
        assert!(root.starts_with(store.memory_folder()));

        let key = key(project.path());
        store.set_project_memory_enabled(&key, false).unwrap();
        assert_eq!(store.memory_for(project.path()), None);
        assert!(store.set_project_memory_enabled("../x", false).is_err());
        let overview = Store::open(data.path()).unwrap().memory_overview();
        assert_eq!(overview.projects.len(), 1);
        assert!(!overview.projects[0].enabled, "the switch was saved");

        store.set_project_memory_enabled(&key, true).unwrap();
        store.set_memory_enabled(false).unwrap();
        assert_eq!(store.memory_for(project.path()), None);
        store.set_memory_enabled(true).unwrap();
        assert!(store.memory_for(project.path()).is_some());
    }

    #[test]
    fn the_chat_area_has_one_store_listed_as_chat_with_its_own_switch() {
        let data = tempfile::tempdir().unwrap();
        let mut store = Store::open(data.path()).unwrap();
        let root = store.chat_area_memory().unwrap();
        assert_eq!(root, store.chat_area_memory().unwrap(), "every Chat chat shares it");
        let overview = store.memory_overview();
        assert_eq!(overview.projects.len(), 1);
        assert_eq!((overview.projects[0].name.as_str(), overview.projects[0].path.as_str()), ("Chat", "Every Chat chat"));
        assert_eq!(overview.projects[0].key, CHAT_MEMORY_KEY);
        store.set_project_memory_enabled(CHAT_MEMORY_KEY, false).unwrap();
        assert_eq!(store.chat_area_memory(), None);
        store.set_project_memory_enabled(CHAT_MEMORY_KEY, true).unwrap();
        store.set_memory_enabled(false).unwrap();
        assert_eq!(store.chat_area_memory(), None, "the master switch covers it");
    }

    #[test]
    fn the_overview_lists_folders_with_their_notes() {
        let data = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let store = Store::open(data.path()).unwrap();
        let root = store.memory_project_folder(project.path()).unwrap();
        let draft = Draft { name: "user_tabs".into(), kind: Some(Kind::User), title: "Tabs".into(), description: String::new(), body: "Prefers tabs".into() };
        save_draft(&root, None, &draft).unwrap();
        fs::create_dir_all(store.memory_folder().join("stray")).unwrap();

        let overview = store.memory_overview();
        assert!(overview.enabled);
        assert_eq!(overview.notes(), 1);
        let listed = &overview.projects[0];
        assert_eq!(listed.dir, root);
        assert_eq!(listed.notes[0].name, "user_tabs");
        assert_eq!(listed.path, project.path().canonicalize().unwrap().to_string_lossy());
        assert_eq!(listed.name, project.path().canonicalize().unwrap().file_name().unwrap().to_string_lossy());
    }

    #[test]
    fn claude_encoding_dashes_everything_but_ascii_alphanumerics() {
        assert_eq!(claude_encode(Path::new("/Users/jack/Documents/App Projects/shed")), "-Users-jack-Documents-App-Projects-shed");
        assert_eq!(claude_encode(Path::new("/a-b/c_d")), "-a-b-c-d");
        assert_eq!(claude_encode(Path::new("/héllo wörld")), "-h-llo-w-rld");
    }

    #[test]
    fn the_claude_switch_is_off_by_default_and_round_trips() {
        let config: MemoryConfig = serde_json::from_str("{}").unwrap();
        assert!(!config.claude.enabled, "a missing switch means off");
        assert_eq!(serde_json::from_str::<MemoryConfig>(&serde_json::to_string(&MemoryConfig::default()).unwrap()).unwrap(), MemoryConfig::default());

        let data = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let mut store = Store::open(data.path()).unwrap();
        store.set_home_override(home.path().to_path_buf());
        assert!(!store.claude_memory_enabled());
        assert_eq!(store.claude_memory_dir(project.path()), None, "off means never even a path");
        store.set_claude_memory_enabled(true).unwrap();
        assert!(store.claude_memory_enabled());
        let expected = home.path().join(".claude/projects").join(claude_encode(&anchor(project.path()))).join("memory");
        assert_eq!(store.claude_memory_dir(project.path()), Some(expected), "named before it exists");
        store.set_claude_memory_enabled(true).unwrap();
        store.set_claude_memory_enabled(false).unwrap();
        assert!(!Store::open(data.path()).unwrap().claude_memory_enabled(), "the switch was saved");
    }

    #[test]
    fn memory_roots_follow_both_switches_with_native_first() {
        let data = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let mut store = Store::open(data.path()).unwrap();
        store.set_home_override(home.path().to_path_buf());

        let formats = |roots: &[MemoryRoot]| roots.iter().map(|root| root.format).collect::<Vec<_>>();
        assert_eq!(formats(&store.memory_roots_for(project.path())), [wack_agent::memory::Format::Native], "no Claude root while sharing is off");

        store.set_claude_memory_enabled(true).unwrap();
        let roots = store.memory_roots_for(project.path());
        assert_eq!(formats(&roots), [wack_agent::memory::Format::Native, wack_agent::memory::Format::Claude], "native first, Claude second");
        assert!(roots[1].path.starts_with(home.path()), "under the home override");
        assert!(!roots[1].path.exists(), "the shared folder is not made ahead of a first save");

        store.set_project_memory_enabled(&key(project.path()), false).unwrap();
        assert!(store.memory_roots_for(project.path()).is_empty(), "a disabled project has no memory at all");
        store.set_project_memory_enabled(&key(project.path()), true).unwrap();
        store.set_memory_enabled(false).unwrap();
        assert!(store.memory_roots_for(project.path()).is_empty(), "the master switch covers both stores");
    }

    #[test]
    fn a_repository_its_subfolders_and_worktrees_share_one_claude_memory() {
        let temp = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        fs::create_dir_all(repo.join("src")).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "start"]);
        let worktree = temp.path().join("worktree");
        git(&repo, &["worktree", "add", "-q", worktree.to_str().unwrap(), "-b", "wt"]);

        let mut store = Store::open(data.path()).unwrap();
        store.set_home_override(home.path().to_path_buf());
        store.set_claude_memory_enabled(true).unwrap();
        let root = store.claude_memory_dir(&repo).unwrap();
        assert_eq!(store.claude_memory_dir(&repo.join("src")), Some(root.clone()), "a subfolder shares the repository's");
        assert_eq!(store.claude_memory_dir(&worktree), Some(root.clone()), "a worktree shares the repository's");
        assert_eq!(root, home.path().join(".claude/projects").join(claude_encode(&crate::git::common_root(&repo).unwrap())).join("memory"));
        let plain = temp.path().join("plain");
        fs::create_dir_all(&plain).unwrap();
        assert_ne!(store.claude_memory_dir(&plain), Some(root));
    }

    /// A Claude memory fixture under `home`, keyed on `anchor`'s encoding, holding `notes`.
    fn claude_fixture(home: &Path, anchor: &Path, notes: usize) -> PathBuf {
        let dir = home.join(".claude/projects").join(claude_encode(anchor)).join("memory");
        fs::create_dir_all(&dir).unwrap();
        for index in 0..notes {
            claude::write(&dir, &format!("project-note-{index}"), Kind::Project, &format!("Note {index}"), "hook", "body").unwrap();
        }
        dir
    }

    #[test]
    fn the_overview_lists_unmatched_claude_memories_as_their_own_cards() {
        let data = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(data.path()).unwrap();
        store.set_home_override(home.path().to_path_buf());

        // Off: nothing Claude appears, and nothing under ~/.claude is even scanned.
        fs::create_dir_all(home.path().join("stranger")).unwrap();
        let stranger = home.path().join("stranger").canonicalize().unwrap();
        claude_fixture(home.path(), &stranger, 1);
        let off = store.memory_overview();
        assert!(off.projects.is_empty());

        store.set_claude_memory_enabled(true).unwrap();
        let overview = store.memory_overview();
        assert_eq!(overview.projects.len(), 1);
        let card = &overview.projects[0];
        assert!(card.claude_only);
        assert_eq!(card.claude_notes.len(), 1);
        assert_eq!(card.claude_dir.as_deref(), Some(claude_fixture(home.path(), &stranger, 0).as_path()));
        assert_eq!(card.dir, card.claude_dir.clone().unwrap(), "a Claude-only card's dir is the shared folder");
        assert!(card.notes.is_empty());
        assert!(card.enabled, "mirrors the master switch");
        // No .claude.json: the encoded name is all there is, in both path and key.
        let encoded = claude_encode(&stranger);
        assert_eq!(card.path, encoded);
        assert_eq!(card.name, "stranger", "the last dash-separated segment");
        assert_eq!(card.key, format!("claude-{encoded}"), "synthetic, stable");
    }

    #[test]
    fn claude_json_reverse_maps_an_encoded_dir_to_its_real_path() {
        let data = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(data.path()).unwrap();
        store.set_home_override(home.path().to_path_buf());
        store.set_claude_memory_enabled(true).unwrap();

        // The launch key is a subfolder of the repository; memory is keyed on its root.
        let repo = home.path().join("mapped");
        fs::create_dir_all(repo.join("src/nested")).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "start"]);
        let root = crate::git::common_root(&repo).unwrap();
        let launch = repo.join("src/nested").canonicalize().unwrap();
        claude_fixture(home.path(), &root, 2);
        fs::write(home.path().join(".claude.json"), serde_json::json!({ "projects": { launch.to_string_lossy(): {} } }).to_string()).unwrap();

        let overview = store.memory_overview();
        assert_eq!(overview.projects.len(), 1);
        let card = &overview.projects[0];
        assert!(card.claude_only);
        assert_eq!(card.path, root.to_string_lossy(), "the launch subfolder reverse-maps to the repository root");
        assert_eq!(card.name, "mapped");
        assert_eq!(card.key, key(&root), "the real key when the path is on disk");
        assert_eq!(card.claude_notes.len(), 2);

        // A corrupt .claude.json falls back to the encoded naming without losing the notes.
        fs::write(home.path().join(".claude.json"), "not json").unwrap();
        let card = store.memory_overview().projects.pop().unwrap();
        assert_eq!(card.path, claude_encode(&root));
        assert_eq!(card.claude_notes.len(), 2);
    }

    #[test]
    fn claude_notes_merge_into_cards_and_empty_dirs_are_skipped() {
        let data = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let mut store = Store::open(data.path()).unwrap();
        store.set_home_override(home.path().to_path_buf());
        store.set_claude_memory_enabled(true).unwrap();

        // A native memory folder whose Claude memory merges into the same card.
        let root = store.memory_project_folder(project.path()).unwrap();
        save_draft(&root, None, &Draft { name: "user_tabs".into(), kind: Some(Kind::User), title: "Tabs".into(), description: String::new(), body: "b".into() }).unwrap();
        let claude_dir = claude_fixture(home.path(), &anchor(project.path()), 1);
        // An empty memory dir (MEMORY.md alone) lists nothing.
        let empty = home.path().join(".claude/projects/-empty-dir/memory");
        fs::create_dir_all(&empty).unwrap();
        fs::write(empty.join("MEMORY.md"), "- [Gone](project-gone.md) — hook\n").unwrap();

        let overview = store.memory_overview();
        assert_eq!(overview.projects.len(), 1, "the empty dir lists nothing: {:?}", overview.projects.iter().map(|project| project.key.clone()).collect::<Vec<_>>());
        let card = &overview.projects[0];
        assert!(!card.claude_only);
        assert_eq!(card.notes.len(), 1);
        assert_eq!(card.claude_notes.len(), 1);
        assert_eq!(card.claude_dir.as_deref(), Some(claude_dir.as_path()));
        assert_eq!(card.dir, root, "the native folder, as before");
    }

    #[test]
    fn a_known_project_without_a_native_folder_still_gets_a_card() {
        let data = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let project_dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(data.path()).unwrap();
        store.set_home_override(home.path().to_path_buf());
        store.set_claude_memory_enabled(true).unwrap();
        let project = store.add_project(project_dir.path()).unwrap();
        claude_fixture(home.path(), &anchor(project_dir.path()), 1);
        // Never created: no native folder.
        assert!(fs::read_dir(store.memory_folder()).map(|mut entries| entries.next().is_none()).unwrap_or(true));

        let overview = store.memory_overview();
        assert_eq!(overview.projects.len(), 1);
        let card = &overview.projects[0];
        assert!(!card.claude_only, "it is a WackCode project");
        assert_eq!(card.name, project.name);
        assert_eq!(card.key, key(project_dir.path()));
        assert!(card.notes.is_empty());
        assert_eq!(card.claude_notes.len(), 1);
        assert!(!card.dir.exists(), "dir is only where native notes would go; nothing is created");
        assert!(card.dir.starts_with(store.memory_folder()));
    }

    #[test]
    fn a_folder_born_in_settings_without_origin_still_merges_its_shared_notes() {
        let data = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let project_dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(data.path()).unwrap();
        store.set_home_override(home.path().to_path_buf());
        store.set_claude_memory_enabled(true).unwrap();
        store.add_project(project_dir.path()).unwrap();
        // The editor's save creates the folder directly: correct name, no origin.json.
        let root = store.memory_folder().join(dir_name(project_dir.path()));
        fs::create_dir_all(&root).unwrap();
        save_draft(&root, None, &Draft { name: "user_tabs".into(), kind: Some(Kind::User), title: "Tabs".into(), description: String::new(), body: "b".into() }).unwrap();
        assert!(!root.join("origin.json").exists());
        claude_fixture(home.path(), &anchor(project_dir.path()), 1);

        let overview = store.memory_overview();
        assert_eq!(overview.projects.len(), 1, "one merged card, not a native card plus a claude-only duplicate");
        let card = &overview.projects[0];
        assert_eq!(card.path, project_dir.path().canonicalize().unwrap().to_string_lossy());
        assert_eq!(card.notes.len(), 1);
        assert_eq!(card.claude_notes.len(), 1);
    }
}
