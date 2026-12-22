//! A chat's living plans, live: what the agent's plan tools mutate, external edits sync into,
//! and the Plan side pane renders.
//!
//! `Plans` is owned by the chat, like its `Canvases`, `Tasks`, `Agents`, and `ChatTabs`:
//! constructed when the chat opens, handed to every run and to `PlanPane`, and outliving both.
//!
//! Invariants:
//! - Every mutation persists atomically to `PlanStore` before notifying the observer.
//! - External disk edits are detected by comparing disk SHA-256 hashes against `agent_hashes`
//!   (what the model last wrote or read). `edit_doc` refuses to clobber an unread external edit
//!   until the model calls `read_doc` on that file.
//! - Snapshots capture all plan folders and their `comments.json` atomically for Rewind / Undo.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
};

use super::{
    comments::{self, CommentAnchor, CommentState, PlanComment, ResolveInput},
    store::{
        ExternalChanges, MAIN_DOC, MAX_DOC_CHARS, MAX_DOCS_PER_PLAN, PlanDocFile, PlanFolder, PlanIndex, PlanStatus, PlanStore,
        now_millis, sha256_hex, slugify_plan, sync_doc_order, unique_slug, validate_doc_path,
    },
};

/// What changed in the chat's plans, for the UI observer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlanSignal {
    /// A plan or document was created, updated, deleted, or changed status.
    Changed { plan: String, doc: Option<String>, created: bool },
    /// An external edit on disk was detected and reloaded into memory.
    ExternalEdit { plan: String, docs: Vec<String> },
    /// Inline comments were added, edited, deleted, armed, or resolved.
    CommentsChanged { plan: String },
    /// All plans were replaced from a rewind or undo-rewind snapshot.
    Reloaded,
}

type Observer = Arc<dyn Fn(PlanSignal) + Send + Sync>;

/// One surgical text replacement for `plan_edit`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextEdit {
    pub old_text: String,
    pub new_text: String,
}

/// Summary returned by `write_doc`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WriteOutcome {
    pub plan_id: String,
    pub title: String,
    pub doc: String,
    pub created_plan: bool,
    pub created_doc: bool,
    pub lines: usize,
    pub chars: usize,
    pub resolved_comments: Vec<String>,
    pub open_comments: usize,
}

/// Summary returned by `edit_doc`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditOutcome {
    pub plan_id: String,
    pub title: String,
    pub doc: String,
    pub deleted: bool,
    pub changes: usize,
    pub added_lines: usize,
    pub removed_lines: usize,
    pub diff_preview: String,
    pub resolved_comments: Vec<String>,
    pub open_comments: usize,
}

struct Inner {
    store: PlanStore,
    plans: Mutex<Option<Vec<PlanFolder>>>,
    observer: Mutex<Option<Observer>>,
    /// External-edit hashes already announced via `take_external_edits_note` so we never nag
    /// twice about the same unmodified edit within one run (`(plan_id, doc_path) -> hash`).
    notified_external: Mutex<HashMap<(String, String), String>>,
}

/// The chat's living plans. Clones share the same backing store and observer.
#[derive(Clone)]
pub struct Plans {
    inner: Arc<Inner>,
}

