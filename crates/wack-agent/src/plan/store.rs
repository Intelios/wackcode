//! On-disk storage for a chat's living plan folders (`v3/plans/<chat>/<slug>/`).
//!
//! ```text
//! v3/plans/<chat>/
//!   .snapshots/<sha256>.json   content-addressed snapshots of every plan folder & its comments
//!   <slug>/
//!     plan.json                index: id, title, status, timestamps, doc_order, agent_hashes
//!     PLAN.md                  the canonical living brief (always present, always first)
//!     <supporting>.md          optional supporting docs (research.md, limitations.md, etc.)
//!     comments.json            the user's inline block comments (comments.rs)
//! ```
//!
//! Invariants:
//! - Every write is atomic (temporary file + rename) and private (files 0600, folders 0700).
//! - Document paths are strictly relative Markdown files inside `<slug>/` (depth <= 2, no `..`,
//!   no dotfiles, no symlinks escaping `<slug>/`, never overwriting `plan.json` or `comments.json`).
//! - The root belongs to its chat and is removed when the chat is deleted.

use std::{
    collections::{BTreeMap, HashSet},
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const MAIN_DOC: &str = "PLAN.md";
pub const INDEX_FILE: &str = "plan.json";
pub const COMMENTS_FILE: &str = "comments.json";
pub const SNAPSHOTS_DIR: &str = ".snapshots";
/// Snapshot id for a chat with no plan folders yet.
pub const EMPTY_SNAPSHOT: &str = "empty";
/// Maximum length of a single plan document, in Unicode scalar values.
pub const MAX_DOC_CHARS: usize = 100_000;
/// Maximum number of Markdown documents inside a single plan folder (including `PLAN.md`).
pub const MAX_DOCS_PER_PLAN: usize = 32;
/// Maximum length of a generated plan folder slug.
const MAX_SLUG_CHARS: usize = 48;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanStatus {
    /// Active living brief being researched, discussed, and updated in Plan mode.
    #[default]
    Drafting,
    /// Finalized via `plan_mode_complete` and waiting on the user to approve, revise, or discard.
    AwaitingReview,
    /// Approved by the user and active for implementation in Build mode.
    Approved,
    /// User sent feedback in Plan mode after a finalized plan; revising before re-submitting.
    Revising,
    /// Superseded by a newer plan folder in the same chat.
    Superseded,
    /// Explicitly discarded by the user.
    Discarded,
}

impl PlanStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Drafting => "Drafting",
            Self::AwaitingReview => "Awaiting review",
            Self::Approved => "Approved",
            Self::Revising => "Revising",
            Self::Superseded => "Superseded",
            Self::Discarded => "Discarded",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanIndex {
    /// Stable folder name (slug) under `v3/plans/<chat>/`.
    pub id: String,
    /// Human-readable display title (refinable as the topic sharpens).
    pub title: String,
    #[serde(default)]
    pub status: PlanStatus,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub updated_at: u64,
    /// Display order of documents (`PLAN.md` always comes first).
    #[serde(default)]
    pub doc_order: Vec<String>,
    /// SHA-256 hex of each doc when the agent last wrote or read it, for external-edit detection.
    #[serde(default)]
    pub agent_hashes: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanDocFile {
    /// Relative path inside `<slug>/` (e.g. `"PLAN.md"`, `"research.md"`, `"specs/api.md"`).
    pub path: String,
    pub content: String,
    pub hash: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanFolder {
    pub index: PlanIndex,
    pub docs: Vec<PlanDocFile>,
}

impl PlanFolder {
    pub fn doc(&self, path: &str) -> Option<&PlanDocFile> {
        self.docs.iter().find(|doc| doc.path == path)
    }

    pub fn main_doc(&self) -> Option<&PlanDocFile> {
        self.doc(MAIN_DOC)
    }

    pub fn supporting_docs(&self) -> Vec<&PlanDocFile> {
        self.docs.iter().filter(|doc| doc.path != MAIN_DOC).collect()
    }
}

/// Differences found when scanning a plan folder on disk against known hashes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExternalChanges {
    pub modified: Vec<String>,
    pub added: Vec<String>,
    pub removed: Vec<String>,
}

impl ExternalChanges {
    pub fn is_empty(&self) -> bool {
        self.modified.is_empty() && self.added.is_empty() && self.removed.is_empty()
    }

    pub fn all_paths(&self) -> Vec<String> {
        let mut paths = Vec::with_capacity(self.modified.len() + self.added.len() + self.removed.len());
        paths.extend(self.modified.iter().cloned());
        paths.extend(self.added.iter().cloned());
        paths.extend(self.removed.iter().cloned());
        paths
    }
}

#[derive(Clone, Debug)]
pub struct PlanStore {
    root: PathBuf,
}

impl PlanStore {
    /// The chat's plan folder, `v3/plans/<chat>`. Nothing is created until a plan is saved.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn dir(&self, slug: &str) -> PathBuf {
        self.root.join(slug)
    }

    /// Loads every valid plan folder for this chat, oldest first.
    pub fn load_all(&self) -> Vec<PlanFolder> {
        let Ok(entries) = std::fs::read_dir(&self.root) else {
            return Vec::new();
        };
        let mut found: Vec<PlanFolder> = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(dir.join(INDEX_FILE)) else {
                continue;
            };
            let Ok(mut index) = serde_json::from_str::<PlanIndex>(&text) else {
                continue;
            };
            if index.id != name {
                continue;
            }
            let docs = scan_dir_docs(&dir, &index.doc_order);
            sync_doc_order(&mut index.doc_order, &docs);
            found.push(PlanFolder { index, docs });
        }
        found.sort_by(|a, b| a.index.created_at.cmp(&b.index.created_at).then_with(|| a.index.id.cmp(&b.index.id)));
        found
    }

    /// Scans a single plan folder on disk for `.md` files (up to depth 2, ignoring dotfiles and
    /// escaping symlinks).
    pub fn scan_docs(&self, slug: &str, preferred_order: &[String]) -> Vec<PlanDocFile> {
        scan_dir_docs(&self.dir(slug), preferred_order)
    }

    /// Saves a plan folder's index and changed documents atomically, removing deleted docs.
    pub fn save_plan(&self, plan: &PlanFolder, changed_docs: &[String], removed_docs: &[String]) -> Result<(), String> {
        let dir = self.dir(&plan.index.id);
        private_dir(&self.root)?;
        private_dir(&dir)?;
        for doc in plan.docs.iter().filter(|doc| changed_docs.contains(&doc.path)) {
            let file_path = safe_join(&dir, &doc.path)?;
            if let Some(parent) = file_path.parent()
                && parent != dir
            {
                private_dir(parent)?;
            }
            write_atomic(&file_path, doc.content.as_bytes())?;
        }
        for removed in removed_docs {
            if let Ok(file_path) = safe_join(&dir, removed) {
                let _ = std::fs::remove_file(&file_path);
                if let Some(parent) = file_path.parent()
                    && parent != dir
                {
                    let _ = std::fs::remove_dir(parent);
                }
            }
        }
        self.save_index(&plan.index)
    }

    /// Saves only `plan.json` for an existing plan folder.
    pub fn save_index(&self, index: &PlanIndex) -> Result<(), String> {
        let dir = self.dir(&index.id);
        private_dir(&self.root)?;
        private_dir(&dir)?;
        let bytes = serde_json::to_vec_pretty(index).map_err(|_| "Could not encode the plan index.".to_string())?;
        write_atomic(&dir.join(INDEX_FILE), &bytes)
    }

    /// Removes every plan folder of the chat.
    pub fn remove_all(&self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }

    /// The content-addressed id of the chat's current plans and comments without writing to disk.
    pub fn snapshot_id(&self, plans: &[PlanFolder]) -> Result<String, String> {
        Ok(self.encode_snapshot(plans)?.0)
    }

    /// Writes a content-addressed snapshot of every plan folder and its comments under
    /// `.snapshots/`, returning its id (`EMPTY_SNAPSHOT` when no plans exist).
    pub fn snapshot(&self, plans: &[PlanFolder]) -> Result<String, String> {
        let (id, bytes) = self.encode_snapshot(plans)?;
        if id == EMPTY_SNAPSHOT {
            return Ok(id);
        }
        let folder = self.root.join(SNAPSHOTS_DIR);
        let path = folder.join(format!("{id}.json"));
        if !path.exists() {
            private_dir(&self.root)?;
            private_dir(&folder)?;
            write_atomic(&path, &bytes)?;
        }
        Ok(id)
    }

    /// Restores all plan folders and their comments to snapshot `id`.
    pub fn restore_snapshot(&self, id: &str) -> Result<Vec<PlanFolder>, String> {
        if !valid_snapshot_id(id) {
            return Err("That plan snapshot is no longer valid.".to_string());
        }
        let snapshot = if id == EMPTY_SNAPSHOT {
            Snapshot { plans: Vec::new() }
        } else {
            let path = self.root.join(SNAPSHOTS_DIR).join(format!("{id}.json"));
            let bytes = std::fs::read(&path).map_err(|_| "The plan snapshot for that message could not be read.".to_string())?;
            serde_json::from_slice::<Snapshot>(&bytes).map_err(|_| "The plan snapshot for that message is damaged.".to_string())?
        };

        let kept: HashSet<&str> = snapshot.plans.iter().map(|entry| entry.index.id.as_str()).collect();
        if let Ok(entries) = std::fs::read_dir(&self.root) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with('.') || kept.contains(name.as_str()) {
                    continue;
                }
                let path = entry.path();
                if path.is_dir() {
                    let _ = std::fs::remove_dir_all(&path);
                }
            }
        }

        let mut restored = Vec::with_capacity(snapshot.plans.len());
        for mut entry in snapshot.plans {
            let dir = self.dir(&entry.index.id);
            private_dir(&self.root)?;
            private_dir(&dir)?;

            // Remove stale files inside the plan directory not present in the snapshot.
            let expected: HashSet<&str> = entry.docs.keys().map(String::as_str).collect();
            clean_stale_docs(&dir, &expected);

            let mut docs = Vec::with_capacity(entry.docs.len());
            for (rel, content) in &entry.docs {
                let file_path = safe_join(&dir, rel)?;
                if let Some(parent) = file_path.parent()
                    && parent != dir
                {
                    private_dir(parent)?;
                }
                write_atomic(&file_path, content.as_bytes())?;
                docs.push(PlanDocFile { path: rel.clone(), hash: sha256_hex(content.as_bytes()), content: content.clone() });
            }
            sort_docs(&mut docs, &entry.index.doc_order);
            sync_doc_order(&mut entry.index.doc_order, &docs);

            let comments_path = dir.join(COMMENTS_FILE);
            match &entry.comments {
                Some(bytes) => write_atomic(&comments_path, bytes)?,
                None => {
                    let _ = std::fs::remove_file(&comments_path);
                }
            }
            self.save_index(&entry.index)?;
            restored.push(PlanFolder { index: entry.index, docs });
        }
        restored.sort_by(|a, b| a.index.created_at.cmp(&b.index.created_at).then_with(|| a.index.id.cmp(&b.index.id)));
        Ok(restored)
    }

    fn encode_snapshot(&self, plans: &[PlanFolder]) -> Result<(String, Vec<u8>), String> {
        if plans.is_empty() {
            return Ok((EMPTY_SNAPSHOT.to_string(), Vec::new()));
        }
        let mut entries = Vec::with_capacity(plans.len());
        for plan in plans {
            let mut docs = BTreeMap::new();
            for doc in &plan.docs {
                docs.insert(doc.path.clone(), doc.content.clone());
            }
            let comments = std::fs::read(self.dir(&plan.index.id).join(COMMENTS_FILE)).ok();
            entries.push(SnapshotPlan { index: plan.index.clone(), docs, comments });
        }
        entries.sort_by(|a, b| a.index.created_at.cmp(&b.index.created_at).then_with(|| a.index.id.cmp(&b.index.id)));
        let snapshot = Snapshot { plans: entries };
        let bytes = serde_json::to_vec(&snapshot).map_err(|_| "Could not encode the plan snapshot.".to_string())?;
        let digest = Sha256::digest(&bytes);
        let id: String = digest.iter().take(16).map(|b| format!("{b:02x}")).collect();
        Ok((id, bytes))
    }
}

