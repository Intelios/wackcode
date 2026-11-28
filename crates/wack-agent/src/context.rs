//! How full the model's context is, part by part: what the composer's context popover lists.
//!
//! The provider only reports a total. Each part here is estimated the way compaction estimates
//! (a quarter of the characters, a picture as [`compaction::IMAGE_CHARS`]), then apportioned with
//! the largest-remainder method so the parts add up *exactly* to the measured total and every
//! part's pieces add up exactly to the part. The parts are read from the request the agent would
//! send next, so they are exactly what goes: the system prompt's parts by their headings (they are
//! built by `prompt` and the kit, which set those headings), the tools' definitions, hidden app
//! notes, and the messages by who wrote them. Tool results are grouped by the tool that made them.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use wack_llm::{Block, Request, Role};

pub use crate::compaction::{compact_reserve, compact_threshold};
use crate::{compaction::IMAGE_CHARS, prompt::ULTRA_PROMPT};

/// One part of the context, with what it is made of.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Part {
    pub kind: Kind,
    pub tokens: u64,
    /// Its pieces, largest first where the order is not fixed ("AGENTS.md", "bash").
    pub pieces: Vec<(String, u64)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Kind {
    /// WackCode's own instructions and its guide to the chat.
    Instructions,
    /// The tools' names, descriptions and arguments.
    Tools,
    /// The project's AGENTS.override.md, AGENTS.md or CLAUDE.md files.
    Project,
    Skills,
    Memory,
    /// What stands in for turns compacted away.
    Summary,
    /// Hidden notes the app wrote for the model (mode contracts, Team, background news).
    AppNotes,
    Messages,
    ToolResults,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::Instructions => "WackCode's instructions",
            Kind::Tools => "Tools",
            Kind::Project => "Project instructions",
            Kind::Skills => "Skills",
            Kind::Memory => "Memory",
            Kind::Summary => "Summary of earlier turns",
            Kind::AppNotes => "App context",
            Kind::Messages => "Messages",
            Kind::ToolResults => "Tool results",
        }
    }

    /// Sent with every request, whatever the conversation holds.
    pub fn always_sent(self) -> bool {
        matches!(self, Kind::Instructions | Kind::Tools | Kind::Project | Kind::Skills | Kind::Memory)
    }
}

/// Tool results past this many tools fold into "Other".
const RESULT_PIECES: usize = 5;
/// Skills and memory notes past this many fold into "N other …".
const LIST_PIECES: usize = 7;

/// Divides `total` over `weights` in their own proportions using largest-remainder apportionment
/// (Hamilton method): floor each share, then hand leftover tokens to the largest remainders.
/// When `total > 0` and at least one weight is positive, the output always sums to `total`.
pub fn apportion(weights: &[usize], total: u64) -> Vec<u64> {
    let sum: u128 = weights.iter().map(|&weight| weight as u128).sum();
    if sum == 0 || total == 0 {
        return vec![0; weights.len()];
    }
    let total_u128 = total as u128;
    let mut out = Vec::with_capacity(weights.len());
    let mut remainders = Vec::with_capacity(weights.len());
    let mut allocated = 0u64;
    for (index, &weight) in weights.iter().enumerate() {
        let num = (weight as u128) * total_u128;
        let floor = (num / sum) as u64;
        let rem = num % sum;
        out.push(floor);
        allocated += floor;
        remainders.push((rem, index));
    }
    let left = total.saturating_sub(allocated) as usize;
    remainders.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    for &(_, index) in remainders.iter().take(left) {
        out[index] += 1;
    }
    out
}

/// `request`'s parts, apportioned to add up to `measured` tokens (estimated when `measured` is 0).
pub fn breakdown(request: &Request, measured: u64) -> Vec<Part> {
    breakdown_with_notes(request, &[], measured)
}

