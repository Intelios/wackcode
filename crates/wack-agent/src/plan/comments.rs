//! Inline user comments pinned to sections/blocks of a living plan document.
//!
//! Modeled directly on `wack-canvas`'s comment lifecycle:
//! - Persisted atomically in `<slug>/comments.json` with monotonic ids (`p1`, `p2`, ...).
//! - A new comment is a `Draft` until the user sends a message (`arm_drafts`), which marks it
//!   `Sent` and `untold = true`.
//! - `Plan::notes` consumes `take_untold` once and injects an app note naming each comment's id,
//!   doc, section, excerpt, and user text so the model incorporates and resolves them via
//!   `resolve_comments` on `plan_edit` / `plan_write`.
//! - Rewinding restores `comments.json` from the pre-send snapshot so armed comments come back as
//!   editable drafts in the composer.

use serde::{Deserialize, Serialize};

use super::store::{COMMENTS_FILE, PlanStore, write_atomic};

pub const MAX_COMMENT_CHARS: usize = 2_000;
pub const MAX_COMMENTS_PER_PLAN: usize = 200;
pub const MAX_EXCERPT_CHARS: usize = 160;
pub const MAX_REPLY_CHARS: usize = 600;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommentState {
    #[default]
    Draft,
    Sent,
    Resolved,
}

/// Where in a plan document a comment is pinned.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommentAnchor {
    /// Relative path inside the plan folder (e.g. `"PLAN.md"`, `"research.md"`).
    pub doc: String,
    /// Nearest enclosing Markdown heading text, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
    /// 0-based top-level Markdown block index when pinned.
    pub block_index: usize,
    /// Plain-text excerpt of the anchored block (capped at [`MAX_EXCERPT_CHARS`]).
    #[serde(default)]
    pub excerpt: String,
}

