//! Peek and jump to a symbol's definition from the diff (`d`).
//!
//! Searches the PR's changed files immediately using their already-parsed
//! tree-sitter scopes, and checks any non-partial local clone at the PR's
//! head commit in the background for definitions in unchanged files.

use std::collections::HashSet;

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

use crate::api::model::RepoId;
use crate::diff::anchor::{LinePos, Side};
use crate::diff::highlight::{Language, Span as TokenSpan, highlight};
use crate::diff::scope;
use crate::diff::text::Text;
use crate::git::repo::Repo;
use crate::route::{Route, code};
use crate::state::{Cmds, Overlay, State};
use crate::theme::{Bg, Fg};
use crate::ui::diff_doc::Doc;
use crate::ui::diff_view::syntax_role;
use crate::ui::{Ctx, PAD_X, fill, fit_spans, inset, key_hints, render_split, row, text};
use crate::work::{self, Cx, Failure, Job};

/// Maximum lines of a definition kept for scrolling in the peek sheet.
const MAX_DEF_LINES: u32 = 48;
/// Maximum unchanged files read from a local clone on a background lookup.
const MAX_LOCAL_FILES: usize = 16;

/// One definition found for a symbol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Definition {
    pub path: String,
    /// 1-based line where the definition starts.
    pub line: u32,
    /// Enclosing scope path (`impl Doc › fn rebuild`).
    pub scope: String,
    /// `(1-based line number, source text, syntax spans)`.
    pub lines: Vec<(u32, String, Vec<TokenSpan>)>,
    /// Index in `diff.doc.files()` when the file is part of the diff.
    pub file_index: Option<usize>,
}

/// Floating peek overlay showing definitions of `symbol`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peek {
    pub symbol: String,
    pub repo: RepoId,
    pub head: Option<String>,
    pub defs: Vec<Definition>,
    pub selected: usize,
    pub scroll: usize,
    /// True while a background lookup in a local clone is still running.
    pub searching: bool,
}

impl Peek {
    pub fn current(&self) -> Option<&Definition> {
        self.defs.get(self.selected)
    }
}

/// Background lookup for definitions in unchanged files of a local clone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FindDefinitions {
    pub repo: RepoId,
    pub head: String,
    pub symbol: String,
    /// Paths already scanned in the diff's loaded files.
    pub skip: Vec<String>,
}

impl Job for FindDefinitions {
    type Out = Vec<Definition>;
    const WRITES: bool = false;

    async fn run(&self, cx: &Cx) -> Result<Vec<Definition>, Failure> {
        let Some(repo) = Repo::find_local(&cx.git.cwd, &self.repo.owner, &self.repo.name).await?
        else {
            return Ok(Vec::new());
        };
        if repo.partial {
            return Ok(Vec::new());
        }
        let skip: HashSet<&str> = self.skip.iter().map(String::as_str).collect();
        let matched = repo.grep_files(&self.head, &self.symbol).await?;
        let candidates: Vec<(String, Language)> = matched
            .into_iter()
            .filter(|p| !skip.contains(p.as_str()))
            .filter_map(|p| Some((p.clone(), Language::from_path(&p)?)))
            .take(MAX_LOCAL_FILES)
            .collect();
        if candidates.is_empty() {
            return Ok(Vec::new());
        }
        let reader = repo.blob_reader()?;
        let specs: Vec<String> = candidates
            .iter()
            .map(|(p, _)| format!("{}:{p}", self.head))
            .collect();
        let spec_refs: Vec<&str> = specs.iter().map(String::as_str).collect();
        let blobs = reader.read_each(&spec_refs).await?;
        let mut out = Vec::new();
        for ((path, lang), bytes) in candidates.into_iter().zip(blobs) {
            let Some(bytes) = bytes else { continue };
            if crate::diff::text::is_binary(&bytes) {
                continue;
            }
            let text = Text::new(&bytes);
            let scopes = scope::scopes(Some(lang), &text);
            let found: Vec<&scope::Scope> = scopes
                .iter()
                .filter(|s| s.defines.as_deref() == Some(self.symbol.as_str()))
                .collect();
            if found.is_empty() {
                continue;
            }
            let spans = highlight(Some(lang), &text);
            for s in found {
                let start = *s.lines.start();
                let end = (*s.lines.end()).min(start.saturating_add(MAX_DEF_LINES - 1));
                let lines = (start..=end)
                    .map(|n| {
                        let line_spans = n
                            .checked_sub(1)
                            .and_then(|i| spans.get(i as usize))
                            .cloned()
                            .unwrap_or_default();
                        (n, text.line_no(n).to_owned(), line_spans)
                    })
                    .collect();
                out.push(Definition {
                    path: path.clone(),
                    line: start,
                    scope: scope::path(&scopes, start).join(" › "),
                    lines,
                    file_index: None,
                });
            }
        }
        Ok(out)
    }

