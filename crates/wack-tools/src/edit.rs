use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use wack_agent::{Loading, Tool, ToolContext, ToolOutput, ToolSpec};

use crate::{
    diff::{AppliedSpan, EditDiff, unified_diff},
    text::{parse, resolve, write_atomic},
};

const BOM: char = '\u{FEFF}';

pub struct Edit;

#[derive(Deserialize)]
struct Input {
    #[serde(alias = "file_path")]
    path: String,
    edits: Vec<Change>,
}

#[derive(Deserialize)]
struct Change {
    #[serde(alias = "oldText", alias = "old_string")]
    old_text: String,
    #[serde(alias = "newText", alias = "new_string")]
    new_text: String,
}

/// The spellings of one replacement's fields that models send at the top level of the call.
const OLD_TEXT: [&str; 3] = ["old_text", "oldText", "old_string"];
const NEW_TEXT: [&str; 3] = ["new_text", "newText", "new_string"];

/// Puts the shapes models send into the one `edit` takes: `edits` as a JSON string of the list
/// or as one replacement rather than a list, and a single replacement's fields at the top level
/// of the call (beside or instead of `edits`). Anything else is left for [`parse`] to refuse.
fn prepare(mut input: Value) -> Value {
    let Some(call) = input.as_object_mut() else {
        return input;
    };
    if let Some(Value::String(text)) = call.get("edits")
        && let Ok(parsed) = serde_json::from_str::<Value>(text)
    {
        call.insert("edits".into(), parsed);
    }
    if let Some(one @ Value::Object(_)) = call.get("edits") {
        call.insert("edits".into(), Value::Array(vec![one.clone()]));
    }
    let old = OLD_TEXT.iter().find_map(|key| call.get(*key).filter(|value| value.is_string()).cloned());
    let new = NEW_TEXT.iter().find_map(|key| call.get(*key).filter(|value| value.is_string()).cloned());
    if let (Some(old), Some(new)) = (old, new) {
        for key in OLD_TEXT.iter().chain(&NEW_TEXT) {
            call.remove(*key);
        }
        let edits = call.entry("edits").or_insert_with(|| Value::Array(Vec::new()));
        if let Value::Array(edits) = edits {
            edits.push(json!({ "old_text": old, "new_text": new }));
        }
    }
    input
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
        let input: Input = parse(prepare(input))?;
        let path = resolve(context, "edit", &input.path)?;
        // Read, changed and written under the file's lock (`lock.rs`), by the blocking task that
        // holds it, so a sub-agent changing the same file can never write over this change.
        let guard = crate::lock::hold(&path).await;
        let shown = input.path.clone();
        let edits = input.edits;
        let count = edits.len();
        let applied = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let bytes = std::fs::read(&path).map_err(|error| format!("Could not read {shown}: {error}."))?;
            let original = String::from_utf8(bytes).map_err(|_| format!("{shown} is not a text file."))?;
            let applied = apply(&original, &edits)?;
            write_atomic(&path, applied.content.as_bytes()).map_err(|error| format!("Could not write {shown}: {error}."))?;
            Ok::<_, String>(applied)
        })
        .await
        .map_err(|error| format!("The edit failed: {error}."))??;
        let noun = if count == 1 { "change" } else { "changes" };
        let matched = match applied.match_kind {
            MatchKind::Exact => "",
            MatchKind::TrailingWhitespace => "; matched with normalized whitespace",
            MatchKind::Fuzzy => "; matched with normalized whitespace/punctuation",
        };
        let header = format!(
            "Edited {} ({count} {noun}, +{} −{}{matched}).",
            input.path,
            applied.diff.added,
            applied.diff.removed
        );
        let text = if applied.diff.text.is_empty() { header } else { format!("{header}\n{}", applied.diff.text) };
        Ok(text.into())
    }
}

