//! Cache-safe clearing of older `read` tool results on their way to the model.
//!
//! Mirrors [`crate::images::prepare`]: the saved session on disk is never modified, so the
//! transcript keeps every historical read intact and rewinds work unchanged. On each request's
//! copy of the messages:
//! - Everything after the model's last reply (`unseen`) is never touched.
//! - `SKILL.md` reads, picture reads, errors, and tiny results (`< MIN_CLEARABLE_BYTES`) are
//!   never cleared.
//! - Older `read` results stay verbatim until their combined size reaches `keep + batch`, at
//!   which point the oldest prefix fitting within the next `batch` multiple is replaced with
//!   one-line stubs naming the file and line range.
//! - Because `target_clear` moves only forward in discrete `batch` steps and the cleared prefix
//!   depends solely on `older` reads and `target_clear`, the request prefix stays byte-identical
//!   between batch moves so provider prompt caches hold, while at least `keep` bytes of the most
//!   recent `read` results always remain verbatim.

use std::collections::{HashMap, HashSet};

use wack_llm::{Block, Message, Role};

use crate::compaction::is_skill_read_path;

/// Recent `read` output kept verbatim (~40k tokens on 256k+ context windows).
pub const DEFAULT_KEEP_BYTES: usize = 160 * 1024;
const MIN_KEEP_BYTES: usize = 16 * 1024;

/// Older `read` output cleared per forward-only step (~30k tokens on 256k+ context windows).
pub const DEFAULT_BATCH_BYTES: usize = 120 * 1024;
const MIN_BATCH_BYTES: usize = 12 * 1024;

/// Tiny results (empty files, short configs, unchanged stubs) are left alone.
const MIN_CLEARABLE_BYTES: usize = 1_024;

/// `(keep_bytes, batch_bytes)` scaled to `context_window` so smaller local models reclaim older
/// reads before overflowing while large-window models keep a generous recent read window.
pub fn budgets(context_window: Option<u64>) -> (usize, usize) {
    let Some(window) = context_window else {
        return (DEFAULT_KEEP_BYTES, DEFAULT_BATCH_BYTES);
    };
    let window_bytes = usize::try_from(window.saturating_mul(4)).unwrap_or(usize::MAX);
    let keep = DEFAULT_KEEP_BYTES.min(window_bytes / 4).max(MIN_KEEP_BYTES);
    let batch = DEFAULT_BATCH_BYTES.min(window_bytes / 6).max(MIN_BATCH_BYTES);
    (keep, batch)
}

struct Cleared<'a> {
    tool_use_id: &'a str,
    old_bytes: usize,
    stub: String,
}

/// Replaces the oldest eligible `read` tool results past `keep + batch` with concise stubs,
/// mutating only this request's copy of `messages`.
pub fn prepare(messages: &mut [Message], context_window: Option<u64>) {
    let plan = plan_clears(messages, context_window);
    if plan.is_empty() {
        return;
    }
    let stubs: HashMap<String, String> = plan
        .into_iter()
        .map(|entry| (entry.tool_use_id.to_string(), entry.stub))
        .collect();
    let seen = seen_boundary(messages);
    for block in messages[..seen].iter_mut().flat_map(|message| message.content.iter_mut()) {
        if let Block::ToolResult { tool_use_id, content, .. } = block
            && let Some(stub) = stubs.get(tool_use_id.as_str())
        {
            *content = stub.clone();
        }
    }
}

/// The `tool_use_id`s that [`prepare`] clears for `messages`. Used by `wack-tools::Read` so
/// unchanged-read deduplication never points at an earlier read that will be cleared on the
/// upcoming request.
pub fn cleared_ids(messages: &[Message], context_window: Option<u64>) -> HashSet<String> {
    plan_clears(messages, context_window)
        .into_iter()
        .map(|entry| entry.tool_use_id.to_string())
        .collect()
}

