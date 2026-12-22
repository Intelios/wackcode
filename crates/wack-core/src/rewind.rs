//! Taking a chat back to just before one of the user's messages: what rewinding does, and what
//! editing and retrying a message do before they send it again.
//!
//! The conversation goes back by one line in the chat's file (`wack_agent::session::rewind`);
//! the chat's canvases always go back with it from their content-addressed snapshot; the project
//! files go back only when the user chooses, from the snapshot taken before that message
//! (`checkpoints`), and only the files they ticked. A rewind remembers how to undo both files and
//! canvases, so undoing the rewind puts everything back.
//!
//! Every call is blocking (it reads the chat's file and runs Git): call it off the UI thread,
//! and only while no run holds the chat's file.

use std::path::Path;

use wack_agent::{FilesUndo, plan::Plans};
use wack_canvas::Canvases;

use crate::checkpoints::{Change, Checkpoints};

/// What rewinding to before a message would find.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Preview {
    /// The file snapshot taken just before the message, when there is one: none for a message
    /// sent while the agent worked, or where no snapshot could be taken.
    pub checkpoint: Option<String>,
    /// The files that changed since it, which the rewind can put back.
    pub changes: Vec<Change>,
    /// Why the files can't be compared with the snapshot, when they can't.
    pub problem: Option<String>,
    /// The canvas snapshot taken just before the message, when there is one.
    pub canvas_checkpoint: Option<String>,
    /// True when the chat's canvases differ from `canvas_checkpoint` and will roll back.
    pub canvas_changed: bool,
    /// The living-plan snapshot taken just before the message, when there is one.
    pub plan_checkpoint: Option<String>,
    /// True when the chat's living plans differ from `plan_checkpoint` and will roll back.
    pub plan_changed: bool,
}

/// The files a rewind, or undoing one, put back and left alone.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Files {
    pub restored: Vec<String>,
    pub skipped: Vec<String>,
}

/// What rewinding the chat in `session` to before the user's `prompt`-th message (from 0) would
/// find in `cwd`, in `canvases`, and in `plans`.
pub fn preview(
    session: &Path,
    prompt: usize,
    store: &Checkpoints,
    cwd: &Path,
    canvases: Option<&Canvases>,
    plans: Option<&Plans>,
) -> Result<Preview, String> {
    let Some(cp) = wack_agent::prompt_checkpoint(session, prompt)? else {
        return Ok(Preview::default());
    };
    let (changes, problem) = match cp.tree.as_deref() {
        Some(tree) => match store.changes(cwd, tree) {
            Ok(changes) => (changes, None),
            Err(problem) => (Vec::new(), Some(problem)),
        },
        None => (Vec::new(), None),
    };
    let canvas_changed = cp.canvas.as_deref().zip(canvases).is_some_and(|(snap, canvases)| canvases.changed_since(snap));
    let plan_changed = cp.plan.as_deref().zip(plans).is_some_and(|(snap, plans)| plans.changed_since(snap));
    Ok(Preview {
        checkpoint: cp.tree,
        changes,
        problem,
        canvas_checkpoint: cp.canvas,
        canvas_changed,
        plan_checkpoint: cp.plan,
        plan_changed,
    })
}

/// Files to put back with a rewind: `paths` of them, as they stood at `checkpoint`.
pub struct Restore<'a> {
    pub store: &'a Checkpoints,
    pub cwd: &'a Path,
    pub checkpoint: &'a str,
    pub paths: &'a [String],
}

