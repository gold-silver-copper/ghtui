//! Moved-code detection, in the spirit of `git diff --color-moved`, plus
//! moved-with-edits detection for refactored blocks.
//!
//! Pass 1 finds verbatim runs of removed lines that reappear as added lines
//! (whitespace-trimmed, so re-indented code counts). Pass 2 pairs remaining
//! removed and added runs that share enough non-trivial lines, diffs them
//! against each other, and marks the changed lines (and their intra-line
//! token diffs) inside the move so only the edits stand out.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use imara_diff::{Algorithm, Diff, InternedInput};

use crate::diff::file::TextDiff;
use crate::diff::hunks::{DiffLine, Whitespace};
use crate::diff::intraline::diff_pair;
use crate::diff::sat_u32;

pub const MIN_LINES: usize = 3;
pub const MIN_CHARS: usize = 30;
/// Minimum percentage of lines (and non-blank chars) in a fuzzy move that
/// must match verbatim between the two ends.
const MIN_LINE_SIMILARITY_PCT: usize = 60;
const MIN_CHAR_SIMILARITY_PCT: usize = 55;
/// Skip lines appearing in more than this many added runs when indexing
/// fuzzy-move candidates, to keep matching linear on large PRs.
const MAX_LINE_FREQ: usize = 16;

/// Where a moved block was removed and where it was added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Move {
    /// `(file index, alignment entries)` of the removed lines.
    pub from: (usize, Range<u32>),
    /// `(file index, alignment entries)` of the added lines.
    pub to: (usize, Range<u32>),
    /// Alignment entries within `from.1` that differ from `to.1` (empty for
    /// exact moves).
    pub from_edits: HashSet<u32>,
    /// Alignment entries within `to.1` that differ from `from.1` (empty for
    /// exact moves).
    pub to_edits: HashSet<u32>,
    /// Intra-line changed byte ranges for edited lines inside `from`.
    pub from_intraline: HashMap<u32, Vec<(u32, u32)>>,
    /// Intra-line changed byte ranges for edited lines inside `to`.
    pub to_intraline: HashMap<u32, Vec<(u32, u32)>>,
}

impl Move {
    /// Whether lines inside this moved block were edited.
    pub fn is_edited(&self) -> bool {
        !self.from_edits.is_empty() || !self.to_edits.is_empty()
    }

    /// How many lines changed inside this moved block.
    pub fn edited_lines(&self) -> usize {
        self.from_edits.len().max(self.to_edits.len())
    }
}

fn key(line: &str) -> &str {
    line.trim()
}

fn trivial(line: &str) -> bool {
    line.chars().filter(|c| c.is_alphanumeric()).count() < 2
}

