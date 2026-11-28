use std::{
    collections::VecDeque,
    fmt::Write as _,
    fs::File,
    io::{BufRead, BufReader},
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use async_trait::async_trait;
use globset::{Glob, GlobMatcher};
use ignore::WalkState;
use regex::{Regex, RegexBuilder};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use wack_agent::{Loading, Tool, ToolContext, ToolOutput, ToolSpec};

use crate::{
    text::{MAX_BYTES, cut, display, looks_binary, parse, resolve},
    walk::walk_parallel,
};

const DEFAULT_LIMIT: usize = 100;
const MAX_LIMIT: usize = 1_000;
const MAX_LINE_BYTES: usize = 500;
/// Files larger than this are skipped during folder walks: they are almost never source.
const MAX_FILE_BYTES: u64 = 5 * 1024 * 1024;
/// Explicitly targeted single files (such as truncated `bash` task logs, capped at 64 MB) can be
/// streamed up to this size.
const MAX_EXPLICIT_FILE_BYTES: u64 = 64 * 1024 * 1024;

pub struct Grep;

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum OutputMode {
    #[default]
    Content,
    FilesWithMatches,
    Count,
}

#[derive(Deserialize)]
struct Input {
    pattern: String,
    path: Option<String>,
    glob: Option<String>,
    #[serde(default)]
    ignore_case: bool,
    #[serde(default)]
    literal: bool,
    #[serde(default)]
    context: usize,
    #[serde(default)]
    output_mode: OutputMode,
    limit: Option<usize>,
}

#[async_trait]
impl Tool for Grep {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "grep".into(),
            description: format!("Searches file contents for a regular expression. Respects .gitignore and skips binary files. Defaults to output_mode=\"content\" (path:line: text), or use \"files_with_matches\" for matching file paths or \"count\" for per-file match counts. Returns up to {DEFAULT_LIMIT} matches (or files) unless you set a limit."),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "A regular expression (Rust regex syntax), or plain text when literal is true." },
                    "path": { "type": "string", "description": "The folder or file to search. Defaults to the working directory." },
                    "glob": { "type": "string", "description": "Only search files matching this glob, such as *.rs or src/**/*.ts." },
                    "ignore_case": { "type": "boolean" },
                    "literal": { "type": "boolean", "description": "Treat the pattern as plain text." },
                    "context": { "type": "integer", "description": "Lines to show before and after each match (only for output_mode=\"content\")." },
                    "output_mode": {
                        "type": "string",
                        "enum": ["content", "files_with_matches", "count"],
                        "description": "What to return: matching lines (default), matching file paths only, or per-file match counts."
                    },
                    "limit": { "type": "integer", "description": format!("The most matches (or files) to return, up to {MAX_LIMIT}.") }
                },
                "required": ["pattern"]
            }),
            loading: Loading::Always,
            parallel_safe: true,
            hint: "search file contents by regular expression".into(),
            guidelines: Vec::new(),
            ends_run: false,
            together: false,
        }
    }

    async fn run(&self, input: Value, context: &ToolContext<'_>) -> Result<ToolOutput, String> {
        let input: Input = parse(input)?;
        let root = resolve(context, "grep", input.path.as_deref().unwrap_or("."))?;
        let cancel = context.cancel.clone();
        // File reading and matching block, so they run off the async threads.
        tokio::task::spawn_blocking(move || search(&input, &root, &cancel))
            .await
            .map_err(|error| format!("The search failed: {error}."))?
            .map(ToolOutput::from)
    }
}

pub(crate) fn glob_matcher(pattern: &str) -> Result<GlobMatcher, String> {
    Glob::new(pattern).map(|glob| glob.compile_matcher()).map_err(|error| format!("The glob is not valid: {error}."))
}