/// Takes the chat in `session` back to just before the user's `prompt`-th message (from 0),
/// restoring its canvases and living plans in lockstep and putting back the files `restore` names
/// first. When the conversation can't go back, files, canvases, and plans are put back as they
/// were and the error says why.
pub fn rewind(
    session: &Path,
    prompt: usize,
    restore: Option<Restore>,
    canvases: Option<&Canvases>,
    plans: Option<&Plans>,
) -> Result<Files, String> {
    let cp = wack_agent::prompt_checkpoint(session, prompt)?;
    let target_canvas = cp.as_ref().and_then(|cp| cp.canvas.clone());
    let target_plan = cp.as_ref().and_then(|cp| cp.plan.clone());
    let canvas_undo = if let (Some(target), Some(canvases)) = (target_canvas.as_deref(), canvases) {
        let before = canvases.snapshot()?;
        if before != target {
            canvases.restore(target)?;
            Some(before)
        } else {
            None
        }
    } else {
        None
    };
    let plan_undo = if let (Some(target), Some(plans)) = (target_plan.as_deref(), plans) {
        let before = match plans.snapshot() {
            Ok(snap) => snap,
            Err(error) => {
                if let (Some(prev), Some(canvases)) = (canvas_undo.as_deref(), canvases) {
                    let _ = canvases.restore(prev);
                }
                return Err(error);
            }
        };
        if before != target {
            if let Err(error) = plans.restore(target) {
                if let (Some(prev), Some(canvases)) = (canvas_undo.as_deref(), canvases) {
                    let _ = canvases.restore(prev);
                }
                return Err(error);
            }
            Some(before)
        } else {
            None
        }
    } else {
        None
    };
    let rollback = |canvas_undo: &Option<String>, plan_undo: &Option<String>| {
        if let (Some(before), Some(canvases)) = (canvas_undo.as_deref(), canvases) {
            let _ = canvases.restore(before);
        }
        if let (Some(before), Some(plans)) = (plan_undo.as_deref(), plans) {
            let _ = plans.restore(before);
        }
    };
    let Some(restore) = restore.filter(|restore| !restore.paths.is_empty()) else {
        if let Err(message) = wack_agent::rewind(session, prompt, None, canvas_undo.clone(), plan_undo.clone()) {
            rollback(&canvas_undo, &plan_undo);
            return Err(message);
        }
        return Ok(Files::default());
    };
    let restored = match restore.store.restore(restore.cwd, restore.checkpoint, Some(restore.paths)) {
        Ok(restored) => restored,
        Err(message) => {
            rollback(&canvas_undo, &plan_undo);
            return Err(message);
        }
    };
    let files_undo = (!restored.restored.is_empty()).then(|| FilesUndo { tree: restored.undo.clone(), paths: restored.restored.clone() });
    if let Err(message) = wack_agent::rewind(session, prompt, files_undo, canvas_undo.clone(), plan_undo.clone()) {
        let _ = restore.store.restore(restore.cwd, &restored.undo, Some(&restored.restored));
        rollback(&canvas_undo, &plan_undo);
        return Err(message);
    }
    Ok(Files { restored: restored.restored, skipped: restored.skipped })
}

