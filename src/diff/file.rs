//! A computed file diff, ready to render.

use std::collections::HashSet;

use crate::diff::anchor::{Commentable, HunkRange, LinePos, Side};
use crate::diff::blocks::{self, ChangeBlock};
use crate::diff::highlight::{Language, MAX_HIGHLIGHT_BYTES, Span, highlight, parse};
use crate::diff::hunks::{Algorithm, DiffLine, Whitespace, align};
use crate::diff::intraline::{IntraLine, intraline};
use crate::diff::scope::{self, Scope};
use crate::diff::structure::{self, Fallback};
use crate::diff::text::{Text, is_binary};

/// Context lines around changes.
pub const CONTEXT: u32 = 3;
/// Blobs larger than this aren't diffed line by line.
pub const MAX_DIFF_BYTES: usize = 16 << 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Content {
    Text(Box<TextDiff>),
    Binary {
        old_size: Option<usize>,
        new_size: Option<usize>,
    },
    TooLarge {
        old_size: Option<usize>,
        new_size: Option<usize>,
    },
    /// Gitlink change; commit IDs, not blobs.
    Submodule {
        old: Option<String>,
        new: Option<String>,
    },
    Error(String),
}

/// One lining up of the old and new text, with its intra-line changes (when
/// rendered) and its blocks, named after the exact change (see [`blocks`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Alignment {
    pub lines: Vec<DiffLine>,
    pub intraline: IntraLine,
    pub blocks: Vec<ChangeBlock>,
    /// Removed and added entries that sit side by side in split view, in
    /// order; the others in a block fill the rows between them. Empty: a
    /// block's removed and added lines are zipped in order.
    pub pairs: Vec<(u32, u32)>,
    /// Changed entries none of whose code is new or gone, read by syntax:
    /// it's all on the other side, laid out differently or around what was
    /// added.
    pub kept: HashSet<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextDiff {
    // Read through a `LinePos`, so a line is always read from its own side.
    old: Text,
    new: Text,
    /// Per-line spans; empty when unhighlighted.
    old_spans: Vec<Vec<Span>>,
    new_spans: Vec<Vec<Span>>,
    exact: Alignment,
    ignoring_whitespace: Alignment,
    /// The alignments read by syntax ([`structure`]): exact, then ignoring
    /// whitespace; or why the file is shown by its lines. `None` when it
    /// wasn't compared (no changes, or never rendered).
    structural: Option<Result<Box<[Alignment; 2]>, Fallback>>,
    /// GitHub-style commentable ranges (Myers, 3 lines of context), used when
    /// GitHub's own patch isn't available.
    pub local_ranges: Vec<HunkRange>,
    /// Named scopes of the new side (functions, types...), outermost first.
    pub scopes: Vec<Scope>,
}

impl TextDiff {
    /// The lines' alignment for `whitespace`.
    pub fn alignment(&self, whitespace: Whitespace) -> &Alignment {
        match whitespace {
            Whitespace::Exact => &self.exact,
            Whitespace::Ignore => &self.ignoring_whitespace,
        }
    }

    /// The alignment for `whitespace` read by syntax when `structural` and
    /// the file was compared that way, else by lines.
    pub fn view(&self, whitespace: Whitespace, structural: bool) -> &Alignment {
        match &self.structural {
            Some(Ok(both)) if structural => {
                let [exact, ignoring] = &**both;
                match whitespace {
                    Whitespace::Exact => exact,
                    Whitespace::Ignore => ignoring,
                }
            }
            _ => self.alignment(whitespace),
        }
    }

    /// Why the file is shown by its lines although structure was asked
    /// for.
    pub fn fallback(&self) -> Option<Fallback> {
        self.structural.as_ref()?.as_ref().err().copied()
    }

    /// A side's text.
    pub(crate) fn side_text(&self, side: Side) -> &Text {
        self.side(side).0
    }

    /// The scopes containing new-side line `line`, outermost first:
    /// `["impl Doc", "fn offset"]`.
    pub fn scope(&self, line: u32) -> Vec<&str> {
        scope::path(&self.scopes, line)
    }

    /// Every named scope in the new side of the file, outermost first.
    pub fn scopes(&self) -> &[Scope] {
        &self.scopes
    }

