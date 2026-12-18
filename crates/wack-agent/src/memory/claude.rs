//! Claude Code's memory note format, adapted onto the same operations [`store`] exposes, so a
//! memory shared with Claude reads and writes as one store.
//!
//! One note per kebab-case `.md` file in `~/.claude/projects/<encoded>/memory/`, with nested
//! YAML frontmatter:
//!
//! ```text
//! ---
//! name: feedback-keep-tests-green
//! description: "Run cargo test after protocol changes"
//! metadata:
//!   node_type: memory
//!   type: feedback
//!   originSessionId: 3f8a2c10-…
//!   modified: 2026-12-17T18:34:09.000Z
//! ---
//! Body markdown, with [[other-note]] wikilinks…
//! ```
//!
//! Unlike [`store`]'s generated index, `MEMORY.md` is a hand-maintained flat index of
//! `- [Title](name.md) — hook` lines. Coverage is not guaranteed, so titles fall back to the
//! filename; lines for notes a write does not touch are preserved byte-for-byte.
//!
//! Claude writes these files with ordinary file tools, even mid-session, so every write is
//! atomic ([`store::write_atomic`]) and an update re-reads the file it replaces: unowned
//! frontmatter keys, `node_type`, `originSessionId` and unknown `metadata` entries survive
//! verbatim, since the text on disk may be newer than whatever the run scanned.

use std::{fs, path::Path};

use crate::skills::frontmatter::{self, Fields, Value};
use crate::memory::store::{self, Draft, Kind, Note};

/// `MEMORY.md`: the flat index Claude keeps by hand.
pub const INDEX_FILE: &str = "MEMORY.md";
/// The longest a hook in a MEMORY.md line runs before truncation, keeping the index small
/// enough for Claude's session-start read.
const HOOK_MAX_CHARS: usize = 140;

/// Why a note may never be called `memory` (or any casing of it): on case-insensitive APFS
/// `memory.md` IS `MEMORY.md`, so writing it would overwrite the index itself.
pub const RESERVED_ERROR: &str = "The name memory is reserved: memory.md is MEMORY.md on this disk.";

fn is_reserved(name: &str) -> bool {
    name.eq_ignore_ascii_case("memory")
}

/// The gate every EXISTING Claude note is addressed through: filesystem safety only. Claude
/// imposes no length or case rules on filenames, so a real note can be long or capitalized and
/// must still scan, recall and update. New notes WackCode writes are held to
/// [`store::is_note_name`] instead.
pub fn is_safe_name(name: &str) -> bool {
    // A leading dot covers ".", ".." and dotfiles; what remains dangerous is a separator.
    !name.is_empty() && !name.starts_with('.') && !name.contains(['/', '\\']) && !is_reserved(name)
}

/// A MEMORY.md line's parts when it links a note file: its target name without `.md`, the
/// link label and the hook after the em dash.
fn parse_index_line(line: &str) -> Option<(String, String, String)> {
    let rest = line.trim_end_matches('\r').strip_prefix("- [")?;
    let label_end = rest.find("](")?;
    let label = &rest[..label_end];
    let rest = &rest[label_end + 2..];
    let close = rest.find(')')?;
    let name = rest[..close].strip_suffix(".md")?.to_string();
    let hook = rest[close + 1..].trim().strip_prefix('—').unwrap_or("").trim().to_string();
    Some((name, label.to_string(), hook))
}

/// The index as it stands, keyed by note name. Missing or unreadable means empty.
fn read_index(root: &Path) -> Vec<(String, String, String)> {
    let Ok(text) = fs::read_to_string(root.join(INDEX_FILE)) else { return Vec::new() };
    text.split('\n').filter_map(parse_index_line).collect()
}

/// `Feedback keep tests green` out of `feedback-keep-tests-green`: the filename is the title
/// of record for notes the index never listed.
fn humanize(name: &str) -> String {
    let stripped = Kind::ALL
        .iter()
        .find_map(|kind| name.strip_prefix(&format!("{}-", kind.as_str())))
        .unwrap_or(name);
    let words: Vec<String> = stripped
        .split(['-', '_'])
        .filter(|word| !word.is_empty())
        .map(|word| {
            let mut characters = word.chars();
            match characters.next() {
                Some(first) => first.to_uppercase().collect::<String>() + characters.as_str(),
                None => String::new(),
            }
        })
        .collect();
    if words.is_empty() { name.to_string() } else { words.join(" ") }
}