/// [`breakdown`] with per-message app-note tags (aligned with `request.messages`, from
/// `Session::notes`) so app notes are attributed to [`Kind::AppNotes`] rather than `"You"`.
pub fn breakdown_with_notes(request: &Request, notes: &[Option<String>], measured: u64) -> Vec<Part> {
    struct Draft {
        kind: Kind,
        /// The group's full character weight (including section preambles/wrappers).
        total_chars: usize,
        pieces: Vec<(String, usize)>,
    }

    struct Drafts(Vec<Draft>);

    impl Drafts {
        fn slot(&mut self, kind: Kind) -> usize {
            match self.0.iter().position(|draft| draft.kind == kind) {
                Some(at) => at,
                None => {
                    self.0.push(Draft { kind, total_chars: 0, pieces: Vec::new() });
                    self.0.len() - 1
                }
            }
        }

        fn add(&mut self, kind: Kind, piece: String, chars: usize) {
            if chars == 0 {
                return;
            }
            let at = self.slot(kind);
            self.0[at].total_chars += chars;
            let pieces = &mut self.0[at].pieces;
            match pieces.iter_mut().find(|(name, _)| *name == piece) {
                Some((_, total)) => *total += chars,
                None => pieces.push((piece, chars)),
            }
        }

        fn add_section(&mut self, kind: Kind, section_chars: usize, items: Vec<(String, usize)>, fallback: &str) {
            if section_chars == 0 {
                return;
            }
            let at = self.slot(kind);
            self.0[at].total_chars += section_chars;
            if items.is_empty() {
                match self.0[at].pieces.iter_mut().find(|(name, _)| name == fallback) {
                    Some((_, total)) => *total += section_chars,
                    None => self.0[at].pieces.push((fallback.to_string(), section_chars)),
                }
                return;
            }
            for (name, chars) in items {
                if chars == 0 {
                    continue;
                }
                match self.0[at].pieces.iter_mut().find(|(existing, _)| *existing == name) {
                    Some((_, total)) => *total += chars,
                    None => self.0[at].pieces.push((name, chars)),
                }
            }
        }
    }

    let mut drafts = Drafts(Vec::new());

    for (index, part) in request.system.iter().enumerate() {
        let text = part.text.as_str();
        if let Some(files) = text.strip_prefix("# Project instructions") {
            let items: Vec<(String, usize)> = files
                .split("\n\n## ")
                .skip(1)
                .map(|file| (short_path(file.lines().next().unwrap_or_default()), file.len()))
                .collect();
            drafts.add_section(Kind::Project, text.len(), items, "Project instructions");
        } else if text.starts_with("# Skills") {
            let items = cap_pieces(parse_skills(text), LIST_PIECES, "skill", "skills");
            drafts.add_section(Kind::Skills, text.len(), items, "Skills");
        } else if text.starts_with("## Memory") || text.starts_with("## Project memory") {
            let items = cap_pieces(parse_memory_notes(text), LIST_PIECES, "note", "notes");
            drafts.add_section(Kind::Memory, text.len(), items, "Memory");
        } else if text == ULTRA_PROMPT || index > 1 {
            drafts.add(Kind::Instructions, "Ultra".into(), text.len());
        } else if index == 0 {
            drafts.add(Kind::Instructions, "How WackCode works".into(), text.len());
        } else {
            drafts.add(Kind::Instructions, "Guide to this chat".into(), text.len());
        }
    }

    let (mut builtin, mut mcp, mut searchable) = ((0, 0), (0, 0), (0, 0));
    for tool in &request.tools {
        let chars = tool.name.len() + tool.description.len() + tool.input_schema.to_string().len();
        let group = if tool.deferred {
            &mut searchable
        } else if tool.name.starts_with("mcp__") {
            &mut mcp
        } else {
            &mut builtin
        };
        group.0 += 1;
        group.1 += chars;
    }
    drafts.add(Kind::Tools, plural(builtin.0, "built-in tool"), builtin.1);
    drafts.add(Kind::Tools, plural(mcp.0, "MCP tool"), mcp.1);
    drafts.add(Kind::Tools, plural(searchable.0, "tool found by search"), searchable.1);

    // A tool result names its call, not its tool: the call comes first in the conversation.
    let mut called: HashMap<&str, &str> = HashMap::new();
    let mut results: Vec<(String, usize)> = Vec::new();
    // After a compaction the first message is the summary of what was dropped.
    let summarised = request.messages.first().is_some_and(|first| {
        first.role == Role::User && matches!(first.content.as_slice(), [Block::Text { text }] if text.starts_with(crate::compaction::SUMMARY_HEADING))
    });
    for (index, message) in request.messages.iter().enumerate() {
        let note_tag = notes.get(index).and_then(Option::as_deref);
        for block in &message.content {
            match (block, message.role) {
                (Block::Text { text }, Role::User) if index == 0 && summarised => drafts.add(Kind::Summary, "Summary".into(), text.len()),
                (Block::Text { text }, Role::User) if note_tag.is_some() => {
                    drafts.add(Kind::AppNotes, note_label(note_tag.unwrap()).into(), text.len());
                }
                (Block::Text { text }, Role::User) => drafts.add(Kind::Messages, "You".into(), text.len()),
                (Block::Text { text }, Role::Assistant) => drafts.add(Kind::Messages, "Replies".into(), text.len()),
                (Block::Thinking { text, .. }, _) => drafts.add(Kind::Messages, "Thinking".into(), text.len()),
                (Block::ToolUse { id, name, input }, _) => {
                    called.insert(id, name);
                    drafts.add(Kind::Messages, "Tool calls".into(), name.len() + input.to_string().len());
                }
                (Block::ToolResult { tool_use_id, content, images, .. }, _) => {
                    let tool = called.get(tool_use_id.as_str()).copied().unwrap_or("Other").to_string();
                    let chars = content.len() + images.len() * IMAGE_CHARS;
                    match results.iter_mut().find(|(name, _)| *name == tool) {
                        Some((_, total)) => *total += chars,
                        None => results.push((tool, chars)),
                    }
                }
                (Block::Image { .. }, _) => drafts.add(Kind::Messages, "Pictures".into(), IMAGE_CHARS),
                (Block::Opaque { value, .. }, _) => drafts.add(Kind::Messages, "Replies".into(), value.to_string().len()),
            }
        }
    }
    results.sort_by_key(|(_, chars)| std::cmp::Reverse(*chars));
    let other: usize = results.iter().skip(RESULT_PIECES).map(|(_, chars)| chars).sum();
    results.truncate(RESULT_PIECES);
    for (tool, chars) in results {
        drafts.add(Kind::ToolResults, tool, chars);
    }
    drafts.add(Kind::ToolResults, "Other".into(), other);

    let mut drafts = drafts.0;

    let order = [
        Kind::Instructions,
        Kind::Tools,
        Kind::Project,
        Kind::Skills,
        Kind::Memory,
        Kind::Summary,
        Kind::AppNotes,
        Kind::Messages,
        Kind::ToolResults,
    ];
    drafts.sort_by_key(|draft| order.iter().position(|kind| *kind == draft.kind));

    let estimated_chars: usize = drafts.iter().map(|draft| draft.total_chars).sum();
    let total_tokens = if measured > 0 { measured } else { estimated_chars.div_ceil(4) as u64 };
    let group_weights: Vec<usize> = drafts.iter().map(|draft| draft.total_chars).collect();
    let group_tokens = apportion(&group_weights, total_tokens);

    let mut out = Vec::with_capacity(drafts.len());
    for (draft, tokens) in drafts.into_iter().zip(group_tokens) {
        if tokens == 0 {
            continue;
        }
        let piece_weights: Vec<usize> = draft.pieces.iter().map(|(_, chars)| *chars).collect();
        let piece_tokens = apportion(&piece_weights, tokens);
        let pieces: Vec<(String, u64)> = draft
            .pieces
            .into_iter()
            .zip(piece_tokens)
            .filter_map(|((name, _), piece)| (piece > 0).then_some((name, piece)))
            .collect();
        out.push(Part { kind: draft.kind, tokens, pieces });
    }
    out
}