#[derive(Serialize, Deserialize)]
struct Snapshot {
    plans: Vec<SnapshotPlan>,
}

#[derive(Serialize, Deserialize)]
struct SnapshotPlan {
    index: PlanIndex,
    docs: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    comments: Option<Vec<u8>>,
}

pub fn valid_snapshot_id(id: &str) -> bool {
    id == EMPTY_SNAPSHOT || (id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn now_millis() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// Validates and normalizes a relative Markdown document path inside a plan folder.
pub fn validate_doc_path(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().strip_prefix("./").unwrap_or(raw.trim());
    if trimmed.is_empty() {
        return Err("Document path must not be empty.".to_string());
    }
    if trimmed.len() > 120 {
        return Err("Document path is too long (120 characters maximum).".to_string());
    }
    if trimmed.starts_with('/') || trimmed.contains('\\') {
        return Err("Document path must be a relative path inside the plan folder.".to_string());
    }
    let segments: Vec<&str> = trimmed.split('/').collect();
    if segments.len() > 2 {
        return Err("Supporting documents can be nested at most one folder deep (e.g. research.md or specs/api.md).".to_string());
    }
    for segment in &segments {
        if segment.is_empty() || *segment == "." || *segment == ".." || segment.starts_with('.') {
            return Err(format!("Invalid document path '{trimmed}'."));
        }
        let mut chars = segment.chars();
        if !chars.next().is_some_and(|ch| ch.is_ascii_alphanumeric()) {
            return Err(format!("Document path segment '{segment}' must start with a letter or digit."));
        }
        if !chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.')) {
            return Err(format!("Document path segment '{segment}' may contain only letters, digits, '-', '_' and '.'."));
        }
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower == INDEX_FILE || lower == COMMENTS_FILE {
        return Err(format!("'{trimmed}' is reserved by WackCode."));
    }
    if !lower.ends_with(".md") {
        return Err("Plan documents must be Markdown files ending in '.md'.".to_string());
    }
    if lower == "plan.md" {
        return Ok(MAIN_DOC.to_string());
    }
    Ok(trimmed.to_string())
}

/// Turns a human title into a readable folder slug (lowercase ASCII + hyphens, max 48 chars).
pub fn slugify_plan(title: &str) -> String {
    let mut slug = String::new();
    let mut dash = false;
    for ch in title.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            slug.push(lower);
            dash = false;
        } else if !dash && !slug.is_empty() {
            slug.push('-');
            dash = true;
        }
        if slug.len() >= MAX_SLUG_CHARS {
            break;
        }
    }
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() { "plan".to_string() } else { trimmed.to_string() }
}

