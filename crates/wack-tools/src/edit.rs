use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use wack_agent::{Loading, Tool, ToolContext, ToolOutput, ToolSpec};

use crate::{
    diff::{AppliedSpan, EditDiff, unified_diff},
    text::{parse, resolve},
};

const BOM: char = '\u{FEFF}';

pub struct Edit;

#[derive(Deserialize)]
struct Input {
    path: String,
    edits: Vec<Change>,
}

#[derive(Deserialize)]
struct Change {
    old_text: String,
    new_text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum MatchKind {
    Exact,
    TrailingWhitespace,
    Fuzzy,
}

#[derive(Debug)]
struct Applied {
    content: String,
    diff: EditDiff,
    match_kind: MatchKind,
}

#[async_trait]
impl Tool for Edit {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "edit".into(),
            description: "Changes a file by replacing pieces of its text and returns a concise unified diff with line numbers. Exact matches are preferred (without line-number prefixes from read); if an exact match is not found, falls back to unambiguous trailing-whitespace or typographic-punctuation matching without altering text outside the matched span. Each old_text must match exactly once in the file as it is now, and the pieces must not overlap; every edit is matched against the original file, not against the result of the edits before it. Either all the edits apply or none do. Include enough surrounding lines to make each piece unique, and no more.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "The file to change, absolute or relative to the working directory." },
                    "edits": {
                        "type": "array",
                        "description": "The replacements to make.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "old_text": { "type": "string", "description": "The exact text to replace (omit line numbers from read)." },
                                "new_text": { "type": "string", "description": "What to put in its place. Empty to delete." }
                            },
                            "required": ["old_text", "new_text"]
                        }
                    }
                },
                "required": ["path", "edits"]
            }),
            loading: Loading::Always,
            parallel_safe: false,
            hint: "change parts of an existing file by text replacement".into(),
            guidelines: Vec::new(),
            ends_run: false,
            together: false,
        }
    }

    async fn run(&self, input: Value, context: &ToolContext<'_>) -> Result<ToolOutput, String> {
        let input: Input = parse(input)?;
        let path = resolve(context, "edit", &input.path)?;
        let bytes = tokio::fs::read(&path).await.map_err(|error| format!("Could not read {}: {error}.", input.path))?;
        let original = String::from_utf8(bytes).map_err(|_| format!("{} is not a text file.", input.path))?;
        let applied = apply(&original, &input.edits)?;
        tokio::fs::write(&path, applied.content).await.map_err(|error| format!("Could not write {}: {error}.", input.path))?;
        let noun = if input.edits.len() == 1 { "change" } else { "changes" };
        let matched = match applied.match_kind {
            MatchKind::Exact => "",
            MatchKind::TrailingWhitespace => "; matched with normalized whitespace",
            MatchKind::Fuzzy => "; matched with normalized whitespace/punctuation",
        };
        let header = format!(
            "Edited {} ({} {noun}, +{} −{}{matched}).",
            input.path,
            input.edits.len(),
            applied.diff.added,
            applied.diff.removed
        );
        let text = if applied.diff.text.is_empty() { header } else { format!("{header}\n{}", applied.diff.text) };
        Ok(text.into())
    }
}

/// Applies every edit to `original`, or explains why none can apply. A UTF-8 BOM and Windows line
/// endings are stripped for matching and restored on write, since models write `\n`.
fn apply(original: &str, edits: &[Change]) -> Result<Applied, String> {
    if edits.is_empty() {
        return Err("There are no edits to make.".to_string());
    }
    let (has_bom, body) = match original.strip_prefix(BOM) {
        Some(rest) => (true, rest),
        None => (false, original),
    };
    let windows = body.contains("\r\n");
    let unix = |text: &str| if windows { text.replace("\r\n", "\n") } else { text.to_string() };
    let text = unix(body);

    let mut norm_ws: Option<Normalized> = None;
    let mut norm_fuzzy: Option<Normalized> = None;
    let mut spans: Vec<(usize, usize, String, usize)> = Vec::with_capacity(edits.len());
    let mut worst_match = MatchKind::Exact;

    for (index, edit) in edits.iter().enumerate() {
        let number = index + 1;
        let old = unix(&edit.old_text);
        if old.is_empty() {
            return Err(format!("Edit {number} has an empty old_text. To create a file, use write."));
        }
        let (start, end, kind) = find_match(&text, &old, number, &mut norm_ws, &mut norm_fuzzy)?;
        worst_match = worst_match.max(kind);
        spans.push((start, end, unix(&edit.new_text), number));
    }
    spans.sort_by_key(|span| span.0);
    for pair in spans.windows(2) {
        if pair[1].0 < pair[0].1 {
            return Err(format!("Edits {} and {} overlap. Merge them into one.", pair[0].3, pair[1].3));
        }
    }

    let mut result = String::with_capacity(text.len());
    let mut applied_spans = Vec::with_capacity(spans.len());
    let mut at = 0;
    for (start, end, new, _) in &spans {
        result.push_str(&text[at..*start]);
        let new_start = result.len();
        result.push_str(new);
        let new_end = result.len();
        applied_spans.push(AppliedSpan { old_start: *start, old_end: *end, new_start, new_end });
        at = *end;
    }
    result.push_str(&text[at..]);
    if result == text {
        return Err("The edits change nothing: each new_text is the same as its old_text.".to_string());
    }

    let diff = unified_diff(&text, &result, &applied_spans);
    let mut content = if windows { result.replace('\n', "\r\n") } else { result };
    if has_bom {
        content.insert(0, BOM);
    }
    Ok(Applied { content, diff, match_kind: worst_match })
}