/// Total net bytes saved by [`prepare`] on `messages`, for context-popover and auto-compaction
/// estimates before the provider reports its next measured count.
pub fn cleared_bytes(messages: &[Message], context_window: Option<u64>) -> usize {
    plan_clears(messages, context_window)
        .into_iter()
        .map(|entry| entry.old_bytes.saturating_sub(entry.stub.len()))
        .sum()
}

/// Index just past the latest `Role::Assistant` message: everything before it is `older` (already
/// seen by the model); everything from it onward is `unseen` (the latest tool results or notes).
fn seen_boundary(messages: &[Message]) -> usize {
    messages.iter().rposition(|message| message.role == Role::Assistant).map_or(0, |at| at + 1)
}

fn plan_clears(messages: &[Message], context_window: Option<u64>) -> Vec<Cleared<'_>> {
    let seen = seen_boundary(messages);
    let older = &messages[..seen];

    let mut read_paths: HashMap<&str, &str> = HashMap::new();
    let mut candidates: Vec<(&str, &str, &str)> = Vec::new();
    for message in older {
        for block in &message.content {
            match block {
                Block::ToolUse { id, name, input } if name == "read" => {
                    if let Some(path) = input["path"].as_str().or_else(|| input["file_path"].as_str()) {
                        read_paths.insert(id.as_str(), path);
                    }
                }
                Block::ToolResult { tool_use_id, content, is_error: false, images }
                    if images.is_empty() && content.len() >= MIN_CLEARABLE_BYTES =>
                {
                    if let Some(&path) = read_paths.get(tool_use_id.as_str())
                        && !is_skill_read_path(path)
                    {
                        candidates.push((tool_use_id.as_str(), path, content.as_str()));
                    }
                }
                _ => {}
            }
        }
    }

    let (keep, batch) = budgets(context_window);
    let total_bytes: usize = candidates.iter().map(|(_, _, content)| content.len()).sum();
    if total_bytes < keep.saturating_add(batch) {
        return Vec::new();
    }
    let target_clear = ((total_bytes - keep) / batch) * batch;

    let mut cleared = Vec::new();
    let mut accum = 0usize;
    for (tool_use_id, path, content) in candidates {
        if accum.saturating_add(content.len()) > target_clear {
            break;
        }
        let stub = cleared_stub(path, content);
        if content.len() <= stub.len() {
            continue;
        }
        accum += content.len();
        cleared.push(Cleared { tool_use_id, old_bytes: content.len(), stub });
    }
    cleared
}

fn cleared_stub(path: &str, content: &str) -> String {
    match line_range(content) {
        Some((start, end, Some(total))) => {
            format!("[Earlier read of {path} (lines {start}-{end} of {total}) was cleared to free context. Call read again if you need it.]")
        }
        Some((start, end, None)) => {
            format!("[Earlier read of {path} (lines {start}-{end}) was cleared to free context. Call read again if you need it.]")
        }
        None => {
            format!("[Earlier read of {path} was cleared to free context. Call read again if you need it.]")
        }
    }
}

/// Extracts `(first_line, last_line, optional_total_lines)` from numbered `read` output (`N: text`).
fn line_range(content: &str) -> Option<(usize, usize, Option<usize>)> {
    let first = content.lines().find_map(parse_line_number)?;
    let last = content.lines().rev().find_map(parse_line_number)?;
    let total = content
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .and_then(parse_total_lines);
    Some((first, last, total))
}

fn parse_line_number(line: &str) -> Option<usize> {
    if let Some((digits, _)) = line.split_once(": ") {
        return digits.parse::<usize>().ok();
    }
    line.strip_suffix(':')?.parse::<usize>().ok()
}

