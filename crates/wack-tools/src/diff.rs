//! Line-level LCS diffing shared by `write` (line-change counts) and `edit` (concise unified
//! diff feedback with real 1-based file line numbers).

use std::fmt::Write as _;

/// Unchanged context lines shown before and after each changed run in `edit` diffs.
pub const DIFF_CONTEXT: usize = 3;
/// Cap formatted diff output so a large edit does not bloat the model's context.
pub const MAX_DIFF_LINES: usize = 120;
pub const MAX_DIFF_BYTES: usize = 12 * 1024;

/// Line pairs compared at most when computing an LCS table (a few milliseconds).
const MAX_COMPARED: usize = 4_000_000;

/// One applied replacement, in byte offsets of the LF-normalized, BOM-stripped original and
/// changed file contents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppliedSpan {
    pub old_start: usize,
    pub old_end: usize,
    pub new_start: usize,
    pub new_end: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditDiff {
    pub text: String,
    pub added: usize,
    pub removed: usize,
    pub truncated: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Context(usize, usize),
    Removed(usize),
    Added(usize),
}

/// How many lines `new` adds to `old` and removes from it: the lines outside their longest
/// common subsequence. A change too big to compare line by line counts its whole middle.
pub fn line_changes(old: &str, new: &str) -> (usize, usize) {
    let old: Vec<&str> = old.lines().collect();
    let new: Vec<&str> = new.lines().collect();
    let prefix = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let suffix = old[prefix..].iter().rev().zip(new[prefix..].iter().rev()).take_while(|(a, b)| a == b).count();
    let (old, new) = (&old[prefix..old.len() - suffix], &new[prefix..new.len() - suffix]);
    if old.len().saturating_mul(new.len()) > MAX_COMPARED {
        return (new.len(), old.len());
    }
    let mut row = vec![0u32; new.len() + 1];
    for a in old {
        let mut diagonal = 0;
        for (j, b) in new.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = if a == b { diagonal + 1 } else { above.max(row[j]) };
            diagonal = above;
        }
    }
    let common = row[new.len()] as usize;
    (new.len() - common, old.len() - common)
}

