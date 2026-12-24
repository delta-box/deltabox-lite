//! Line-level 3-way text merge for commit-time conflict resolution.
//!
//! Used by private sessions when `CommitParams.merge` is enabled and a
//! contested regular file on the host was modified by a digest-endorsed
//! sibling publication. Non-text (binary/non-UTF-8) or oversized files are
//! rejected so callers fail closed.

use similar::{DiffOp, TextDiff};

/// Maximum per-side byte size eligible for commit-time 3-way text merge.
/// Matches `deltafs-fuse`'s `DIFF_CONTENT_LIMIT` (1 MiB).
pub const MERGE_CONTENT_LIMIT: usize = 1024 * 1024;

/// Default conflict marker labels written into a session's private workspace.
pub const DEFAULT_OURS_LABEL: &str = "ours";
pub const DEFAULT_THEIRS_LABEL: &str = "theirs";

/// Why a file could not participate in 3-way text merge (caller must fail closed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeIneligible {
    TooLarge,
    NotText,
}

/// Outcome of a 3-way text merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeOutcome {
    /// All changes merged cleanly without overlapping edits.
    Clean(Vec<u8>),
    /// One or more regions had overlapping incompatible edits; bytes contain
    /// standard Git-style conflict markers (`<<<<<<<` / `=======` / `>>>>>>>`).
    Conflict(Vec<u8>),
}

/// Attempt a 3-way text merge of raw bytes (`base`, `ours`, `theirs`).
///
/// Rejects any side larger than [`MERGE_CONTENT_LIMIT`], containing NUL bytes,
/// or not valid UTF-8 so binary files never get corrupted with text markers.
pub fn merge_bytes(
    base: &[u8],
    ours: &[u8],
    theirs: &[u8],
    ours_label: &str,
    theirs_label: &str,
) -> Result<MergeOutcome, MergeIneligible> {
    if base.len() > MERGE_CONTENT_LIMIT
        || ours.len() > MERGE_CONTENT_LIMIT
        || theirs.len() > MERGE_CONTENT_LIMIT
    {
        return Err(MergeIneligible::TooLarge);
    }
    if base.contains(&0) || ours.contains(&0) || theirs.contains(&0) {
        return Err(MergeIneligible::NotText);
    }
    let base_str = std::str::from_utf8(base).map_err(|_| MergeIneligible::NotText)?;
    let ours_str = std::str::from_utf8(ours).map_err(|_| MergeIneligible::NotText)?;
    let theirs_str = std::str::from_utf8(theirs).map_err(|_| MergeIneligible::NotText)?;

    Ok(match merge_text(base_str, ours_str, theirs_str, ours_label, theirs_label) {
        TextMergeOutcome::Clean(text) => MergeOutcome::Clean(text.into_bytes()),
        TextMergeOutcome::Conflict(text) => MergeOutcome::Conflict(text.into_bytes()),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TextMergeOutcome {
    Clean(String),
    Conflict(String),
}

#[derive(Debug, Clone)]
struct Edit<'a> {
    base_start: usize,
    base_end: usize,
    lines: Vec<&'a str>,
}

impl<'a> Edit<'a> {
    fn is_insert(&self) -> bool {
        self.base_start == self.base_end
    }
}

fn collect_edits<'a>(diff: &TextDiff<'a, 'a, 'a, str>) -> Vec<Edit<'a>> {
    let new_slices = diff.new_slices();
    let mut edits = Vec::new();
    for op in diff.ops() {
        match *op {
            DiffOp::Equal { .. } => {}
            DiffOp::Delete {
                old_index, old_len, ..
            } => edits.push(Edit {
                base_start: old_index,
                base_end: old_index + old_len,
                lines: Vec::new(),
            }),
            DiffOp::Insert {
                old_index,
                new_index,
                new_len,
            } => edits.push(Edit {
                base_start: old_index,
                base_end: old_index,
                lines: new_slices[new_index..new_index + new_len].to_vec(),
            }),
            DiffOp::Replace {
                old_index,
                old_len,
                new_index,
                new_len,
            } => edits.push(Edit {
                base_start: old_index,
                base_end: old_index + old_len,
                lines: new_slices[new_index..new_index + new_len].to_vec(),
            }),
        }
    }
    edits
}

/// Whether two edits against the same `base` line sequence collide.
fn edits_collide(a: &Edit<'_>, b: &Edit<'_>) -> bool {
    if a.is_insert() && b.is_insert() {
        a.base_start == b.base_start
    } else if a.is_insert() {
        b.base_start < a.base_start && a.base_start < b.base_end
    } else if b.is_insert() {
        a.base_start < b.base_start && b.base_start < a.base_end
    } else {
        a.base_start < b.base_end && b.base_start < a.base_end
    }
}