/// One file as a note. Files are always notes here: the kind and title have filename fallbacks,
/// so a note Claude wrote with a sparse frontmatter still loads.
pub fn parse(name: &str, text: &str, indexed: &[(String, String, String)]) -> Note {
    let (yaml, body) = frontmatter::split(text);
    let fields = Fields::parse(yaml.as_deref()).unwrap_or(Fields::parse(None).unwrap());
    let entry = indexed.iter().find(|(candidate, _, _)| candidate == name);
    let kind = fields
        .nested("metadata", "type")
        .and_then(|kind| Kind::parse(&kind))
        .or_else(|| Kind::ALL.into_iter().find(|kind| name.starts_with(&format!("{}-", kind.as_str()))))
        .unwrap_or(Kind::Project);
    Note {
        name: name.to_string(),
        kind,
        title: entry.map(|(_, label, _)| label.clone()).unwrap_or_else(|| humanize(name)),
        description: fields.text("description").map(|d| d.trim().to_string()).filter(|d| !d.is_empty()).or_else(|| entry.map(|(_, _, hook)| hook.clone())).unwrap_or_default(),
        modified: fields.nested("metadata", "modified").filter(|modified| !modified.is_empty()),
        body,
    }
}

/// Every note in `root`, by name. `MEMORY.md`, dot files, `.trash` and names unsafe or
/// reserved as paths never load; a missing folder is empty.
pub fn scan(root: &Path) -> Vec<Note> {
    let Ok(entries) = fs::read_dir(root) else { return Vec::new() };
    let indexed = read_index(root);
    let mut notes: Vec<Note> = entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter_map(|entry| {
            let file = entry.file_name().to_string_lossy().into_owned();
            let name = file.strip_suffix(".md").filter(|_| !file.starts_with('.'))?;
            if file == INDEX_FILE || !is_safe_name(name) {
                return None;
            }
            Some(parse(name, &fs::read_to_string(entry.path()).ok()?, &indexed))
        })
        .collect();
    notes.sort_by(|a, b| a.name.cmp(&b.name));
    notes
}

/// One note by name.
pub fn read(root: &Path, name: &str) -> Option<Note> {
    if !is_safe_name(name) {
        return None;
    }
    let indexed = read_index(root);
    Some(parse(name, &fs::read_to_string(root.join(format!("{name}.md"))).ok()?, &indexed))
}

/// `<kind>-<slug>`: hyphens, matching what Claude itself writes (and unlike the native
/// format's underscore).
pub fn note_name(kind: Kind, title: &str) -> String {
    format!("{}-{}", kind.as_str(), store::slugify(title))
}

/// A name no file holds yet, numbered after a collision exactly as [`store::available_name`].
/// A colliding `memory` is never generated: numbered instead.
pub fn available_name(root: &Path, base: &str) -> String {
    if is_reserved(base) {
        return available_name(root, &format!("{base}-2"));
    }
    store::available_name(root, base)
}

/// The nested `metadata:` lines an update writes: the owned keys rewritten, every line it does
/// not own — `originSessionId`, unknown keys, deeper structures, comments — as the file on disk
/// has them, re-indented to the output's canonical two spaces. Without that shift a block
/// written at any other indent would corrupt: unowned keys would sit deeper or shallower than
/// the rewritten owned ones, producing invalid YAML or wrong values.
fn compose_metadata(original: Option<&str>, kind: Kind, modified: &str) -> String {
    let mut owned = [
        ("node_type", Some("memory".to_string())),
        ("type", Some(kind.as_str().to_string())),
        ("modified", Some(modified.to_string())),
    ];
    // Kept lines as (leading whitespace, content) so the original indent can shift as a whole.
    let mut kept: Vec<(String, String)> = Vec::new();
    if let Some(yaml) = original.and_then(|text| frontmatter::split(text).0) {
        let lines: Vec<&str> = yaml.split('\n').collect();
        let mut at = 0;
        while at < lines.len() {
            if lines[at].starts_with("metadata:") || lines[at] == "metadata" {
                at += 1;
                // The block's own indent is its first content line's; only keys at exactly
                // that indent are candidates for rewriting, so a deeper nested `type:` is
                // never duplicated. A first content line at column 0 means the block is
                // empty and there is nothing to scan.
                let indent = lines[at..]
                    .iter()
                    .find(|line| !line.trim().is_empty())
                    .map(|line| line.len() - line.trim_start().len())
                    .filter(|indent| *indent > 0);
                let Some(indent) = indent else { break };
                while at < lines.len() {
                    let line = lines[at];
                    let leading = line.len() - line.trim_start().len();
                    if line.trim().is_empty() {
                        at += 1;
                        continue;
                    }
                    if leading < indent || (leading == 0 && !line.starts_with([' ', '\t'])) {
                        break;
                    }
                    if leading == indent
                        && let Some((key, value)) = line.trim().split_once(':')
                        && let Some(slot) = owned.iter_mut().find(|(owned_key, _)| *owned_key == key)
                    {
                        // node_type keeps the file's own value; type and modified are always
                        // rewritten. Any repeat of an owned key falls through verbatim below.
                        if key != "type" && key != "modified" {
                            slot.1 = Some(value.trim().to_string());
                        }
                        at += 1;
                        continue;
                    }
                    kept.push((line[..leading].to_string(), line[leading..].to_string()));
                    at += 1;
                }
                break;
            }
            at += 1;
        }
    }
    // Every kept line shifts by the same delta: the shallowest lands at the canonical two
    // spaces, deeper ones keep their extra depth, whatever indent the original block used.
    let mut out = String::new();
    for (key, value) in owned {
        if let Some(value) = value {
            out.push_str(&format!("  {key}: {value}\n"));
        }
    }
    let base = kept.iter().map(|(whitespace, _)| whitespace.len()).min().unwrap_or(2);
    for (whitespace, content) in kept {
        // The shallowest kept line lands at two spaces; deeper ones keep their extra depth.
        let extra = whitespace.len().saturating_sub(base);
        out.push_str(&format!("  {}{}\n", " ".repeat(extra), content));
    }
    out
}