    fn done(self, state: &mut State, result: Result<Vec<Definition>, Failure>) -> Cmds {
        let Some(Overlay::Peek(peek)) = &mut state.overlay else { return Cmds::new() };
        if peek.symbol != self.symbol || peek.repo != self.repo {
            return Cmds::new();
        }
        peek.searching = false;
        if let Ok(extra) = result {
            for def in extra {
                let dup = peek
                    .defs
                    .iter()
                    .any(|d| d.path == def.path && d.line == def.line);
                if !dup {
                    peek.defs.push(def);
                }
            }
        }
        if peek.defs.is_empty() {
            let symbol = peek.symbol.clone();
            state.overlay = None;
            state.info(format!("No definition of “{symbol}” found"));
        }
        Cmds::new()
    }
}

/// Definitions of `symbol` across the diff's loaded files, preferring the
/// current file first.
pub fn definitions_in_doc(doc: &Doc, symbol: &str, current_file: usize) -> Vec<Definition> {
    let mut defs = Vec::new();
    for (file_index, file) in doc.files().iter().enumerate() {
        let Some(text) = file.text() else { continue };
        for s in text.scopes() {
            if s.defines.as_deref() != Some(symbol) {
                continue;
            }
            let start = *s.lines.start();
            let end = (*s.lines.end()).min(start.saturating_add(MAX_DEF_LINES - 1));
            let lines = (start..=end)
                .map(|line| {
                    let pos = LinePos {
                        side: Side::Right,
                        line,
                    };
                    (line, text.line(pos).to_owned(), text.spans(pos).to_vec())
                })
                .collect();
            defs.push(Definition {
                path: file.meta.path().to_owned(),
                line: start,
                scope: text.scope(start).join(" › "),
                lines,
                file_index: Some(file_index),
            });
        }
    }
    defs.sort_by_key(|d| (d.file_index != Some(current_file), d.file_index, d.line));
    defs
}

/// Words that are almost never the symbol a user means when pressing `d` on a
/// line without first positioning the word cursor.
fn is_keyword(w: &str) -> bool {
    matches!(
        w,
        "pub"
            | "fn"
            | "let"
            | "mut"
            | "const"
            | "static"
            | "return"
            | "if"
            | "else"
            | "for"
            | "in"
            | "while"
            | "match"
            | "use"
            | "mod"
            | "struct"
            | "enum"
            | "trait"
            | "impl"
            | "type"
            | "async"
            | "await"
            | "def"
            | "class"
            | "func"
            | "var"
            | "function"
            | "export"
            | "import"
            | "default"
            | "private"
            | "public"
            | "protected"
            | "void"
            | "int"
            | "bool"
            | "self"
            | "this"
            | "true"
            | "false"
    )
}