/// Reconstruct the text produced by applying `edits` (all contained within
/// `span_start..span_end`) to `base[span_start..span_end]`.
fn apply_span(base: &[&str], span_start: usize, span_end: usize, edits: &[Edit<'_>]) -> String {
    let mut out = String::new();
    let mut cursor = span_start;
    for edit in edits {
        for line in &base[cursor..edit.base_start] {
            out.push_str(line);
        }
        for line in &edit.lines {
            out.push_str(line);
        }
        cursor = edit.base_end;
    }
    for line in &base[cursor..span_end] {
        out.push_str(line);
    }
    out
}

fn push_conflict_markers(
    out: &mut String,
    ours_text: &str,
    theirs_text: &str,
    ours_label: &str,
    theirs_label: &str,
) {
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str("<<<<<<< ");
    out.push_str(ours_label);
    out.push('\n');
    out.push_str(ours_text);
    if !ours_text.is_empty() && !ours_text.ends_with('\n') {
        out.push('\n');
    }
    out.push_str("=======\n");
    out.push_str(theirs_text);
    if !theirs_text.is_empty() && !theirs_text.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(">>>>>>> ");
    out.push_str(theirs_label);
    out.push('\n');
}

fn merge_text(
    base: &str,
    ours: &str,
    theirs: &str,
    ours_label: &str,
    theirs_label: &str,
) -> TextMergeOutcome {
    if ours == theirs {
        return TextMergeOutcome::Clean(ours.to_string());
    }
    if ours == base {
        return TextMergeOutcome::Clean(theirs.to_string());
    }
    if theirs == base {
        return TextMergeOutcome::Clean(ours.to_string());
    }

    let diff_ours = TextDiff::from_lines(base, ours);
    let diff_theirs = TextDiff::from_lines(base, theirs);
    let base_lines = diff_ours.old_slices();
    let ours_edits = collect_edits(&diff_ours);
    let theirs_edits = collect_edits(&diff_theirs);

    let mut out = String::with_capacity(ours.len().max(theirs.len()));
    let mut had_conflict = false;
    let mut cursor = 0usize;
    let mut oi = 0usize;
    let mut ti = 0usize;

    while oi < ours_edits.len() || ti < theirs_edits.len() {
        match (ours_edits.get(oi), theirs_edits.get(ti)) {
            (Some(oe), None) => {
                for line in &base_lines[cursor..oe.base_start] {
                    out.push_str(line);
                }
                for line in &oe.lines {
                    out.push_str(line);
                }
                cursor = oe.base_end;
                oi += 1;
            }
            (None, Some(te)) => {
                for line in &base_lines[cursor..te.base_start] {
                    out.push_str(line);
                }
                for line in &te.lines {
                    out.push_str(line);
                }
                cursor = te.base_end;
                ti += 1;
            }
            (Some(oe), Some(te)) => {
                if !edits_collide(oe, te) {
                    // Pick whichever edit comes strictly earlier in `base`.
                    // When an insert sits at the start of the other side's
                    // non-empty edit (e.g. insert at [k,k) vs replace [k,k+1)),
                    // emit the insert first so both apply without losing lines.
                    let ours_first = (oe.base_start, oe.base_end) < (te.base_start, te.base_end);
                    if ours_first {
                        for line in &base_lines[cursor..oe.base_start] {
                            out.push_str(line);
                        }
                        for line in &oe.lines {
                            out.push_str(line);
                        }
                        cursor = oe.base_end;
                        oi += 1;
                    } else {
                        for line in &base_lines[cursor..te.base_start] {
                            out.push_str(line);
                        }
                        for line in &te.lines {
                            out.push_str(line);
                        }
                        cursor = te.base_end;
                        ti += 1;
                    }
                } else {
                    // Coalesce transitively overlapping edits from both sides
                    // into one unified conflict span [span_start..span_end).
                    let span_start = oe.base_start.min(te.base_start);
                    let mut span_end = oe.base_end.max(te.base_end);
                    let oi_start = oi;
                    let ti_start = ti;
                    oi += 1;
                    ti += 1;

                    loop {
                        let mut grew = false;
                        while let Some(next_o) = ours_edits.get(oi) {
                            let overlaps = if next_o.is_insert() {
                                next_o.base_start < span_end
                                    || (span_start == span_end && next_o.base_start == span_end)
                            } else {
                                next_o.base_start < span_end
                            };
                            if overlaps {
                                span_end = span_end.max(next_o.base_end);
                                oi += 1;
                                grew = true;
                            } else {
                                break;
                            }
                        }
                        while let Some(next_t) = theirs_edits.get(ti) {
                            let overlaps = if next_t.is_insert() {
                                next_t.base_start < span_end
                                    || (span_start == span_end && next_t.base_start == span_end)
                            } else {
                                next_t.base_start < span_end
                            };
                            if overlaps {
                                span_end = span_end.max(next_t.base_end);
                                ti += 1;
                                grew = true;
                            } else {
                                break;
                            }
                        }
                        if !grew {
                            break;
                        }
                    }

                    for line in &base_lines[cursor..span_start] {
                        out.push_str(line);
                    }
                    let ours_span =
                        apply_span(base_lines, span_start, span_end, &ours_edits[oi_start..oi]);
                    let theirs_span = apply_span(
                        base_lines,
                        span_start,
                        span_end,
                        &theirs_edits[ti_start..ti],
                    );
                    if ours_span == theirs_span {
                        out.push_str(&ours_span);
                    } else {
                        had_conflict = true;
                        push_conflict_markers(
                            &mut out,
                            &ours_span,
                            &theirs_span,
                            ours_label,
                            theirs_label,
                        );
                    }
                    cursor = span_end;
                }
            }
            (None, None) => break,
        }
    }

    for line in &base_lines[cursor..] {
        out.push_str(line);
    }

    if had_conflict {
        TextMergeOutcome::Conflict(out)
    } else {
        TextMergeOutcome::Clean(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn merge(base: &str, ours: &str, theirs: &str) -> Result<MergeOutcome, MergeIneligible> {
        merge_bytes(
            base.as_bytes(),
            ours.as_bytes(),
            theirs.as_bytes(),
            DEFAULT_OURS_LABEL,
            DEFAULT_THEIRS_LABEL,
        )
    }

    #[test]
    fn disjoint_edits_merge_cleanly() {
        let base = "alpha\nbeta\ngamma\ndelta\n";
        let ours = "ALPHA\nbeta\ngamma\ndelta\n";
        let theirs = "alpha\nbeta\ngamma\nDELTA\n";
        assert_eq!(
            merge(base, ours, theirs),
            Ok(MergeOutcome::Clean(
                b"ALPHA\nbeta\ngamma\nDELTA\n".to_vec()
            ))
        );
    }

    #[test]
    fn identical_concurrent_edits_merge_cleanly() {
        let base = "a\nb\nc\n";
        let ours = "a\nB\nc\n";
        let theirs = "a\nB\nc\n";
        assert_eq!(
            merge(base, ours, theirs),
            Ok(MergeOutcome::Clean(b"a\nB\nc\n".to_vec()))
        );
    }

    #[test]
    fn overlapping_edits_produce_conflict_markers() {
        let base = "line1\nline2\nline3\n";
        let ours = "line1\nours2\nline3\n";
        let theirs = "line1\ntheirs2\nline3\n";
        let expected = "\
line1
<<<<<<< ours
ours2
=======
theirs2
>>>>>>> theirs
line3
";
        assert_eq!(
            merge(base, ours, theirs),
            Ok(MergeOutcome::Conflict(expected.as_bytes().to_vec()))
        );
    }

    #[test]
    fn same_point_different_insertions_conflict() {
        let base = "top\nbottom\n";
        let ours = "top\nfrom_ours\nbottom\n";
        let theirs = "top\nfrom_theirs\nbottom\n";
        let expected = "\
top
<<<<<<< ours
from_ours
=======
from_theirs
>>>>>>> theirs
bottom
";
        assert_eq!(
            merge(base, ours, theirs),
            Ok(MergeOutcome::Conflict(expected.as_bytes().to_vec()))
        );
    }

    #[test]
    fn delete_vs_modify_conflicts() {
        let base = "a\nb\nc\n";
        let ours = "a\nc\n";
        let theirs = "a\nB_MODIFIED\nc\n";
        let expected = "\
a
<<<<<<< ours
=======
B_MODIFIED
>>>>>>> theirs
c
";
        assert_eq!(
            merge(base, ours, theirs),
            Ok(MergeOutcome::Conflict(expected.as_bytes().to_vec()))
        );
    }

    #[test]
    fn binary_and_oversized_files_are_rejected() {
        assert_eq!(
            merge_bytes(b"ok\n", b"bin\x00data", b"ok\n", "ours", "theirs"),
            Err(MergeIneligible::NotText)
        );
        assert_eq!(
            merge_bytes(b"ok\n", &[0xff, 0xfe], b"ok\n", "ours", "theirs"),
            Err(MergeIneligible::NotText)
        );
        let big = vec![b'a'; MERGE_CONTENT_LIMIT + 1];
        assert_eq!(
            merge_bytes(b"ok\n", &big, b"ok\n", "ours", "theirs"),
            Err(MergeIneligible::TooLarge)
        );
    }

    #[test]
    fn files_without_trailing_newline_still_merge_cleanly() {
        let base = "first\nsecond\nthird";
        let ours = "FIRST\nsecond\nthird";
        let theirs = "first\nsecond\nTHIRD";
        assert_eq!(
            merge(base, ours, theirs),
            Ok(MergeOutcome::Clean(b"FIRST\nsecond\nTHIRD".to_vec()))
        );
    }
}