/// One MEMORY.md line for a note. Brackets cannot appear in the label without breaking the
/// link, so they go.
fn index_line(title: &str, name: &str, hook: &str) -> String {
    let title: String = title.replace(['[', ']'], "");
    if hook.is_empty() { format!("- [{title}]({name}.md)") } else { format!("- [{title}]({name}.md) — {hook}") }
}

/// One line of whitespace-collapsed text, cut at a word boundary under the cap.
fn hook(text: &str) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= HOOK_MAX_CHARS {
        return flat;
    }
    let cut: String = flat.chars().take(HOOK_MAX_CHARS).collect();
    match cut.rfind(' ') {
        Some(space) if space > HOOK_MAX_CHARS / 2 => cut[..space].to_string(),
        _ => cut,
    }
}

/// Rewrites `MEMORY.md` minimally: the note's line replaced in place, inserted after the last
/// line when absent, or removed on trash — every other line, byte-for-byte. Each line keeps
/// its own ending: a CRLF file's lines end in `\r` inside the split, and a replaced or
/// inserted line adopts the ending of the line it replaces or follows.
fn update_index(root: &Path, name: &str, line: Option<&str>) -> Result<(), String> {
    let file = root.join(INDEX_FILE);
    let original = fs::read_to_string(&file).unwrap_or_default();
    let mut lines: Vec<String> = original.split('\n').map(str::to_string).collect();
    let owned = |candidate: &str| parse_index_line(candidate).is_some_and(|(target, _, _)| target == name);
    match line {
        Some(line) => {
            if let Some(at) = lines.iter().position(|candidate| owned(candidate)) {
                if lines[at].ends_with('\r') {
                    lines[at] = format!("{line}\r");
                } else {
                    lines[at] = line.to_string();
                }
            } else {
                let last = lines.iter().rposition(|candidate| !candidate.trim().is_empty());
                let crlf = last.is_some_and(|at| lines[at].ends_with('\r'));
                let line = if crlf { format!("{line}\r") } else { line.to_string() };
                lines.insert(last.map(|at| at + 1).unwrap_or(0), line);
            }
        }
        None => lines.retain(|candidate| !owned(candidate)),
    }
    // split() keeps a trailing empty piece for a file that ends with a newline; joining then
    // restores the file's exact framing.
    let mut text = lines.join("\n");
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    store::write_atomic(&file, &text)
}

/// Writes one note, stamping it with the time now. The memory directory is created here when
/// missing — the only place it ever is. `MEMORY.md` gains or refreshes the note's line. New
/// notes must pass [`store::is_note_name`]; an existing file may be rewritten under any safe
/// name, since Claude's own filenames answer to no stricter rule.
pub fn write(root: &Path, name: &str, kind: Kind, title: &str, description: &str, body: &str) -> Result<(), String> {
    if !is_safe_name(name) {
        return Err(if is_reserved(name) { RESERVED_ERROR.into() } else { store::NAME_RULE.into() });
    }
    let file = root.join(format!("{name}.md"));
    if !store::is_note_name(name) && !fs::symlink_metadata(&file).is_ok() {
        return Err(store::NAME_RULE.into());
    }
    // Re-read what is there now rather than trusting the scan: Claude may have edited the
    // note mid-run, and its unowned keys must survive.
    let original = fs::read_to_string(&file).ok();
    let metadata = compose_metadata(original.as_deref(), kind, &store::now_iso());
    let text = frontmatter::compose(
        original.as_deref(),
        &[
            ("name", Some(Value::Text(name))),
            ("description", Some(Value::Text(description))),
            ("metadata", Some(Value::Block(&metadata))),
        ],
        body,
    );
    store::write_atomic(&file, &text)?;
    let hook = hook(description);
    update_index(root, name, Some(&index_line(title, name, &hook)))
}

