use std::{
    collections::HashMap,
    fmt::Write as _,
    path::{Path, PathBuf},
};

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use wack_agent::{Loading, Tool, ToolContext, ToolOutput, ToolSpec, images::view};
use wack_llm::{Block, Image};

use crate::text::{MAX_BYTES, MAX_LINES, cut, looks_binary, parse, resolve};

/// Larger files are refused rather than loaded whole into memory.
const MAX_FILE_BYTES: u64 = 20 * 1024 * 1024;

/// Individual lines longer than this are truncated (unless `limit: 1` is explicitly requested),
/// protecting context against minified bundles, SVG paths, base64 data URIs and single-line JSON.
const MAX_LINE_BYTES: usize = 2_000;

/// Unparameterized reads (no explicit `limit`) on files/slices that exceed the full cap
/// (`MAX_LINES` / `MAX_BYTES`) return this initial window along with a `grep`-first hint.
const DEFAULT_LARGE_LINES: usize = 500;
const DEFAULT_LARGE_BYTES: usize = 24 * 1024;

/// Minimum formatted output size before unchanged re-read deduplication kicks in, so small
/// targeted slices always return verbatim.
const DEDUP_MIN_BYTES: usize = 4 * 1024;

/// Phrase carried in unchanged re-read stubs (also matched by `wack-ui` for the row's meta tag).
pub const UNCHANGED_MARKER: &str = "is unchanged since your earlier read in this conversation.";

pub struct Read;