/// A glob with no slash names files anywhere; one with a slash is a path under the search root.
pub(crate) fn glob_matches(matcher: &GlobMatcher, pattern: &str, relative: &Path) -> bool {
    if pattern.contains('/') { matcher.is_match(relative) } else { relative.file_name().is_some_and(|name| matcher.is_match(name)) }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HitLine {
    Before,
    Match,
    After,
}

struct FileHit {
    name: String,
    /// `(kind, formatted_line)` for `Content` mode; empty for `FilesWithMatches`/`Count`.
    lines: Vec<(HitLine, String)>,
    /// Number of matching lines in this file (1 in `FilesWithMatches` since scanning stops early).
    matches: usize,
    /// True if this single file stopped mid-file because it reached `limit` or `MAX_BYTES`.
    truncated_in_file: bool,
}

fn search(input: &Input, root: &Path, cancel: &CancellationToken) -> Result<String, String> {
    if !root.exists() {
        return Err(format!("{} does not exist.", root.display()));
    }
    let pattern = if input.literal { regex::escape(&input.pattern) } else { input.pattern.clone() };
    let regex = RegexBuilder::new(&pattern)
        .case_insensitive(input.ignore_case)
        .build()
        .map_err(|error| format!("The pattern is not a valid regular expression: {error}"))?;
    let glob = input.glob.as_deref().map(glob_matcher).transpose()?;
    let limit = input.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let base = if root.is_dir() { root } else { root.parent().unwrap_or(root) };

    if root.is_file() {
        if cancel.is_cancelled() {
            return Err("The search was stopped.".to_string());
        }
        let relative = root.strip_prefix(base).unwrap_or(root);
        if let (Some(matcher), Some(pattern)) = (&glob, &input.glob)
            && !glob_matches(matcher, pattern, relative)
        {
            return Ok("No matches.".to_string());
        }
        if let Ok(meta) = std::fs::metadata(root)
            && meta.len() > MAX_EXPLICIT_FILE_BYTES
        {
            return Err(format!(
                "{} is too large to search ({} MB; limit is {} MB).",
                display(root, base),
                meta.len() / 1024 / 1024,
                MAX_EXPLICIT_FILE_BYTES / 1024 / 1024
            ));
        }
        let mut buf = Vec::with_capacity(4_096);
        let hit = search_file(root, &display(root, base), &regex, input.output_mode, input.context, limit, MAX_BYTES, cancel, &mut buf)
            .map_err(|()| "The search was stopped.".to_string())?;
        let hits = hit.into_iter().collect();
        return Ok(format_hits(hits, input.output_mode, input.context, limit, false));
    }

    let cancelled = AtomicBool::new(false);
    let stopped = AtomicBool::new(false);
    let approx_items = AtomicUsize::new(0);
    let approx_bytes = AtomicUsize::new(0);
    let hits: Mutex<Vec<FileHit>> = Mutex::new(Vec::new());

    walk_parallel(root).run(|| {
        let mut buf = Vec::with_capacity(4_096);
        let regex = &regex;
        let glob = &glob;
        let glob_pattern = &input.glob;
        let mode = input.output_mode;
        let context = input.context;
        let cancelled = &cancelled;
        let stopped = &stopped;
        let approx_items = &approx_items;
        let approx_bytes = &approx_bytes;
        let hits = &hits;

        Box::new(move |entry| {
            if cancel.is_cancelled() {
                cancelled.store(true, Ordering::Relaxed);
                return WalkState::Quit;
            }
            if stopped.load(Ordering::Relaxed) {
                return WalkState::Quit;
            }
            let Ok(entry) = entry else {
                return WalkState::Continue;
            };
            if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                return WalkState::Continue;
            }
            let path = entry.path();
            let relative = path.strip_prefix(base).unwrap_or(path);
            if let (Some(matcher), Some(pattern)) = (glob, glob_pattern)
                && !glob_matches(matcher, pattern, relative)
            {
                return WalkState::Continue;
            }
            if entry.metadata().is_ok_and(|metadata| metadata.len() > MAX_FILE_BYTES) {
                return WalkState::Continue;
            }
            let name = display(path, base);
            let hit = match search_file(path, &name, regex, mode, context, limit, MAX_BYTES, cancel, &mut buf) {
                Ok(Some(hit)) => hit,
                Ok(None) => return WalkState::Continue,
                Err(_) => {
                    cancelled.store(true, Ordering::Relaxed);
                    return WalkState::Quit;
                }
            };
            let added_items = match mode {
                OutputMode::Content => hit.matches,
                OutputMode::FilesWithMatches | OutputMode::Count => 1,
            };
            let added_bytes: usize = match mode {
                OutputMode::Content => hit.lines.iter().map(|(_, line)| line.len() + 1).sum(),
                OutputMode::FilesWithMatches => hit.name.len() + 1,
                OutputMode::Count => hit.name.len() + 2 + digits(hit.matches) + 1,
            };
            let truncated = hit.truncated_in_file;
            hits.lock().unwrap().push(hit);
            let total_items = approx_items.fetch_add(added_items, Ordering::Relaxed) + added_items;
            let total_bytes = approx_bytes.fetch_add(added_bytes, Ordering::Relaxed) + added_bytes;
            // Only stop early once strictly past `limit` (or at byte cap / mid-file cut), so an
            // exact-limit result doesn't falsely report `[Stopped at N ...]` when nothing more exists.
            if truncated || total_items > limit || total_bytes > MAX_BYTES {
                stopped.store(true, Ordering::Relaxed);
                return WalkState::Quit;
            }
            WalkState::Continue
        })
    });

    if cancel.is_cancelled() || cancelled.load(Ordering::Relaxed) {
        return Err("The search was stopped.".to_string());
    }
    let mut hits = hits.into_inner().unwrap();
    hits.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(format_hits(hits, input.output_mode, input.context, limit, stopped.load(Ordering::Relaxed)))
}