/// Applies every edit to `original`, or explains why none can apply. A UTF-8 BOM is preserved,
/// and `\r\n` line endings are normalized only for matching while mapping matched spans back to
/// their exact byte offsets in `original`, so bytes outside each matched span (including mixed
/// `\n` and `\r\n` line endings) are never mutated.
fn apply(original: &str, edits: &[Change]) -> Result<Applied, String> {
    if edits.is_empty() {
        return Err("There are no edits to make.".to_string());
    }
    let (has_bom, body) = match original.strip_prefix(BOM) {
        Some(rest) => (true, rest),
        None => (false, original),
    };
    let (text, lf_to_body) = normalize_crlf(body);

    let mut norm_ws: Option<Normalized> = None;
    let mut norm_fuzzy: Option<Normalized> = None;
    let mut spans: Vec<(usize, usize, String, usize)> = Vec::with_capacity(edits.len());
    let mut worst_match = MatchKind::Exact;

    for (index, edit) in edits.iter().enumerate() {
        let number = index + 1;
        let old = edit.old_text.replace("\r\n", "\n");
        if old.is_empty() {
            return Err(format!("Edit {number} has an empty old_text. To create a file, use write."));
        }
        let (start, end, kind) = find_match(&text, &old, number, &mut norm_ws, &mut norm_fuzzy)?;
        worst_match = worst_match.max(kind);
        spans.push((start, end, edit.new_text.replace("\r\n", "\n"), number));
    }
    spans.sort_by_key(|span| span.0);
    for pair in spans.windows(2) {
        if pair[1].0 < pair[0].1 {
            return Err(format!("Edits {} and {} overlap. Merge them into one.", pair[0].3, pair[1].3));
        }
    }

    let mut lf_result = String::with_capacity(text.len());
    let mut body_result = String::with_capacity(body.len());
    let mut applied_spans = Vec::with_capacity(spans.len());
    let mut lf_at = 0;
    let mut body_at = 0;
    for (start, end, new, _) in &spans {
        lf_result.push_str(&text[lf_at..*start]);
        let new_start = lf_result.len();
        lf_result.push_str(new);
        let new_end = lf_result.len();
        applied_spans.push(AppliedSpan { old_start: *start, old_end: *end, new_start, new_end });
        lf_at = *end;

        let body_start = lf_to_body[*start];
        let body_end = lf_to_body[*end];
        body_result.push_str(&body[body_at..body_start]);
        if span_uses_crlf(body, body_start, body_end) {
            body_result.push_str(&new.replace('\n', "\r\n"));
        } else {
            body_result.push_str(new);
        }
        body_at = body_end;
    }
    lf_result.push_str(&text[lf_at..]);
    body_result.push_str(&body[body_at..]);
    if lf_result == text && body_result == body {
        return Err("The edits change nothing: each new_text is the same as its old_text.".to_string());
    }

    let diff = unified_diff(&text, &lf_result, &applied_spans);
    let mut content = body_result;
    if has_bom {
        content.insert(0, BOM);
    }
    Ok(Applied { content, diff, match_kind: worst_match })
}

/// Builds an LF-normalized copy of `body` together with `lf_to_body`, mapping every byte offset
/// `0..=lf.len()` back to its exact byte offset in `body` (collapsing `\r\n` to `\n` without
/// touching lone `\r`).
fn normalize_crlf(body: &str) -> (String, Vec<usize>) {
    let mut lf = String::with_capacity(body.len());
    let mut lf_to_body = Vec::with_capacity(body.len() + 1);
    let bytes = body.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
            lf_to_body.push(i);
            lf.push('\n');
            i += 2;
        } else {
            let ch = body[i..].chars().next().unwrap();
            let len = ch.len_utf8();
            for offset in 0..len {
                lf_to_body.push(i + offset);
            }
            lf.push(ch);
            i += len;
        }
    }
    lf_to_body.push(body.len());
    (lf, lf_to_body)
}