/// Moves a note into the folder's `.trash` (numbered on collision, as [`store::trash`]) and
/// takes its line out of `MEMORY.md` FIRST: when the move then fails, a note without an index
/// line is merely unlisted and recoverable, while the other order could leave a dangling link
/// to a note that no longer exists.
pub fn trash(root: &Path, name: &str) -> Result<(), String> {
    if !is_safe_name(name) {
        return Err(store::NAME_RULE.into());
    }
    update_index(root, name, None)?;
    store::trash(root, name)
}

/// Retargets one MEMORY.md line after a rename: `(previous.md)` becomes `({name}.md)` on the
/// note's own line, the rest of the line — label and hook — exactly as written. No line, no
/// edit: the write that follows adds the new one.
fn rename_in_index(root: &Path, previous: &str, name: &str) -> Result<(), String> {
    let file = root.join(INDEX_FILE);
    let original = fs::read_to_string(&file).unwrap_or_default();
    let mut lines: Vec<String> = original.split('\n').map(str::to_string).collect();
    for line in &mut lines {
        let Some((target, _, _)) = parse_index_line(line) else { continue };
        if target == previous {
            // The link target sits between "](" and ")"; slicing by those offsets leaves the
            // label and hook untouched whatever they contain.
            let open = line.find("](").map(|at| at + 2).unwrap_or(0);
            let close = line[open..].find(')').map(|at| at + open).unwrap_or(line.len());
            if let (Some(before), Some(after)) = (line.get(..open), line.get(close..)) {
                *line = format!("{before}{name}.md{after}");
            }
        }
    }
    let mut text = lines.join("\n");
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    store::write_atomic(&file, &text)
}