#[allow(clippy::too_many_arguments)]
fn search_file(
    path: &Path,
    name: &str,
    regex: &Regex,
    mode: OutputMode,
    context: usize,
    match_limit: usize,
    byte_limit: usize,
    cancel: &CancellationToken,
    buf: &mut Vec<u8>,
) -> Result<Option<FileHit>, ()> {
    let Ok(file) = File::open(path) else {
        return Ok(None);
    };
    let mut reader = BufReader::with_capacity(8_192, file);
    let Ok(head) = reader.fill_buf() else {
        return Ok(None);
    };
    if head.is_empty() || looks_binary(head) {
        return Ok(None);
    }

    match mode {
        OutputMode::FilesWithMatches => {
            let mut line_num = 0usize;
            loop {
                if line_num.is_multiple_of(512) && cancel.is_cancelled() {
                    return Err(());
                }
                buf.clear();
                let Ok(read) = reader.read_until(b'\n', buf) else {
                    return Ok(None);
                };
                if read == 0 {
                    break;
                }
                line_num += 1;
                let line = trim_line_end(buf);
                let text = String::from_utf8_lossy(line);
                if regex.is_match(&text) {
                    return Ok(Some(FileHit { name: name.to_string(), lines: Vec::new(), matches: 1, truncated_in_file: false }));
                }
                shrink_if_huge(buf);
            }
            Ok(None)
        }
        OutputMode::Count => {
            let mut matches = 0usize;
            let mut line_num = 0usize;
            loop {
                if line_num.is_multiple_of(512) && cancel.is_cancelled() {
                    return Err(());
                }
                buf.clear();
                let Ok(read) = reader.read_until(b'\n', buf) else {
                    return Ok(None);
                };
                if read == 0 {
                    break;
                }
                line_num += 1;
                let line = trim_line_end(buf);
                let text = String::from_utf8_lossy(line);
                if regex.is_match(&text) {
                    matches += 1;
                }
                shrink_if_huge(buf);
            }
            Ok((matches > 0).then(|| FileHit { name: name.to_string(), lines: Vec::new(), matches, truncated_in_file: false }))
        }
        OutputMode::Content => {
            let mut out_lines: Vec<(HitLine, String)> = Vec::new();
            let mut bytes = 0usize;
            let mut matches = 0usize;
            let mut truncated_in_file = false;
            let mut before: VecDeque<(usize, String)> = VecDeque::with_capacity(context);
            let mut after_remaining = 0usize;
            let mut last_printed = 0usize;
            let mut line_num = 0usize;

            loop {
                if line_num.is_multiple_of(512) && cancel.is_cancelled() {
                    return Err(());
                }
                buf.clear();
                let Ok(read) = reader.read_until(b'\n', buf) else {
                    return Ok(None);
                };
                if read == 0 {
                    break;
                }
                line_num += 1;
                let line_bytes = trim_line_end(buf);
                let text = String::from_utf8_lossy(line_bytes);
                if regex.is_match(&text) {
                    if matches == match_limit || bytes > byte_limit {
                        truncated_in_file = true;
                        break;
                    }
                    matches += 1;
                    while before.front().is_some_and(|(n, _)| *n <= last_printed) {
                        before.pop_front();
                    }
                    let first_to_print = before.front().map_or(line_num, |(n, _)| *n);
                    if context > 0 && last_printed > 0 && first_to_print > last_printed + 1 {
                        out_lines.push((HitLine::Before, "--".to_string()));
                        bytes += 3;
                    }
                    while let Some((n, ctx_text)) = before.pop_front() {
                        let formatted = format!("{name}-{n}- {ctx_text}");
                        bytes += formatted.len() + 1;
                        out_lines.push((HitLine::Before, formatted));
                    }
                    let formatted = format!("{name}:{line_num}: {}", cut(&text, MAX_LINE_BYTES));
                    bytes += formatted.len() + 1;
                    out_lines.push((HitLine::Match, formatted));
                    last_printed = line_num;
                    after_remaining = context;
                } else if after_remaining > 0 {
                    if bytes <= byte_limit {
                        let formatted = format!("{name}-{line_num}- {}", cut(&text, MAX_LINE_BYTES));
                        bytes += formatted.len() + 1;
                        out_lines.push((HitLine::After, formatted));
                        last_printed = line_num;
                    }
                    after_remaining -= 1;
                } else if context > 0 && matches < match_limit {
                    if before.len() == context {
                        before.pop_front();
                    }
                    before.push_back((line_num, cut(&text, MAX_LINE_BYTES).to_string()));
                }
                shrink_if_huge(buf);
            }

            Ok((matches > 0).then(|| FileHit { name: name.to_string(), lines: out_lines, matches, truncated_in_file }))
        }
    }
}