/// 3-tier match: exact → trailing horizontal whitespace stripped → typographic punctuation +
/// trailing whitespace normalized. Fallback only runs when exact finds 0 matches, only succeeds
/// when unambiguous (count == 1), and always maps back to the exact byte span in `text`.
fn find_match(
    text: &str,
    old: &str,
    number: usize,
    norm_ws: &mut Option<Normalized>,
    norm_fuzzy: &mut Option<Normalized>,
) -> Result<(usize, usize, MatchKind), String> {
    let mut exact = text.match_indices(old);
    if let Some((start, _)) = exact.next() {
        let more = exact.count();
        if more > 0 {
            return Err(format!(
                "Edit {number}: old_text appears {} times in the file. Add surrounding lines so it matches only once.",
                more + 1
            ));
        }
        return Ok((start, start + old.len(), MatchKind::Exact));
    }

    let ws_haystack = norm_ws.get_or_insert_with(|| Normalized::build(text, false));
    if let Some(found) = ws_haystack.find_unique(text, old, false, number, "normalizing trailing whitespace")? {
        return Ok((found.0, found.1, MatchKind::TrailingWhitespace));
    }

    let fuzzy_haystack = norm_fuzzy.get_or_insert_with(|| Normalized::build(text, true));
    if let Some(found) = fuzzy_haystack.find_unique(text, old, true, number, "normalizing whitespace and punctuation")? {
        return Ok((found.0, found.1, MatchKind::Fuzzy));
    }

    let hint = if looks_like_numbered_lines(old) {
        " It looks like old_text may include line numbers from read; pass only the file's text."
    } else {
        ""
    };
    Err(format!(
        "Edit {number}: old_text was not found in the file. It must match the file's text, including indentation and line breaks. Read the file again if it may have changed.{hint}"
    ))
}

struct Normalized {
    text: String,
    /// For every byte `i` of `text`, the byte offset in the original string where its char starts.
    starts: Vec<usize>,
    /// For every byte `i` of `text`, the byte offset in the original string where its char ends.
    ends: Vec<usize>,
}

impl Normalized {
    fn build(raw: &str, typography: bool) -> Self {
        let mut text = String::with_capacity(raw.len());
        let mut starts = Vec::with_capacity(raw.len());
        let mut ends = Vec::with_capacity(raw.len());
        let mut pos = 0;
        while pos < raw.len() {
            let rest = &raw[pos..];
            let (line, nl_len) = match rest.find('\n') {
                Some(nl) => (&rest[..nl], 1),
                None => (rest, 0),
            };
            let trimmed = line.trim_end_matches(|ch| is_horizontal_ws(ch, typography));
            for (rel, ch) in trimmed.char_indices() {
                let mapped = if typography { normalize_char(ch) } else { ch };
                let orig_start = pos + rel;
                let orig_end = orig_start + ch.len_utf8();
                let mut buf = [0u8; 4];
                let encoded = mapped.encode_utf8(&mut buf);
                text.push_str(encoded);
                for _ in 0..encoded.len() {
                    starts.push(orig_start);
                    ends.push(orig_end);
                }
            }
            if nl_len > 0 {
                let nl_pos = pos + line.len();
                text.push('\n');
                starts.push(nl_pos);
                ends.push(nl_pos + 1);
            }
            pos += line.len() + nl_len;
        }
        Self { text, starts, ends }
    }