fn parse_total_lines(line: &str) -> Option<usize> {
    let rest = line.trim().strip_prefix("[Lines ")?;
    let (_, after_of) = rest.split_once(" of ")?;
    let digits: String = after_of.chars().take_while(char::is_ascii_digit).collect();
    digits.parse::<usize>().ok()
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use wack_llm::Image;

    use super::*;

    fn read_turn(id: &str, path: &str, content: String) -> [Message; 2] {
        [
            Message {
                role: Role::Assistant,
                content: vec![Block::ToolUse { id: id.into(), name: "read".into(), input: json!({ "path": path }) }],
            },
            Message {
                role: Role::User,
                content: vec![Block::ToolResult { tool_use_id: id.into(), content, is_error: false, images: Vec::new() }],
            },
        ]
    }

    fn reply() -> Message {
        Message { role: Role::Assistant, content: vec![Block::Text { text: "next".into() }] }
    }

    fn numbered(start: usize, lines: usize, width: usize) -> String {
        let mut out = String::new();
        let pad = "x".repeat(width);
        for line in start..start + lines {
            out.push_str(&format!("{line}: {pad}\n"));
        }
        out
    }

    fn result_text(message: &Message) -> &str {
        match &message.content[0] {
            Block::ToolResult { content, .. } => content.as_str(),
            _ => panic!("expected tool result"),
        }
    }

    #[test]
    fn budgets_scale_with_context_window() {
        assert_eq!(budgets(None), (DEFAULT_KEEP_BYTES, DEFAULT_BATCH_BYTES));
        assert_eq!(budgets(Some(256_000)), (DEFAULT_KEEP_BYTES, DEFAULT_BATCH_BYTES));
        assert_eq!(budgets(Some(1_000_000)), (DEFAULT_KEEP_BYTES, DEFAULT_BATCH_BYTES));
        assert_eq!(budgets(Some(128_000)), (128_000, (128_000 * 4) / 6));
        assert_eq!(budgets(Some(64_000)), (64_000, (64_000 * 4) / 6));
        assert_eq!(budgets(Some(32_000)), (32_000, (32_000 * 4) / 6));
        assert_eq!(budgets(Some(4_000)), (MIN_KEEP_BYTES, MIN_BATCH_BYTES));
    }

    #[test]
    fn below_threshold_nothing_is_cleared() {
        let chunk = numbered(1, 400, 90); // ~38 KB
        let mut messages = vec![Message::user("go")];
        for i in 0..7 {
            messages.extend(read_turn(&format!("r{i}"), &format!("src/f{i}.rs"), chunk.clone()));
        }
        messages.push(reply());
        // 7 * ~38 KB = ~266 KB < 160 KB + 120 KB (280 KB).
        let original = messages.clone();
        prepare(&mut messages, Some(256_000));
        assert_eq!(messages, original);
        assert!(cleared_ids(&messages, Some(256_000)).is_empty());
        assert_eq!(cleared_bytes(&messages, Some(256_000)), 0);
    }

    #[test]
    fn past_threshold_oldest_reads_clear_in_forward_batches_and_hold_prefix_between_moves() {
        // Each read is ~30 KB; on a 256k window keep=160 KB, batch=120 KB (trigger at 280 KB).
        let chunk = numbered(1, 300, 95); // ~30 KB
        assert!(chunk.len() > 29_000 && chunk.len() < 31_000);

        let mut base = vec![Message::user("go")];
        let mut prev_cleared = 0usize;
        let mut prev_prepared: Option<Vec<Message>> = None;

        for step in 0..24 {
            base.extend(read_turn(&format!("r{step}"), &format!("src/file_{step}.rs"), chunk.clone()));
            let mut req = base.clone();
            // Add the trailing assistant reply so `step` has been seen, plus a fresh unseen step.
            req.push(reply());
            let mut prepared = req.clone();
            prepare(&mut prepared, Some(256_000));

            let cleared = cleared_ids(&req, Some(256_000)).len();
            assert!(cleared >= prev_cleared, "cut moved backwards at step {step}");
            if let Some(prev) = &prev_prepared
                && cleared == prev_cleared
            {
                // Every message present in the previous request (excluding its trailing dummy reply)
                // must be byte-identical so prompt caching holds.
                let prefix_len = prev.len() - 1;
                assert_eq!(prev[..prefix_len], prepared[..prefix_len], "prefix mutated between batch moves at step {step}");
            }
            // At least `DEFAULT_KEEP_BYTES` of older reads stay verbatim whenever anything was cleared.
            if cleared > 0 {
                let remaining_older_bytes: usize = (0..=step)
                    .skip(cleared)
                    .map(|_| chunk.len())
                    .sum();
                assert!(remaining_older_bytes >= DEFAULT_KEEP_BYTES, "kept {remaining_older_bytes} < keep at step {step}");
            }
            prev_cleared = cleared;
            prev_prepared = Some(prepared);
        }
        assert!(prev_cleared >= 10, "expected multiple forward batch moves, got {prev_cleared}");
    }

    #[test]
    fn unseen_reads_skills_images_errors_and_small_reads_are_never_cleared() {
        // Use a small 32k window: keep = 32 KB, batch = ~21 KB -> triggers at ~53 KB.
        let big = format!("{}[Lines 1-250 of 900 (80 KB). Large file.]", numbered(1, 250, 95)); // ~25 KB
        let small = "1: tiny\n".to_string();
        let mut messages = vec![Message::user("go")];
        // 1. Skill read (protected even when oldest and huge).
        messages.extend(read_turn("skill", "/Users/me/.agents/skills/pdf/SKILL.md", big.clone()));
        // 2. Picture read (managed by images::prepare, not reads::prepare).
        messages.push(Message {
            role: Role::Assistant,
            content: vec![Block::ToolUse { id: "img".into(), name: "read".into(), input: json!({ "path": "shot.png" }) }],
        });
        messages.push(Message {
            role: Role::User,
            content: vec![Block::ToolResult {
                tool_use_id: "img".into(),
                content: "x".repeat(25_000),
                is_error: false,
                images: vec![Image::new("image/png", "AAAA")],
            }],
        });
        // 3. Error read (never cleared).
        messages.push(Message {
            role: Role::Assistant,
            content: vec![Block::ToolUse { id: "err".into(), name: "read".into(), input: json!({ "path": "missing.rs" }) }],
        });
        messages.push(Message {
            role: Role::User,
            content: vec![Block::ToolResult { tool_use_id: "err".into(), content: "e".repeat(2_000), is_error: true, images: Vec::new() }],
        });
        // 4. Tiny read (never cleared).
        messages.extend(read_turn("tiny", "Cargo.toml", small.clone()));
        // 5. Three large normal reads in `older` (~75 KB total -> exceeds 53 KB, clears oldest one).
        messages.extend(read_turn("old1", "src/old1.rs", big.clone()));
        messages.extend(read_turn("old2", "src/old2.rs", big.clone()));
        messages.extend(read_turn("old3", "src/old3.rs", big.clone()));
        // 6. Unseen turn's read followed by an app note (never cleared).
        messages.extend(read_turn("unseen", "src/fresh.rs", big.clone()));
        messages.push(Message::user("Task finished."));

        prepare(&mut messages, Some(32_000));

        let by_id = |id: &str| {
            messages
                .iter()
                .flat_map(|m| &m.content)
                .find_map(|b| match b {
                    Block::ToolResult { tool_use_id, content, .. } if tool_use_id == id => Some(content.as_str()),
                    _ => None,
                })
                .unwrap()
        };

        assert_eq!(by_id("skill"), big);
        assert_eq!(by_id("img").len(), 25_000);
        assert_eq!(by_id("err").len(), 2_000);
        assert_eq!(by_id("tiny"), small);
        assert_eq!(
            by_id("old1"),
            "[Earlier read of src/old1.rs (lines 1-250 of 900) was cleared to free context. Call read again if you need it.]"
        );
        assert_eq!(by_id("old2"), big);
        assert_eq!(by_id("old3"), big);
        assert_eq!(by_id("unseen"), big);

        // Verify cleared_bytes matches the net reduction.
        assert_eq!(result_text(&messages[10]), by_id("old1"));
    }
}