/// Opens the definition peek sheet for the word under the cursor on the diff
/// screen.
pub fn open(state: &mut State) -> Cmds {
    let Some((screen, diff)) = state.diff_parts() else {
        return state.just_say("Peek definition works in Files changed");
    };
    let code = diff.doc.code_at(screen.cursor, screen.half).unwrap_or("");
    let words = text::words(code);
    let chosen = match screen.word {
        Some(col) => text::word_at(&words, col),
        None => words
            .iter()
            .find(|w| code.get(w.bytes.clone()).is_some_and(|s| !is_keyword(s)))
            .or_else(|| words.first()),
    };
    let Some(word) = chosen
        .and_then(|w| code.get(w.bytes.clone()))
        .map(str::to_owned)
    else {
        return state.just_say("No symbol under the cursor");
    };
    let current_file = screen.cursor.file;
    let defs = definitions_in_doc(&diff.doc, &word, current_file);
    let repo = screen.of.repo().clone();
    let head = diff.head().map(|o| o.to_string());
    let skip: Vec<String> = diff
        .doc
        .files()
        .iter()
        .filter(|f| f.text().is_some())
        .map(|f| f.meta.path().to_owned())
        .collect();
    if defs.is_empty() && head.is_none() {
        return state.just_say(format!("No definition of “{word}” in this diff"));
    }
    let searching = head.is_some();
    let peek = Peek {
        symbol: word.clone(),
        repo: repo.clone(),
        head: head.clone(),
        defs,
        selected: 0,
        scroll: 0,
        searching,
    };
    state.overlay = Some(Overlay::Peek(Box::new(peek)));
    match head {
        Some(head) => work::start(FindDefinitions {
            repo,
            head,
            symbol: word,
            skip,
        }),
        None => Cmds::new(),
    }
}

/// Handles keys while the definition peek overlay is open.
pub fn on_key(state: &mut State, key: KeyEvent) -> Cmds {
    let Some(Overlay::Peek(peek)) = &mut state.overlay else { return Cmds::new() };
    match key.code {
        KeyCode::Esc | KeyCode::Char('q') => {
            state.overlay = None;
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if let Some(def) = peek.current() {
                let max = def.lines.len().saturating_sub(1);
                peek.scroll = (peek.scroll + 1).min(max);
            }
        }
        KeyCode::Up | KeyCode::Char('k') => {
            peek.scroll = peek.scroll.saturating_sub(1);
        }
        KeyCode::PageDown => {
            if let Some(def) = peek.current() {
                let max = def.lines.len().saturating_sub(1);
                peek.scroll = (peek.scroll + 8).min(max);
            }
        }
        KeyCode::PageUp => {
            peek.scroll = peek.scroll.saturating_sub(8);
        }
        KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') if !peek.defs.is_empty() => {
            peek.selected = (peek.selected + 1) % peek.defs.len();
            peek.scroll = 0;
        }
        KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') if !peek.defs.is_empty() => {
            let n = peek.defs.len();
            peek.selected = (peek.selected + n - 1) % n;
            peek.scroll = 0;
        }
        KeyCode::Enter => {
            let Some(def) = peek.current().cloned() else { return Cmds::new() };
            let (repo, head) = (peek.repo.clone(), peek.head.clone());
            state.overlay = None;
            if let Some(file_index) = def.file_index
                && let Some((screen, diff)) = state.diff_parts()
            {
                let pos = LinePos {
                    side: Side::Right,
                    line: def.line,
                };
                if let Some(at) = diff.doc.reveal_line(file_index, pos) {
                    screen.cursor = at;
                    screen.half = Side::Right;
                    screen.word = None;
                    screen.reveal = true;
                    return Cmds::new();
                }
            }
            if let Some(rev) = head {
                let blob = code::Blob {
                    repo,
                    rev,
                    path: def.path,
                    lines: Some((def.line, def.line)),
                };
                return state.push(Route::Code(blob));
            }
        }
        _ => {}
    }
    Cmds::new()
}