    fn find_unique(
        &self,
        original: &str,
        old: &str,
        typography: bool,
        number: usize,
        label: &str,
    ) -> Result<Option<(usize, usize)>, String> {
        let needle = Normalized::build(old, typography).text;
        // Guard against whitespace-only `old_text` collapsing to empty and matching everywhere.
        if needle.is_empty() {
            return Ok(None);
        }
        // If `old` did not end with `\n` and had trailing horizontal whitespace stripped from its
        // final line, a match is only valid when its end actually sits at end-of-line in `original`
        // (so `"foo "` never falsely matches `"foo"` inside `"foo_bar"`).
        let trimmed_final_tail = !old.ends_with('\n') && old.chars().next_back().is_some_and(|ch| is_horizontal_ws(ch, typography));
        let mut matches = self.text.match_indices(&needle).filter_map(|(norm_start, _)| {
            let norm_end = norm_start + needle.len();
            let orig_start = self.starts[norm_start];
            let mut orig_end = self.ends[norm_end - 1];
            let ends_at_nl = original[..orig_end].ends_with('\n');
            if !ends_at_nl || trimmed_final_tail {
                let line_rest = &original[orig_end..];
                let to_nl = line_rest.find('\n').unwrap_or(line_rest.len());
                let at_eol = line_rest[..to_nl].chars().all(|ch| is_horizontal_ws(ch, typography));
                if trimmed_final_tail && !at_eol {
                    return None;
                }
                // If the match reached the end of the non-whitespace content on its last line,
                // absorb any trailing horizontal whitespace on that line so none is left dangling.
                if at_eol {
                    orig_end += to_nl;
                }
            }
            Some((orig_start, orig_end))
        });
        let Some(first) = matches.next() else {
            return Ok(None);
        };
        let more = matches.count();
        if more > 0 {
            return Err(format!(
                "Edit {number}: old_text matched {} places after {label}. Add surrounding lines so it matches only once.",
                more + 1
            ));
        }
        Ok(Some(first))
    }
}

fn is_horizontal_ws(ch: char, typography: bool) -> bool {
    matches!(ch, ' ' | '\t') || (typography && normalize_char(ch) == ' ')
}

fn normalize_char(ch: char) -> char {
    match ch {
        '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
        '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}' | '\u{2212}' => '-',
        '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
        other => other,
    }
}

/// True when every non-empty line in `old` begins with `read`'s `<digits>: ` line-number prefix
/// (and when multiple lines are present, their numbers strictly increase).
fn looks_like_numbered_lines(old: &str) -> bool {
    let mut prev: Option<usize> = None;
    let mut count = 0usize;
    for line in old.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let trimmed = line.trim_start();
        let Some((digits, rest)) = trimmed.split_once(':') else {
            return false;
        };
        if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return false;
        }
        if !rest.is_empty() && !rest.starts_with(' ') {
            return false;
        }
        let Ok(number) = digits.parse::<usize>() else {
            return false;
        };
        if let Some(last) = prev
            && number <= last
        {
            return false;
        }
        prev = Some(number);
        count += 1;
    }
    count > 0
}

#[cfg(test)]
mod tests {

    use super::*;

    fn change(old: &str, new: &str) -> Change {
        Change { old_text: old.into(), new_text: new.into() }
    }

    #[test]
    fn edits_apply_against_the_original_in_any_order() {
        let original = "fn a() {}\nfn b() {}\nfn c() {}\n";
        let edits = [change("fn c() {}", "fn c() { 3 }"), change("fn a() {}", "fn a() { 1 }")];
        let applied = apply(original, &edits).unwrap();
        assert_eq!(applied.content, "fn a() { 1 }\nfn b() {}\nfn c() { 3 }\n");
        assert_eq!(applied.match_kind, MatchKind::Exact);
        assert_eq!((applied.diff.added, applied.diff.removed), (2, 2));
        assert!(applied.diff.text.contains("@@ -1,3 +1,3 @@"));
    }

    #[test]
    fn nothing_applies_unless_everything_does() {
        let original = "let x = 1;\nlet y = 1;\n";
        assert!(apply(original, &[change("= 1;", "= 2;")]).unwrap_err().contains("appears 2 times"));
        assert!(apply(original, &[change("let z", "let w")]).unwrap_err().contains("was not found"));
        assert!(apply(original, &[change("let x = 1;", "a"), change("x = 1;\nlet y", "b")]).unwrap_err().contains("overlap"));
        assert!(apply(original, &[change("let x", "let x")]).unwrap_err().contains("change nothing"));
        assert!(apply(original, &[change("", "x")]).unwrap_err().contains("empty old_text"));
        assert!(apply(original, &[]).is_err());
    }

    #[test]
    fn windows_line_endings_and_bom_are_matched_and_kept() {
        let original = "\u{FEFF}one\r\ntwo\r\nthree\r\n";
        let applied = apply(original, &[change("one\ntwo", "1\n2")]).unwrap();
        assert_eq!(applied.content, "\u{FEFF}1\r\n2\r\nthree\r\n");
    }