/// Undoes the chat's last rewind while nothing has been written since: the conversation comes
/// back, and so do any files, canvases, and living plans it put back.
pub fn undo(
    session: &Path,
    store: &Checkpoints,
    cwd: &Path,
    canvases: Option<&Canvases>,
    plans: Option<&Plans>,
) -> Result<Files, String> {
    let undo = wack_agent::unrewind(session)?;
    let mut extra_error = None;
    if let (Some(snapshot), Some(canvases)) = (undo.canvas.as_deref(), canvases)
        && let Err(error) = canvases.restore(snapshot)
    {
        extra_error = Some(error);
    }
    if let (Some(snapshot), Some(plans)) = (undo.plan.as_deref(), plans)
        && let Err(error) = plans.restore(snapshot)
    {
        extra_error = extra_error.or(Some(error));
    }
    let files = match undo.files {
        Some(files) => {
            let restored = store.restore(cwd, &files.tree, Some(&files.paths))?;
            Files { restored: restored.restored, skipped: restored.skipped }
        }
        None => Files::default(),
    };
    if let Some(error) = extra_error {
        return Err(error);
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::json;
    use wack_agent::{Session, history};
    use wack_llm::{Block, Message, Role};

    use super::*;
    use crate::checkpoints::Action;

    fn reply(text: &str) -> Message {
        Message { role: Role::Assistant, content: vec![Block::Text { text: text.into() }] }
    }

    #[test]
    fn a_rewind_puts_back_the_files_ticked_and_its_undo_brings_them_back() {
        let folder = tempfile::tempdir().unwrap();
        let project = folder.path().join("project");
        let data = folder.path().join("data");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&data).unwrap();
        let store = Checkpoints::new(data.join("v3/checkpoints/chat"), data.clone());
        let path = data.join("v3/sessions/chat.jsonl");

        fs::write(project.join("app.rs"), "fn main() {}\n").unwrap();
        fs::write(project.join("notes.md"), "mine\n").unwrap();
        let mut session = Session::create(&path, &project).unwrap();
        session.checkpoint(Some(&store.snapshot(&project).unwrap()), None, None).unwrap();
        session.push(Message::user("add a feature"), None).unwrap();
        session.push(reply("done"), None).unwrap();
        drop(session);
        // The agent changed one file and added another; the user changed their notes.
        fs::write(project.join("app.rs"), "fn main() { feature(); }\n").unwrap();
        fs::write(project.join("feature.rs"), "fn feature() {}\n").unwrap();
        fs::write(project.join("notes.md"), "mine, edited\n").unwrap();

        let preview = preview(&path, 0, &store, &project, None, None).unwrap();
        let mut changes: Vec<(String, Action)> = preview.changes.iter().map(|change| (change.path.clone(), change.action)).collect();
        changes.sort();
        assert_eq!(changes, [("app.rs".into(), Action::Revert), ("feature.rs".into(), Action::Delete), ("notes.md".into(), Action::Revert)]);
        assert!(!preview.canvas_changed);
        assert!(!preview.plan_changed);

        // The user keeps their notes.
        let ticked = vec!["app.rs".to_string(), "feature.rs".to_string()];
        let checkpoint = preview.checkpoint.unwrap();
        let files = rewind(&path, 0, Some(Restore { store: &store, cwd: &project, checkpoint: &checkpoint, paths: &ticked }), None, None).unwrap();
        assert_eq!(files.restored, ticked);
        assert_eq!(fs::read_to_string(project.join("app.rs")).unwrap(), "fn main() {}\n");
        assert!(!project.join("feature.rs").exists());
        assert_eq!(fs::read_to_string(project.join("notes.md")).unwrap(), "mine, edited\n");
        assert!(matches!(history(&path).unwrap().last(), Some(wack_agent::HistoryEntry::Rewound { files: true, canvas: false, plan: false })));

        undo(&path, &store, &project, None, None).unwrap();
        assert_eq!(fs::read_to_string(project.join("app.rs")).unwrap(), "fn main() { feature(); }\n");
        assert_eq!(fs::read_to_string(project.join("feature.rs")).unwrap(), "fn feature() {}\n");
        assert_eq!(Session::open(&path).unwrap().messages().len(), 2);
    }

    #[test]
    fn a_rewind_keeps_canvases_and_drafts_in_lockstep_even_when_files_stay_put() {
        let folder = tempfile::tempdir().unwrap();
        let project = folder.path().join("project");
        let data = folder.path().join("data");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&data).unwrap();
        let store = Checkpoints::new(data.join("v3/checkpoints/chat"), data.clone());
        let canvases = Canvases::new(data.join("v3/canvases/chat"), None);
        let path = data.join("v3/sessions/chat.jsonl");

        let plans = Plans::new(data.join("v3/plans/chat"));
        let mut session = Session::create(&path, &project).unwrap();
        // Turn 1: starts with no canvases or plans.
        session.checkpoint(None, Some(&canvases.snapshot().unwrap()), Some(&plans.snapshot().unwrap())).unwrap();
        session.push(Message::user("draw directions"), None).unwrap();
        canvases
            .apply(&json!({ "title": "Home", "artboards": [{ "name": "Calm", "width": 800, "html": "<p>v1</p>" }] }))
            .unwrap();
        plans.write_doc(None, None, Some("Home"), "# Home\n\nv1\n", false, &[]).unwrap();
        session.push(reply("drawn"), None).unwrap();

        // User drafts comments before Turn 2; snapshots happen before arm_drafts().
        canvases.add_comment("home", "calm", 1, wack_canvas::comments::Anchor::default(), "Make it warmer").unwrap();
        plans
            .add_comment(
                "home",
                wack_agent::plan::CommentAnchor { doc: "PLAN.md".into(), section: None, block_index: 1, excerpt: "v1".into() },
                "Add fallback",
            )
            .unwrap();
        let before_t2 = canvases.snapshot().unwrap();
        let before_plan_t2 = plans.snapshot().unwrap();
        canvases.arm_drafts();
        plans.arm_drafts();
        session.checkpoint(None, Some(&before_t2), Some(&before_plan_t2)).unwrap();
        session.push(Message::user("revise"), None).unwrap();
        canvases
            .apply(&json!({ "canvas": "home", "artboards": [
                { "id": "calm", "html": "<p>v2</p>" },
                { "name": "Bold", "width": 800, "html": "<p>bold</p>" }
            ] }))
            .unwrap();
        plans.write_doc(Some("home"), None, None, "# Home\n\nv2\n", false, &[]).unwrap();
        session.push(reply("revised"), None).unwrap();
        drop(session);

        // Preview before Turn 2 shows canvases & plans changed even with no file changes.
        let p = preview(&path, 1, &store, &project, Some(&canvases), Some(&plans)).unwrap();
        assert!(p.canvas_changed);
        assert!(p.plan_changed);
        assert!(p.changes.is_empty());

        // Rewind to before Turn 2: canvases, plans, and draft comments go back.
        rewind(&path, 1, None, Some(&canvases), Some(&plans)).unwrap();
        let home = canvases.get("home").unwrap();
        assert_eq!(home.artboards.len(), 1);
        assert_eq!(home.artboards[0].html.as_deref(), Some("<p>v1</p>"));
        assert_eq!(canvases.draft_count(), 1, "comment returns as an editable draft");
        assert_eq!(plans.draft_count(), 1, "plan comment returns as an editable draft");
        assert_eq!(plans.get("home").unwrap().main_doc().unwrap().content.trim(), "# Home\n\nv1");
        assert!(matches!(history(&path).unwrap().last(), Some(wack_agent::HistoryEntry::Rewound { files: false, canvas: true, plan: true })));

        // Undo brings back artboard Bold, Calm v2, plan v2, and sent comments.
        undo(&path, &store, &project, Some(&canvases), Some(&plans)).unwrap();
        let home = canvases.get("home").unwrap();
        assert_eq!(home.artboards.len(), 2);
        assert_eq!(home.artboards[0].html.as_deref(), Some("<p>v2</p>"));
        assert_eq!(canvases.draft_count(), 0);
        assert_eq!(plans.draft_count(), 0);
        assert_eq!(plans.get("home").unwrap().main_doc().unwrap().content.trim(), "# Home\n\nv2");

        // Rewind all the way to before Turn 1: canvases and plans become empty again.
        rewind(&path, 0, None, Some(&canvases), Some(&plans)).unwrap();
        assert!(canvases.is_empty());
        assert!(plans.is_empty());
    }

    #[test]
    fn a_message_with_no_snapshot_rewinds_the_conversation_alone() {
        let folder = tempfile::tempdir().unwrap();
        let store = Checkpoints::new(folder.path().join("store"), folder.path().join("data"));
        let path = folder.path().join("chat.jsonl");
        let mut session = Session::create(&path, folder.path()).unwrap();
        session.push(Message::user("hello"), None).unwrap();
        drop(session);
        assert_eq!(preview(&path, 0, &store, folder.path(), None, None).unwrap(), Preview::default());
        assert_eq!(rewind(&path, 0, None, None, None).unwrap(), Files::default());
        assert!(Session::open(&path).unwrap().messages().is_empty());
        assert_eq!(undo(&path, &store, folder.path(), None, None).unwrap(), Files::default());
        assert_eq!(Session::open(&path).unwrap().messages().len(), 1);
        assert!(preview(&path, 3, &store, folder.path(), None, None).is_err());
    }
}