/// Picks a unique slug against `existing` (`foo`, `foo-2`, `foo-3`, ...).
pub fn unique_slug(existing: &[String], base: &str) -> String {
    if !existing.iter().any(|item| item == base) {
        return base.to_string();
    }
    for n in 2..10_000 {
        let candidate = format!("{base}-{n}");
        if !existing.iter().any(|item| item == &candidate) {
            return candidate;
        }
    }
    format!("{base}-{}", now_millis())
}

/// Keeps `doc_order` consistent with `docs`, always placing `PLAN.md` first.
pub fn sync_doc_order(doc_order: &mut Vec<String>, docs: &[PlanDocFile]) {
    let present: HashSet<&str> = docs.iter().map(|d| d.path.as_str()).collect();
    doc_order.retain(|path| present.contains(path.as_str()));
    if present.contains(MAIN_DOC) {
        doc_order.retain(|path| path != MAIN_DOC);
        doc_order.insert(0, MAIN_DOC.to_string());
    }
    let mut remaining: Vec<String> = docs
        .iter()
        .map(|d| d.path.clone())
        .filter(|path| !doc_order.contains(path))
        .collect();
    remaining.sort();
    doc_order.extend(remaining);
}

fn sort_docs(docs: &mut [PlanDocFile], preferred_order: &[String]) {
    docs.sort_by(|a, b| {
        let rank = |path: &str| {
            if path == MAIN_DOC {
                (0usize, 0usize)
            } else if let Some(pos) = preferred_order.iter().position(|item| item == path) {
                (1, pos)
            } else {
                (2, usize::MAX)
            }
        };
        rank(&a.path).cmp(&rank(&b.path)).then_with(|| a.path.cmp(&b.path))
    });
}