/// Renders the floating definition peek sheet centered in `area`.
pub fn render(ctx: Ctx<'_>, peek: &Peek, area: Rect, buf: &mut Buffer) {
    if area.width < 20 || area.height < 6 {
        return;
    }
    let width = ((usize::from(area.width) * 4) / 5).clamp(40, 112);
    let width = u16::try_from(width).unwrap_or(area.width).min(area.width);
    let code_rows = peek.current().map_or(1, |d| d.lines.len()).clamp(3, 16);
    let height = u16::try_from(code_rows + 5)
        .unwrap_or(area.height)
        .min(area.height.saturating_sub(2).max(6));
    let rect = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };

    let theme = ctx.theme;
    let bg = Bg::ContainerHigh;
    fill(buf, rect, theme, bg);
    draw_border(rect, theme, bg, buf);

    let inner = inset(rect, 1, 1);
    if inner.height < 3 || inner.width < 4 {
        return;
    }

    // Header row: symbol + path:line + position indicator.
    let header_area = inset(row(inner, inner.y), PAD_X, 0);
    let mut left = vec![Span::styled(
        format!("Definition of {}", peek.symbol),
        theme.title(bg),
    )];
    let mut right = Vec::new();
    if let Some(def) = peek.current() {
        left.push(Span::styled(
            format!("  {}:{}", def.path, def.line),
            theme.style(Fg::Primary, bg),
        ));
        if peek.defs.len() > 1 {
            right.push(Span::styled(
                format!("{}/{}", peek.selected + 1, peek.defs.len()),
                theme.meta(bg),
            ));
        }
    }
    if peek.searching {
        right.push(Span::styled("  searching…", theme.meta(bg)));
    }
    render_split(header_area, buf, &left, &right, 2);

    // Scope subtitle row.
    let sub_area = inset(row(inner, inner.y + 1), PAD_X, 0);
    if let Some(def) = peek.current() {
        let subtitle = if def.scope.is_empty() {
            def.path.as_str()
        } else {
            def.scope.as_str()
        };
        Span::styled(
            text::fit(subtitle, usize::from(sub_area.width)),
            theme.meta(bg),
        )
        .render(sub_area, buf);
    }

    // Code body.
    let body_top = inner.y + 2;
    let footer_y = inner.bottom().saturating_sub(1);
    let body_height = usize::from(footer_y.saturating_sub(body_top));
    if let Some(def) = peek.current() {
        let max_line = def.lines.last().map_or(1, |(n, ..)| *n);
        let num_w = max_line.to_string().len().max(2);
        let code_bg = Bg::Diff(crate::theme::DiffBg::Context);
        let body_area = Rect {
            x: inner.x,
            y: body_top,
            width: inner.width,
            height: u16::try_from(body_height).unwrap_or(0),
        };
        fill(buf, body_area, theme, code_bg);
        for (idx, (line_no, code, spans)) in def
            .lines
            .iter()
            .skip(peek.scroll)
            .take(body_height)
            .enumerate()
        {
            let y = body_top + u16::try_from(idx).unwrap_or(0);
            let line_area = inset(row(inner, y), PAD_X, 0);
            let mut out = vec![Span::styled(
                format!("{line_no:>num_w$}  "),
                theme.meta(code_bg),
            )];
            out.extend(highlighted_spans(code, spans, theme, code_bg));
            Line::from(fit_spans(&out, line_area.width)).render(line_area, buf);
        }
    } else {
        let msg_area = inset(row(inner, body_top), PAD_X, 0);
        let msg = if peek.searching {
            format!("Searching local clone for “{}”…", peek.symbol)
        } else {
            format!("No definition of “{}” found", peek.symbol)
        };
        Span::styled(msg, theme.meta(bg)).render(msg_area, buf);
    }

    // Footer hints.
    let footer_area = inset(row(inner, footer_y), PAD_X, 0);
    let mut hints = vec![("↵", "jump")];
    if peek.defs.len() > 1 {
        hints.push(("tab", "next match"));
    }
    hints.push(("↑/↓", "scroll"));
    hints.push(("esc", "close"));
    let spans = key_hints(theme, bg, &hints);
    Line::from(fit_spans(&spans, footer_area.width)).render(footer_area, buf);
}