/// Moves among `files`: `(file index, text)`, in their exact alignments.
pub fn detect_moves(files: &[(usize, &TextDiff)]) -> Vec<Move> {
    let files: Vec<_> = (files.iter())
        .map(|&(i, t)| (i, t, &t.alignment(Whitespace::Exact).lines))
        .collect();
    // Every added line, by content.
    let mut added: HashMap<&str, Vec<(usize, usize)>> = HashMap::new();
    for (fi, (_, text, lines)) in files.iter().enumerate() {
        for (e, line) in lines.iter().enumerate() {
            let content = key(text.line(line.shown()));
            if matches!(line, DiffLine::Added(_)) && !content.is_empty() {
                added.entry(content).or_default().push((fi, e));
            }
        }
    }
    let mut used_removed: Vec<Vec<bool>> =
        files.iter().map(|(_, _, l)| vec![false; l.len()]).collect();
    let mut used_added: Vec<Vec<bool>> =
        files.iter().map(|(_, _, l)| vec![false; l.len()]).collect();
    let mut moves = Vec::new();

    // Pass 1: exact moved runs (whitespace-trimmed).
    for (fi, &(file_index, text, lines)) in files.iter().enumerate() {
        let mut e = 0;
        while let Some(line) = lines.get(e) {
            let content = text.line(line.shown());
            if !matches!(line, DiffLine::Removed(_)) || trivial(content) {
                e += 1;
                continue;
            }
            // Longest run of consecutive removed lines matching consecutive
            // added lines, over every candidate start.
            // (target file, its position in `files`, target entry, length)
            let mut best: Option<(usize, usize, usize, usize)> = None;
            for &(tf, te) in added.get(key(content)).map_or(&[][..], Vec::as_slice) {
                let (Some((target, ttext, tlines)), Some(used)) =
                    (files.get(tf), used_added.get(tf))
                else {
                    continue;
                };
                if used.get(te).is_none_or(|&u| u) {
                    continue;
                }
                let n = lines
                    .iter()
                    .skip(e)
                    .zip(tlines.iter().zip(used).skip(te))
                    .take_while(|(l, (t, used))| {
                        matches!((l, t), (DiffLine::Removed(_), DiffLine::Added(_)))
                            && !**used
                            && key(text.line(l.shown())) == key(ttext.line(t.shown()))
                    })
                    .count();
                if best.is_none_or(|(.., len)| n > len) {
                    best = Some((*target, tf, te, n));
                }
            }
            let chars = |n| -> usize {
                let run = lines.iter().skip(e).take(n);
                run.map(|l| key(text.line(l.shown())).len()).sum()
            };
            let Some((target, tf, te, n)) =
                best.filter(|&(.., n)| n >= MIN_LINES && chars(n) >= MIN_CHARS)
            else {
                e += 1;
                continue;
            };
            for u in used_removed
                .get_mut(fi)
                .into_iter()
                .flatten()
                .skip(e)
                .take(n)
            {
                *u = true;
            }
            for u in used_added
                .get_mut(tf)
                .into_iter()
                .flatten()
                .skip(te)
                .take(n)
            {
                *u = true;
            }
            moves.push(Move {
                from: (file_index, sat_u32(e)..sat_u32(e + n)),
                to: (target, sat_u32(te)..sat_u32(te + n)),
                from_edits: HashSet::new(),
                to_edits: HashSet::new(),
                from_intraline: HashMap::new(),
                to_intraline: HashMap::new(),
            });
            e += n;
        }
    }

    // Pass 2: moved-with-edits blocks among remaining unmatched runs.
    detect_edited_moves(&files, &mut used_removed, &mut used_added, &mut moves);
    moves
}

struct Run {
    fi: usize,
    file_index: usize,
    range: Range<usize>,
}

fn collect_runs(
    files: &[(usize, &TextDiff, &Vec<DiffLine>)],
    used: &[Vec<bool>],
    want_removed: bool,
) -> Vec<Run> {
    let mut runs = Vec::new();
    for (fi, &(file_index, _, lines)) in files.iter().enumerate() {
        let Some(flags) = used.get(fi) else { continue };
        let mut i = 0;
        while i < lines.len() {
            let ok = |idx: usize| {
                let line = lines.get(idx);
                let is_side = if want_removed {
                    matches!(line, Some(DiffLine::Removed(_)))
                } else {
                    matches!(line, Some(DiffLine::Added(_)))
                };
                is_side && flags.get(idx) == Some(&false)
            };
            if !ok(i) {
                i += 1;
                continue;
            }
            let start = i;
            while ok(i) {
                i += 1;
            }
            if i - start >= MIN_LINES {
                runs.push(Run {
                    fi,
                    file_index,
                    range: start..i,
                });
            }
        }
    }
    runs
}

struct FuzzyCandidate {
    matched_chars: usize,
    rem_fi: usize,
    rem_span: Range<usize>,
    add_fi: usize,
    add_span: Range<usize>,
    mv: Move,
}