#[derive(Deserialize)]
struct Input {
    #[serde(alias = "file_path")]
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

enum LineText<'a> {
    Whole(&'a str),
    Truncated { prefix: &'a str, total_bytes: usize },
}

impl<'a> LineText<'a> {
    fn for_line(line: &'a str, single_line_explicit: bool) -> Self {
        if !single_line_explicit && line.len() > MAX_LINE_BYTES {
            Self::Truncated { prefix: cut(line, MAX_LINE_BYTES), total_bytes: line.len() }
        } else {
            Self::Whole(line)
        }
    }

    fn formatted_len(&self, number: usize) -> usize {
        let prefix_len = digits(number) + 2;
        let body_len = match self {
            Self::Whole(line) => line.len(),
            Self::Truncated { prefix, total_bytes } => {
                prefix.len() + " … [line truncated: ".len() + digits(*total_bytes) + " bytes total]".len()
            }
        };
        prefix_len + body_len + 1
    }

    fn write_to(&self, out: &mut String, number: usize) {
        match self {
            Self::Whole(line) => {
                let _ = writeln!(out, "{number}: {line}");
            }
            Self::Truncated { prefix, total_bytes } => {
                let _ = writeln!(out, "{number}: {prefix} … [line truncated: {total_bytes} bytes total]");
            }
        }
    }
}

#[async_trait]
impl Tool for Read {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read".into(),
            description: format!(
                "Reads a text file, or shows you a picture file (PNG, JPEG, GIF, WebP, BMP or TIFF). Returns files up to {MAX_LINES} lines or {} KB whole with 1-based line numbers (e.g. 42: text); for larger files without an explicit limit, returns {DEFAULT_LARGE_LINES} lines or {} KB and notes how to continue (pass offset and limit up to {MAX_LINES} lines / {} KB, or use grep on the file first to jump to a specific section). Individual lines longer than {MAX_LINE_BYTES} bytes are truncated unless limit=1. Large unchanged ranges already in this conversation are not repeated. Omit the line-number prefix when passing old_text to edit.",
                MAX_BYTES / 1024,
                DEFAULT_LARGE_BYTES / 1024,
                MAX_BYTES / 1024,
            ),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "The file to read, absolute or relative to the working directory." },
                    "offset": { "type": "integer", "description": "The line to start from, counting from 1." },
                    "limit": { "type": "integer", "description": "The most lines to return." }
                },
                "required": ["path"]
            }),
            loading: Loading::Always,
            parallel_safe: true,
            hint: "read a file's contents".into(),
            guidelines: Vec::new(),
            ends_run: false,
            together: false,
        }
    }

    async fn run(&self, input: Value, context: &ToolContext<'_>) -> Result<ToolOutput, String> {
        let input: Input = parse(input)?;
        let path = resolve(context, "read", &input.path)?;
        let size = tokio::fs::metadata(&path).await.map_err(|error| format!("Could not read {}: {error}.", input.path))?;
        if size.is_dir() {
            return Err(format!("{} is a folder. Use ls to list it.", input.path));
        }
        if size.len() > MAX_FILE_BYTES {
            return Err(format!("{} is too large to read ({} MB). Search it with grep, or read part of it with a shell command.", input.path, size.len() / 1024 / 1024));
        }
        let bytes = tokio::fs::read(&path).await.map_err(|error| format!("Could not read {}: {error}.", input.path))?;
        // BMP and TIFF are shown as PNG: no provider takes them as they are.
        let bytes = view::as_png(&bytes).unwrap_or(bytes);
        if let Some(media) = view::media_type(&bytes) {
            // The agent makes the viewing copy and saves the original (`images::ingest`), and
            // leaves the picture out of the request when this model cannot view it.
            let (width, height) = view::dimensions(&bytes).unwrap_or_default();
            let text = format!("{} is a picture, {width} × {height} pixels.", input.path);
            return Ok(ToolOutput::with_images(text, vec![Image::new(media, view::encode(&bytes)).labelled(input.path.clone())]));
        }
        if looks_binary(&bytes) {
            return Err(format!("{} is not a text file.", input.path));
        }
        let text = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = text.lines().collect();
        if lines.is_empty() {
            return Ok("(The file is empty.)".to_string().into());
        }
        let start = input.offset.unwrap_or(1).max(1) - 1;
        if start >= lines.len() {
            return Err(format!("The file has only {} lines.", lines.len()));
        }

        let single_line_explicit = input.limit == Some(1);
        let large_default = input.limit.is_none() && !fits_in_cap(&lines[start..], start, single_line_explicit);
        let (most_lines, max_bytes) = if large_default {
            (DEFAULT_LARGE_LINES, DEFAULT_LARGE_BYTES)
        } else {
            (input.limit.unwrap_or(MAX_LINES).clamp(1, MAX_LINES), MAX_BYTES)
        };

        let mut shown = String::new();
        let mut end = start;
        while end < lines.len() && end - start < most_lines {
            let line = lines[end];
            let number = end + 1;
            let entry = LineText::for_line(line, single_line_explicit);
            let entry_len = entry.formatted_len(number);
            if shown.len() + entry_len > max_bytes {
                if end == start {
                    // One line larger than a whole result (only reachable when `limit == 1`
                    // bypasses `MAX_LINE_BYTES`): show its start rather than nothing.
                    let prefix_len = digits(number) + 2;
                    let _ = write!(shown, "{number}: ");
                    shown.push_str(cut(line, max_bytes.saturating_sub(prefix_len)));
                    shown.push_str("\n[This line is too long to show in full.]\n");
                    end += 1;
                }
                break;
            }
            entry.write_to(&mut shown, number);
            end += 1;
        }

        if shown.len() >= DEDUP_MIN_BYTES && is_unchanged_in_context(&path, &shown, context) {
            let stub = if end < lines.len() {
                format!(
                    "[{} (lines {}-{} of {}) {UNCHANGED_MARKER} Use grep on this file or pass offset={} to read further.]",
                    input.path,
                    start + 1,
                    end,
                    lines.len(),
                    end + 1
                )
            } else {
                format!(
                    "[{} (lines {}-{} of {}) {UNCHANGED_MARKER}]",
                    input.path,
                    start + 1,
                    end,
                    lines.len()
                )
            };
            return Ok(stub.into());
        }

        if end < lines.len() {
            if large_default {
                let _ = write!(
                    shown,
                    "\n[Lines {}-{} of {} ({}). Large file: use grep on this file to locate a specific symbol or section, or read with offset={} and limit.]",
                    start + 1,
                    end,
                    lines.len(),
                    format_size(bytes.len()),
                    end + 1
                );
            } else {
                let _ = write!(shown, "\n[Lines {}-{} of {}. Continue with offset={}.]", start + 1, end, lines.len(), end + 1);
            }
        }
        Ok(shown.into())
    }
}