fn highlighted_spans(
    code: &str,
    spans: &[TokenSpan],
    theme: &crate::theme::Theme,
    bg: Bg,
) -> Vec<Span<'static>> {
    let base = theme.body(bg);
    if spans.is_empty() {
        return vec![Span::styled(code.to_owned(), base)];
    }
    let mut out = Vec::new();
    let mut at = 0usize;
    for s in spans {
        let (start, end) = (
            (s.start as usize).min(code.len()),
            (s.end as usize).min(code.len()),
        );
        if start > at
            && let Some(plain) = code.get(at..start)
        {
            out.push(Span::styled(plain.to_owned(), base));
        }
        if end > start
            && let Some(tok) = code.get(start..end)
        {
            let role = syntax_role(s.kind);
            let style = theme.style(Fg::Syntax(role), bg);
            let style = if role == crate::theme::Syntax::Comment {
                style.add_modifier(Modifier::ITALIC)
            } else {
                style
            };
            out.push(Span::styled(tok.to_owned(), style));
        }
        at = at.max(end);
    }
    if at < code.len()
        && let Some(rest) = code.get(at..)
    {
        out.push(Span::styled(rest.to_owned(), base));
    }
    out
}

fn draw_border(rect: Rect, theme: &crate::theme::Theme, bg: Bg, buf: &mut Buffer) {
    let style = theme.separator(bg);
    let (x0, x1) = (rect.x, rect.right().saturating_sub(1));
    let (y0, y1) = (rect.y, rect.bottom().saturating_sub(1));
    for x in x0..=x1 {
        if let Some(c) = buf.cell_mut((x, y0)) {
            c.set_symbol("─").set_style(style);
        }
        if let Some(c) = buf.cell_mut((x, y1)) {
            c.set_symbol("─").set_style(style);
        }
    }
    for y in y0..=y1 {
        if let Some(c) = buf.cell_mut((x0, y)) {
            c.set_symbol("│").set_style(style);
        }
        if let Some(c) = buf.cell_mut((x1, y)) {
            c.set_symbol("│").set_style(style);
        }
    }
    for ((x, y), ch) in [
        ((x0, y0), "╭"),
        ((x1, y0), "╮"),
        ((x0, y1), "╰"),
        ((x1, y1), "╯"),
    ] {
        if let Some(c) = buf.cell_mut((x, y)) {
            c.set_symbol(ch).set_style(style);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use super::*;
    use crate::diff::FileDiff;
    use crate::git::Oid;
    use crate::git::files::{ChangedFile, FileStatus};
    use crate::ui::diff_doc::DocInputs;

    fn changed(path: &str) -> ChangedFile {
        ChangedFile {
            status: FileStatus::Modified,
            old_path: Some(path.into()),
            new_path: Some(path.into()),
            old_mode: 0o100644,
            new_mode: 0o100644,
            old_oid: Oid::parse(&"1".repeat(40)).unwrap(),
            new_oid: Oid::parse(&"2".repeat(40)).unwrap(),
            similarity: None,
        }
    }

    #[test]
    fn finds_definitions_in_diff_preferring_current_file() {
        let a = "fn helper() -> u32 {\n    1\n}\nfn main() {\n    helper();\n}\n";
        let b = "fn helper() -> u32 {\n    2\n}\n";
        let mut doc = Doc::new(
            vec![changed("a.rs"), changed("b.rs")],
            &HashSet::new(),
            DocInputs::default(),
        );
        doc.set_diff(
            0,
            Arc::new(FileDiff::compute(
                "a.rs",
                Some(b"fn x() {}\n"),
                Some(a.as_bytes()),
            )),
        );
        doc.set_diff(
            1,
            Arc::new(FileDiff::compute(
                "b.rs",
                Some(b"fn y() {}\n"),
                Some(b.as_bytes()),
            )),
        );
        let defs = definitions_in_doc(&doc, "helper", 1);
        assert_eq!(defs.len(), 2);
        assert_eq!(defs[0].path, "b.rs");
        assert_eq!(defs[0].line, 1);
        assert_eq!(defs[1].path, "a.rs");
        assert_eq!(defs[1].scope, "fn helper");
        assert!(!defs[1].lines[0].2.is_empty(), "lines carry syntax spans");
    }

    #[test]
    fn peek_cycles_scrolls_and_jumps_into_diff_or_blob() {
        use crossterm::event::KeyModifiers;
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);

        let mut s = crate::state::tests::state();
        let repo = RepoId::new("o", "r");
        let head = Oid::parse(&"a".repeat(40)).unwrap();
        let _ = s.open_diff(
            crate::diff_screen::DiffOf::Commit(repo.clone(), head.clone()),
            None,
        );
        let mut a = String::from("fn helper() -> u32 {\n    1\n}\n");
        for i in 0..20 {
            a.push_str(&format!("fn filler_{i}() {{}}\n"));
        }
        a.push_str("fn caller() {\n    helper();\n}\n");
        let a_old = a.replace("helper();", "old();");
        let files = crate::diff_job::DiffFiles {
            refs: crate::git::repo::PrRefs {
                head: head.clone(),
                base: Oid::parse(&"b".repeat(40)).unwrap(),
                merge_base: Oid::parse(&"b".repeat(40)).unwrap(),
            },
            files: vec![changed("a.rs")],
            generated: HashSet::new(),
        };
        let (_, diff) = s.diff_parts().unwrap();
        diff.set_files(files);
        diff.doc.set_diff(
            0,
            Arc::new(FileDiff::compute(
                "a.rs",
                Some(a_old.as_bytes()),
                Some(a.as_bytes()),
            )),
        );
        // Move cursor to the added `helper();` line and press `d`.
        let (screen, diff) = s.diff_parts().unwrap();
        let row = (0..diff.doc.files()[0].rows().len())
            .find(|&r| {
                diff.doc
                    .code_at(crate::ui::diff_doc::Pos { file: 0, row: r }, Side::Right)
                    .is_some_and(|c| c.contains("helper();"))
            })
            .unwrap();
        screen.cursor = crate::ui::diff_doc::Pos { file: 0, row };
        screen.half = Side::Right;
        let cmds = open(&mut s);
        assert!(!cmds.is_empty(), "starts background local-clone lookup");
        let Some(Overlay::Peek(peek)) = &s.overlay else {
            panic!("peek overlay did not open");
        };
        assert_eq!(peek.symbol, "helper");
        assert_eq!(peek.defs.len(), 1);
        assert_eq!(peek.defs[0].line, 1);

        // Rendering the peek sheet exercises all theme pairs (including syntax).
        let area = Rect::new(0, 0, 120, 30);
        let mut buf = Buffer::empty(area);
        let ctx = Ctx {
            theme: &s.theme,
            icons: crate::ui::Icons::default(),
            now: 0,
        };
        render(ctx, peek, area, &mut buf);

        // Jumping reveals `fn helper` at line 1 (which was inside a hidden gap).
        let _ = on_key(&mut s, key(KeyCode::Enter));
        assert!(s.overlay.is_none());
        let (screen, diff) = s.diff_parts().unwrap();
        assert_eq!(
            diff.doc.line_at(screen.cursor, Side::Right),
            Some(LinePos {
                side: Side::Right,
                line: 1
            })
        );

        // Background definition in an unchanged file jumps to Route::Code(Blob).
        let _ = open(&mut s);
        let job = FindDefinitions {
            repo: repo.clone(),
            head: head.to_string(),
            symbol: "helper".into(),
            skip: vec!["a.rs".into()],
        };
        let extra = Definition {
            path: "src/other.rs".into(),
            line: 42,
            scope: "fn helper".into(),
            lines: vec![(42, "pub fn helper() {}".into(), Vec::new())],
            file_index: None,
        };
        let _ = job.done(&mut s, Ok(vec![extra]));
        let _ = on_key(&mut s, key(KeyCode::Tab));
        let _ = on_key(&mut s, key(KeyCode::Enter));
        assert_eq!(
            s.route(),
            Some(&Route::Code(code::Blob {
                repo,
                rev: head.to_string(),
                path: "src/other.rs".into(),
                lines: Some((42, 42)),
            }))
        );
    }
}