    fn side(&self, side: Side) -> (&Text, &[Vec<Span>]) {
        match side {
            Side::Left => (&self.old, &self.old_spans),
            Side::Right => (&self.new, &self.new_spans),
        }
    }

    /// The text of a line, without its terminator.
    pub fn line(&self, pos: LinePos) -> &str {
        self.side_text(pos.side).line_no(pos.line)
    }

    /// A line's highlighting; empty when unhighlighted.
    pub fn spans(&self, pos: LinePos) -> &[Span] {
        nth(self.side(pos.side).1, pos.line).map_or(&[], Vec::as_slice)
    }

    /// The line ended in `\r\n`.
    pub fn crlf(&self, pos: LinePos) -> bool {
        nth(&self.side(pos.side).0.crlf, pos.line) == Some(&true)
    }

    /// The last line of its side.
    pub fn is_last(&self, pos: LinePos) -> bool {
        pos.line as usize == self.side(pos.side).0.len()
    }

    /// The last line of its side, with no newline after it.
    pub fn ends_without_newline(&self, pos: LinePos) -> bool {
        self.is_last(pos) && self.side(pos.side).0.missing_final_newline
    }

    /// `lines` gain or lose the final newline: a real change (with its
    /// own marker), never formatting.
    pub(crate) fn touches_end<'a>(&self, lines: impl IntoIterator<Item = &'a DiffLine>) -> bool {
        self.old.missing_final_newline != self.new.missing_final_newline
            && (lines.into_iter())
                .flat_map(|l| l.lines())
                .any(|p| self.is_last(p))
    }

    /// Lines in the longer side.
    pub fn max_lines(&self) -> usize {
        self.old.len().max(self.new.len())
    }
}