fn fits_in_cap(slice: &[&str], start: usize, single_line_explicit: bool) -> bool {
    if slice.len() > MAX_LINES {
        return false;
    }
    let mut total = 0usize;
    for (offset, line) in slice.iter().enumerate() {
        let entry = LineText::for_line(line, single_line_explicit);
        total += entry.formatted_len(start + offset + 1);
        if total > MAX_BYTES {
            return false;
        }
    }
    true
}

fn format_size(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{} KB", bytes.div_ceil(1024))
    }
}

fn canonical_or_owned(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// True when `shown` (numbered lines already formatted from the current file on disk) appears
/// verbatim in an intact, non-cleared earlier `read` of `target` in `context.seen.messages`, with
/// no intervening `edit`/`write` on `target` and without two consecutive dedup stubs in a row.
fn is_unchanged_in_context(target: &Path, shown: &str, context: &ToolContext<'_>) -> bool {
    let messages = context.seen.messages;
    if messages.is_empty() {
        return false;
    }
    let window = context.seen.settings.and_then(|settings| settings.context_window);
    let cleared = wack_agent::reads::cleared_ids(messages, window);
    let target = canonical_or_owned(target);

    enum CallKind {
        Read,
        Mutate,
    }

    let mut calls: HashMap<&str, CallKind> = HashMap::new();
    let mut intact_reads: Vec<&str> = Vec::new();
    let mut last_was_stub = false;

    for message in messages {
        for block in &message.content {
            match block {
                Block::ToolUse { id, name, input } if matches!(name.as_str(), "read" | "edit" | "write") => {
                    let Some(raw) = input["path"].as_str().or_else(|| input["file_path"].as_str()) else {
                        continue;
                    };
                    let Ok(resolved) = resolve(context, name, raw) else {
                        continue;
                    };
                    if canonical_or_owned(&resolved) != target {
                        continue;
                    }
                    if name == "read" {
                        calls.insert(id.as_str(), CallKind::Read);
                    } else {
                        calls.insert(id.as_str(), CallKind::Mutate);
                        // Any edit/write (successful or failed) invalidates prior reads for dedup
                        // so the model always receives fresh text afterwards.
                        intact_reads.clear();
                        last_was_stub = false;
                    }
                }
                Block::ToolResult { tool_use_id, content, is_error, images } => match calls.get(tool_use_id.as_str()) {
                    Some(CallKind::Mutate) => {
                        intact_reads.clear();
                        last_was_stub = false;
                    }
                    Some(CallKind::Read) if !is_error && images.is_empty() => {
                        if cleared.contains(tool_use_id.as_str()) {
                            continue;
                        }
                        if content.contains(UNCHANGED_MARKER) {
                            last_was_stub = true;
                        } else {
                            last_was_stub = false;
                            intact_reads.push(content.as_str());
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }
    }

    !last_was_stub && intact_reads.iter().any(|prior| contains_numbered_block(prior, shown))
}

/// True when `needle` (one or more `\n`-terminated numbered lines) appears verbatim on a line
/// boundary inside `haystack`, so `"1: foo\n"` never matches inside `"11: foo\n"`.
fn contains_numbered_block(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    let mut offset = 0;
    while let Some(pos) = haystack[offset..].find(needle) {
        let abs = offset + pos;
        let at_line_start = abs == 0 || haystack.as_bytes()[abs - 1] == b'\n';
        let at_line_end = abs + needle.len() == haystack.len()
            || needle.ends_with('\n')
            || haystack.as_bytes()[abs + needle.len()] == b'\n';
        if at_line_start && at_line_end {
            return true;
        }
        offset = abs + 1;
        while offset < haystack.len() && !haystack.is_char_boundary(offset) {
            offset += 1;
        }
    }
    false
}

fn digits(mut n: usize) -> usize {
    let mut count = 1;
    while n >= 10 {
        n /= 10;
        count += 1;
    }
    count
}

#[cfg(test)]
mod tests {
    use wack_agent::{Seen, Settings};
    use wack_llm::{Message, Role};

    use super::*;

    fn context(folder: &tempfile::TempDir) -> ToolContext<'static> {
        ToolContext::detached(folder.path().to_path_buf())
    }

    fn context_with_history<'a>(folder: &tempfile::TempDir, messages: &'a [Message], settings: Option<&'a Settings>) -> ToolContext<'a> {
        let mut ctx = ToolContext::detached(folder.path().to_path_buf());
        ctx.seen = Seen { messages, settings, ..Seen::default() };
        ctx
    }

    fn read_pair(id: &str, path: &str, result: impl Into<String>) -> [Message; 2] {
        [
            Message {
                role: Role::Assistant,
                content: vec![Block::ToolUse { id: id.into(), name: "read".into(), input: json!({ "path": path }) }],
            },
            Message {
                role: Role::User,
                content: vec![Block::ToolResult { tool_use_id: id.into(), content: result.into(), is_error: false, images: Vec::new() }],
            },
        ]
    }

    fn edit_pair(id: &str, path: &str, result: &str, is_error: bool) -> [Message; 2] {
        [
            Message {
                role: Role::Assistant,
                content: vec![Block::ToolUse { id: id.into(), name: "edit".into(), input: json!({ "path": path, "edits": [] }) }],
            },
            Message {
                role: Role::User,
                content: vec![Block::ToolResult { tool_use_id: id.into(), content: result.into(), is_error, images: Vec::new() }],
            },
        ]
    }

    fn test_settings(context_window: Option<u64>) -> Settings {
        Settings {
            model: "m".into(),
            model_name: None,
            effort: None,
            output_limit: None,
            context_window,
            accepts_images: true,
            ultra: false,
            ultra_prompt: None,
            compaction_prompt: None,
            commit_attribution: false,
            session_id: None,
            auto_retry: true,
        }
    }

    #[test]
    fn formatted_line_length_matches_written_bytes() {
        for (number, line, single) in [
            (1, "hello", false),
            (42, "", false),
            (999, &"é".repeat(1_500), false),
            (1_234, &"a".repeat(3_500), false),
            (1, &"a".repeat(3_500), true),
        ] {
            let entry = LineText::for_line(line, single);
            let mut out = String::new();
            entry.write_to(&mut out, number);
            assert_eq!(entry.formatted_len(number), out.len());
        }
    }

    #[tokio::test]
    async fn a_picture_file_comes_back_as_a_picture() {
        let folder = tempfile::tempdir().unwrap();
        let mut png = Vec::new();
        image::DynamicImage::new_rgb8(3, 2).write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
        std::fs::write(folder.path().join("logo.png"), &png).unwrap();
        let output = Read.run(json!({ "path": "logo.png" }), &context(&folder)).await.unwrap();
        assert_eq!(output.text, "logo.png is a picture, 3 × 2 pixels.");
        assert_eq!(output.images.len(), 1);
        assert_eq!(output.images[0].media_type, "image/png");
        assert_eq!(output.images[0].label.as_deref(), Some("logo.png"));
        assert_eq!(view::decode(&output.images[0].data).unwrap(), png);
    }

    #[tokio::test]
    async fn a_bmp_comes_back_as_a_png_and_text_starting_bm_stays_text() {
        let folder = tempfile::tempdir().unwrap();
        let mut bmp = Vec::new();
        image::DynamicImage::new_rgb8(4, 2).write_to(&mut std::io::Cursor::new(&mut bmp), image::ImageFormat::Bmp).unwrap();
        std::fs::write(folder.path().join("old.bmp"), &bmp).unwrap();
        std::fs::write(folder.path().join("notes.txt"), "BMW service notes\n").unwrap();
        let output = Read.run(json!({ "path": "old.bmp" }), &context(&folder)).await.unwrap();
        assert_eq!(output.text, "old.bmp is a picture, 4 × 2 pixels.");
        assert_eq!(output.images[0].media_type, "image/png");
        assert_eq!(Read.run(json!({ "path": "notes.txt" }), &context(&folder)).await.unwrap().text, "1: BMW service notes\n");
    }

    #[tokio::test]
    async fn reads_a_file_whole_and_in_parts_with_line_numbers() {
        let folder = tempfile::tempdir().unwrap();
        let body: String = (1..=10).map(|line| format!("line {line}\n")).collect();
        let expected: String = (1..=10).map(|line| format!("{line}: line {line}\n")).collect();
        std::fs::write(folder.path().join("a.txt"), &body).unwrap();
        let context = context(&folder);

        assert_eq!(Read.run(json!({ "path": "a.txt" }), &context).await.unwrap().text, expected);
        let part = Read.run(json!({ "path": "a.txt", "offset": 4, "limit": 2 }), &context).await.unwrap().text;
        assert_eq!(part, "4: line 4\n5: line 5\n\n[Lines 4-5 of 10. Continue with offset=6.]");
        assert!(Read.run(json!({ "path": "a.txt", "offset": 11 }), &context).await.unwrap_err().contains("only 10 lines"));
    }

    #[tokio::test]
    async fn medium_files_up_to_full_cap_still_return_whole() {
        let folder = tempfile::tempdir().unwrap();
        // ~35 KB / 800 lines: exceeds DEFAULT_LARGE_BYTES (24 KB) and DEFAULT_LARGE_LINES (500),
        // but fits inside MAX_BYTES (50 KB) and MAX_LINES (2000), so it must return whole.
        let body: String = (1..=800).map(|line| format!("line {line:03} {}\n", "x".repeat(30))).collect();
        assert!(body.len() > DEFAULT_LARGE_BYTES && body.len() < MAX_BYTES - 6_000);
        std::fs::write(folder.path().join("medium.txt"), &body).unwrap();

        let shown = Read.run(json!({ "path": "medium.txt" }), &context(&folder)).await.unwrap().text;
        assert!(shown.contains("1: line 001 "));
        assert!(shown.contains("800: line 800 "));
        assert!(!shown.contains("[Lines "), "whole file fits without truncation: {}", &shown[shown.len().saturating_sub(120)..]);
    }

    #[tokio::test]
    async fn oversized_files_use_initial_slice_by_default_and_full_cap_with_explicit_limit() {
        let folder = tempfile::tempdir().unwrap();
        let body: String = (1..=5_000).map(|line| format!("{line} {}\n", "x".repeat(40))).collect();
        std::fs::write(folder.path().join("big.txt"), body).unwrap();
        let ctx = context(&folder);

        // Default unparameterized read on >50 KB file caps at 500 lines / 24 KB with grep hint.
        let initial = Read.run(json!({ "path": "big.txt" }), &ctx).await.unwrap().text;
        assert!(initial.len() <= DEFAULT_LARGE_BYTES + 200);
        assert!(initial.contains("Large file: use grep on this file"), "{initial}");
        let next: usize = initial
            .rsplit_once("offset=")
            .unwrap()
            .1
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert!(next <= DEFAULT_LARGE_LINES + 1);
        assert!(initial.contains(&format!("\n{0}: {0} x", next - 1)) && !initial.contains(&format!("\n{next}: {next} x")));

        // Explicit `limit` honors up to MAX_LINES / MAX_BYTES (50 KB).
        let explicit = Read.run(json!({ "path": "big.txt", "offset": 1, "limit": 2_000 }), &ctx).await.unwrap().text;
        assert!(explicit.len() > DEFAULT_LARGE_BYTES + 10_000 && explicit.len() <= MAX_BYTES + 120);
        assert!(explicit.contains("Continue with offset="));
    }

    #[tokio::test]
    async fn per_line_cap_truncates_huge_lines_and_limit_one_bypasses_it() {
        let folder = tempfile::tempdir().unwrap();
        let long_line = "é".repeat(2_000); // 4,000 bytes (> MAX_LINE_BYTES)
        let normal_line = "a".repeat(1_800); // <= MAX_LINE_BYTES
        std::fs::write(folder.path().join("minified.js"), format!("{long_line}\n{normal_line}\n")).unwrap();
        let ctx = context(&folder);

        let shown = Read.run(json!({ "path": "minified.js" }), &ctx).await.unwrap().text;
        let out_lines: Vec<&str> = shown.lines().collect();
        assert_eq!(out_lines.len(), 2);
        assert!(out_lines[0].contains(" … [line truncated: 4000 bytes total]"));
        assert!(out_lines[0].len() < MAX_LINE_BYTES + 80);
        assert_eq!(out_lines[1], format!("2: {normal_line}"));

        // Explicit `limit: 1` bypasses the 2,000-byte per-line cap (still bounded by MAX_BYTES).
        let single = Read.run(json!({ "path": "minified.js", "offset": 1, "limit": 1 }), &ctx).await.unwrap().text;
        assert!(single.starts_with(&format!("1: {long_line}\n")));

        // Even with `limit: 1`, a single line larger than MAX_BYTES is safely cut.
        std::fs::write(folder.path().join("wide.txt"), "a".repeat(MAX_BYTES * 2)).unwrap();
        let cut_single = Read.run(json!({ "path": "wide.txt", "offset": 1, "limit": 1 }), &ctx).await.unwrap().text;
        assert!(cut_single.starts_with("1: aaa"));
        assert!(cut_single.contains("[This line is too long to show in full.]"));
        assert!(cut_single.len() <= MAX_BYTES + 64);

        // Default read of that same 100 KB single line truncates cleanly at MAX_LINE_BYTES.
        let cut_default = Read.run(json!({ "path": "wide.txt" }), &ctx).await.unwrap().text;
        assert!(cut_default.contains(&format!(" … [line truncated: {} bytes total]", MAX_BYTES * 2)));
        assert!(cut_default.len() < MAX_LINE_BYTES + 80);
    }

    #[tokio::test]
    async fn unchanged_large_rereads_are_deduplicated_with_safety_guards() {
        let folder = tempfile::tempdir().unwrap();
        let body: String = (1..=160).map(|line| format!("fn item_{line:03}() {{ let v = \"{}\"; }}\n", "x".repeat(25))).collect();
        std::fs::write(folder.path().join("src.rs"), &body).unwrap();

        let first = Read.run(json!({ "path": "src.rs" }), &context(&folder)).await.unwrap().text;
        assert!(first.len() >= DEDUP_MIN_BYTES);

        // 1. Exact re-read (including alternate relative/absolute spelling) returns a concise stub.
        let mut history: Vec<Message> = Vec::new();
        history.extend(read_pair("r1", "src.rs", first.clone()));
        history.push(Message {
            role: Role::Assistant,
            content: vec![Block::ToolUse { id: "r2".into(), name: "read".into(), input: json!({ "path": "./src.rs" }) }],
        });
        let deduped = Read.run(json!({ "path": "./src.rs" }), &context_with_history(&folder, &history, None)).await.unwrap().text;
        assert_eq!(deduped, format!("[./src.rs (lines 1-160 of 160) {UNCHANGED_MARKER}]"));

        // 2. Small targeted slice (< DEDUP_MIN_BYTES) still returns verbatim even when unchanged.
        let small_slice = Read
            .run(json!({ "path": "src.rs", "offset": 10, "limit": 20 }), &context_with_history(&folder, &history, None))
            .await
            .unwrap()
            .text;
        assert!(small_slice.starts_with("10: fn item_010"), "{small_slice}");

        // 3. Large unchanged sub-range (>= DEDUP_MIN_BYTES) inside the earlier read is deduplicated.
        let large_sub = Read
            .run(json!({ "path": "src.rs", "offset": 1, "limit": 120 }), &context_with_history(&folder, &history, None))
            .await
            .unwrap()
            .text;
        assert!(large_sub.contains(UNCHANGED_MARKER) && large_sub.contains("offset=121"), "{large_sub}");

        // 4. Consecutive retry escape hatch: after receiving a stub, calling read again returns full text.
        history.push(Message {
            role: Role::User,
            content: vec![Block::ToolResult { tool_use_id: "r2".into(), content: deduped, is_error: false, images: Vec::new() }],
        });
        history.push(Message {
            role: Role::Assistant,
            content: vec![Block::ToolUse { id: "r3".into(), name: "read".into(), input: json!({ "path": "src.rs" }) }],
        });
        let retried = Read.run(json!({ "path": "src.rs" }), &context_with_history(&folder, &history, None)).await.unwrap().text;
        assert_eq!(retried, first);

        // 5. After a failed edit on the same file, read returns fresh content (never a stub).
        let mut after_failed_edit: Vec<Message> = Vec::new();
        after_failed_edit.extend(read_pair("r1", "src.rs", first.clone()));
        after_failed_edit.extend(edit_pair("e1", "src.rs", "Edit 1: old_text was not found.", true));
        after_failed_edit.push(Message {
            role: Role::Assistant,
            content: vec![Block::ToolUse { id: "r2".into(), name: "read".into(), input: json!({ "path": "src.rs" }) }],
        });
        let fresh_after_err = Read
            .run(json!({ "path": "src.rs" }), &context_with_history(&folder, &after_failed_edit, None))
            .await
            .unwrap()
            .text;
        assert_eq!(fresh_after_err, first);

        // 6. If the file changes on disk externally, read returns the updated content.
        std::fs::write(folder.path().join("src.rs"), body.replace("item_050", "item_050_changed")).unwrap();
        let mut before_external: Vec<Message> = Vec::new();
        before_external.extend(read_pair("r1", "src.rs", first.clone()));
        before_external.push(Message {
            role: Role::Assistant,
            content: vec![Block::ToolUse { id: "r2".into(), name: "read".into(), input: json!({ "path": "src.rs" }) }],
        });
        let updated = Read
            .run(json!({ "path": "src.rs" }), &context_with_history(&folder, &before_external, None))
            .await
            .unwrap()
            .text;
        assert!(updated.contains("item_050_changed") && !updated.contains(UNCHANGED_MARKER));
    }

    #[tokio::test]
    async fn dedup_never_stubs_an_earlier_read_that_reads_prepare_will_clear() {
        let folder = tempfile::tempdir().unwrap();
        // ~25 KB file; on a 32k window keep=32 KB, batch=~21 KB -> triggers at ~53 KB.
        let body: String = (1..=300).map(|line| format!("let line_{line:03} = \"{}\";\n", "z".repeat(65))).collect();
        std::fs::write(folder.path().join("old.rs"), &body).unwrap();
        let first = Read.run(json!({ "path": "old.rs" }), &context(&folder)).await.unwrap().text;
        assert!(first.len() > 24_000);

        let mut history: Vec<Message> = vec![Message::user("go")];
        // `old.rs` is read first, followed by two other ~25 KB reads so total older reads (~75 KB)
        // exceed keep+batch (~53 KB) and `r1` enters `reads::cleared_ids`.
        history.extend(read_pair("r1", "old.rs", first.clone()));
        history.extend(read_pair("r2", "other1.rs", first.clone()));
        history.extend(read_pair("r3", "other2.rs", first.clone()));
        history.push(Message {
            role: Role::Assistant,
            content: vec![Block::ToolUse { id: "r4".into(), name: "read".into(), input: json!({ "path": "old.rs" }) }],
        });

        let settings = test_settings(Some(32_000));
        assert!(wack_agent::reads::cleared_ids(&history, settings.context_window).contains("r1"));
        let reread = Read
            .run(json!({ "path": "old.rs" }), &context_with_history(&folder, &history, Some(&settings)))
            .await
            .unwrap()
            .text;
        assert_eq!(reread, first, "must return full text when the prior read is about to be cleared");
    }

    #[tokio::test]
    async fn agent_loop_dedups_intact_reread_and_serves_fresh_read_on_clearing_boundary() {
        use std::sync::Arc;
        use wack_agent::{Agent, Control, Outcome, Profile, Registry, Session};
        use wack_llm::testing::{ScriptedProvider, call, say};

        let folder = tempfile::tempdir().unwrap();
        let make_file = |tag: &str| -> String {
            (1..=260).map(|line| format!("pub fn {tag}_{line:03}() {{ let s = \"{}\"; }}\n", "k".repeat(60))).collect()
        };
        std::fs::write(folder.path().join("a.rs"), make_file("alpha")).unwrap();
        std::fs::write(folder.path().join("b.rs"), make_file("beta")).unwrap();
        std::fs::write(folder.path().join("c.rs"), make_file("gamma")).unwrap();

        let steps = vec![
            call(&[("r1", "read", json!({ "path": "a.rs" }))]),
            // Immediate re-read of unchanged a.rs while r1 is intact -> deduplicated stub.
            call(&[("r2", "read", json!({ "path": "a.rs" }))]),
            call(&[("r3", "read", json!({ "path": "b.rs" }))]),
            call(&[("r4", "read", json!({ "path": "c.rs" }))]),
            // Now older reads = [r1 (~24KB), r3 (~24KB), r4 (~24KB)] (~72 KB >= 53 KB on 32k window),
            // so r1 enters reads::cleared_ids on this exact turn -> r5 must return full a.rs!
            call(&[("r5", "read", json!({ "path": "a.rs" }))]),
            say("Done."),
        ];

        let provider = ScriptedProvider::new(steps);
        let session = Session::create(&folder.path().join("chat.jsonl"), folder.path()).unwrap();
        let registry = Arc::new(Registry::new(vec![Arc::new(Read)]).unwrap());
        let mut agent = Agent::new(Arc::new(provider.clone()), registry, session, &Profile::code(), test_settings(Some(32_000)));
        assert_eq!(agent.run("inspect", &Control::new(), &|_| {}).await, Ok(Outcome::Done));

        let result_in_session = |id: &str| {
            agent
                .session()
                .messages()
                .iter()
                .flat_map(|m| &m.content)
                .find_map(|b| match b {
                    Block::ToolResult { tool_use_id, content, .. } if tool_use_id == id => Some(content.as_str()),
                    _ => None,
                })
                .unwrap()
                .to_string()
        };
        let r1 = result_in_session("r1");
        let r2 = result_in_session("r2");
        let r5 = result_in_session("r5");
        assert!(r1.contains("pub fn alpha_001"));
        assert!(r2.contains(UNCHANGED_MARKER), "r2 should deduplicate intact r1: {r2}");
        assert_eq!(r5, r1, "r5 must return full content when r1 crosses into cleared_ids");

        // Final provider request must carry r1 cleared and r5 verbatim.
        let final_req = provider.requests().last().unwrap().clone();
        let result_in_req = |id: &str| {
            final_req
                .messages
                .iter()
                .flat_map(|m| &m.content)
                .find_map(|b| match b {
                    Block::ToolResult { tool_use_id, content, .. } if tool_use_id == id => Some(content.as_str()),
                    _ => None,
                })
                .unwrap()
                .to_string()
        };
        assert!(result_in_req("r1").contains("Earlier read of a.rs"));
        assert_eq!(result_in_req("r5"), r1);
    }

    #[tokio::test]
    async fn refuses_what_is_not_a_text_file() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("image.png"), [0x89, b'P', b'N', b'G', 0, 0, 1]).unwrap();
        std::fs::write(folder.path().join("empty.txt"), "").unwrap();
        let context = context(&folder);
        assert!(Read.run(json!({ "path": "image.png" }), &context).await.unwrap_err().contains("not a text file"));
        assert!(Read.run(json!({ "path": "." }), &context).await.unwrap_err().contains("is a folder"));
        assert!(Read.run(json!({ "path": "missing.txt" }), &context).await.is_err());
        assert!(Read.run(json!({ "file": "a" }), &context).await.unwrap_err().contains("input is wrong"));
        assert_eq!(Read.run(json!({ "path": "empty.txt" }), &context).await.unwrap().text, "(The file is empty.)");
    }
}