fn note_label(tag: &str) -> &'static str {
    if tag.starts_with("contract:") {
        "Mode contract"
    } else if tag.starts_with("team:") {
        "Team mode"
    } else if tag.starts_with("task:") {
        "Background tasks"
    } else if tag.starts_with("agent:") {
        "Sub-agents"
    } else if tag.starts_with("canvas") {
        "Canvas"
    } else if tag.starts_with("mcp:") {
        "MCP"
    } else {
        "Other"
    }
}

fn parse_skills(text: &str) -> Vec<(String, usize)> {
    let mut items = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find("<skill>") {
        let after = &rest[open + "<skill>".len()..];
        let Some(close) = after.find("</skill>") else { break };
        let block = &after[..close];
        let len = "<skill>".len() + block.len() + "</skill>".len();
        if let Some(name) = xml_tag_text(block, "name") {
            items.push((name, len));
        }
        rest = &after[close + "</skill>".len()..];
    }
    if items.is_empty() {
        for line in text.lines() {
            if let Some(entry) = line.strip_prefix("- ") {
                let name = entry.split_once(':').map_or(entry, |(name, _)| name).trim();
                if !name.is_empty() {
                    items.push((name.to_string(), line.len()));
                }
            }
        }
    }
    items
}

fn xml_tag_text(block: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = block.find(&open)? + open.len();
    let end = block[start..].find(&close)?;
    let value = block[start..start + end].trim();
    (!value.is_empty()).then(|| {
        value
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&")
    })
}