/// Line `line`'s item (1-based) of a per-line list.
fn nth<T>(items: &[T], line: u32) -> Option<&T> {
    items.get(line.checked_sub(1)? as usize)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiff {
    pub content: Content,
    pub additions: u32,
    pub deletions: u32,
}

/// Added and removed line counts of an alignment.
pub fn counts(lines: &[DiffLine]) -> (u32, u32) {
    lines.iter().fold((0, 0), |(a, d), l| match l {
        DiffLine::Added(_) => (a + 1, d),
        DiffLine::Removed(_) => (a, d + 1),
        DiffLine::Context { .. } => (a, d),
    })
}

impl FileDiff {
    /// A diff without line changes.
    fn empty(content: Content) -> Self {
        Self {
            content,
            additions: 0,
            deletions: 0,
        }
    }

    pub fn submodule(old: Option<String>, new: Option<String>) -> Self {
        Self::empty(Content::Submodule { old, new })
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self::empty(Content::Error(message.into()))
    }

    /// Diffs two blob contents (`None` for an absent side). `path` picks the
    /// highlighting language.
    pub fn compute(path: &str, old: Option<&[u8]>, new: Option<&[u8]>) -> Self {
        Self::compute_with(path, old, new, true)
    }

    /// Alignments only: no highlighting or intra-line diffs (for comparing
    /// against an earlier version, never rendered).
    pub fn compute_plain(path: &str, old: Option<&[u8]>, new: Option<&[u8]>) -> Self {
        Self::compute_with(path, old, new, false)
    }

    fn compute_with(path: &str, old: Option<&[u8]>, new: Option<&[u8]>, rich: bool) -> Self {
        let (old_size, new_size) = (old.map(<[u8]>::len), new.map(<[u8]>::len));
        if old_size.max(new_size) > Some(MAX_DIFF_BYTES) {
            return Self::empty(Content::TooLarge { old_size, new_size });
        }
        if old.is_some_and(is_binary) || new.is_some_and(is_binary) {
            return Self::empty(Content::Binary { old_size, new_size });
        }
        let old = Text::new(old.unwrap_or_default());
        let new = Text::new(new.unwrap_or_default());
        let lines = align(&old, &new, Algorithm::Histogram, Whitespace::Exact);
        let (additions, deletions) = counts(&lines);
        // Only highlight and compare by syntax files with changes to show.
        let rich = rich && additions + deletions > 0;
        // A plain diff only reads exact blocks, and an ignoring alignment
        // equal to the exact one would derive the same everything.
        let ignoring = rich
            .then(|| align(&old, &new, Algorithm::Histogram, Whitespace::Ignore))
            .filter(|l| *l != lines);
        let lang = Language::from_path(path).filter(|_| rich);
        let trees = lang.map(|lang| (parse(lang, &old), parse(lang, &new)));
        let (local_ranges, old_spans, new_spans, scopes) = if rich {
            let ranges = Commentable::local(&old, &new).ranges;
            let new_tree = trees.as_ref().and_then(|t| t.1.as_ref());
            let scopes = scope::scopes_in(lang, new_tree, &new);
            (ranges, highlight(lang, &old), highlight(lang, &new), scopes)
        } else {
            Default::default()
        };
        let matching = rich.then(|| match &trees {
            None => Err(Fallback::NoGrammar),
            Some((Some(a), Some(b))) => structure::compare((a, &old), (b, &new)),
            Some(_) if old.source.len().max(new.source.len()) > MAX_HIGHLIGHT_BYTES => {
                Err(Fallback::TooBig)
            }
            Some(_) => Err(Fallback::Unparsed),
        });
        let mut text = TextDiff {
            old,
            new,
            old_spans,
            new_spans,
            exact: Alignment::default(),
            ignoring_whitespace: Alignment::default(),
            structural: None,
            local_ranges,
            scopes,
        };
        let alignment = |lines: Vec<DiffLine>| Alignment {
            intraline: intraline(&text, if rich { lines.as_slice() } else { &[] }),
            blocks: blocks::change_blocks(path, &text, &lines),
            lines,
            pairs: Vec::new(),
            kept: HashSet::new(),
        };
        let exact = alignment(lines);
        let mut ignoring = ignoring.map_or_else(|| exact.clone(), alignment);
        blocks::name_after(&exact, &mut ignoring);
        text.structural = matching.map(|m| {
            m.map(|m| {
                let exact_match = m.apply(&text, &exact);
                let ignoring_match = if ignoring.lines == exact.lines {
                    exact_match.clone()
                } else {
                    m.apply(&text, &ignoring)
                };
                Box::new([exact_match, ignoring_match])
            })
        });
        (text.exact, text.ignoring_whitespace) = (exact, ignoring);
        Self {
            content: Content::Text(Box::new(text)),
            additions,
            deletions,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The text diff of `old` to `new`.
    pub(crate) fn text_diff(path: &str, old: &str, new: &str) -> Box<TextDiff> {
        match FileDiff::compute(path, Some(old.as_bytes()), Some(new.as_bytes())).content {
            Content::Text(text) => text,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn text_diff_counts_and_highlights() {
        let diff = FileDiff::compute(
            "a.rs",
            Some(b"fn a() {}\n"),
            Some(b"fn b() {}\nfn c() {}\n"),
        );
        assert_eq!((diff.additions, diff.deletions), (2, 1));
        let Content::Text(text) = &diff.content else { panic!("{diff:?}") };
        assert!(!text.alignment(Whitespace::Exact).blocks.is_empty());
        let new = |line| LinePos {
            side: Side::Right,
            line,
        };
        assert!(!text.spans(new(1)).is_empty());
        assert!(text.spans(new(99)).is_empty());
    }

    #[test]
    fn added_deleted_binary_and_large() {
        let added = FileDiff::compute("x.txt", None, Some(b"a\nb\n"));
        assert_eq!((added.additions, added.deletions), (2, 0));
        let deleted = FileDiff::compute("x.txt", Some(b"a\n"), None);
        assert_eq!((deleted.additions, deleted.deletions), (0, 1));
        let binary = FileDiff::compute("x.png", Some(b"\0\x01"), Some(b"\0\x02\x03"));
        assert_eq!(
            binary.content,
            Content::Binary {
                old_size: Some(2),
                new_size: Some(3)
            }
        );
        let big = vec![b'a'; MAX_DIFF_BYTES + 1];
        assert!(matches!(
            FileDiff::compute("x.txt", None, Some(&big)).content,
            Content::TooLarge { .. }
        ));
    }
}