/// Builds a concise unified diff (`@@ -old,len +new,len @@`) covering `spans`, which must be
/// sorted by `old_start` and non-overlapping.
pub fn unified_diff(original: &str, changed: &str, spans: &[AppliedSpan]) -> EditDiff {
    let old_lines = split_lines_with_offsets(original);
    let new_lines = split_lines_with_offsets(changed);

    // Convert each byte span to aligned 0-based line ranges in `old_lines` and `new_lines`.
    let mut regions: Vec<(usize, usize, usize, usize)> = Vec::with_capacity(spans.len());
    for span in spans {
        let (mut ol0, mut ol1) = byte_span_to_lines(original, &old_lines, span.old_start, span.old_end);
        let (mut nl0, mut nl1) = byte_span_to_lines(changed, &new_lines, span.new_start, span.new_end);
        // When an edit ends mid-line on one side and at a line start on the other (inserting or
        // deleting a newline that splits or joins the following line), include that boundary line
        // on both sides so everything outside the region stays line-aligned.
        let old_at_start = span.old_end == original.len() || line_starts_at(&old_lines, span.old_end);
        let new_at_start = span.new_end == changed.len() || line_starts_at(&new_lines, span.new_end);
        if old_at_start != new_at_start {
            if span.old_end < original.len() {
                ol1 = ol1.max(line_index_at(&old_lines, span.old_end) + 1);
            }
            if span.new_end < changed.len() {
                nl1 = nl1.max(line_index_at(&new_lines, span.new_end) + 1);
            }
        }
        // Symmetrically, if `old_start` and `new_start` disagreed on line-start alignment, align.
        let old_s_start = span.old_start == original.len() || line_starts_at(&old_lines, span.old_start);
        let new_s_start = span.new_start == changed.len() || line_starts_at(&new_lines, span.new_start);
        if old_s_start != new_s_start {
            if span.old_start < original.len() {
                ol0 = ol0.min(line_index_at(&old_lines, span.old_start));
            }
            if span.new_start < changed.len() {
                nl0 = nl0.min(line_index_at(&new_lines, span.new_start));
            }
        }
        if let Some(last) = regions.last_mut()
            && ol0 <= last.1.saturating_add(DIFF_CONTEXT * 2)
            && nl0 <= last.3.saturating_add(DIFF_CONTEXT * 2)
        {
            last.1 = last.1.max(ol1);
            last.3 = last.3.max(nl1);
        } else {
            regions.push((ol0, ol1, nl0, nl1));
        }
    }

    let mut total_added = 0usize;
    let mut total_removed = 0usize;
    let mut rendered_lines: Vec<String> = Vec::new();

    for (ol0, ol1, nl0, nl1) in regions {
        let ops = diff_region(&old_lines, ol0, ol1, &new_lines, nl0, nl1);
        for op in &ops {
            match op {
                Op::Added(_) => total_added += 1,
                Op::Removed(_) => total_removed += 1,
                Op::Context(_, _) => {}
            }
        }
        // Split each region's ops into tight hunks with `DIFF_CONTEXT` lines around changes,
        // pulling outer file context from `old_lines` / `new_lines`.
        let change_positions: Vec<usize> = ops
            .iter()
            .enumerate()
            .filter_map(|(idx, op)| (!matches!(op, Op::Context(_, _))).then_some(idx))
            .collect();
        if change_positions.is_empty() {
            continue;
        }
        let mut hunks: Vec<(usize, usize)> = Vec::new();
        for pos in change_positions {
            if let Some(last) = hunks.last_mut()
                && pos <= last.1 + DIFF_CONTEXT * 2 + 1
            {
                last.1 = pos;
            } else {
                hunks.push((pos, pos));
            }
        }
        for (first_change, last_change) in hunks {
            let op_start = first_change.saturating_sub(DIFF_CONTEXT);
            let op_end = (last_change + DIFF_CONTEXT + 1).min(ops.len());
            let mut hunk_ops: Vec<Op> = Vec::new();

            // Outer leading context from before `ol0` / `nl0` when `first_change` is close to the start.
            let need_lead = DIFF_CONTEXT.saturating_sub(first_change);
            let lead = need_lead.min(ol0).min(nl0);
            for offset in (1..=lead).rev() {
                hunk_ops.push(Op::Context(ol0 - offset, nl0 - offset));
            }
            hunk_ops.extend_from_slice(&ops[op_start..op_end]);
            // Outer trailing context from after `ol1` / `nl1`.
            let after_in_ops = ops.len().saturating_sub(last_change + 1);
            let need_trail = DIFF_CONTEXT.saturating_sub(after_in_ops);
            let trail = need_trail.min(old_lines.len().saturating_sub(ol1)).min(new_lines.len().saturating_sub(nl1));
            for offset in 0..trail {
                hunk_ops.push(Op::Context(ol1 + offset, nl1 + offset));
            }

            let old_count = hunk_ops.iter().filter(|op| matches!(op, Op::Context(_, _) | Op::Removed(_))).count();
            let new_count = hunk_ops.iter().filter(|op| matches!(op, Op::Context(_, _) | Op::Added(_))).count();
            let first_old = hunk_ops.iter().find_map(|op| match *op {
                Op::Context(o, _) | Op::Removed(o) => Some(o),
                Op::Added(_) => None,
            });
            let first_new = hunk_ops.iter().find_map(|op| match *op {
                Op::Context(_, n) | Op::Added(n) => Some(n),
                Op::Removed(_) => None,
            });
            // Unified diff uses 1-based start line, or the preceding line (0 for top of file) when count == 0.
            let old_start = match first_old {
                Some(o) => o + 1,
                None => ol0,
            };
            let new_start = match first_new {
                Some(n) => n + 1,
                None => nl0,
            };
            rendered_lines.push(format!("@@ -{old_start},{old_count} +{new_start},{new_count} @@"));
            for op in hunk_ops {
                match op {
                    Op::Context(o, _) => rendered_lines.push(format!(" {}", old_lines[o].0)),
                    Op::Removed(o) => rendered_lines.push(format!("-{}", old_lines[o].0)),
                    Op::Added(n) => rendered_lines.push(format!("+{}", new_lines[n].0)),
                }
            }
        }
    }

    if rendered_lines.is_empty() && original != changed {
        return EditDiff {
            text: "(Trailing newline changed.)".to_string(),
            added: 0,
            removed: 0,
            truncated: false,
        };
    }

    let mut out = String::new();
    let mut shown = 0usize;
    let mut truncated = false;
    for line in &rendered_lines {
        if shown >= MAX_DIFF_LINES || (!out.is_empty() && out.len() + line.len() + 1 > MAX_DIFF_BYTES) {
            truncated = true;
            break;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(line);
        shown += 1;
    }
    if truncated {
        let more = rendered_lines.len() - shown;
        let noun = if more == 1 { "line" } else { "lines" };
        let _ = write!(out, "\n[Diff truncated: {more} more {noun}.]");
    }
    EditDiff { text: out, added: total_added, removed: total_removed, truncated }
}

/// `(line_text_without_nl, byte_start, byte_end_including_nl)`.
fn split_lines_with_offsets(text: &str) -> Vec<(&str, usize, usize)> {
    let mut lines = Vec::new();
    let mut pos = 0;
    while pos < text.len() {
        let rest = &text[pos..];
        match rest.find('\n') {
            Some(nl) => {
                lines.push((&rest[..nl], pos, pos + nl + 1));
                pos += nl + 1;
            }
            None => {
                lines.push((rest, pos, text.len()));
                break;
            }
        }
    }
    lines
}

fn line_starts_at(lines: &[(&str, usize, usize)], byte: usize) -> bool {
    lines.binary_search_by_key(&byte, |line| line.1).is_ok()
}

fn line_index_at(lines: &[(&str, usize, usize)], byte: usize) -> usize {
    if lines.is_empty() {
        return 0;
    }
    lines.partition_point(|line| line.2 <= byte).min(lines.len() - 1)
}

fn byte_span_to_lines(text: &str, lines: &[(&str, usize, usize)], start: usize, end: usize) -> (usize, usize) {
    if lines.is_empty() {
        return (0, 0);
    }
    if start == end {
        if start == text.len() {
            if text.ends_with('\n') {
                return (lines.len(), lines.len());
            }
            return (lines.len() - 1, lines.len());
        }
        let idx = line_index_at(lines, start);
        if start == lines[idx].1 {
            return (idx, idx);
        }
        return (idx, idx + 1);
    }
    let l0 = line_index_at(lines, start);
    let l1 = line_index_at(lines, end - 1) + 1;
    (l0, l1)
}

/// Computes minimal line operations between `old_lines[ol0..ol1]` and `new_lines[nl0..nl1]`.
fn diff_region(
    old_lines: &[(&str, usize, usize)],
    ol0: usize,
    ol1: usize,
    new_lines: &[(&str, usize, usize)],
    nl0: usize,
    nl1: usize,
) -> Vec<Op> {
    let old_slice = &old_lines[ol0..ol1];
    let new_slice = &new_lines[nl0..nl1];
    let prefix = old_slice.iter().zip(new_slice).take_while(|(a, b)| a.0 == b.0).count();
    let suffix = old_slice[prefix..]
        .iter()
        .rev()
        .zip(new_slice[prefix..].iter().rev())
        .take_while(|(a, b)| a.0 == b.0)
        .count();

    let mut ops = Vec::with_capacity(old_slice.len() + new_slice.len());
    for i in 0..prefix {
        ops.push(Op::Context(ol0 + i, nl0 + i));
    }

    let mid_old = &old_slice[prefix..old_slice.len() - suffix];
    let mid_new = &new_slice[prefix..new_slice.len() - suffix];
    let m = mid_old.len();
    let n = mid_new.len();

    if m == 0 || n == 0 || m.saturating_mul(n) > MAX_COMPARED {
        for i in 0..m {
            ops.push(Op::Removed(ol0 + prefix + i));
        }
        for j in 0..n {
            ops.push(Op::Added(nl0 + prefix + j));
        }
    } else {
        // Full LCS table for backtracking minimal line operations inside this edit region.
        let cols = n + 1;
        let mut dp = vec![0u32; (m + 1) * cols];
        for i in (0..m).rev() {
            for j in (0..n).rev() {
                dp[i * cols + j] = if mid_old[i].0 == mid_new[j].0 {
                    dp[(i + 1) * cols + (j + 1)] + 1
                } else {
                    dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < m && j < n {
            if mid_old[i].0 == mid_new[j].0 {
                ops.push(Op::Context(ol0 + prefix + i, nl0 + prefix + j));
                i += 1;
                j += 1;
            } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
                ops.push(Op::Removed(ol0 + prefix + i));
                i += 1;
            } else {
                ops.push(Op::Added(nl0 + prefix + j));
                j += 1;
            }
        }
        while i < m {
            ops.push(Op::Removed(ol0 + prefix + i));
            i += 1;
        }
        while j < n {
            ops.push(Op::Added(nl0 + prefix + j));
            j += 1;
        }
    }

    let old_tail = old_slice.len() - suffix;
    let new_tail = new_slice.len() - suffix;
    for i in 0..suffix {
        ops.push(Op::Context(ol0 + old_tail + i, nl0 + new_tail + i));
    }
    ops
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_what_a_replacement_changed() {
        assert_eq!(line_changes("a\nb\nc\n", "a\nb\nc\n"), (0, 0));
        assert_eq!(line_changes("a\nb\nc", "a\nx\nc\nd"), (2, 1));
        assert_eq!(line_changes("h\n1\n2\n3\nt", "h\n0\n1\n2\n3\n4\nt"), (2, 0));
        assert_eq!(line_changes("", "a\nb"), (2, 0));
    }

    #[test]
    fn builds_unified_diff_with_real_line_numbers_and_context() {
        let original = "1\n2\n3\n4\n5\n6\n7\n8\n9\n";
        let changed = "1\n2\n3\n4\nFIVE\nSIX\n6\n7\n8\n9\n";
        let span = AppliedSpan { old_start: 8, old_end: 9, new_start: 8, new_end: 16 };
        let diff = unified_diff(original, changed, &[span]);
        assert_eq!((diff.added, diff.removed, diff.truncated), (2, 1, false));
        assert_eq!(
            diff.text,
            "@@ -2,7 +2,8 @@\n 2\n 3\n 4\n-5\n+FIVE\n+SIX\n 6\n 7\n 8"
        );
    }

    #[test]
    fn handles_line_join_and_line_split_across_newline_boundaries() {
        // Deleting a newline joins two lines into one.
        let original = "alpha\nbeta\n";
        let changed = "alphabeta\n";
        let diff = unified_diff(original, changed, &[AppliedSpan { old_start: 5, old_end: 6, new_start: 5, new_end: 5 }]);
        assert_eq!((diff.added, diff.removed), (1, 2));
        assert_eq!(diff.text, "@@ -1,2 +1,1 @@\n-alpha\n-beta\n+alphabeta");

        // Inserting a newline splits one line into two.
        let diff = unified_diff("ab", "a\nb", &[AppliedSpan { old_start: 0, old_end: 1, new_start: 0, new_end: 2 }]);
        assert_eq!((diff.added, diff.removed), (2, 1));
        assert_eq!(diff.text, "@@ -1,1 +1,2 @@\n-ab\n+a\n+b");
    }

    #[test]
    fn handles_trailing_newline_only_edit() {
        let diff = unified_diff("a\nb", "a\nb\n", &[AppliedSpan { old_start: 2, old_end: 3, new_start: 2, new_end: 4 }]);
        assert_eq!((diff.added, diff.removed), (0, 0));
        assert_eq!(diff.text, "(Trailing newline changed.)");
    }

    #[test]
    fn truncates_very_large_diffs_while_keeping_exact_counts() {
        let original = "old\n";
        let changed: String = (1..=200).map(|n| format!("line {n}\n")).collect();
        let diff = unified_diff(original, &changed, &[AppliedSpan { old_start: 0, old_end: original.len(), new_start: 0, new_end: changed.len() }]);
        assert_eq!((diff.added, diff.removed, diff.truncated), (200, 1, true));
        assert!(diff.text.contains("[Diff truncated:"));
    }
}