fn detect_edited_moves(
    files: &[(usize, &TextDiff, &Vec<DiffLine>)],
    used_removed: &mut [Vec<bool>],
    used_added: &mut [Vec<bool>],
    moves: &mut Vec<Move>,
) {
    let rem_runs = collect_runs(files, used_removed, true);
    let add_runs = collect_runs(files, used_added, false);
    if rem_runs.is_empty() || add_runs.is_empty() {
        return;
    }

    // Index non-trivial trimmed lines in added runs.
    let mut by_line: HashMap<&str, Vec<usize>> = HashMap::new();
    for (ai, run) in add_runs.iter().enumerate() {
        let Some((_, text, lines)) = files.get(run.fi) else { continue };
        let mut seen = HashSet::new();
        for line in lines.get(run.range.clone()).into_iter().flatten() {
            let trimmed = key(text.line(line.shown()));
            if !trivial(trimmed) && seen.insert(trimmed) {
                by_line.entry(trimmed).or_default().push(ai);
            }
        }
    }

    let mut candidates = Vec::new();
    for rrun in &rem_runs {
        let Some((_, rtext, rlines)) = files.get(rrun.fi) else { continue };
        let mut hits: HashMap<usize, usize> = HashMap::new();
        let mut seen = HashSet::new();
        for line in rlines.get(rrun.range.clone()).into_iter().flatten() {
            let trimmed = key(rtext.line(line.shown()));
            if trivial(trimmed) || !seen.insert(trimmed) {
                continue;
            }
            if let Some(ais) = by_line.get(trimmed).filter(|v| v.len() <= MAX_LINE_FREQ) {
                for &ai in ais {
                    *hits.entry(ai).or_default() += 1;
                }
            }
        }
        let mut top: Vec<(usize, usize)> = hits.into_iter().filter(|&(_, n)| n >= 2).collect();
        top.sort_by_key(|a| std::cmp::Reverse(a.1));
        for (ai, _) in top.into_iter().take(8) {
            let Some(arun) = add_runs.get(ai) else { continue };
            if let Some(cand) = score_fuzzy(files, rrun, arun) {
                candidates.push(cand);
            }
        }
    }

    // Greedily accept the strongest non-overlapping fuzzy moves.
    candidates.sort_by_key(|a| std::cmp::Reverse(a.matched_chars));
    for cand in candidates {
        let rem_free = used_removed
            .get(cand.rem_fi)
            .and_then(|u| u.get(cand.rem_span.clone()))
            .is_some_and(|s| s.iter().all(|&b| !b));
        let add_free = used_added
            .get(cand.add_fi)
            .and_then(|u| u.get(cand.add_span.clone()))
            .is_some_and(|s| s.iter().all(|&b| !b));
        if !rem_free || !add_free {
            continue;
        }
        if let Some(s) = used_removed
            .get_mut(cand.rem_fi)
            .and_then(|u| u.get_mut(cand.rem_span.clone()))
        {
            s.fill(true);
        }
        if let Some(s) = used_added
            .get_mut(cand.add_fi)
            .and_then(|u| u.get_mut(cand.add_span.clone()))
        {
            s.fill(true);
        }
        moves.push(cand.mv);
    }
}