impl CommentAnchor {
    pub fn describe(&self) -> String {
        let section = match &self.section {
            Some(sec) if !sec.trim().is_empty() => format!(" § \"{}\"", sec.trim()),
            _ => String::new(),
        };
        let excerpt = self.excerpt.trim();
        if excerpt.is_empty() {
            format!("{}{section}", self.doc)
        } else {
            format!("{}{section} — \"{}\"", self.doc, excerpt)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanComment {
    pub id: String,
    pub anchor: CommentAnchor,
    pub body: String,
    #[serde(default)]
    pub state: CommentState,
    /// Optional concise reply recorded by the agent when resolving the comment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
    /// True when the anchored text/section can no longer be found after a document edit.
    #[serde(default)]
    pub detached: bool,
    /// Sent with a message whose app note has not been written to the session yet.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub untold: bool,
}

/// One comment resolution submitted by the agent on `plan_edit` or `plan_write`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolveInput {
    pub id: String,
    pub reply: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct Saved {
    next: u32,
    comments: Vec<PlanComment>,
}

fn read(store: &PlanStore, plan: &str) -> Saved {
    let Ok(bytes) = std::fs::read(store.dir(plan).join(COMMENTS_FILE)) else {
        return Saved::default();
    };
    serde_json::from_slice::<Saved>(&bytes).unwrap_or_default()
}

fn write(store: &PlanStore, plan: &str, saved: &Saved) -> Result<(), String> {
    let dir = store.dir(plan);
    if !dir.exists() {
        return Err("That plan folder no longer exists.".to_string());
    }
    let bytes = serde_json::to_vec_pretty(saved).map_err(|_| "Could not save plan comments.".to_string())?;
    write_atomic(&dir.join(COMMENTS_FILE), &bytes)
}

fn change<T>(store: &PlanStore, plan: &str, f: impl FnOnce(&mut Vec<PlanComment>) -> Result<(T, bool), String>) -> Result<T, String> {
    let mut saved = read(store, plan);
    let (out, changed) = f(&mut saved.comments)?;
    if changed {
        write(store, plan, &saved)?;
    }
    Ok(out)
}

pub fn load(store: &PlanStore, plan: &str) -> Vec<PlanComment> {
    read(store, plan).comments
}

/// Sent comments awaiting the agent's attention.
pub fn waiting(store: &PlanStore, plan: &str) -> Vec<PlanComment> {
    load(store, plan).into_iter().filter(|c| c.state == CommentState::Sent).collect()
}

/// Adds a new draft comment on `plan`, returning it with its fresh monotonic id (`p1`, `p2`, ...).
pub fn add(store: &PlanStore, plan: &str, mut anchor: CommentAnchor, body: &str) -> Result<PlanComment, String> {
    let body = body.trim();
    if body.is_empty() {
        return Err("Write a comment before saving.".to_string());
    }
    if body.chars().count() > MAX_COMMENT_CHARS {
        return Err(format!("Comments can be at most {MAX_COMMENT_CHARS} characters."));
    }
    anchor.excerpt = truncate_excerpt(&anchor.excerpt);
    let mut saved = read(store, plan);
    if saved.comments.len() >= MAX_COMMENTS_PER_PLAN {
        saved.comments.retain(|c| c.state != CommentState::Resolved);
        if saved.comments.len() >= MAX_COMMENTS_PER_PLAN {
            return Err("This plan has too many open comments. Resolve or delete some first.".to_string());
        }
    }
    let used = saved.comments.iter().filter_map(|c| c.id.strip_prefix('p')?.parse::<u32>().ok()).max().unwrap_or(0);
    let next = saved.next.max(used + 1).max(1);
    saved.next = next + 1;
    let comment = PlanComment {
        id: format!("p{next}"),
        anchor,
        body: body.to_string(),
        state: CommentState::Draft,
        reply: None,
        detached: false,
        untold: false,
    };
    saved.comments.push(comment.clone());
    write(store, plan, &saved)?;
    Ok(comment)
}

/// Edits a comment's body (`Some`) or deletes it (`None`).
pub fn edit(store: &PlanStore, plan: &str, id: &str, body: Option<&str>) -> Result<(), String> {
    change(store, plan, |comments| {
        match body.map(str::trim) {
            Some("") => return Err("Write a comment before saving.".to_string()),
            Some(text) if text.chars().count() > MAX_COMMENT_CHARS => {
                return Err(format!("Comments can be at most {MAX_COMMENT_CHARS} characters."));
            }
            Some(text) => {
                let comment = comments.iter_mut().find(|c| c.id == id).ok_or("That comment no longer exists.")?;
                if comment.state != CommentState::Draft {
                    return Err("Sent comments cannot be edited.".to_string());
                }
                comment.body = text.to_string();
            }
            None => comments.retain(|c| c.id != id),
        }
        Ok(((), true))
    })
}

/// Marks all draft comments on `plan` as `Sent` + `untold = true` when the user sends a message.
pub fn arm_drafts(store: &PlanStore, plan: &str) -> Result<Vec<PlanComment>, String> {
    change(store, plan, |comments| {
        let mut armed = Vec::new();
        for comment in comments.iter_mut().filter(|c| c.state == CommentState::Draft) {
            comment.state = CommentState::Sent;
            comment.untold = true;
            armed.push(comment.clone());
        }
        let changed = !armed.is_empty();
        Ok((armed, changed))
    })
}

/// Returns sent comments whose app note hasn't been written yet and clears `untold`.
pub fn take_untold(store: &PlanStore, plan: &str) -> Result<Vec<PlanComment>, String> {
    change(store, plan, |comments| {
        let mut told = Vec::new();
        for comment in comments.iter_mut().filter(|c| c.untold) {
            comment.untold = false;
            if comment.state == CommentState::Sent {
                told.push(comment.clone());
            }
        }
        let changed = !told.is_empty();
        Ok((told, changed))
    })
}

/// Resolves sent comments named in `resolutions`, recording any concise reply. Never resolves drafts.
pub fn resolve(store: &PlanStore, plan: &str, resolutions: &[ResolveInput]) -> Result<Vec<String>, String> {
    if resolutions.is_empty() {
        return Ok(Vec::new());
    }
    change(store, plan, |comments| {
        let mut resolved = Vec::new();
        for item in resolutions {
            if let Some(comment) = comments.iter_mut().find(|c| c.id == item.id && c.state == CommentState::Sent) {
                comment.state = CommentState::Resolved;
                comment.untold = false;
                comment.reply = item
                    .reply
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| truncate_chars(s, MAX_REPLY_CHARS));
                resolved.push(comment.id.clone());
            }
        }
        let changed = !resolved.is_empty();
        Ok((resolved, changed))
    })
}

/// Updates `detached` flags on comments targeting `doc` based on whether their anchored excerpt or
/// section heading is still present in `markdown`.
pub fn reanchor_for_doc(store: &PlanStore, plan: &str, doc: &str, markdown: Option<&str>) {
    let normalized = markdown.map(normalize_for_match);
    let _ = change(store, plan, |comments| {
        let mut changed = false;
        for comment in comments.iter_mut().filter(|c| c.anchor.doc == doc && c.state != CommentState::Resolved) {
            let still_found = match &normalized {
                None => false,
                Some(haystack) => {
                    let excerpt_match = {
                        let needle = normalize_for_match(&comment.anchor.excerpt);
                        let key: String = needle.chars().take(48).collect();
                        !key.is_empty() && haystack.contains(&key)
                    };
                    let section_match = comment.anchor.section.as_deref().is_some_and(|sec| {
                        let key = normalize_for_match(sec);
                        !key.is_empty() && haystack.contains(&key)
                    });
                    excerpt_match || section_match
                }
            };
            let detached = !still_found;
            if comment.detached != detached {
                comment.detached = detached;
                changed = true;
            }
        }
        Ok(((), changed))
    });
}

/// Formats armed plan comments as an app note injected before the user's message.
pub fn format_note(plan_title: &str, plan_slug: &str, comments: &[PlanComment]) -> String {
    let mut lines = vec![format!(
        "[WACKCODE PLAN COMMENTS]\nThe user left inline comments on the plan “{plan_title}” (plan: \"{plan_slug}\"). Address each comment — update the affected document or reply in chat — and resolve handled comments via `resolve_comments` on `plan_edit` or `plan_write` (include a short `reply` when helpful; leave a comment open if it conflicts with chat and needs clarification):"
    )];
    for comment in comments {
        lines.push(format!("- [{}] ({}): {}", comment.id, comment.anchor.describe(), comment.body));
    }
    lines.join("\n")
}

fn truncate_excerpt(text: &str) -> String {
    let collapsed: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&collapsed, MAX_EXCERPT_CHARS)
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let short: String = text.chars().take(max.saturating_sub(1)).collect();
    format!("{}…", short.trim_end())
}

fn normalize_for_match(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut space = false;
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
            space = false;
        } else if !space && !out.is_empty() {
            out.push(' ');
            space = true;
        }
    }
    out.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::store::{MAIN_DOC, PlanDocFile, PlanFolder, PlanIndex, PlanStatus, sha256_hex};
    use std::collections::BTreeMap;

    fn setup() -> (tempfile::TempDir, PlanStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = PlanStore::new(dir.path());
        let plan = PlanFolder {
            index: PlanIndex {
                id: "my-plan".into(),
                title: "My Plan".into(),
                status: PlanStatus::Drafting,
                created_at: 1,
                updated_at: 1,
                doc_order: vec![MAIN_DOC.into()],
                agent_hashes: BTreeMap::new(),
            },
            docs: vec![PlanDocFile {
                path: MAIN_DOC.into(),
                content: "# My Plan\n\n## Storage\nKeep named folders under v3/plans.".into(),
                hash: sha256_hex(b"# My Plan\n\n## Storage\nKeep named folders under v3/plans."),
            }],
        };
        store.save_plan(&plan, &[MAIN_DOC.into()], &[]).unwrap();
        (dir, store)
    }

    #[test]
    fn draft_arm_tell_and_resolve_lifecycle() {
        let (_dir, store) = setup();
        let anchor = CommentAnchor {
            doc: MAIN_DOC.into(),
            section: Some("Storage".into()),
            block_index: 2,
            excerpt: "Keep named folders under v3/plans.".into(),
        };
        let c1 = add(&store, "my-plan", anchor.clone(), "Also snapshot on rewind.").unwrap();
        assert_eq!(c1.id, "p1");
        assert_eq!(c1.state, CommentState::Draft);

        // Drafts cannot be resolved by the agent before the user sends them.
        assert!(resolve(&store, "my-plan", &[ResolveInput { id: "p1".into(), reply: None }]).unwrap().is_empty());
        assert!(take_untold(&store, "my-plan").unwrap().is_empty());

        edit(&store, "my-plan", "p1", Some("Snapshot on rewind too.")).unwrap();
        let armed = arm_drafts(&store, "my-plan").unwrap();
        assert_eq!(armed.len(), 1);
        assert_eq!(armed[0].body, "Snapshot on rewind too.");
        assert!(edit(&store, "my-plan", "p1", Some("too late")).is_err());

        let told = take_untold(&store, "my-plan").unwrap();
        assert_eq!(told.len(), 1);
        assert!(take_untold(&store, "my-plan").unwrap().is_empty(), "told once only");

        let note = format_note("My Plan", "my-plan", &told);
        assert!(note.contains("[p1]") && note.contains("Storage") && note.contains("Snapshot on rewind too."));

        let resolved = resolve(
            &store,
            "my-plan",
            &[ResolveInput { id: "p1".into(), reply: Some("Added rewind snapshots to Storage.".into()) }],
        )
        .unwrap();
        assert_eq!(resolved, vec!["p1"]);
        let all = load(&store, "my-plan");
        assert_eq!(all[0].state, CommentState::Resolved);
        assert_eq!(all[0].reply.as_deref(), Some("Added rewind snapshots to Storage."));
    }

    #[test]
    fn reanchor_detaches_when_text_and_section_disappear() {
        let (_dir, store) = setup();
        let anchor = CommentAnchor {
            doc: MAIN_DOC.into(),
            section: Some("Storage".into()),
            block_index: 2,
            excerpt: "Keep named folders under v3/plans.".into(),
        };
        add(&store, "my-plan", anchor, "Clarify permissions.").unwrap();

        reanchor_for_doc(&store, "my-plan", MAIN_DOC, Some("# My Plan\n\n## Storage\nKeep named folders under v3/plans with 0700."));
        assert!(!load(&store, "my-plan")[0].detached);

        reanchor_for_doc(&store, "my-plan", MAIN_DOC, Some("# My Plan\n\n## Completely Different\nUnrelated prose."));
        assert!(load(&store, "my-plan")[0].detached);
    }
}