/// Decides whether newlines inserted inside `body[start..end]` should be `\r\n` or `\n` based on
/// the matched span's own line endings (or, for single-line spans, the ending of the line they
/// sit on). Never inspects unrelated parts of the file.
fn span_uses_crlf(body: &str, start: usize, end: usize) -> bool {
    let span = &body[start..end];
    let total_nl = span.bytes().filter(|&b| b == b'\n').count();
    if total_nl > 0 {
        let crlf = span.matches("\r\n").count();
        return crlf > total_nl - crlf;
    }
    let bytes = body.as_bytes();
    if let Some(rel) = bytes[end..].iter().position(|&b| b == b'\n') {
        let nl = end + rel;
        return nl > 0 && bytes[nl - 1] == b'\r';
    }
    if let Some(nl) = bytes[..start].iter().rposition(|&b| b == b'\n') {
        return nl > 0 && bytes[nl - 1] == b'\r';
    }
    false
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

        // Single-line edits inside a CRLF file also keep CRLF when inserting newlines.
        let inserted = apply(original, &[change("one", "1a\n1b")]).unwrap();
        assert_eq!(inserted.content, "\u{FEFF}1a\r\n1b\r\ntwo\r\nthree\r\n");
    }

    #[test]
    fn mixed_line_endings_never_mutate_bytes_outside_the_matched_span() {
        let original = "alpha\nbeta\ngamma\r\ndelta\nepsilon\n";

        // Editing an LF region leaves the stray CRLF line and all other LF lines untouched.
        let lf_edit = apply(original, &[change("alpha\nbeta", "ALPHA\nBETA")]).unwrap();
        assert_eq!(lf_edit.content, "ALPHA\nBETA\ngamma\r\ndelta\nepsilon\n");

        // Inserting a newline on an LF line uses LF and leaves gamma's CRLF untouched.
        let lf_insert = apply(original, &[change("delta", "DELTA1\nDELTA2")]).unwrap();
        assert_eq!(lf_insert.content, "alpha\nbeta\ngamma\r\nDELTA1\nDELTA2\nepsilon\n");

        // Editing the CRLF line itself preserves its CRLF without converting the LF lines.
        let crlf_edit = apply(original, &[change("gamma", "GAMMA1\nGAMMA2")]).unwrap();
        assert_eq!(crlf_edit.content, "alpha\nbeta\nGAMMA1\r\nGAMMA2\r\ndelta\nepsilon\n");

        // Multi-byte UTF-8 characters before and after mixed line endings map cleanly.
        let unicode = "café\nnaïve\r\n🦀\n";
        let uni_edit = apply(unicode, &[change("🦀", "🦆")]).unwrap();
        assert_eq!(uni_edit.content, "café\nnaïve\r\n🦆\n");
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
    async fn takes_the_shapes_models_send() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("a.rs");
        std::fs::write(&path, "one\ntwo\nthree\nfour\nfive\n").unwrap();
        let context = ToolContext::detached(folder.path().to_path_buf());
        let shapes = [
            json!({ "path": "a.rs", "edits": "[{\"old_text\": \"one\", \"new_text\": \"1\"}]" }),
            json!({ "file_path": "a.rs", "edits": { "oldText": "two", "newText": "2" } }),
            json!({ "path": "a.rs", "old_string": "three", "new_string": "3" }),
            json!({ "path": "a.rs", "edits": [{ "old_text": "four", "new_text": "4" }], "old_text": "five", "new_text": "5" }),
        ];
        for shape in shapes {
            Edit.run(shape, &context).await.unwrap();
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "1\n2\n3\n4\n5\n");
        assert!(Edit.run(json!({ "path": "a.rs", "edits": "not json" }), &context).await.unwrap_err().contains("input is wrong"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn edits_to_one_file_from_many_agents_at_once_all_land() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("shared.rs");
        let lines: String = (0..32).map(|line| format!("line {line};\n")).collect();
        std::fs::write(&path, lines).unwrap();
        let root = folder.path().to_path_buf();
        let edits: Vec<_> = (0..32).map(|line| {
            let root = root.clone();
            tokio::spawn(async move {
                let context = ToolContext::detached(root);
                let input = json!({ "path": "shared.rs", "edits": [{ "old_text": format!("line {line};"), "new_text": format!("LINE {line};") }] });
                Edit.run(input, &context).await.map(|_| ())
            })
        })
        .collect();
        // Spawned, they all run at once; awaiting them in turn only collects the results.
        for edit in edits {
            edit.await.unwrap().unwrap();
        }
        let after = std::fs::read_to_string(&path).unwrap();
        assert_eq!(after.matches("LINE").count(), 32, "no edit was written over:\n{after}");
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