impl Plans {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            inner: Arc::new(Inner {
                store: PlanStore::new(root),
                plans: Mutex::new(None),
                observer: Mutex::new(None),
                notified_external: Mutex::new(HashMap::new()),
            }),
        }
    }

    pub fn store(&self) -> &PlanStore {
        &self.inner.store
    }

    pub fn plan_dir(&self, slug: &str) -> PathBuf {
        self.inner.store.dir(slug)
    }

    pub fn set_observer(&self, observer: impl Fn(PlanSignal) + Send + Sync + 'static) {
        *lock(&self.inner.observer) = Some(Arc::new(observer));
    }

    fn signal(&self, signal: PlanSignal) {
        let observer = lock(&self.inner.observer).clone();
        if let Some(observer) = observer {
            observer(signal);
        }
    }

    fn loaded(&self) -> MutexGuard<'_, Option<Vec<PlanFolder>>> {
        let mut plans = lock(&self.inner.plans);
        if plans.is_none() {
            *plans = Some(self.inner.store.load_all());
        }
        plans
    }

    pub fn list(&self) -> Vec<PlanFolder> {
        self.loaded().as_deref().unwrap_or(&[]).to_vec()
    }

    pub fn is_empty(&self) -> bool {
        self.loaded().as_deref().is_none_or(<[PlanFolder]>::is_empty)
    }

    pub fn get(&self, slug: &str) -> Option<PlanFolder> {
        self.loaded().as_deref()?.iter().find(|p| p.index.id == slug).cloned()
    }

    /// The latest plan folder in this chat, or the one matching `preferred` when it still exists.
    pub fn resolve(&self, preferred: Option<&str>) -> Option<PlanFolder> {
        let guard = self.loaded();
        let plans = guard.as_deref()?;
        if let Some(slug) = preferred
            && let Some(found) = plans.iter().find(|p| p.index.id == slug)
        {
            return Some(found.clone());
        }
        plans.last().cloned()
    }

    /// Updates a plan folder's lifecycle status on disk and notifies the UI.
    pub fn set_status(&self, slug: &str, status: PlanStatus) -> Result<(), String> {
        let changed = {
            let mut guard = self.loaded();
            let plans = guard.get_or_insert_with(Vec::new);
            let Some(plan) = plans.iter_mut().find(|p| p.index.id == slug) else {
                return Ok(());
            };
            if plan.index.status == status {
                false
            } else {
                plan.index.status = status;
                plan.index.updated_at = now_millis();
                self.inner.store.save_index(&plan.index)?;
                true
            }
        };
        if changed {
            self.signal(PlanSignal::Changed { plan: slug.to_string(), doc: None, created: false });
        }
        Ok(())
    }

    /// Creates or replaces a document (`PLAN.md` or a supporting `.md` file) in the active plan
    /// folder — or creates a fresh named plan folder when none exists or `new_plan` is true.
    pub fn write_doc(
        &self,
        active_slug: Option<&str>,
        doc_path: Option<&str>,
        title: Option<&str>,
        content: &str,
        new_plan: bool,
        resolve_comments: &[ResolveInput],
    ) -> Result<WriteOutcome, String> {
        let doc = validate_doc_path(doc_path.unwrap_or(MAIN_DOC))?;
        let trimmed = content.trim();
        if trimmed.is_empty() {
            return Err("Document content must not be empty.".to_string());
        }
        let chars = trimmed.chars().count();
        if chars > MAX_DOC_CHARS {
            return Err(format!("Document content must not exceed {MAX_DOC_CHARS} characters."));
        }
        let normalized_content = format!("{trimmed}\n");
        let hash = sha256_hex(normalized_content.as_bytes());
        let lines = normalized_content.lines().count();

        let (outcome, created_plan) = {
            let mut guard = self.loaded();
            let plans = guard.get_or_insert_with(Vec::new);

            let existing_pos = if new_plan {
                None
            } else {
                active_slug
                    .and_then(|slug| plans.iter().position(|p| p.index.id == slug))
                    .or_else(|| {
                        plans
                            .iter()
                            .rposition(|p| matches!(p.index.status, PlanStatus::Drafting | PlanStatus::Revising | PlanStatus::AwaitingReview))
                    })
            };

            let (plan_idx, created_plan) = match existing_pos {
                Some(idx) => (idx, false),
                None => {
                    if doc != MAIN_DOC {
                        return Err("Create PLAN.md first before adding supporting documents.".to_string());
                    }
                    // Mark any earlier active draft/awaiting plan as superseded when starting fresh.
                    for earlier in plans.iter_mut() {
                        if matches!(earlier.index.status, PlanStatus::Drafting | PlanStatus::Revising | PlanStatus::AwaitingReview) {
                            earlier.index.status = PlanStatus::Superseded;
                            let _ = self.inner.store.save_index(&earlier.index);
                        }
                    }
                    let inferred = title
                        .map(str::trim)
                        .filter(|t| !t.is_empty())
                        .map(str::to_string)
                        .or_else(|| super::plan_title(&normalized_content))
                        .unwrap_or_else(|| "Implementation plan".to_string());
                    let existing_ids: Vec<String> = plans.iter().map(|p| p.index.id.clone()).collect();
                    let slug = unique_slug(&existing_ids, &slugify_plan(&inferred));
                    let now = now_millis();
                    plans.push(PlanFolder {
                        index: PlanIndex {
                            id: slug,
                            title: inferred,
                            status: PlanStatus::Drafting,
                            created_at: now,
                            updated_at: now,
                            doc_order: vec![MAIN_DOC.to_string()],
                            agent_hashes: BTreeMap::new(),
                        },
                        docs: Vec::new(),
                    });
                    (plans.len() - 1, true)
                }
            };

            let plan = &mut plans[plan_idx];

            // External-edit conflict guard when replacing an existing file.
            if !created_plan && let Some(expected_hash) = plan.index.agent_hashes.get(&doc) {
                let disk_docs = self.inner.store.scan_docs(&plan.index.id, &plan.index.doc_order);
                if let Some(disk_doc) = disk_docs.iter().find(|d| d.path == doc)
                    && &disk_doc.hash != expected_hash
                {
                    plan.docs = disk_docs;
                    sync_doc_order(&mut plan.index.doc_order, &plan.docs);
                    return Err(format!(
                        "'{doc}' was edited externally since you last read it. Call read_plan with doc: \"{doc}\" first so you preserve the user's changes."
                    ));
                }
            }

            let created_doc = if let Some(existing) = plan.docs.iter_mut().find(|d| d.path == doc) {
                existing.content = normalized_content.clone();
                existing.hash = hash.clone();
                false
            } else {
                if plan.docs.len() >= MAX_DOCS_PER_PLAN {
                    return Err(format!("A plan can hold at most {MAX_DOCS_PER_PLAN} documents."));
                }
                plan.docs.push(PlanDocFile { path: doc.clone(), content: normalized_content.clone(), hash: hash.clone() });
                true
            };

            if let Some(explicit_title) = title.map(str::trim).filter(|t| !t.is_empty()) {
                plan.index.title = explicit_title.to_string();
            } else if doc == MAIN_DOC
                && let Some(h1) = super::plan_title(&normalized_content)
            {
                plan.index.title = h1;
            }
            if matches!(plan.index.status, PlanStatus::Approved | PlanStatus::Discarded | PlanStatus::Superseded) {
                plan.index.status = PlanStatus::Drafting;
            }
            plan.index.updated_at = now_millis();
            plan.index.agent_hashes.insert(doc.clone(), hash.clone());
            sync_doc_order(&mut plan.index.doc_order, &plan.docs);
            self.inner.store.save_plan(plan, std::slice::from_ref(&doc), &[])?;

            let plan_id = plan.index.id.clone();
            let title = plan.index.title.clone();

            comments::reanchor_for_doc(&self.inner.store, &plan_id, &doc, Some(&normalized_content));
            let resolved_comments = comments::resolve(&self.inner.store, &plan_id, resolve_comments)?;
            let open_comments = comments::waiting(&self.inner.store, &plan_id).len();
            lock(&self.inner.notified_external).remove(&(plan_id.clone(), doc.clone()));

            (
                WriteOutcome {
                    plan_id,
                    title,
                    doc: doc.clone(),
                    created_plan,
                    created_doc,
                    lines,
                    chars,
                    resolved_comments,
                    open_comments,
                },
                created_plan,
            )
        };

        self.signal(PlanSignal::Changed {
            plan: outcome.plan_id.clone(),
            doc: Some(outcome.doc.clone()),
            created: created_plan,
        });
        if !outcome.resolved_comments.is_empty() {
            self.signal(PlanSignal::CommentsChanged { plan: outcome.plan_id.clone() });
        }
        Ok(outcome)
    }

    /// Applies surgical replacements to an existing document, deletes a supporting document,
    /// updates the plan's title, and/or resolves user comments.
    pub fn edit_doc(
        &self,
        active_slug: Option<&str>,
        doc_path: Option<&str>,
        edits: &[TextEdit],
        title: Option<&str>,
        delete: bool,
        resolve_comments: &[ResolveInput],
    ) -> Result<EditOutcome, String> {
        let doc = validate_doc_path(doc_path.unwrap_or(MAIN_DOC))?;
        if delete && doc == MAIN_DOC {
            return Err("PLAN.md cannot be deleted; edit or replace it instead.".to_string());
        }
        if !delete && edits.is_empty() && title.is_none() && resolve_comments.is_empty() {
            return Err("Provide at least one edit, a new title, delete: true, or resolve_comments.".to_string());
        }

        let outcome = {
            let mut guard = self.loaded();
            let plans = guard.get_or_insert_with(Vec::new);
            let idx = active_slug
                .and_then(|slug| plans.iter().position(|p| p.index.id == slug))
                .or_else(|| (!plans.is_empty()).then(|| plans.len() - 1))
                .ok_or("No active plan exists yet. Call plan_write first to start PLAN.md.")?;
            let plan = &mut plans[idx];

            let plan_id = plan.index.id.clone();

            // Refresh from disk first to detect external modifications before editing.
            let disk_docs = self.inner.store.scan_docs(&plan_id, &plan.index.doc_order);
            if (!edits.is_empty() || delete)
                && let Some(expected_hash) = plan.index.agent_hashes.get(&doc)
                && let Some(disk_doc) = disk_docs.iter().find(|d| d.path == doc)
                && &disk_doc.hash != expected_hash
            {
                plan.docs = disk_docs;
                sync_doc_order(&mut plan.index.doc_order, &plan.docs);
                return Err(format!(
                    "'{doc}' was edited externally since you last read it. Call read_plan with doc: \"{doc}\" first so you preserve the user's changes."
                ));
            }

            let mut added_lines = 0usize;
            let mut removed_lines = 0usize;
            let mut diff_preview = String::new();
            let mut changed_docs = Vec::new();
            let mut removed_docs = Vec::new();

            if delete {
                let before = plan.docs.len();
                plan.docs.retain(|d| d.path != doc);
                if plan.docs.len() == before {
                    return Err(format!("Supporting document '{doc}' does not exist in plan '{plan_id}'."));
                }
                plan.index.agent_hashes.remove(&doc);
                removed_docs.push(doc.clone());
                comments::reanchor_for_doc(&self.inner.store, &plan_id, &doc, None);
            } else if !edits.is_empty() {
                let target = plan
                    .docs
                    .iter_mut()
                    .find(|d| d.path == doc)
                    .ok_or_else(|| format!("Document '{doc}' does not exist in plan '{plan_id}'. Use plan_write to create it."))?;
                let applied = apply_text_edits(&target.content, edits)?;
                if applied.content.chars().count() > MAX_DOC_CHARS {
                    return Err(format!("Edited document would exceed {MAX_DOC_CHARS} characters."));
                }
                let hash = sha256_hex(applied.content.as_bytes());
                target.content = applied.content.clone();
                target.hash = hash.clone();
                added_lines = applied.added_lines;
                removed_lines = applied.removed_lines;
                diff_preview = applied.diff_preview;
                plan.index.agent_hashes.insert(doc.clone(), hash);
                changed_docs.push(doc.clone());
                comments::reanchor_for_doc(&self.inner.store, &plan_id, &doc, Some(&applied.content));
                if doc == MAIN_DOC && title.is_none()
                    && let Some(h1) = super::plan_title(&applied.content)
                {
                    plan.index.title = h1;
                }
            }

            if let Some(explicit_title) = title.map(str::trim).filter(|t| !t.is_empty()) {
                plan.index.title = explicit_title.to_string();
            }

            plan.index.updated_at = now_millis();
            sync_doc_order(&mut plan.index.doc_order, &plan.docs);
            self.inner.store.save_plan(plan, &changed_docs, &removed_docs)?;

            let resolved_comments = comments::resolve(&self.inner.store, &plan_id, resolve_comments)?;
            let open_comments = comments::waiting(&self.inner.store, &plan_id).len();
            lock(&self.inner.notified_external).remove(&(plan_id.clone(), doc.clone()));

            EditOutcome {
                plan_id,
                title: plan.index.title.clone(),
                doc: doc.clone(),
                deleted: delete,
                changes: edits.len(),
                added_lines,
                removed_lines,
                diff_preview,
                resolved_comments,
                open_comments,
            }
        };

        self.signal(PlanSignal::Changed {
            plan: outcome.plan_id.clone(),
            doc: Some(outcome.doc.clone()),
            created: false,
        });
        if !outcome.resolved_comments.is_empty() {
            self.signal(PlanSignal::CommentsChanged { plan: outcome.plan_id.clone() });
        }
        Ok(outcome)
    }

    /// Reads a plan document from disk (syncing any external edits and updating `agent_hashes` for
    /// the read doc so subsequent `plan_edit` calls know the agent saw the user's changes).
    pub fn read_doc(&self, plan_slug: Option<&str>, doc_path: Option<&str>) -> Result<Option<String>, String> {
        let target_doc = match doc_path {
            Some(raw) => Some(validate_doc_path(raw)?),
            None => None,
        };
        let (plan_id, output, external_synced) = {
            let mut guard = self.loaded();
            let plans = guard.get_or_insert_with(Vec::new);
            let Some(idx) = plan_slug
                .and_then(|slug| plans.iter().position(|p| p.index.id == slug))
                .or_else(|| (!plans.is_empty()).then(|| plans.len() - 1))
            else {
                return Ok(None);
            };
            let plan = &mut plans[idx];
            let plan_id = plan.index.id.clone();

            // Always pick up fresh disk state when the model reads the plan.
            let disk_docs = self.inner.store.scan_docs(&plan_id, &plan.index.doc_order);
            let disk_changed = disk_docs != plan.docs;
            if disk_changed {
                plan.docs = disk_docs;
                sync_doc_order(&mut plan.index.doc_order, &plan.docs);
            }

            let requested = target_doc.as_deref().unwrap_or(MAIN_DOC);
            let Some(file) = plan.docs.iter().find(|d| d.path == requested).cloned() else {
                let available: Vec<&str> = plan.docs.iter().map(|d| d.path.as_str()).collect();
                return Err(format!(
                    "Document '{requested}' was not found in plan '{}'. Available documents: {}.",
                    plan.index.id,
                    available.join(", ")
                ));
            };

            // Mark this doc as read by the agent so external-edit conflict checks pass.
            if plan.index.agent_hashes.get(&file.path) != Some(&file.hash) {
                plan.index.agent_hashes.insert(file.path.clone(), file.hash.clone());
                let _ = self.inner.store.save_index(&plan.index);
            }
            lock(&self.inner.notified_external).remove(&(plan_id.clone(), file.path.clone()));

            let mut sections = Vec::new();
            sections.push(format!(
                "**{}** — `{}` (plan: `{}`, status: {})\n\n{}",
                plan.index.title,
                file.path,
                plan.index.id,
                plan.index.status.label(),
                file.content.trim_end()
            ));

            // When reading the main plan (or omitting `doc`), also list supporting docs & open comments.
            if target_doc.is_none() || requested == MAIN_DOC {
                let supporting: Vec<String> = plan
                    .docs
                    .iter()
                    .filter(|d| d.path != MAIN_DOC)
                    .map(|d| {
                        let heading = super::plan_title(&d.content).map(|t| format!(" — {t}")).unwrap_or_default();
                        format!("- `{}`{heading} ({} lines)", d.path, d.content.lines().count())
                    })
                    .collect();
                if !supporting.is_empty() {
                    sections.push(format!("### Supporting documents\n{}", supporting.join("\n")));
                }
                let open = comments::waiting(&self.inner.store, &plan_id);
                if !open.is_empty() {
                    let list: Vec<String> = open
                        .iter()
                        .map(|c| format!("- [{}] ({}): {}", c.id, c.anchor.describe(), c.body))
                        .collect();
                    sections.push(format!("### Open user comments\n{}", list.join("\n")));
                }
            }
            (plan_id, sections.join("\n\n"), disk_changed)
        };

        if external_synced {
            self.signal(PlanSignal::ExternalEdit { plan: plan_id, docs: Vec::new() });
        }
        Ok(Some(output))
    }

    /// Scans the active (or latest) plan folder on disk for external user edits (files added,
    /// modified, or removed outside WackCode). Updates in-memory docs and notifies the UI if any
    /// file changed.
    pub fn sync_from_disk(&self, preferred_slug: Option<&str>) -> Option<(String, ExternalChanges)> {
        let detected = {
            let mut guard = self.loaded();
            let plans = guard.get_or_insert_with(Vec::new);
            let idx = preferred_slug
                .and_then(|slug| plans.iter().position(|p| p.index.id == slug))
                .or_else(|| (!plans.is_empty()).then(|| plans.len() - 1))?;
            let plan = &mut plans[idx];
            let disk_docs = self.inner.store.scan_docs(&plan.index.id, &plan.index.doc_order);
            let old_map: HashMap<&str, &str> = plan.docs.iter().map(|d| (d.path.as_str(), d.hash.as_str())).collect();
            let new_map: HashMap<&str, &str> = disk_docs.iter().map(|d| (d.path.as_str(), d.hash.as_str())).collect();

            let mut changes = ExternalChanges::default();
            for doc in &disk_docs {
                match old_map.get(doc.path.as_str()) {
                    None => changes.added.push(doc.path.clone()),
                    Some(prev) if *prev != doc.hash.as_str() => changes.modified.push(doc.path.clone()),
                    _ => {}
                }
            }
            for doc in &plan.docs {
                if !new_map.contains_key(doc.path.as_str()) {
                    changes.removed.push(doc.path.clone());
                }
            }
            if changes.is_empty() {
                return None;
            }
            let slug = plan.index.id.clone();
            plan.docs = disk_docs;
            if let Some(main) = plan.main_doc()
                && let Some(h1) = super::plan_title(&main.content)
            {
                plan.index.title = h1;
            }
            sync_doc_order(&mut plan.index.doc_order, &plan.docs);
            plan.index.updated_at = now_millis();
            let _ = self.inner.store.save_index(&plan.index);
            for path in &changes.modified {
                let content = plan.doc(path).map(|d| d.content.as_str());
                comments::reanchor_for_doc(&self.inner.store, &slug, path, content);
            }
            for path in &changes.removed {
                comments::reanchor_for_doc(&self.inner.store, &slug, path, None);
            }
            Some((slug, changes))
        };

        if let Some((slug, changes)) = detected {
            let docs = changes.all_paths();
            self.signal(PlanSignal::ExternalEdit { plan: slug.clone(), docs });
            return Some((slug, changes));
        }
        None
    }

    /// Checks disk against `agent_hashes` for the active plan and returns a one-time app note if
    /// the user edited, added, or removed files externally since the model last read/wrote them.
    pub fn take_external_edits_note(&self, active_slug: Option<&str>) -> Option<String> {
        // First refresh in-memory view from disk so UI and store match.
        let _ = self.sync_from_disk(active_slug);

        let guard = self.loaded();
        let plans = guard.as_deref()?;
        let plan = active_slug
            .and_then(|slug| plans.iter().find(|p| p.index.id == slug))
            .or_else(|| plans.last())?;

        let mut notified = lock(&self.inner.notified_external);
        let mut lines = Vec::new();
        let disk_set: HashSet<&str> = plan.docs.iter().map(|d| d.path.as_str()).collect();

        for doc in &plan.docs {
            let key = (plan.index.id.clone(), doc.path.clone());
            match plan.index.agent_hashes.get(&doc.path) {
                Some(known) if known == &doc.hash => {
                    notified.remove(&key);
                }
                Some(_) => {
                    if notified.get(&key).map(String::as_str) != Some(doc.hash.as_str()) {
                        notified.insert(key, doc.hash.clone());
                        lines.push(format!("- Modified externally: `{}`", doc.path));
                    }
                }
                None => {
                    if notified.get(&key).map(String::as_str) != Some(doc.hash.as_str()) {
                        notified.insert(key, doc.hash.clone());
                        lines.push(format!("- Added externally: `{}`", doc.path));
                    }
                }
            }
        }
        for known_path in plan.index.agent_hashes.keys() {
            if !disk_set.contains(known_path.as_str()) {
                let key = (plan.index.id.clone(), known_path.clone());
                if notified.get(&key).map(String::as_str) != Some("<deleted>") {
                    notified.insert(key, "<deleted>".to_string());
                    lines.push(format!("- Removed externally: `{known_path}`"));
                }
            }
        }
        if lines.is_empty() {
            return None;
        }
        Some(format!(
            "[WACKCODE PLAN EXTERNAL EDITS]\nThe user edited files in plan “{}” (plan: \"{}\") on disk since your last turn:\n{}\nCall `read_plan` on each modified or added document before editing it so you preserve their changes and treat their edits as input.",
            plan.index.title,
            plan.index.id,
            lines.join("\n")
        ))
    }

    // ── Inline comments ──────────────────────────────────────────────

    pub fn comments(&self, plan: &str) -> Vec<PlanComment> {
        comments::load(&self.inner.store, plan)
    }

    pub fn add_comment(&self, plan: &str, anchor: CommentAnchor, body: &str) -> Result<PlanComment, String> {
        let comment = comments::add(&self.inner.store, plan, anchor, body)?;
        self.signal(PlanSignal::CommentsChanged { plan: plan.to_string() });
        Ok(comment)
    }

    pub fn edit_comment(&self, plan: &str, id: &str, body: Option<&str>) -> Result<(), String> {
        comments::edit(&self.inner.store, plan, id, body)?;
        self.signal(PlanSignal::CommentsChanged { plan: plan.to_string() });
        Ok(())
    }

    /// All drafted (unsent) comments across every plan folder in this chat: `(plan_slug, comment)`.
    pub fn drafts(&self) -> Vec<(String, PlanComment)> {
        let ids: Vec<String> = self.list().into_iter().map(|p| p.index.id).collect();
        let mut out = Vec::new();
        for id in ids {
            for comment in comments::load(&self.inner.store, &id) {
                if comment.state == CommentState::Draft {
                    out.push((id.clone(), comment));
                }
            }
        }
        out
    }

    pub fn draft_count(&self) -> usize {
        self.drafts().len()
    }

    /// Arms every draft comment on every plan folder as `Sent` + `untold = true` right as the user
    /// sends a message.
    pub fn arm_drafts(&self) -> Vec<(String, PlanComment)> {
        let ids: Vec<String> = self.list().into_iter().map(|p| p.index.id).collect();
        let mut armed = Vec::new();
        let mut touched = Vec::new();
        for id in ids {
            if let Ok(list) = comments::arm_drafts(&self.inner.store, &id)
                && !list.is_empty()
            {
                touched.push(id.clone());
                armed.extend(list.into_iter().map(|c| (id.clone(), c)));
            }
        }
        for id in touched {
            self.signal(PlanSignal::CommentsChanged { plan: id });
        }
        armed
    }

    /// Returns armed untold comments grouped by plan `(plan_title, plan_slug, comments)` and clears
    /// their `untold` flags.
    pub fn take_untold_comments(&self) -> Vec<(String, String, Vec<PlanComment>)> {
        let list = self.list();
        let mut out = Vec::new();
        for plan in list {
            if let Ok(told) = comments::take_untold(&self.inner.store, &plan.index.id)
                && !told.is_empty()
            {
                out.push((plan.index.title, plan.index.id, told));
            }
        }
        out
    }

    // ── Rewind snapshots ─────────────────────────────────────────────

    pub fn snapshot(&self) -> Result<String, String> {
        let plans = self.list();
        self.inner.store.snapshot(&plans)
    }

    pub fn changed_since(&self, snapshot_id: &str) -> bool {
        let plans = self.list();
        self.inner.store.snapshot_id(&plans).is_ok_and(|current| current != snapshot_id)
    }

    pub fn restore(&self, snapshot_id: &str) -> Result<(), String> {
        let restored = self.inner.store.restore_snapshot(snapshot_id)?;
        *lock(&self.inner.plans) = Some(restored);
        lock(&self.inner.notified_external).clear();
        self.signal(PlanSignal::Reloaded);
        Ok(())
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

// ── 3-tier surgical text replacement (exact → trailing whitespace → typographic) ─────────

struct AppliedEdit {
    content: String,
    added_lines: usize,
    removed_lines: usize,
    diff_preview: String,
}

fn apply_text_edits(original: &str, edits: &[TextEdit]) -> Result<AppliedEdit, String> {
    let text = original.replace("\r\n", "\n");
    let mut spans: Vec<(usize, usize, String, usize)> = Vec::with_capacity(edits.len());
    for (idx, edit) in edits.iter().enumerate() {
        let num = idx + 1;
        let old = edit.old_text.replace("\r\n", "\n");
        if old.is_empty() {
            return Err(format!("Edit {num} has an empty old_text. Use plan_write to replace or create a document."));
        }
        let (start, end) = find_unique_span(&text, &old, num)?;
        spans.push((start, end, edit.new_text.replace("\r\n", "\n"), num));
    }
    spans.sort_by_key(|span| span.0);
    for pair in spans.windows(2) {
        if pair[1].0 < pair[0].1 {
            return Err(format!("Edits {} and {} overlap. Merge them into one.", pair[0].3, pair[1].3));
        }
    }

    let mut result = String::with_capacity(text.len());
    let mut added_lines = 0usize;
    let mut removed_lines = 0usize;
    let mut previews = Vec::new();
    let mut cursor = 0usize;
    for (start, end, new, _) in &spans {
        result.push_str(&text[cursor..*start]);
        let removed = &text[*start..*end];
        let old_count = count_lines(removed);
        let new_count = count_lines(new);
        removed_lines += old_count;
        added_lines += new_count;
        let line_no = text[..*start].bytes().filter(|b| *b == b'\n').count() + 1;
        previews.push(format_hunk_preview(line_no, removed, new));
        result.push_str(new);
        cursor = *end;
    }
    result.push_str(&text[cursor..]);
    if result == text {
        return Err("The edits change nothing: each new_text matches its old_text.".to_string());
    }
    if !result.ends_with('\n') {
        result.push('\n');
    }
    Ok(AppliedEdit {
        content: result,
        added_lines,
        removed_lines,
        diff_preview: previews.join("\n"),
    })
}

fn count_lines(text: &str) -> usize {
    if text.is_empty() { 0 } else { text.lines().count().max(1) }
}

fn format_hunk_preview(line_no: usize, removed: &str, added: &str) -> String {
    let mut out = vec![format!("@@ line {line_no} @@")];
    for line in removed.lines().take(6) {
        out.push(format!("- {line}"));
    }
    if removed.lines().count() > 6 {
        out.push("  …".to_string());
    }
    for line in added.lines().take(6) {
        out.push(format!("+ {line}"));
    }
    if added.lines().count() > 6 {
        out.push("  …".to_string());
    }
    out.join("\n")
}

/// 3-tier unique match: exact → trailing horizontal whitespace stripped → typographic punctuation.
fn find_unique_span(text: &str, needle: &str, number: usize) -> Result<(usize, usize), String> {
    // Tier 1: exact match.
    let exact: Vec<(usize, &str)> = text.match_indices(needle).collect();
    if exact.len() == 1 {
        let start = exact[0].0;
        return Ok((start, start + needle.len()));
    }
    if exact.len() > 1 {
        return Err(format!(
            "Edit {number} matched {} times. Include more surrounding lines to make old_text unique.",
            exact.len()
        ));
    }

    // Tier 2: line-by-line match ignoring trailing spaces/tabs.
    if let Some(span) = find_line_normalized(text, needle, strip_trailing_ws)? {
        return Ok(span);
    }
    // Tier 3: line-by-line match normalizing typographic quotes, dashes, and NBSP.
    if let Some(span) = find_line_normalized(text, needle, normalize_typographic)? {
        return Ok(span);
    }
    Err(format!("Edit {number} could not find old_text in the document. Call read_plan to verify the current text."))
}

fn strip_trailing_ws(line: &str) -> String {
    line.trim_end_matches([' ', '\t']).to_string()
}

fn normalize_typographic(line: &str) -> String {
    line.trim_end_matches([' ', '\t'])
        .chars()
        .map(|ch| match ch {
            '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
            '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
            '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}' | '\u{2212}' => '-',
            '\u{00A0}' | '\u{202F}' | '\u{2007}' => ' ',
            other => other,
        })
        .collect()
}

fn find_line_normalized(text: &str, needle: &str, norm: fn(&str) -> String) -> Result<Option<(usize, usize)>, String> {
    // Build byte ranges of each line (without trailing '\n').
    let mut lines: Vec<(usize, usize, String)> = Vec::new();
    let mut start = 0usize;
    for segment in text.split('\n') {
        let end = start + segment.len();
        lines.push((start, end, norm(segment)));
        start = end + 1;
    }
    let needle_lines: Vec<String> = needle.split('\n').map(norm).collect();
    if needle_lines.is_empty() || needle_lines.len() > lines.len() {
        return Ok(None);
    }
    let mut matches = Vec::new();
    for i in 0..=lines.len() - needle_lines.len() {
        let all_match = (0..needle_lines.len()).all(|j| lines[i + j].2 == needle_lines[j]);
        if all_match {
            let span_start = lines[i].0;
            let span_end = lines[i + needle_lines.len() - 1].1;
            matches.push((span_start, span_end));
        }
    }
    match matches.len() {
        0 => Ok(None),
        1 => Ok(Some(matches[0])),
        n => Err(format!("Matched {n} times after whitespace/punctuation normalization. Include more context.")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_edit_read_and_external_edit_guard() {
        let tmp = tempfile::tempdir().unwrap();
        let plans = Plans::new(tmp.path());

        let created = plans
            .write_doc(None, None, Some("Plan Mode 2.0"), "# Plan Mode 2.0\n\n## Scope\n- Living brief\n", false, &[])
            .unwrap();
        assert!(created.created_plan);
        assert_eq!(created.plan_id, "plan-mode-2-0");
        assert_eq!(created.doc, MAIN_DOC);

        // Add supporting doc.
        let sup = plans
            .write_doc(Some(&created.plan_id), Some("research.md"), None, "# Research\n\nFound existing Canvas store.\n", false, &[])
            .unwrap();
        assert!(!sup.created_plan);
        assert!(sup.created_doc);

        // Surgical edit on PLAN.md.
        let edited = plans
            .edit_doc(
                Some(&created.plan_id),
                None,
                &[TextEdit { old_text: "- Living brief".into(), new_text: "- Living brief\n- Supporting docs".into() }],
                None,
                false,
                &[],
            )
            .unwrap();
        assert_eq!(edited.changes, 1);
        assert!(plans.get(&created.plan_id).unwrap().main_doc().unwrap().content.contains("Supporting docs"));

        // External edit on disk triggers conflict guard until read_doc syncs it.
        let disk_path = plans.plan_dir(&created.plan_id).join(MAIN_DOC);
        std::fs::write(&disk_path, "# Plan Mode 2.0\n\n## Scope\n- Living brief\n- User manual edit\n").unwrap();

        let note = plans.take_external_edits_note(Some(&created.plan_id)).unwrap();
        assert!(note.contains("Modified externally: `PLAN.md`"));
        assert!(plans.take_external_edits_note(Some(&created.plan_id)).is_none(), "not repeated once noted");

        let blocked = plans
            .edit_doc(
                Some(&created.plan_id),
                None,
                &[TextEdit { old_text: "- Living brief".into(), new_text: "- Overwritten".into() }],
                None,
                false,
                &[],
            )
            .unwrap_err();
        assert!(blocked.contains("edited externally"));

        // Reading syncs agent_hashes, allowing edit again.
        let read = plans.read_doc(Some(&created.plan_id), None).unwrap().unwrap();
        assert!(read.contains("User manual edit"));
        assert!(read.contains("research.md"));

        plans
            .edit_doc(
                Some(&created.plan_id),
                None,
                &[TextEdit { old_text: "- User manual edit".into(), new_text: "- User manual edit (kept)".into() }],
                None,
                false,
                &[],
            )
            .unwrap();
        assert!(plans.get(&created.plan_id).unwrap().main_doc().unwrap().content.contains("(kept)"));
    }

    #[test]
    fn snapshots_restore_draft_comments_and_docs_on_rewind() {
        let tmp = tempfile::tempdir().unwrap();
        let plans = Plans::new(tmp.path());
        let created = plans.write_doc(None, None, Some("Cache"), "# Cache\n\nStep 1\n", false, &[]).unwrap();
        plans
            .add_comment(
                &created.plan_id,
                CommentAnchor { doc: MAIN_DOC.into(), section: Some("Cache".into()), block_index: 1, excerpt: "Step 1".into() },
                "Use LRU.",
            )
            .unwrap();

        // Snapshot before arm_drafts (mirrors AppState::run).
        let snap = plans.snapshot().unwrap();
        assert_eq!(plans.arm_drafts().len(), 1);
        assert_eq!(plans.draft_count(), 0);
        plans
            .edit_doc(
                Some(&created.plan_id),
                None,
                &[TextEdit { old_text: "Step 1".into(), new_text: "Step 1 (LRU)".into() }],
                None,
                false,
                &[ResolveInput { id: "p1".into(), reply: Some("Switched to LRU.".into()) }],
            )
            .unwrap();
        assert!(plans.changed_since(&snap));

        plans.restore(&snap).unwrap();
        assert_eq!(plans.draft_count(), 1, "comment returns as an editable draft");
        assert_eq!(plans.get(&created.plan_id).unwrap().main_doc().unwrap().content.trim(), "# Cache\n\nStep 1");
    }
}