fn scan_dir_docs(dir: &Path, preferred_order: &[String]) -> Vec<PlanDocFile> {
    let Ok(canonical_dir) = dir.canonicalize() else {
        return Vec::new();
    };
    let mut docs = Vec::new();
    collect_docs_recursive(dir, &canonical_dir, "", 0, &mut docs);
    sort_docs(&mut docs, preferred_order);
    docs
}

fn collect_docs_recursive(dir: &Path, root_canonical: &Path, prefix: &str, depth: usize, out: &mut Vec<PlanDocFile>) {
    if depth > 1 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            let next_prefix = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
            collect_docs_recursive(&path, root_canonical, &next_prefix, depth + 1, out);
        } else if meta.is_file() {
            let rel = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
            let Ok(normalized) = validate_doc_path(&rel) else {
                continue;
            };
            let Ok(real) = path.canonicalize() else {
                continue;
            };
            if !real.starts_with(root_canonical) {
                continue;
            }
            if meta.len() > (MAX_DOC_CHARS * 4) as u64 {
                continue;
            }
            if let Ok(content) = std::fs::read_to_string(&path) {
                let hash = sha256_hex(content.as_bytes());
                out.push(PlanDocFile { path: normalized, content, hash });
            }
        }
    }
}

fn clean_stale_docs(dir: &Path, expected: &HashSet<&str>) {
    fn walk(current: &Path, prefix: &str, depth: usize, expected: &HashSet<&str>) {
        if depth > 1 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(current) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || (depth == 0 && (name == INDEX_FILE || name == COMMENTS_FILE)) {
                continue;
            }
            let path = entry.path();
            if path.is_dir() {
                let next = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
                walk(&path, &next, depth + 1, expected);
                let _ = std::fs::remove_dir(&path);
            } else {
                let rel = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
                if !expected.contains(rel.as_str()) {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
    }
    walk(dir, "", 0, expected);
}

fn safe_join(dir: &Path, rel: &str) -> Result<PathBuf, String> {
    let valid = validate_doc_path(rel)?;
    let joined = dir.join(&valid);
    if let Ok(root_real) = dir.canonicalize()
        && let Some(parent) = joined.parent()
        && let Ok(parent_real) = parent.canonicalize()
        && !parent_real.starts_with(&root_real)
    {
        return Err("Document path escapes the plan folder.".to_string());
    }
    Ok(joined)
}

pub fn private_dir(path: &Path) -> Result<(), String> {
    std::fs::create_dir_all(path).map_err(|error| format!("Could not create plan folder: {error}"))?;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    Ok(())
}

/// Atomic 0600 write via a sibling temp file + rename.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let Some(parent) = path.parent() else {
        return Err("Invalid plan file path.".to_string());
    };
    private_dir(parent)?;
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = parent.join(format!(".{file_name}.{}.{}.tmp", std::process::id(), now_millis()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|error| format!("Could not write {file_name}: {error}"))?;
    if let Err(error) = file.write_all(bytes).and_then(|()| file.sync_data()) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("Could not write {file_name}: {error}"));
    }
    drop(file);
    if let Err(error) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("Could not save {file_name}: {error}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_and_normalizes_doc_paths() {
        assert_eq!(validate_doc_path("PLAN.md").unwrap(), "PLAN.md");
        assert_eq!(validate_doc_path("./plan.md").unwrap(), "PLAN.md");
        assert_eq!(validate_doc_path("research.md").unwrap(), "research.md");
        assert_eq!(validate_doc_path("specs/api_v2.md").unwrap(), "specs/api_v2.md");

        for bad in ["", "../secret.md", "/etc/passwd.md", ".hidden.md", "plan.json", "comments.json", "notes.txt", "a/b/c.md", "foo\\bar.md"] {
            assert!(validate_doc_path(bad).is_err(), "{bad} should fail");
        }
    }

    #[test]
    fn slugify_and_unique_slug_handle_collisions() {
        assert_eq!(slugify_plan("Plan Mode 2.0 — Living Briefs!"), "plan-mode-2-0-living-briefs");
        assert_eq!(slugify_plan("   "), "plan");
        let existing = vec!["auth".to_string(), "auth-2".to_string()];
        assert_eq!(unique_slug(&existing, "auth"), "auth-3");
    }

    #[test]
    fn snapshot_and_restore_roundtrip_folders_docs_and_comments() {
        let tmp = tempfile::tempdir().unwrap();
        let store = PlanStore::new(tmp.path());
        assert_eq!(store.snapshot(&[]).unwrap(), EMPTY_SNAPSHOT);

        let plan = PlanFolder {
            index: PlanIndex {
                id: "auth-refactor".into(),
                title: "Auth Refactor".into(),
                status: PlanStatus::Drafting,
                created_at: 10,
                updated_at: 20,
                doc_order: vec![MAIN_DOC.into(), "research.md".into()],
                agent_hashes: BTreeMap::from([(MAIN_DOC.into(), sha256_hex(b"# v1"))]),
            },
            docs: vec![
                PlanDocFile { path: MAIN_DOC.into(), content: "# v1".into(), hash: sha256_hex(b"# v1") },
                PlanDocFile { path: "research.md".into(), content: "Findings".into(), hash: sha256_hex(b"Findings") },
            ],
        };
        store.save_plan(&plan, &[MAIN_DOC.into(), "research.md".into()], &[]).unwrap();
        write_atomic(&store.dir("auth-refactor").join(COMMENTS_FILE), br#"{"next":2,"comments":[]}"#).unwrap();

        let snap1 = store.snapshot(std::slice::from_ref(&plan)).unwrap();
        assert_ne!(snap1, EMPTY_SNAPSHOT);

        // Mutate and add a second plan folder.
        let mut plan2 = plan.clone();
        plan2.docs[0].content = "# v2".into();
        plan2.docs[0].hash = sha256_hex(b"# v2");
        store.save_plan(&plan2, &[MAIN_DOC.into()], &["research.md".into()]).unwrap();

        let extra = PlanFolder {
            index: PlanIndex {
                id: "other".into(),
                title: "Other".into(),
                status: PlanStatus::Drafting,
                created_at: 30,
                updated_at: 30,
                doc_order: vec![MAIN_DOC.into()],
                agent_hashes: BTreeMap::new(),
            },
            docs: vec![PlanDocFile { path: MAIN_DOC.into(), content: "# Other".into(), hash: sha256_hex(b"# Other") }],
        };
        store.save_plan(&extra, &[MAIN_DOC.into()], &[]).unwrap();
        assert_eq!(store.load_all().len(), 2);

        // Restore snap1: extra folder removed, research.md & v1 content & comments restored.
        let restored = store.restore_snapshot(&snap1).unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].main_doc().unwrap().content, "# v1");
        assert_eq!(restored[0].doc("research.md").unwrap().content, "Findings");
        assert!(store.dir("auth-refactor").join(COMMENTS_FILE).exists());
        assert!(!store.dir("other").exists());

        // Restoring EMPTY_SNAPSHOT clears all folders.
        let cleared = store.restore_snapshot(EMPTY_SNAPSHOT).unwrap();
        assert!(cleared.is_empty());
        assert!(store.load_all().is_empty());
    }
}
