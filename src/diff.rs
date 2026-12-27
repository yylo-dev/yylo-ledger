//! Zero-dependency pure-Rust unified line diff implementation.

use std::fmt::Write;

/// Maximum combined changed-region line count (`old_mid.len() + new_mid.len()`)
/// before falling back from O(N*M) LCS DP to a linear full-region hunk.
const MAX_LCS_LINES: usize = 4_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpKind {
    Equal,
    Delete,
    Insert,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DiffOp {
    kind: OpKind,
    old_idx: usize,
    new_idx: usize,
}

/// Produce a standard unified diff between `old_text` and `new_text`.
///
/// Returns an empty string if `old_text == new_text`.
/// Uses prefix/suffix trimming plus an LCS table for bounded regions,
/// gracefully falling back to a single delete/insert hunk when more than
/// 4,000 lines differ in the changed middle region.
pub fn unified_diff(
    old_label: &str,
    new_label: &str,
    old_text: &str,
    new_text: &str,
    context_lines: usize,
) -> String {
    if old_text == new_text {
        return String::new();
    }

    let old_lines: Vec<&str> = split_lines_inclusive(old_text);
    let new_lines: Vec<&str> = split_lines_inclusive(new_text);

    let ops = compute_ops(&old_lines, &new_lines);
    let hunks = build_hunks(&ops, context_lines);
    if hunks.is_empty() {
        return String::new();
    }

    let mut out = String::with_capacity(old_label.len() + new_label.len() + 128);
    let _ = writeln!(out, "--- {old_label}");
    let _ = writeln!(out, "+++ {new_label}");

    for (start, end) in hunks {
        let slice = &ops[start..end];
        let first = slice[0];
        let mut old_count = 0usize;
        let mut new_count = 0usize;
        for op in slice {
            match op.kind {
                OpKind::Equal => {
                    old_count += 1;
                    new_count += 1;
                }
                OpKind::Delete => old_count += 1,
                OpKind::Insert => new_count += 1,
            }
        }
        let old_start = if old_count == 0 {
            first.old_idx
        } else {
            first.old_idx + 1
        };
        let new_start = if new_count == 0 {
            first.new_idx
        } else {
            first.new_idx + 1
        };

        let _ = writeln!(out, "@@ -{old_start},{old_count} +{new_start},{new_count} @@");

        for op in slice {
            match op.kind {
                OpKind::Equal => write_diff_line(&mut out, ' ', old_lines[op.old_idx]),
                OpKind::Delete => write_diff_line(&mut out, '-', old_lines[op.old_idx]),
                OpKind::Insert => write_diff_line(&mut out, '+', new_lines[op.new_idx]),
            }
        }
    }

    out
}

fn split_lines_inclusive(text: &str) -> Vec<&str> {
    if text.is_empty() {
        Vec::new()
    } else {
        text.split_inclusive('\n').collect()
    }
}

fn write_diff_line(out: &mut String, prefix: char, line: &str) {
    out.push(prefix);
    if let Some(stripped) = line.strip_suffix('\n') {
        out.push_str(stripped);
        out.push('\n');
    } else {
        out.push_str(line);
        out.push_str("\n\\ No newline at end of file\n");
    }
}

fn compute_ops(old_lines: &[&str], new_lines: &[&str]) -> Vec<DiffOp> {
    let n = old_lines.len();
    let m = new_lines.len();

    let mut prefix = 0usize;
    while prefix < n && prefix < m && old_lines[prefix] == new_lines[prefix] {
        prefix += 1;
    }

    let mut suffix = 0usize;
    while suffix < (n - prefix)
        && suffix < (m - prefix)
        && old_lines[n - 1 - suffix] == new_lines[m - 1 - suffix]
    {
        suffix += 1;
    }

    let old_mid = &old_lines[prefix..n - suffix];
    let new_mid = &new_lines[prefix..m - suffix];

    let mut ops = Vec::with_capacity(n + m);
    for i in 0..prefix {
        ops.push(DiffOp {
            kind: OpKind::Equal,
            old_idx: i,
            new_idx: i,
        });
    }

    if old_mid.is_empty() {
        for j in 0..new_mid.len() {
            ops.push(DiffOp {
                kind: OpKind::Insert,
                old_idx: prefix,
                new_idx: prefix + j,
            });
        }
    } else if new_mid.is_empty() {
        for i in 0..old_mid.len() {
            ops.push(DiffOp {
                kind: OpKind::Delete,
                old_idx: prefix + i,
                new_idx: prefix,
            });
        }
    } else if old_mid.len() + new_mid.len() > MAX_LCS_LINES {
        // Bounded-memory fallback for very large changed regions.
        for i in 0..old_mid.len() {
            ops.push(DiffOp {
                kind: OpKind::Delete,
                old_idx: prefix + i,
                new_idx: prefix,
            });
        }
        for j in 0..new_mid.len() {
            ops.push(DiffOp {
                kind: OpKind::Insert,
                old_idx: prefix + old_mid.len(),
                new_idx: prefix + j,
            });
        }
    } else {
        lcs_middle_ops(old_mid, new_mid, prefix, &mut ops);
    }

    let old_tail = n - suffix;
    let new_tail = m - suffix;
    for k in 0..suffix {
        ops.push(DiffOp {
            kind: OpKind::Equal,
            old_idx: old_tail + k,
            new_idx: new_tail + k,
        });
    }

    ops
}

fn lcs_middle_ops(old_mid: &[&str], new_mid: &[&str], offset: usize, out: &mut Vec<DiffOp>) {
    let n = old_mid.len();
    let m = new_mid.len();
    let cols = m + 1;
    // dp[i * cols + j] = LCS length of old_mid[i..] and new_mid[j..].
    let mut dp = vec![0u32; (n + 1) * cols];

    for i in (0..n).rev() {
        let row = i * cols;
        let next_row = (i + 1) * cols;
        for j in (0..m).rev() {
            dp[row + j] = if old_mid[i] == new_mid[j] {
                dp[next_row + j + 1] + 1
            } else {
                let down = dp[next_row + j];
                let right = dp[row + j + 1];
                if down >= right { down } else { right }
            };
        }
    }

    let mut i = 0usize;
    let mut j = 0usize;
    while i < n && j < m {
        if old_mid[i] == new_mid[j] {
            out.push(DiffOp {
                kind: OpKind::Equal,
                old_idx: offset + i,
                new_idx: offset + j,
            });
            i += 1;
            j += 1;
        } else if dp[(i + 1) * cols + j] >= dp[i * cols + j + 1] {
            out.push(DiffOp {
                kind: OpKind::Delete,
                old_idx: offset + i,
                new_idx: offset + j,
            });
            i += 1;
        } else {
            out.push(DiffOp {
                kind: OpKind::Insert,
                old_idx: offset + i,
                new_idx: offset + j,
            });
            j += 1;
        }
    }

    while i < n {
        out.push(DiffOp {
            kind: OpKind::Delete,
            old_idx: offset + i,
            new_idx: offset + j,
        });
        i += 1;
    }

    while j < m {
        out.push(DiffOp {
            kind: OpKind::Insert,
            old_idx: offset + i,
            new_idx: offset + j,
        });
        j += 1;
    }
}

fn build_hunks(ops: &[DiffOp], context_lines: usize) -> Vec<(usize, usize)> {
    let mut raw: Vec<(usize, usize)> = Vec::new();
    let mut i = 0usize;
    while i < ops.len() {
        if ops[i].kind != OpKind::Equal {
            let change_start = i;
            while i < ops.len() && ops[i].kind != OpKind::Equal {
                i += 1;
            }
            let change_end = i;
            let hunk_start = change_start.saturating_sub(context_lines);
            let hunk_end = change_end.saturating_add(context_lines).min(ops.len());
            if let Some(last) = raw.last_mut() {
                if hunk_start <= last.1 {
                    last.1 = last.1.max(hunk_end);
                } else {
                    raw.push((hunk_start, hunk_end));
                }
            } else {
                raw.push((hunk_start, hunk_end));
            }
        } else {
            i += 1;
        }
    }
    raw
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_texts_return_empty() {
        assert_eq!(unified_diff("a", "b", "hello\nworld\n", "hello\nworld\n", 3), "");
        assert_eq!(unified_diff("a", "b", "", "", 3), "");
    }

    #[test]
    fn single_line_edit() {
        let old = "alpha\nbeta\ngamma\n";
        let new = "alpha\nBETA\ngamma\n";
        let diff = unified_diff("doc@v1", "doc@v2", old, new, 3);
        let expected = "\
--- doc@v1
+++ doc@v2
@@ -1,3 +1,3 @@
 alpha
-beta
+BETA
 gamma
";
        assert_eq!(diff, expected);
    }

    #[test]
    fn pure_insertions_and_empty_old() {
        let diff = unified_diff("empty", "filled", "", "one\ntwo\n", 3);
        let expected = "\
--- empty
+++ filled
@@ -0,0 +1,2 @@
+one
+two
";
        assert_eq!(diff, expected);

        let mid = unified_diff("a", "b", "first\nlast\n", "first\nmid\nlast\n", 1);
        assert!(mid.contains("@@ -1,2 +1,3 @@"));
        assert!(mid.contains(" first\n+mid\n last\n"));
    }

    #[test]
    fn pure_deletions_and_empty_new() {
        let diff = unified_diff("filled", "empty", "one\ntwo\n", "", 3);
        let expected = "\
--- filled
+++ empty
@@ -1,2 +0,0 @@
-one
-two
";
        assert_eq!(diff, expected);

        let del = unified_diff("a", "b", "first\nmid\nlast\n", "first\nlast\n", 1);
        assert!(del.contains("@@ -1,3 +1,2 @@"));
        assert!(del.contains(" first\n-mid\n last\n"));
    }

    #[test]
    fn multi_hunk_separation() {
        let mut old_lines = Vec::new();
        let mut new_lines = Vec::new();
        for i in 1..=20 {
            old_lines.push(format!("line {i}\n"));
            if i == 2 {
                new_lines.push("LINE TWO\n".to_string());
            } else if i == 19 {
                new_lines.push("LINE NINETEEN\n".to_string());
            } else {
                new_lines.push(format!("line {i}\n"));
            }
        }
        let old_text = old_lines.concat();
        let new_text = new_lines.concat();
        let diff = unified_diff("old", "new", &old_text, &new_text, 2);
        let hunk_count = diff.lines().filter(|l| l.starts_with("@@ ")).count();
        assert_eq!(hunk_count, 2, "expected 2 separate hunks, got:\n{diff}");
        assert!(diff.contains("-line 2\n+LINE TWO\n"));
        assert!(diff.contains("-line 19\n+LINE NINETEEN\n"));
        assert!(!diff.contains("line 10"));
    }

    #[test]
    fn large_input_uses_bounded_fallback_cleanly() {
        let mut old_buf = String::new();
        let mut new_buf = String::new();
        // Common prefix & suffix around >4000 changed lines.
        for i in 0..5 {
            let _ = writeln!(old_buf, "prefix {i}");
            let _ = writeln!(new_buf, "prefix {i}");
        }
        for i in 0..2_500 {
            let _ = writeln!(old_buf, "old_changed {i}");
            let _ = writeln!(new_buf, "new_changed {i}");
        }
        for i in 0..5 {
            let _ = writeln!(old_buf, "suffix {i}");
            let _ = writeln!(new_buf, "suffix {i}");
        }

        let diff = unified_diff("big_a", "big_b", &old_buf, &new_buf, 2);
        assert!(diff.starts_with("--- big_a\n+++ big_b\n"));
        assert!(diff.contains("@@ -4,2504 +4,2504 @@"));
        assert!(diff.contains(" prefix 3\n prefix 4\n-old_changed 0\n"));
        assert!(diff.contains("+new_changed 2499\n suffix 0\n suffix 1\n"));
    }

    #[test]
    fn trailing_newline_difference_is_detected() {
        let diff = unified_diff("no_nl", "with_nl", "hello", "hello\n", 3);
        assert!(diff.contains("-hello\n\\ No newline at end of file\n+hello\n"));
    }
}