fn parse_memory_notes(text: &str) -> Vec<(String, usize)> {
    let mut items = Vec::new();
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("- [") else { continue };
        let Some((_, after_kind)) = rest.split_once("] ") else { continue };
        let without_name = after_kind.rsplit_once(" (name: ").map_or(after_kind, |(head, _)| head);
        let title = without_name.split_once(" — ").map_or(without_name, |(title, _)| title).trim();
        if !title.is_empty() {
            items.push((title.to_string(), line.len()));
        }
    }
    items
}

fn cap_pieces(mut items: Vec<(String, usize)>, limit: usize, singular: &str, plural_noun: &str) -> Vec<(String, usize)> {
    items.sort_by_key(|(_, chars)| std::cmp::Reverse(*chars));
    if items.len() <= limit {
        return items;
    }
    let extra_count = items.len() - limit;
    let extra_chars: usize = items.drain(limit..).map(|(_, chars)| chars).sum();
    let label = if extra_count == 1 { format!("1 other {singular}") } else { format!("{extra_count} other {plural_noun}") };
    items.push((label, extra_chars));
    items
}

fn plural(count: usize, noun: &str) -> String {
    if count == 1 { format!("1 {noun}") } else { format!("{count} {noun}s") }
}

/// An instruction file as the popover names it: its folder and name.
fn short_path(path: &str) -> String {
    let parts: Vec<&str> = path.trim().rsplit('/').take(2).collect();
    parts.into_iter().rev().collect::<Vec<_>>().join("/")
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use wack_llm::{Message, SystemPart, ToolDef};

    use super::*;

    fn request() -> Request {
        Request {
            model: "m".into(),
            system: vec![
                SystemPart { text: "core ".repeat(40) },
                SystemPart { text: "guide ".repeat(20) },
                SystemPart { text: format!("# Project instructions\n\nintro\n\n## /code/app/AGENTS.md\n\n{}", "rule ".repeat(30)) },
                SystemPart {
                    text: "# Skills\n\n<available_skills>\n  <skill>\n    <name>pdf</name>\n    <description>reads PDFs &amp; forms</description>\n    <location>/s/pdf/SKILL.md</location>\n  </skill>\n  <skill>\n    <name>notes</name>\n    <description>writes notes</description>\n    <location>/s/notes/SKILL.md</location>\n  </skill>\n</available_skills>".into(),
                },
                SystemPart {
                    text: "## Project memory\n\nIntro.\n\n- [feedback] Run tests first — Before review (name: feedback_run-tests)\n- [user] Prefers tabs (name: user_tabs)\n\nFooter.".into(),
                },
            ],
            messages: vec![
                Message { role: Role::User, content: vec![Block::Text { text: "Plan rules ".repeat(15) }] },
                Message { role: Role::User, content: vec![Block::Text { text: "fix the tests".into() }] },
                Message {
                    role: Role::Assistant,
                    content: vec![Block::ToolUse { id: "a".into(), name: "read".into(), input: json!({"path": "src/lib.rs"}) }],
                },
                Message {
                    role: Role::User,
                    content: vec![Block::ToolResult { tool_use_id: "a".into(), content: "x".repeat(400), is_error: false, images: Vec::new() }],
                },
            ],
            tools: vec![
                ToolDef { name: "read".into(), description: "Reads a file".into(), input_schema: json!({}), deferred: false },
                ToolDef { name: "mcp__notes__find".into(), description: "Finds".into(), input_schema: json!({}), deferred: false },
            ],
            max_output_tokens: None,
            output_limit: None,
            effort: None,
            session_id: None,
        }
    }

    #[test]
    fn apportion_always_sums_exactly_to_total() {
        assert_eq!(apportion(&[1, 1, 1], 10), [4, 3, 3]);
        assert_eq!(apportion(&[0, 5], 7), [0, 7]);
        assert_eq!(apportion(&[100, 200], 0), [0, 0]);
        for total in [1, 7, 1_000, 9_300, 123_457] {
            let out = apportion(&[13, 29, 41, 7, 101], total);
            assert_eq!(out.iter().sum::<u64>(), total);
        }
    }

    #[test]
    fn the_parts_add_up_exactly_to_what_was_measured() {
        let notes = vec![Some("contract:plan".to_string()), None, None, None];
        for measured in [7, 1_000, 9_300, 40_000] {
            let parts = breakdown_with_notes(&request(), &notes, measured);
            let total: u64 = parts.iter().map(|part| part.tokens).sum();
            assert_eq!(total, measured);
            for part in &parts {
                let piece_sum: u64 = part.pieces.iter().map(|(_, tokens)| tokens).sum();
                assert_eq!(piece_sum, part.tokens, "{:?}", part.kind);
            }
        }
        let parts = breakdown_with_notes(&request(), &notes, 1_000);
        let kinds: Vec<Kind> = parts.iter().map(|part| part.kind).collect();
        assert_eq!(
            kinds,
            [
                Kind::Instructions,
                Kind::Tools,
                Kind::Project,
                Kind::Skills,
                Kind::Memory,
                Kind::AppNotes,
                Kind::Messages,
                Kind::ToolResults,
            ]
        );
    }

    #[test]
    fn each_part_names_its_pieces_including_individual_skills_memory_and_app_notes() {
        let notes = vec![Some("contract:plan".to_string()), None, None, None];
        let parts = breakdown_with_notes(&request(), &notes, 0);
        assert_eq!(pieces_of(&parts, Kind::Project), ["app/AGENTS.md"]);
        assert_eq!(pieces_of(&parts, Kind::Skills), ["pdf", "notes"]);
        assert_eq!(pieces_of(&parts, Kind::Memory), ["Run tests first", "Prefers tabs"]);
        assert_eq!(pieces_of(&parts, Kind::AppNotes), ["Mode contract"]);
        assert_eq!(pieces_of(&parts, Kind::Tools), ["1 built-in tool", "1 MCP tool"]);
        assert_eq!(pieces_of(&parts, Kind::ToolResults), ["read"]);
        assert_eq!(pieces_of(&parts, Kind::Messages), ["You", "Tool calls"]);

        // A customised Ultra instruction at the end of `system` still counts as "Ultra".
        let mut with_custom_ultra = request();
        with_custom_ultra.system.push(SystemPart { text: "Custom thorough instructions.".into() });
        let parts = breakdown_with_notes(&with_custom_ultra, &notes, 0);
        assert_eq!(pieces_of(&parts, Kind::Instructions), ["How WackCode works", "Guide to this chat", "Ultra"]);
    }

    #[test]
    fn long_skill_and_memory_lists_roll_overflow_into_other() {
        let mut skill_xml = String::from("# Skills\n\n<available_skills>\n");
        for i in 1..=10 {
            skill_xml.push_str(&format!(
                "  <skill>\n    <name>skill-{i}</name>\n    <description>{}</description>\n    <location>/s/{i}/SKILL.md</location>\n  </skill>\n",
                "d".repeat(i * 10)
            ));
        }
        skill_xml.push_str("</available_skills>");
        let mut mem_md = String::from("## Memory\n\n");
        for i in 1..=9 {
            mem_md.push_str(&format!("- [project] Note {i} — {} (name: project_n{i})\n", "x".repeat(i * 10)));
        }
        let req = Request {
            model: "m".into(),
            system: vec![SystemPart { text: skill_xml }, SystemPart { text: mem_md }],
            messages: Vec::new(),
            tools: Vec::new(),
            max_output_tokens: None,
            output_limit: None,
            effort: None,
            session_id: None,
        };
        let parts = breakdown(&req, 10_000);
        assert_eq!(pieces_of(&parts, Kind::Skills).len(), LIST_PIECES + 1);
        assert_eq!(pieces_of(&parts, Kind::Skills).last().unwrap(), "3 other skills");
        assert_eq!(pieces_of(&parts, Kind::Memory).len(), LIST_PIECES + 1);
        assert_eq!(pieces_of(&parts, Kind::Memory).last().unwrap(), "2 other notes");
    }

    fn pieces_of(parts: &[Part], kind: Kind) -> Vec<String> {
        parts.iter().find(|part| part.kind == kind).unwrap().pieces.iter().map(|(name, _)| name.clone()).collect()
    }
}