/// Saves a draft from Settings into `root`, as [`store::save_draft`] does it: same validation,
/// same refusal to create over an existing name, same rename under a new name — except the
/// write keeps Claude's frontmatter shape and the rename retargets the note's MEMORY.md line.
pub fn save_draft(root: &Path, previous: Option<&str>, draft: &Draft) -> Result<String, String> {
    if let Some(issue) = store::draft_issue(draft) {
        // Claude writes no naming rule, so a note it made can be one draft_issue refuses
        // (uppercase, spaces, past the length cap). Editing it in place is fine — only the
        // name rule waives, and only for a safe name that already exists unchanged.
        let editing_as_written = Some(draft.name.trim()) == previous
            && is_safe_name(draft.name.trim())
            && root.join(format!("{}.md", draft.name.trim())).is_file()
            && issue == store::NAME_RULE;
        if !editing_as_written {
            return Err(issue);
        }
    }
    let name = draft.name.trim();
    let held = fs::symlink_metadata(root.join(format!("{name}.md"))).is_ok();
    if held && previous != Some(name) {
        return Err(format!("A memory named {name} already exists."));
    }
    if let Some(previous) = previous.filter(|previous| *previous != name) {
        if !is_safe_name(previous) {
            return Err(store::NAME_RULE.into());
        }
        let old = root.join(format!("{previous}.md"));
        fs::rename(&old, root.join(format!("{name}.md")))
            .map_err(|error| format!("The memory's file could not be renamed: {error}"))?;
        rename_in_index(root, previous, name)?;
    }
    let kind = draft.kind.expect("checked by draft_issue");
    write(root, name, kind, draft.title.trim(), draft.description.trim(), draft.body.trim())?;
    Ok(name.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODERN: &str = "---\nname: feedback-keep-tests-green\ndescription: \"Run cargo test after protocol changes because the wire format is easy to break\"\nmetadata:\n  node_type: memory\n  type: feedback\n  originSessionId: 3f8a2c10-1111-4222-8333-444455556666\n  modified: 2026-12-17T18:34:09.000Z\n---\nOpening sentence paragraph.\n\n**Label:** prose sometimes containing [[project-roadmap]] wikilinks and `code`\n- bullet, often **bold lead-in**: text\n";

    const MINIMAL: &str = "---\nname: project-roadmap\ndescription: Where the release plan lives\nmetadata:\n  type: project\n---\nThe roadmap is in docs/roadmap.md.\n";

    fn memory(folder: &Path, files: &[(&str, &str)]) {
        fs::create_dir_all(folder).unwrap();
        for (name, text) in files {
            fs::write(folder.join(name), text).unwrap();
        }
    }

    #[test]
    fn the_modern_format_parses() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        memory(root, &[
            ("MEMORY.md", "- [Keep tests green](feedback-keep-tests-green.md) — cargo test catches wire breaks early\n"),
            ("feedback-keep-tests-green.md", MODERN),
        ]);
        let note = scan(root).pop().unwrap();
        assert_eq!(note.name, "feedback-keep-tests-green");
        assert_eq!(note.kind, Kind::Feedback);
        assert_eq!(note.title, "Keep tests green", "the index label is the title");
        assert_eq!(note.description, "Run cargo test after protocol changes because the wire format is easy to break");
        assert_eq!(note.modified.as_deref(), Some("2026-12-17T18:34:09.000Z"));
        assert!(note.body.contains("[[project-roadmap]] wikilinks"), "the body is verbatim");
    }

    #[test]
    fn the_older_minimal_format_parses() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        memory(root, &[("project-roadmap.md", MINIMAL)]);
        let note = scan(root).pop().unwrap();
        assert_eq!(note.kind, Kind::Project);
        assert_eq!(note.title, "Roadmap", "unindexed: the humanized slug, kind prefix stripped");
        assert_eq!(note.description, "Where the release plan lives");
        assert_eq!(note.modified, None);
    }

    #[test]
    fn kind_and_title_fall_back_to_the_filename() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        memory(root, &[
            ("MEMORY.md", "- [Hook only](user-editor-choice.md) — uses neovim for everything\n"),
            ("user-editor-choice.md", "No frontmatter at all, just prose.\n"),
            ("loose-note.md", MINIMAL),
        ]);
        let notes = scan(root);
        let editor = notes.iter().find(|note| note.name == "user-editor-choice").unwrap();
        assert_eq!(editor.kind, Kind::User, "the filename prefix supplies the kind");
        assert_eq!(editor.title, "Hook only");
        assert_eq!(editor.description, "uses neovim for everything", "the hook is the description fallback");
        let loose = notes.iter().find(|note| note.name == "loose-note").unwrap();
        assert_eq!(loose.kind, Kind::Project, "no prefix and no metadata type: project");
        assert_eq!(loose.title, "Loose Note");
    }

    #[test]
    fn scan_skips_non_notes() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        memory(root, &[
            ("MEMORY.md", "- [A](feedback-real.md) — hook\n"),
            ("feedback-real.md", MODERN),
            (".hidden.md", MODERN),
            ("Has Space.md", MODERN),
            ("UPPER.md", MODERN),
            ("notes.txt", "not markdown"),
        ]);
        fs::create_dir_all(root.join(".trash")).unwrap();
        fs::write(root.join(".trash/user-old.md"), MODERN).unwrap();
        let mut names: Vec<String> = scan(root).into_iter().map(|note| note.name).collect();
        names.sort();
        // Claude's own filenames answer to no case or space rule, so they scan; only dot
        // files, the trash, non-markdown and the index itself stay invisible.
        assert_eq!(names, ["Has Space", "UPPER", "feedback-real"]);
    }

    #[test]
    fn a_long_mixed_case_filename_scans_reads_updates_and_forgets() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        let name = "Feedback-The-VERY-long-note-name-that-Claude-wrote-itself-with-mixed-CASE-and-plenty-of-chars";
        assert!(name.len() > 90);
        memory(root, &[(&format!("{name}.md"), MODERN)]);
        let note = scan(root).pop().unwrap();
        assert_eq!(note.name, name, "scanned despite length and case");
        assert!(read(root, name).is_some(), "readable");
        write(root, name, Kind::Feedback, "T", "d", "updated body").unwrap();
        assert_eq!(read(root, name).unwrap().body, "updated body", "updatable in place");
        trash(root, name).unwrap();
        assert!(root.join(format!(".trash/{name}.md")).exists(), "forgettable");
        assert!(scan(root).is_empty());
    }

    #[test]
    fn memory_is_reserved_everywhere() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        assert!(scan(root).is_empty());
        assert_eq!(write(root, "memory", Kind::User, "T", "", "b").unwrap_err(), RESERVED_ERROR);
        assert_eq!(write(root, "Memory", Kind::User, "T", "", "b").unwrap_err(), RESERVED_ERROR);
        assert_eq!(save_draft(root, None, &draft("memory")).unwrap_err(), RESERVED_ERROR);
        assert!(read(root, "memory").is_none());
        assert_eq!(available_name(root, "memory"), "memory-2", "never generated bare");
        // A memory.md placed by hand is MEMORY.md here: it never scans as a note.
        fs::write(root.join("MEMORY.md"), "- [X](feedback-real.md) — hook\n").unwrap();
        fs::write(root.join("feedback-real.md"), MODERN).unwrap();
        assert_eq!(scan(root).len(), 1);
    }

    #[test]
    fn a_write_round_trips_and_indexes() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        write(root, "feedback-keep-tests-green", Kind::Feedback, "Keep tests green", "Run cargo test after protocol changes", "Opening sentence.\n\n- bullet with [[other]] link").unwrap();
        let text = fs::read_to_string(root.join("feedback-keep-tests-green.md")).unwrap();
        let expected_shape = "---\nname: feedback-keep-tests-green\ndescription: Run cargo test after protocol changes\nmetadata:\n  node_type: memory\n  type: feedback\n  modified: ";
        assert!(text.starts_with(expected_shape), "{text}");
        assert!(text.contains("---\n\nOpening sentence.\n\n- bullet with [[other]] link\n"));

        let index = fs::read_to_string(root.join("MEMORY.md")).unwrap();
        assert_eq!(index, "- [Keep tests green](feedback-keep-tests-green.md) — Run cargo test after protocol changes\n");

        let note = scan(root).pop().unwrap();
        assert_eq!(note.kind, Kind::Feedback);
        assert_eq!(note.title, "Keep tests green");
        assert_eq!(note.description, "Run cargo test after protocol changes");
        assert!(note.modified.is_some_and(|modified| modified.ends_with('Z')));
        assert_eq!(note.body, "Opening sentence.\n\n- bullet with [[other]] link");
    }

    #[test]
    fn writes_create_the_directory() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().join("deeply/nested/memory");
        write(&root, "user-tabs", Kind::User, "Tabs", "", "Prefers tabs").unwrap();
        assert!(root.join("user-tabs.md").exists());
    }

    #[test]
    fn updates_preserve_what_they_do_not_own() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        let original = "---\nname: feedback-keep-tests-green\ndescription: old\ncustom: stay\nmetadata:\n  node_type: memory\n  type: feedback\n  originSessionId: 3f8a2c10-1111-4222-8333-444455556666\n  modified: 2026-12-17T18:34:09.000Z\n  extra_nested: keepsake\n---\nOld body\n";
        memory(root, &[
            ("MEMORY.md", "- [Keep tests green](feedback-keep-tests-green.md) — old hook\n"),
            ("feedback-keep-tests-green.md", original),
        ]);
        write(root, "feedback-keep-tests-green", Kind::Feedback, "Keep tests green", "new description", "New body").unwrap();
        let text = fs::read_to_string(root.join("feedback-keep-tests-green.md")).unwrap();
        assert!(text.contains("originSessionId: 3f8a2c10-1111-4222-8333-444455556666"), "{text}");
        assert!(text.contains("extra_nested: keepsake"), "{text}");
        assert!(text.contains("custom: stay"), "{text}");
        assert!(text.contains("node_type: memory"), "{text}");
        assert!(!text.contains("2026-12-17T18:34:09.000Z"), "modified is rewritten");
        let note = read(root, "feedback-keep-tests-green").unwrap();
        assert_ne!(note.modified.as_deref(), Some("2026-12-17T18:34:09.000Z"));
        assert_eq!(note.body, "New body");

        let index = fs::read_to_string(root.join("MEMORY.md")).unwrap();
        assert_eq!(index, "- [Keep tests green](feedback-keep-tests-green.md) — new description\n", "the line updates in place");
    }

    #[test]
    fn memory_md_edits_are_surgical() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        let foreign = "- [Foreign one](user-foreign.md) — untouched  \n# a comment line\n\n- [Foreign two](project-unindexed.md) — also untouched\n";
        memory(root, &[
            ("MEMORY.md", foreign),
            ("project-unindexed.md", MINIMAL),
        ]);
        write(root, "feedback-new-note", Kind::Feedback, "New note", "fresh", "body").unwrap();
        let index = fs::read_to_string(root.join("MEMORY.md")).unwrap();
        assert_eq!(index, format!("{foreign}- [New note](feedback-new-note.md) — fresh\n"), "foreign lines are byte-for-byte");
        assert!(scan(root).iter().any(|note| note.name == "project-unindexed"), "unindexed notes are never dropped");
    }

    #[test]
    fn long_descriptions_truncate_at_a_word_boundary() {
        let long = "word ".repeat(40).trim().to_string();
        let hooked = hook(&long);
        assert!(hooked.chars().count() <= HOOK_MAX_CHARS);
        assert!(!hooked.ends_with('w'), "cut mid-word only without a boundary");
        assert!(hooked.ends_with("word"));
    }

    #[test]
    fn trash_moves_the_file_and_drops_the_line() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        write(root, "user-tabs", Kind::User, "Tabs", "", "Prefers tabs").unwrap();
        write(root, "user-tabs", Kind::User, "Tabs", "", "again").unwrap();
        trash(root, "user-tabs").unwrap();
        assert!(root.join(".trash/user-tabs.md").exists());
        assert!(!root.join("user-tabs.md").exists());
        assert_eq!(fs::read_to_string(root.join("MEMORY.md")).unwrap(), "");
        write(root, "user-tabs", Kind::User, "Tabs", "", "once more").unwrap();
        trash(root, "user-tabs").unwrap();
        assert!(root.join(".trash/user-tabs-2.md").exists(), "trash collisions number");
        assert!(trash(root, "user-tabs").is_err(), "a second forget fails: the file is gone");
    }

    #[test]
    fn four_space_indented_metadata_reparses_with_keys_intact() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        let original = "---\nname: feedback-tests\ndescription: old\nmetadata:\n    node_type: memory\n    type: feedback\n    originSessionId: 3f8a2c10-1111-4222-8333-444455556666\n    modified: 2026-12-17T18:34:09.000Z\n    extra_nested: keepsake\n---\nBody\n";
        memory(root, &[("feedback-tests.md", original)]);
        write(root, "feedback-tests", Kind::Feedback, "T", "new", "New body").unwrap();
        let text = fs::read_to_string(root.join("feedback-tests.md")).unwrap();
        let (yaml, _) = frontmatter::split(&text);
        let fields = Fields::parse(yaml.as_deref()).expect("the output must be valid YAML");
        assert_eq!(fields.nested("metadata", "originSessionId").as_deref(), Some("3f8a2c10-1111-4222-8333-444455556666"), "{text}");
        assert_eq!(fields.nested("metadata", "extra_nested").as_deref(), Some("keepsake"));
        assert_eq!(fields.nested("metadata", "type").as_deref(), Some("feedback"));
        assert_eq!(fields.nested("metadata", "node_type").as_deref(), Some("memory"));
    }

    #[test]
    fn every_indentation_variant_produces_valid_yaml() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        for (name, indent) in [("user-two", "  "), ("user-four", "    "), ("user-three", "   "), ("user-tab", "\t")] {
            let original = format!(
                "---\nname: {name}\ndescription: old\nmetadata:\n{indent}node_type: memory\n{indent}type: user\n{indent}originSessionId: ab12cd34-1111-4222-8333-444455556666\n{indent}deep:\n{indent}  inner: value\n---\nBody\n"
            );
            memory(root, &[(&format!("{name}.md"), &original)]);
        }
        for name in ["user-two", "user-four", "user-three", "user-tab"] {
            write(root, name, Kind::User, "T", "d", "b").unwrap();
            let text = fs::read_to_string(root.join(format!("{name}.md"))).unwrap();
            let (yaml, _) = frontmatter::split(&text);
            yaml_rust2::YamlLoader::load_from_str(&yaml.unwrap_or_default()).unwrap_or_else(|error| panic!("{name} produced invalid YAML: {error}\n{text}"));
            let fields = Fields::parse(frontmatter::split(&text).0.as_deref()).unwrap();
            assert_eq!(fields.nested("metadata", "originSessionId").as_deref(), Some("ab12cd34-1111-4222-8333-444455556666"), "{name}: {text}");
        }
    }

    #[test]
    fn crlf_endings_survive_index_edits() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        let original = "- [Old](feedback-old.md) — foreign one\r\n- [Tests](feedback-tests.md) — old hook\r\n- [Other](user-other.md) — foreign two\r\n";
        memory(root, &[("MEMORY.md", original), ("feedback-tests.md", MODERN)]);
        write(root, "feedback-tests", Kind::Feedback, "Tests", "new hook", "body").unwrap();
        let index = fs::read_to_string(root.join("MEMORY.md")).unwrap();
        assert_eq!(
            index,
            "- [Old](feedback-old.md) — foreign one\r\n- [Tests](feedback-tests.md) — new hook\r\n- [Other](user-other.md) — foreign two\r\n",
            "foreign lines keep their \\r, the replaced line keeps its own"
        );
        write(root, "user-brand-new", Kind::User, "New", "fresh", "body").unwrap();
        let index = fs::read_to_string(root.join("MEMORY.md")).unwrap();
        assert!(index.contains("- [New](user-brand-new.md) — fresh\r\n"), "an inserted line adopts the file's ending: {index:?}");
        trash(root, "feedback-tests").unwrap();
        let index = fs::read_to_string(root.join("MEMORY.md")).unwrap();
        assert_eq!(
            index,
            "- [Old](feedback-old.md) — foreign one\r\n- [Other](user-other.md) — foreign two\r\n- [New](user-brand-new.md) — fresh\r\n",
            "removal drops only the trashed note's line"
        );
    }

    #[test]
    fn names_are_hyphenated_and_checked() {
        assert_eq!(note_name(Kind::Feedback, "Keep tests green!"), "feedback-keep-tests-green");
        assert_eq!(note_name(Kind::User, "???"), "user-note");
        assert_eq!(write(Path::new("/tmp"), "Bad Name", Kind::User, "T", "", "b").unwrap_err(), store::NAME_RULE);
    }

    fn draft(name: &str) -> Draft {
        Draft {
            name: name.into(),
            kind: Some(Kind::Feedback),
            title: "Keep tests green".into(),
            description: "cargo test catches wire breaks".into(),
            body: "Run the tests.".into(),
        }
    }

    #[test]
    fn save_draft_creates_and_updates_in_place() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        assert_eq!(save_draft(root, None, &draft("feedback-tests")).unwrap(), "feedback-tests");
        assert!(root.join("feedback-tests.md").exists());
        let index = fs::read_to_string(root.join("MEMORY.md")).unwrap();
        assert_eq!(index, "- [Keep tests green](feedback-tests.md) — cargo test catches wire breaks\n");

        let mut editing = draft("feedback-tests");
        editing.body = "Run them, then clippy.".into();
        save_draft(root, Some("feedback-tests"), &editing).unwrap();
        assert_eq!(read(root, "feedback-tests").unwrap().body, "Run them, then clippy.");
        assert_eq!(scan(root).len(), 1, "no duplicate file");
        assert_eq!(fs::read_to_string(root.join("MEMORY.md")).unwrap().matches("feedback-tests.md").count(), 1, "no duplicate line");
    }

    #[test]
    fn save_draft_refuses_creating_over_an_existing_name() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        save_draft(root, None, &draft("feedback-tests")).unwrap();
        assert_eq!(save_draft(root, None, &draft("feedback-tests")).unwrap_err(), "A memory named feedback-tests already exists.");
        assert_eq!(save_draft(root, Some("other-note"), &draft("feedback-tests")).unwrap_err(), "A memory named feedback-tests already exists.");
    }

    #[test]
    fn save_draft_rename_retargets_the_index_line() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        memory(root, &[
            ("MEMORY.md", "- [Keep tests green](feedback-tests-old.md) — the original hook  \n- [Foreign](user-foreign.md) — untouched\n"),
            ("feedback-tests-old.md", MODERN),
        ]);
        let mut renaming = draft("feedback-tests-new");
        renaming.description = "a fresh hook".into();
        save_draft(root, Some("feedback-tests-old"), &renaming).unwrap();
        assert!(!root.join("feedback-tests-old.md").exists());
        assert!(root.join("feedback-tests-new.md").exists());
        let index = fs::read_to_string(root.join("MEMORY.md")).unwrap();
        assert_eq!(
            index,
            "- [Keep tests green](feedback-tests-new.md) — a fresh hook\n- [Foreign](user-foreign.md) — untouched\n",
            "the line updates in place, the foreign line byte-for-byte"
        );
    }

    #[test]
    fn save_draft_rename_without_an_index_line_just_adds_one() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        memory(root, &[
            ("MEMORY.md", "- [Foreign](user-foreign.md) — untouched\n"),
            ("feedback-tests-old.md", MODERN),
        ]);
        save_draft(root, Some("feedback-tests-old"), &draft("feedback-tests-new")).unwrap();
        let index = fs::read_to_string(root.join("MEMORY.md")).unwrap();
        assert_eq!(
            index,
            "- [Foreign](user-foreign.md) — untouched\n- [Keep tests green](feedback-tests-new.md) — cargo test catches wire breaks\n",
        );
    }

    #[test]
    fn save_draft_keeps_claude_frontmatter_and_modified() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        memory(root, &[(
            "feedback-tests.md",
            "---\nname: feedback-tests\ndescription: old\nmetadata:\n  node_type: memory\n  type: feedback\n  originSessionId: 3f8a2c10-1111-4222-8333-444455556666\n  modified: 2026-12-17T18:34:09.000Z\n---\nOld body\n",
        )]);
        save_draft(root, Some("feedback-tests"), &draft("feedback-tests")).unwrap();
        let text = fs::read_to_string(root.join("feedback-tests.md")).unwrap();
        assert!(text.contains("originSessionId: 3f8a2c10-1111-4222-8333-444455556666"), "{text}");
        assert!(text.contains("metadata:\n  node_type: memory\n  type: feedback\n  modified: "), "{text}");
        let note = read(root, "feedback-tests").unwrap();
        assert_ne!(note.modified.as_deref(), Some("2026-12-17T18:34:09.000Z"), "modified is restamped");
    }

    #[test]
    fn save_draft_edits_a_non_strict_name_claude_wrote_without_renaming_it() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        // Claude imposes no naming rule: uppercase, spaces and length are all fair game there.
        memory(root, &[(
            "Has Space.md",
            "---\nname: Has Space\ndescription: old\nmetadata:\n  type: feedback\n---\nOld body\n",
        )]);
        let mut editing = draft("Has Space");
        editing.body = "New body".into();
        // Renaming to it (creating) is still refused; editing it as written is not.
        assert_eq!(save_draft(root, None, &editing).unwrap_err(), store::NAME_RULE);
        save_draft(root, Some("Has Space"), &editing).unwrap();
        assert_eq!(read(root, "Has Space").unwrap().body, "New body");
        // A change of name is a rename, and the strict rule applies to what we create.
        assert_eq!(save_draft(root, Some("Has Space"), &draft("Has Space Renamed")).unwrap_err(), store::NAME_RULE);
    }
}