fn trim_line_end(buf: &[u8]) -> &[u8] {
    let buf = buf.strip_suffix(b"\n").unwrap_or(buf);
    buf.strip_suffix(b"\r").unwrap_or(buf)
}

fn shrink_if_huge(buf: &mut Vec<u8>) {
    if buf.capacity() > 64 * 1024 {
        buf.clear();
        buf.shrink_to(4_096);
    }
}

fn digits(mut n: usize) -> usize {
    let mut count = 1;
    while n >= 10 {
        n /= 10;
        count += 1;
    }
    count
}

fn format_hits(hits: Vec<FileHit>, mode: OutputMode, context: usize, limit: usize, walker_stopped: bool) -> String {
    if hits.is_empty() {
        return "No matches.".to_string();
    }
    let mut out = String::new();
    let mut shown = 0usize;
    let mut stopped_early = walker_stopped;

    match mode {
        OutputMode::FilesWithMatches => {
            for hit in hits {
                if shown == limit || out.len() > MAX_BYTES {
                    stopped_early = true;
                    break;
                }
                let _ = writeln!(out, "{}", hit.name);
                shown += 1;
            }
            if stopped_early {
                let _ = write!(out, "\n[Stopped at {shown} files. Narrow the pattern or path, or set a higher limit.]");
            }
        }
        OutputMode::Count => {
            for hit in hits {
                if shown == limit || out.len() > MAX_BYTES {
                    stopped_early = true;
                    break;
                }
                let _ = writeln!(out, "{}: {}", hit.name, hit.matches);
                shown += 1;
            }
            if stopped_early {
                let _ = write!(out, "\n[Stopped at {shown} files. Narrow the pattern or path, or set a higher limit.]");
            }
        }
        OutputMode::Content => {
            for (file_idx, hit) in hits.into_iter().enumerate() {
                if hit.truncated_in_file {
                    stopped_early = true;
                }
                if shown >= limit || out.len() > MAX_BYTES {
                    stopped_early = true;
                    break;
                }
                if context > 0 && file_idx > 0 && !out.is_empty() {
                    out.push_str("--\n");
                }
                let mut hit_cap = false;
                for (kind, line) in hit.lines {
                    if (shown >= limit && kind != HitLine::After) || out.len() > MAX_BYTES {
                        stopped_early = true;
                        hit_cap = true;
                        break;
                    }
                    out.push_str(&line);
                    out.push('\n');
                    if kind == HitLine::Match {
                        shown += 1;
                    }
                }
                if hit_cap {
                    break;
                }
            }
            if stopped_early {
                let _ = write!(out, "\n[Stopped at {shown} matches. Narrow the pattern or path, or set a higher limit.]");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project() -> tempfile::TempDir {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        std::fs::create_dir_all(root.join("src/deep")).unwrap();
        std::fs::create_dir_all(root.join("target")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".gitignore"), "target/\n").unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {\n    parse();\n}\n\nfn parse() {}\n").unwrap();
        std::fs::write(root.join("src/deep/lexer.ts"), "export function Parse() {}\n").unwrap();
        std::fs::write(root.join("target/out.rs"), "fn parse() {}\n").unwrap();
        std::fs::write(root.join(".git/config"), "parse\n").unwrap();
        std::fs::write(root.join(".env.example"), "PARSE_MODE=fast\n").unwrap();
        std::fs::write(root.join("blob.bin"), b"parse\0parse").unwrap();
        folder
    }

    async fn grep(folder: &tempfile::TempDir, input: Value) -> String {
        let context = ToolContext::detached(folder.path().to_path_buf());
        Grep.run(input, &context).await.unwrap().text
    }

    #[tokio::test]
    async fn finds_matches_and_skips_ignored_binary_and_git_files() {
        let folder = project();
        assert_eq!(grep(&folder, json!({ "pattern": "parse" })).await, "src/main.rs:2:     parse();\nsrc/main.rs:5: fn parse() {}\n");
        let any_case = grep(&folder, json!({ "pattern": "parse", "ignore_case": true })).await;
        assert_eq!(
            any_case,
            ".env.example:1: PARSE_MODE=fast\nsrc/deep/lexer.ts:1: export function Parse() {}\nsrc/main.rs:2:     parse();\nsrc/main.rs:5: fn parse() {}\n",
            "parallel walk results are deterministically sorted by path"
        );
        assert!(!any_case.contains("target") && !any_case.contains(".git/") && !any_case.contains("blob"));
    }

    #[tokio::test]
    async fn supports_files_with_matches_and_count_output_modes() {
        let folder = project();
        let files = grep(&folder, json!({ "pattern": "parse", "ignore_case": true, "output_mode": "files_with_matches" })).await;
        assert_eq!(files, ".env.example\nsrc/deep/lexer.ts\nsrc/main.rs\n");

        let counts = grep(&folder, json!({ "pattern": "parse", "ignore_case": true, "output_mode": "count" })).await;
        assert_eq!(counts, ".env.example: 1\nsrc/deep/lexer.ts: 1\nsrc/main.rs: 2\n");

        let limited = grep(&folder, json!({ "pattern": "parse", "ignore_case": true, "output_mode": "files_with_matches", "limit": 2 })).await;
        assert!(limited.contains("[Stopped at 2 files."), "{limited}");
    }

    #[tokio::test]
    async fn narrows_by_glob_path_and_literal_text() {
        let folder = project();
        assert_eq!(grep(&folder, json!({ "pattern": "parse", "ignore_case": true, "glob": "*.ts" })).await, "src/deep/lexer.ts:1: export function Parse() {}\n");
        assert_eq!(grep(&folder, json!({ "pattern": "Parse", "glob": "src/**/*.ts" })).await.lines().count(), 1);
        assert_eq!(grep(&folder, json!({ "pattern": "parse()", "literal": true, "path": "src/main.rs" })).await.lines().count(), 2);
        assert_eq!(grep(&folder, json!({ "pattern": "parse()" })).await.lines().count(), 2, "an empty group still matches");
        assert_eq!(grep(&folder, json!({ "pattern": "nothing_here" })).await, "No matches.");
    }

    #[tokio::test]
    async fn shows_context_once_with_separators_and_stops_at_the_limit() {
        let folder = project();
        let with_context = grep(&folder, json!({ "pattern": "parse", "context": 1 })).await;
        assert_eq!(
            with_context,
            "src/main.rs-1- fn main() {\nsrc/main.rs:2:     parse();\nsrc/main.rs-3- }\nsrc/main.rs-4- \nsrc/main.rs:5: fn parse() {}\n"
        );
        // Non-adjacent matches in the same file emit `--` between hunks.
        std::fs::write(folder.path().join("spaced.txt"), "hit1\n2\n3\n4\n5\nhit2\n").unwrap();
        let separated = grep(&folder, json!({ "pattern": "hit", "path": "spaced.txt", "context": 1 })).await;
        assert_eq!(separated, "spaced.txt:1: hit1\nspaced.txt-2- 2\n--\nspaced.txt-5- 5\nspaced.txt:6: hit2\n");

        let limited = grep(&folder, json!({ "pattern": "parse", "limit": 1 })).await;
        assert!(limited.starts_with("src/main.rs:2:") && limited.contains("[Stopped at 1 matches."));
    }

    #[tokio::test]
    async fn mid_file_limit_with_context_omits_dangling_separator_and_before_context() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("a.txt"), "hit a1\na2\na3\n").unwrap();
        std::fs::write(
            folder.path().join("b.txt"),
            "b1\nb2\nb3\nb4\nhit b5\nb6\nb7\nb8\nb9\nb10\nb11\nb12\nb13\nb14\nb15\nb16\nb17\nb18\nb19\nhit b20\n",
        )
        .unwrap();
        let out = grep(&folder, json!({ "pattern": "hit", "context": 2, "limit": 2 })).await;
        assert_eq!(
            out,
            "a.txt:1: hit a1\na.txt-2- a2\na.txt-3- a3\n--\nb.txt-3- b3\nb.txt-4- b4\nb.txt:5: hit b5\nb.txt-6- b6\nb.txt-7- b7\n\n[Stopped at 2 matches. Narrow the pattern or path, or set a higher limit.]"
        );
    }

    #[tokio::test]
    async fn streams_explicit_large_file_beyond_directory_walk_cap() {
        let folder = tempfile::tempdir().unwrap();
        let log = folder.path().join("huge.log");
        let mut data = "ok line padding padding padding\n".repeat(175_000); // > 5 MB
        data.push_str("ERROR: boom at the end\n");
        std::fs::write(&log, data).unwrap();
        assert!(std::fs::metadata(&log).unwrap().len() > MAX_FILE_BYTES);

        // Directory walk skips >5 MB files; explicit file search streams them cleanly.
        assert_eq!(grep(&folder, json!({ "pattern": "ERROR: boom" })).await, "No matches.");
        let found = grep(&folder, json!({ "pattern": "ERROR: boom", "path": "huge.log" })).await;
        assert!(found.contains("huge.log:175001: ERROR: boom at the end"), "{found}");
    }

    #[tokio::test]
    async fn a_bad_pattern_is_explained() {
        let folder = project();
        let context = ToolContext::detached(folder.path().to_path_buf());
        assert!(Grep.run(json!({ "pattern": "(" }), &context).await.unwrap_err().contains("not a valid regular expression"));
        assert!(Grep.run(json!({ "pattern": "x", "path": "nowhere" }), &context).await.unwrap_err().contains("does not exist"));
    }
}