fn score_fuzzy(
    files: &[(usize, &TextDiff, &Vec<DiffLine>)],
    rrun: &Run,
    arun: &Run,
) -> Option<FuzzyCandidate> {
    let (_, rtext, rlines) = *files.get(rrun.fi)?;
    let (_, atext, alines) = *files.get(arun.fi)?;
    let r_slice = rlines.get(rrun.range.clone())?;
    let a_slice = alines.get(arun.range.clone())?;
    let r_keys: Vec<&str> = r_slice.iter().map(|l| key(rtext.line(l.shown()))).collect();
    let a_keys: Vec<&str> = a_slice.iter().map(|l| key(atext.line(l.shown()))).collect();
    let r_joined = r_keys.join("\n");
    let a_joined = a_keys.join("\n");
    let input = InternedInput::new(r_joined.as_str(), a_joined.as_str());
    let diff = Diff::compute(Algorithm::Histogram, &input);

    // Collect unchanged (matched) pairs from the diff between the two runs.
    let mut matched_r = vec![false; r_keys.len()];
    let mut matched_a = vec![false; a_keys.len()];
    let (mut ri, mut ai) = (0usize, 0usize);
    let mut hunks = Vec::new();
    for h in diff.hunks() {
        let (b_start, b_end) = (h.before.start as usize, h.before.end as usize);
        let (a_start, a_end) = (h.after.start as usize, h.after.end as usize);
        let same = b_start.saturating_sub(ri).min(a_start.saturating_sub(ai));
        for k in 0..same {
            if let Some(m) = matched_r.get_mut(ri + k) {
                *m = true;
            }
            if let Some(m) = matched_a.get_mut(ai + k) {
                *m = true;
            }
        }
        hunks.push((b_start..b_end, a_start..a_end));
        ri = b_end;
        ai = a_end;
    }
    let tail = r_keys
        .len()
        .saturating_sub(ri)
        .min(a_keys.len().saturating_sub(ai));
    for k in 0..tail {
        if let Some(m) = matched_r.get_mut(ri + k) {
            *m = true;
        }
        if let Some(m) = matched_a.get_mut(ai + k) {
            *m = true;
        }
    }

    // Trim both spans to the first and last matched non-trivial line.
    let mut first_r = (0..r_keys.len()).find(|&i| {
        matched_r.get(i) == Some(&true) && !trivial(r_keys.get(i).copied().unwrap_or(""))
    })?;
    let mut last_r = (0..r_keys.len()).rfind(|&i| {
        matched_r.get(i) == Some(&true) && !trivial(r_keys.get(i).copied().unwrap_or(""))
    })?;
    let mut first_a = (0..a_keys.len()).find(|&i| {
        matched_a.get(i) == Some(&true) && !trivial(a_keys.get(i).copied().unwrap_or(""))
    })?;
    let mut last_a = (0..a_keys.len()).rfind(|&i| {
        matched_a.get(i) == Some(&true) && !trivial(a_keys.get(i).copied().unwrap_or(""))
    })?;

    let core_r = first_r..last_r + 1;
    let core_a = first_a..last_a + 1;
    let matched_lines = core_r
        .clone()
        .filter(|&i| matched_r.get(i) == Some(&true))
        .count();
    let matched_chars: usize = core_r
        .clone()
        .filter(|&i| matched_r.get(i) == Some(&true))
        .map(|i| r_keys.get(i).map_or(0, |s| s.len()))
        .sum();
    let rem_chars: usize = core_r
        .clone()
        .map(|i| r_keys.get(i).map_or(0, |s| s.len()))
        .sum();
    let add_chars: usize = core_a
        .clone()
        .map(|i| a_keys.get(i).map_or(0, |s| s.len()))
        .sum();
    let max_lines = core_r.len().max(core_a.len());
    let max_chars = rem_chars.max(add_chars);

    if matched_lines < MIN_LINES
        || matched_chars < MIN_CHARS
        || matched_lines * 100 < MIN_LINE_SIMILARITY_PCT * max_lines
        || matched_chars * 100 < MIN_CHAR_SIMILARITY_PCT * max_chars
    {
        return None;
    }

    // Include a paired edited boundary line (e.g. `fn f()` -> `pub fn f()`)
    // and a matching closing delimiter (`}`) if present on both ends.
    let similar = |ri: usize, ai: usize| -> bool {
        let (Some(rl), Some(al)) = (r_slice.get(ri), a_slice.get(ai)) else { return false };
        let (rp, ap) = (rl.shown(), al.shown());
        !trivial(rtext.line(rp))
            && !trivial(atext.line(ap))
            && diff_pair(
                rtext.line(rp),
                atext.line(ap),
                rtext.spans(rp),
                atext.spans(ap),
            )
            .is_some()
    };
    if first_r > 0 && first_a > 0 && similar(first_r - 1, first_a - 1) {
        first_r -= 1;
        first_a -= 1;
    }
    if last_r + 1 < r_keys.len() && last_a + 1 < a_keys.len() {
        let same_close = matched_r.get(last_r + 1) == Some(&true)
            && matched_a.get(last_a + 1) == Some(&true)
            && r_keys.get(last_r + 1) == a_keys.get(last_a + 1);
        if same_close || similar(last_r + 1, last_a + 1) {
            last_r += 1;
            last_a += 1;
        }
    }

    let r_local = first_r..last_r + 1;
    let a_local = first_a..last_a + 1;

    let from_edits: HashSet<u32> = r_local
        .clone()
        .filter(|&i| matched_r.get(i) == Some(&false))
        .map(|i| sat_u32(rrun.range.start + i))
        .collect();
    let to_edits: HashSet<u32> = a_local
        .clone()
        .filter(|&i| matched_a.get(i) == Some(&false))
        .map(|i| sat_u32(arun.range.start + i))
        .collect();
    if from_edits.is_empty() && to_edits.is_empty() {
        return None;
    }

    // Compute intra-line diffs for lines modified in place inside the move.
    let mut from_intraline = HashMap::new();
    let mut to_intraline = HashMap::new();
    for (b, a) in hunks {
        let b_in = b.start.max(r_local.start)..b.end.min(r_local.end);
        let a_in = a.start.max(a_local.start)..a.end.min(a_local.end);
        let pairs = b_in.len().min(a_in.len());
        for k in 0..pairs {
            let (bi, ai) = (b_in.start + k, a_in.start + k);
            let (Some(rl), Some(al)) = (r_slice.get(bi), a_slice.get(ai)) else { continue };
            let (rp, ap) = (rl.shown(), al.shown());
            if let Some((rc, ac)) = diff_pair(
                rtext.line(rp),
                atext.line(ap),
                rtext.spans(rp),
                atext.spans(ap),
            ) {
                from_intraline.insert(sat_u32(rrun.range.start + bi), rc);
                to_intraline.insert(sat_u32(arun.range.start + ai), ac);
            }
        }
    }

    let rem_span = rrun.range.start + r_local.start..rrun.range.start + r_local.end;
    let add_span = arun.range.start + a_local.start..arun.range.start + a_local.end;
    Some(FuzzyCandidate {
        matched_chars,
        rem_fi: rrun.fi,
        rem_span: rem_span.clone(),
        add_fi: arun.fi,
        add_span: add_span.clone(),
        mv: Move {
            from: (
                rrun.file_index,
                sat_u32(rem_span.start)..sat_u32(rem_span.end),
            ),
            to: (
                arun.file_index,
                sat_u32(add_span.start)..sat_u32(add_span.end),
            ),
            from_edits,
            to_edits,
            from_intraline,
            to_intraline,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::file::tests::text_diff as text;

    const BLOCK: &str = "fn helper(x: u32) -> u32 {\n    let y = x * 2;\n    y + 1\n}\n";

    #[test]
    fn finds_moves_across_files() {
        let a = text(
            "a.rs",
            &format!("fn main() {{}}\n{BLOCK}"),
            "fn main() {}\n",
        );
        let b = text("b.rs", "// b\n", &format!("// b\n{BLOCK}"));
        let moves = detect_moves(&[(0, &a), (1, &b)]);
        assert_eq!(moves.len(), 1, "{moves:?}");
        assert_eq!(moves[0].from.0, 0);
        assert_eq!(moves[0].to.0, 1);
        assert!(moves[0].from.1.len() >= 3);
    }

    #[test]
    fn finds_moves_within_a_file_even_reindented() {
        let indented: String = BLOCK.lines().map(|l| format!("    {l}\n")).collect();
        let old = format!("{BLOCK}mod inner {{\n}}\n");
        let new = format!("mod inner {{\n{indented}}}\n");
        let t = text("a.rs", &old, &new);
        let moves = detect_moves(&[(0, &t)]);
        assert_eq!(moves.len(), 1, "{moves:?}");
    }

    #[test]
    fn ignores_small_or_trivial_matches() {
        let t = text("a.rs", "x\n}\n}\n}\ny\n", "y\n}\n}\n}\nx\n");
        assert!(detect_moves(&[(0, &t)]).is_empty());
        let short = text("a.rs", "let a = 1;\nkeep\n", "keep\nlet a = 1;\n");
        assert!(detect_moves(&[(0, &short)]).is_empty());
    }

    #[test]
    fn finds_moved_with_edits_and_marks_only_changed_lines() {
        let old_fn = "fn compute(x: u32) -> u32 {\n    let a = x * 2;\n    let b = a + 3;\n    let c = b * 4;\n    c + 1\n}\n";
        let new_fn = "pub fn compute(x: u32) -> u32 {\n    let a = x * 2;\n    let b = a + 7;\n    let c = b * 4;\n    c + 1\n}\n";
        let a = text(
            "a.rs",
            &format!("fn main() {{}}\n{old_fn}"),
            "fn main() {}\n",
        );
        let b = text("b.rs", "// b\n", &format!("// b\n{new_fn}"));
        let moves = detect_moves(&[(0, &a), (1, &b)]);
        assert_eq!(moves.len(), 1, "{moves:?}");
        let m = &moves[0];
        assert!(m.is_edited());
        assert_eq!(m.edited_lines(), 2);
        assert_eq!(m.from_edits.len(), 2);
        assert_eq!(m.to_edits.len(), 2);
        assert_eq!(
            m.to_intraline.len(),
            2,
            "intra-line diffs on both edited lines"
        );
    }

    #[test]
    fn rejects_unrelated_blocks_with_low_similarity() {
        let old = "fn alpha() {\n    let x = 1;\n    let y = 2;\n    foo();\n    bar();\n    baz();\n    qux();\n    end();\n}\n";
        let new = "fn beta() {\n    let x = 1;\n    let y = 2;\n    totally_different_1();\n    totally_different_2();\n    totally_different_3();\n    totally_different_4();\n    totally_different_5();\n}\n";
        let a = text("a.rs", &format!("// keep\n{old}"), "// keep\n");
        let b = text("b.rs", "// b\n", &format!("// b\n{new}"));
        assert!(detect_moves(&[(0, &a), (1, &b)]).is_empty());
    }
}