    #[test]
    fn trailing_whitespace_fallback_matches_without_touching_other_lines() {
        let original = "fn first() {}   \nfn target() {   \n    old();\n}\nfn last() {}   \n";
        let applied = apply(original, &[change("fn target() {\n    old();\n}", "fn target() {\n    new();\n}")]).unwrap();
        assert_eq!(applied.match_kind, MatchKind::TrailingWhitespace);
        assert_eq!(applied.content, "fn first() {}   \nfn target() {\n    new();\n}\nfn last() {}   \n");
        assert!(applied.diff.text.contains("@@ -1,5 +1,5 @@"));
    }

    #[test]
    fn typographic_fallback_matches_without_mutating_outside_the_span() {
        let original = "let keep = “untouched”;\nlet target = “hello” — world;\nlet also_keep = ‘fine’;\n";
        let applied = apply(original, &[change("let target = \"hello\" - world;", "let target = \"hi\" - world;")]).unwrap();
        assert_eq!(applied.match_kind, MatchKind::Fuzzy);
        assert_eq!(
            applied.content,
            "let keep = “untouched”;\nlet target = \"hi\" - world;\nlet also_keep = ‘fine’;\n"
        );
    }

    #[test]
    fn fuzzy_fallback_rejects_ambiguous_or_whitespace_only_targets() {
        let original = "let a = “same”;\nlet b = \"same\";\n";
        assert!(apply(original, &[change("\"same\"", "\"x\"")]).is_ok(), "exact match wins over fuzzy duplicate");
        let curly_twice = "let a = “same”;\nlet b = “same”;\n";
        assert!(apply(curly_twice, &[change("\"same\"", "\"x\"")]).unwrap_err().contains("matched 2 places"));
        assert!(apply("a\nb\n", &[change("   ", "x")]).unwrap_err().contains("was not found"));
    }

    #[test]
    fn trailing_space_in_old_text_never_matches_mid_line_and_nbsp_trims_in_fuzzy_tier() {
        // Trailing space in `old_text` must not strip and corrupt an identifier prefix mid-line.
        let original = "fn foo_bar() {}\nfn baz() {}\n";
        assert!(apply(original, &[change("foo ", "qux ")]).unwrap_err().contains("was not found"));
        assert!(apply("fn a() {}\nbar\n", &[change("fn a() {}\n   ", "fn a() {}\n")]).unwrap_err().contains("was not found"));

        // When a match genuinely sits at end-of-line, trailing space still matches cleanly.
        let at_eol = "fn foo_bar() {}\nfoo\n";
        let applied = apply(at_eol, &[change("foo ", "qux")]).unwrap();
        assert_eq!(applied.match_kind, MatchKind::TrailingWhitespace);
        assert_eq!(applied.content, "fn foo_bar() {}\nqux\n");

        // Tier 3 strips and absorbs trailing NBSP just like ASCII spaces.
        let with_nbsp = "let a = “hi”;\u{00A0}\nlet b = 2;\n";
        let applied = apply(with_nbsp, &[change("let a = \"hi\";", "let a = \"bye\";")]).unwrap();
        assert_eq!(applied.match_kind, MatchKind::Fuzzy);
        assert_eq!(applied.content, "let a = \"bye\";\nlet b = 2;\n");

        let nbsp_multiline = "hello\u{00A0}\nworld\n";
        let applied = apply(nbsp_multiline, &[change("hello\nworld", "hi\nworld")]).unwrap();
        assert_eq!(applied.match_kind, MatchKind::Fuzzy);
        assert_eq!(applied.content, "hi\nworld\n");
    }

    #[test]
    fn hints_when_old_text_looks_like_numbered_lines_from_read() {
        let original = "fn main() {\n    run();\n}\n";
        let err = apply(original, &[change("1: fn main() {\n2:     run();", "fn main() {}")]).unwrap_err();
        assert!(err.contains("line numbers from read"), "{err}");
        let plain_err = apply(original, &[change("missing()", "other()")]).unwrap_err();
        assert!(!plain_err.contains("line numbers from read"), "{plain_err}");
    }

    #[tokio::test]
    async fn a_failed_edit_leaves_the_file_alone_and_success_returns_unified_diff() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("a.rs");
        std::fs::write(&path, "alpha\nbeta\ngamma\n").unwrap();
        let context = ToolContext::detached(folder.path().to_path_buf());

        let input = json!({ "path": "a.rs", "edits": [{ "old_text": "alpha", "new_text": "ALPHA" }, { "old_text": "delta", "new_text": "x" }] });
        assert!(Edit.run(input, &context).await.is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "alpha\nbeta\ngamma\n");

        let input = json!({ "path": "a.rs", "edits": [{ "old_text": "beta", "new_text": "BETA" }] });
        let out = Edit.run(input, &context).await.unwrap().text;
        assert_eq!(out, "Edited a.rs (1 change, +1 −1).\n@@ -1,3 +1,3 @@\n alpha\n-beta\n+BETA\n gamma");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "alpha\nBETA\ngamma\n");
    }
}
