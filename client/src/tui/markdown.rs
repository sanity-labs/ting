//! Markdown renderer ported from Spinor's TUI: headings, emphasis, inline code,
//! code blocks on a panel, lists with hanging indents, task lists, quotes,
//! links, rules and tables.

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::rc::Rc;

use pulldown_cmark::{Alignment, Event, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use unicode_segmentation::UnicodeSegmentation;

use crate::tui::text::width;
use crate::tui::theme::*;

pub type Span = (String, Style);
pub type Line = Vec<Span>;

const MAX_CACHED: usize = 256;

fn options() -> Options {
    Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS
}

type CacheKey = (u64, usize, Rgb, Palette);

#[derive(Default)]
struct Cache {
    map: HashMap<CacheKey, (Rc<Vec<Line>>, u64)>,
    tick: u64,
}

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::new(Cache::default());
}

#[allow(dead_code)]
pub(crate) fn clear_cache() {
    CACHE.with(|cache| cache.borrow_mut().map.clear());
}

#[cfg(test)]
pub(crate) fn cached() -> usize {
    CACHE.with(|cache| cache.borrow().map.len())
}

#[allow(dead_code)]
pub fn render_uncached(md: &str, w: usize, base: Rgb, palette: &Palette) -> Vec<Line> {
    Renderer::new(w.max(4), base, palette).run(md)
}

/// `md` as lines at most `w` columns wide, in `base` colour.
pub fn render(md: &str, w: usize, base: Rgb, palette: &Palette) -> Rc<Vec<Line>> {
    let mut hasher = DefaultHasher::new();
    md.hash(&mut hasher);
    let key = (hasher.finish(), w, base, *palette);
    let hit = CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        cache.tick += 1;
        let tick = cache.tick;
        cache.map.get_mut(&key).map(|(lines, used)| {
            *used = tick;
            lines.clone()
        })
    });
    if let Some(hit) = hit {
        return hit;
    }
    let lines = Rc::new(Renderer::new(w.max(4), base, palette).run(md));
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.map.len() >= MAX_CACHED {
            let mut used: Vec<u64> = cache.map.values().map(|(_, used)| *used).collect();
            let (_, cut, _) = used.select_nth_unstable(MAX_CACHED / 4);
            let cut = *cut;
            cache.map.retain(|_, (_, used)| *used > cut);
        }
        let tick = cache.tick;
        cache.map.insert(key, (lines.clone(), tick));
    });
    lines
}

/// `md`'s inline formatting on one line: block structure becomes spaces.
#[allow(dead_code)]
pub fn inline(md: &str, base: Rgb, palette: &Palette) -> Line {
    let mut line: Line = Vec::new();
    let mut styles = vec![fg(base)];
    let mut space = false;
    for event in Parser::new_ext(md, options()) {
        let style = *styles.last().unwrap();
        match event {
            Event::Start(Tag::Emphasis) => styles.push(style.add_modifier(Modifier::ITALIC)),
            Event::Start(Tag::Strong) => styles.push(style.add_modifier(Modifier::BOLD)),
            Event::Start(Tag::Strikethrough) => {
                styles.push(style.add_modifier(Modifier::CROSSED_OUT))
            }
            Event::Start(Tag::Link { .. }) => styles.push(link_style(style, palette)),
            Event::End(
                TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough | TagEnd::Link,
            ) => {
                styles.pop();
            }
            Event::Start(_) | Event::End(_) | Event::SoftBreak | Event::HardBreak | Event::Rule => {
                space = !line.is_empty();
            }
            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => {
                if std::mem::take(&mut space) {
                    push(&mut line, " ", style);
                }
                push(&mut line, &text.replace('\n', " "), style);
            }
            Event::Code(code) | Event::InlineMath(code) | Event::DisplayMath(code) => {
                if std::mem::take(&mut space) {
                    push(&mut line, " ", style);
                }
                push(&mut line, &code, code_style(style, palette));
            }
            Event::TaskListMarker(done) => push(&mut line, if done { "☑ " } else { "☐ " }, style),
            Event::FootnoteReference(label) => push(&mut line, &format!("[{label}]"), style),
        }
    }
    line
}

fn code_style(style: Style, palette: &Palette) -> Style {
    style.fg(col(palette.code))
}

fn link_style(style: Style, palette: &Palette) -> Style {
    style
        .fg(col(palette.link))
        .add_modifier(Modifier::UNDERLINED)
}

fn push(line: &mut Line, text: &str, style: Style) {
    if text.is_empty() {
        return;
    }
    match line.last_mut() {
        Some((last, last_style)) if *last_style == style => last.push_str(text),
        _ => line.push((text.to_owned(), style)),
    }
}

pub fn line_width(line: &[Span]) -> usize {
    line.iter().map(|(text, _)| width(text)).sum()
}

#[allow(dead_code)]
pub fn truncate(line: &[Span], max: usize) -> Line {
    if line_width(line) <= max {
        return line.to_vec();
    }
    let mut out = Vec::new();
    let mut used = 0;
    let room = max.saturating_sub(1);
    'spans: for (text, style) in line {
        for g in text.graphemes(true) {
            let gw = width(g);
            if used + gw > room {
                break 'spans;
            }
            push(&mut out, g, *style);
            used += gw;
        }
    }
    if max > 0 {
        let style = line.last().map(|(_, style)| *style).unwrap_or_default();
        push(&mut out, "…", style);
    }
    out
}

pub fn wrap(spans: &[Span], w: usize) -> Vec<Line> {
    wrap_first(spans, w, w)
}

pub fn wrap_first(spans: &[Span], first: usize, rest: usize) -> Vec<Line> {
    let mut wrapper = Wrapper {
        w: first.max(1),
        rest: rest.max(1),
        lines: Vec::new(),
        line: Vec::new(),
        used: 0,
        word: Vec::new(),
        word_w: 0,
        space: Style::default(),
    };
    for (text, style) in spans {
        for g in text.graphemes(true) {
            match g {
                " " => {
                    wrapper.place();
                    wrapper.space = *style;
                }
                "\n" | "\r\n" => {
                    wrapper.place();
                    wrapper.newline();
                }
                _ => {
                    push(&mut wrapper.word, g, *style);
                    wrapper.word_w += width(g);
                }
            }
        }
    }
    wrapper.place();
    wrapper.lines.push(wrapper.line);
    wrapper.lines
}

struct Wrapper {
    w: usize,
    rest: usize,
    lines: Vec<Line>,
    line: Line,
    used: usize,
    word: Line,
    word_w: usize,
    space: Style,
}

impl Wrapper {
    fn newline(&mut self) {
        self.lines.push(std::mem::take(&mut self.line));
        self.used = 0;
        self.w = self.rest;
    }

    fn place(&mut self) {
        if self.word.is_empty() {
            return;
        }
        let word = std::mem::take(&mut self.word);
        let ww = std::mem::take(&mut self.word_w);
        if self.used > 0 && self.used + 1 + ww > self.w {
            self.newline();
        }
        if self.used > 0 {
            push(&mut self.line, " ", self.space);
            self.used += 1;
        }
        if ww <= self.w {
            for (text, style) in word {
                push(&mut self.line, &text, style);
            }
            self.used += ww;
            return;
        }
        for (text, style) in word {
            for g in text.graphemes(true) {
                let gw = width(g);
                if self.used + gw > self.w {
                    self.newline();
                }
                push(&mut self.line, g, style);
                self.used += gw;
            }
        }
    }
}

struct Table {
    aligns: Vec<Alignment>,
    rows: Vec<Vec<Line>>,
    row: Vec<Line>,
    cell: Line,
    head: usize,
}

struct Renderer {
    palette: Palette,
    w: usize,
    out: Vec<Line>,
    cur: Line,
    styles: Vec<Style>,
    quote: usize,
    lists: Vec<Option<u64>>,
    indent: Vec<usize>,
    marker: Option<String>,
    code: Option<String>,
    links: Vec<(String, usize)>,
    table: Option<Table>,
}

impl Renderer {
    fn new(w: usize, base: Rgb, palette: &Palette) -> Self {
        Renderer {
            palette: *palette,
            w,
            out: Vec::new(),
            cur: Vec::new(),
            styles: vec![fg(base)],
            quote: 0,
            lists: Vec::new(),
            indent: Vec::new(),
            marker: None,
            code: None,
            links: Vec::new(),
            table: None,
        }
    }

    fn style(&self) -> Style {
        *self.styles.last().unwrap()
    }

    fn run(mut self, md: &str) -> Vec<Line> {
        for event in Parser::new_ext(md, options()) {
            self.event(event);
        }
        if let Some(code) = self.code.take() {
            self.code_block(&code);
        }
        self.flush();
        while self.out.last().is_some_and(|line| line_width(line) == 0) {
            self.out.pop();
        }
        self.out
    }

    fn prefix(&mut self, first: bool) -> (Line, usize) {
        let palette = &{ self.palette };
        let mut line = Vec::new();
        for _ in 0..self.quote {
            push(&mut line, "│ ", fg(palette.dim));
        }
        let outer: usize = self.indent.iter().rev().skip(1).sum();
        let own = self.indent.last().copied().unwrap_or(0);
        push(&mut line, &" ".repeat(outer), Style::default());
        match self.marker.take().filter(|_| first) {
            Some(marker) => push(&mut line, &marker, fg(palette.muted)),
            None => push(&mut line, &" ".repeat(own), Style::default()),
        }
        let w = 2 * self.quote + outer + own;
        (line, w)
    }

    fn flush(&mut self) {
        if self.cur.is_empty() && self.marker.is_none() {
            return;
        }
        let cur = std::mem::take(&mut self.cur);
        let indent: usize = self.indent.iter().sum();
        let room = self.w.saturating_sub(2 * self.quote + indent).max(4);
        for (i, wrapped) in wrap(&cur, room).into_iter().enumerate() {
            let (mut line, _) = self.prefix(i == 0);
            line.extend(wrapped);
            self.out.push(line);
        }
    }

    fn gap(&mut self) {
        let palette = &{ self.palette };
        self.flush();
        if self.marker.is_some() {
            return;
        }
        if self.out.last().is_none_or(|line| {
            line.iter()
                .all(|(text, _)| text.trim_matches(|c| c == ' ' || c == '│').is_empty())
        }) {
            return;
        }
        let mut line = Vec::new();
        for _ in 0..self.quote {
            push(&mut line, "│ ", fg(palette.dim));
        }
        self.out.push(line);
    }

    fn text(&mut self, text: &str, style: Style) {
        if let Some(table) = &mut self.table {
            push(&mut table.cell, text, style);
        } else {
            push(&mut self.cur, text, style);
        }
    }

    fn event(&mut self, event: Event) {
        let palette = &{ self.palette };
        if let Some(code) = &mut self.code {
            match event {
                Event::Text(text) => code.push_str(&text),
                Event::End(TagEnd::CodeBlock) => {
                    let code = self.code.take().unwrap_or_default();
                    self.code_block(&code);
                }
                _ => {}
            }
            return;
        }
        let style = self.style();
        match event {
            Event::Start(tag) => self.start(tag, style),
            Event::End(tag) => self.end(tag),
            Event::Text(text) => self.text(&text, style),
            Event::Code(code) | Event::InlineMath(code) => {
                self.text(&code, code_style(style, palette))
            }
            Event::DisplayMath(code) => self.code_block(&code),
            Event::Html(html) | Event::InlineHtml(html) => self.text(&html, fg(palette.muted)),
            Event::SoftBreak => self.text(" ", style),
            Event::HardBreak => self.text("\n", style),
            Event::Rule => {
                self.gap();
                let (mut line, used) = self.prefix(false);
                push(
                    &mut line,
                    &"─".repeat(self.w.saturating_sub(used)),
                    fg(palette.dim),
                );
                self.out.push(line);
            }
            Event::TaskListMarker(done) => {
                let mark = if done { "☑ " } else { "☐ " };
                self.text(mark, fg(if done { palette.ok } else { palette.muted }));
            }
            Event::FootnoteReference(label) => self.text(&format!("[{label}]"), fg(palette.muted)),
        }
    }

    fn start(&mut self, tag: Tag, style: Style) {
        let palette = &{ self.palette };
        match tag {
            Tag::Paragraph => self.gap(),
            Tag::Heading { level, .. } => {
                self.gap();
                let color = match level as usize {
                    1 => palette.peak,
                    2 => palette.text,
                    _ => palette.soft,
                };
                self.styles.push(bold(color));
            }
            Tag::BlockQuote(_) => {
                self.gap();
                self.quote += 1;
                self.styles.push(style.fg(col(palette.soft)));
            }
            Tag::CodeBlock(_) => {
                self.gap();
                self.code = Some(String::new());
            }
            Tag::List(start) => {
                if self.lists.is_empty() {
                    self.gap();
                } else {
                    self.flush();
                }
                self.lists.push(start);
            }
            Tag::Item => {
                self.flush();
                let depth = self.lists.len();
                let marker = match self.lists.last_mut() {
                    Some(Some(n)) => {
                        let marker = format!("{n}. ");
                        *n += 1;
                        marker
                    }
                    _ => match depth {
                        1 => "• ",
                        2 => "◦ ",
                        _ => "▪ ",
                    }
                    .to_owned(),
                };
                self.indent.push(width(&marker));
                self.marker = Some(marker);
            }
            Tag::Emphasis => self.styles.push(style.add_modifier(Modifier::ITALIC)),
            Tag::Strong => self.styles.push(style.add_modifier(Modifier::BOLD)),
            Tag::Strikethrough => self.styles.push(style.add_modifier(Modifier::CROSSED_OUT)),
            Tag::Link { dest_url, .. } => {
                let at = self.cur.len();
                self.links.push((dest_url.to_string(), at));
                self.styles.push(link_style(style, palette));
            }
            Tag::Image { .. } => {
                self.text("[image: ", fg(palette.muted));
                self.styles.push(fg(palette.muted));
            }
            Tag::Table(aligns) => {
                self.gap();
                self.table = Some(Table {
                    aligns,
                    rows: Vec::new(),
                    row: Vec::new(),
                    cell: Vec::new(),
                    head: 0,
                });
            }
            Tag::TableHead => self.styles.push(style.add_modifier(Modifier::BOLD)),
            Tag::TableRow | Tag::TableCell => {}
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        let palette = &{ self.palette };
        match tag {
            TagEnd::Paragraph => self.flush(),
            TagEnd::Heading(_) => {
                self.flush();
                self.styles.pop();
            }
            TagEnd::BlockQuote(_) => {
                self.flush();
                self.quote = self.quote.saturating_sub(1);
                self.styles.pop();
            }
            TagEnd::List(_) => {
                self.flush();
                self.lists.pop();
            }
            TagEnd::Item => {
                self.flush();
                self.indent.pop();
                self.marker = None;
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => {
                self.styles.pop();
            }
            TagEnd::Link => {
                self.styles.pop();
                if let Some((url, at)) = self.links.pop() {
                    let shown: String = self.cur[at.min(self.cur.len())..]
                        .iter()
                        .map(|(text, _)| text.as_str())
                        .collect();
                    let bare = url.trim_start_matches("mailto:");
                    if !url.is_empty() && !url.starts_with('#') && shown.trim() != bare {
                        self.text(&format!(" ({url})"), fg(palette.muted));
                    }
                }
            }
            TagEnd::Image => {
                self.styles.pop();
                self.text("]", fg(palette.muted));
            }
            TagEnd::TableCell => {
                if let Some(table) = &mut self.table {
                    let cell = std::mem::take(&mut table.cell);
                    table.row.push(cell);
                }
            }
            TagEnd::TableHead => {
                self.styles.pop();
                if let Some(table) = &mut self.table {
                    let row = std::mem::take(&mut table.row);
                    table.rows.push(row);
                    table.head = 1;
                }
            }
            TagEnd::TableRow => {
                if let Some(table) = &mut self.table {
                    let row = std::mem::take(&mut table.row);
                    table.rows.push(row);
                }
            }
            TagEnd::Table => {
                if let Some(table) = self.table.take() {
                    self.table(table);
                }
            }
            _ => {}
        }
    }

    fn code_block(&mut self, code: &str) {
        let palette = &{ self.palette };
        self.flush();
        let style = fg(palette.soft).bg(col(palette.code_bg));
        let (_, used) = self.prefix(false);
        let room = self.w.saturating_sub(used + 2).max(4);
        for source in code.trim_end_matches('\n').split('\n') {
            let source = source.replace('\t', "    ");
            let mut chunks = vec![String::new()];
            let mut cw = 0;
            for g in source.graphemes(true) {
                let gw = width(g);
                if cw + gw > room {
                    chunks.push(String::new());
                    cw = 0;
                }
                chunks.last_mut().unwrap().push_str(g);
                cw += gw;
            }
            for chunk in chunks {
                let (mut line, _) = self.prefix(false);
                let pad = room.saturating_sub(width(&chunk));
                push(&mut line, &format!(" {chunk}{} ", " ".repeat(pad)), style);
                self.out.push(line);
            }
        }
    }

    fn table(&mut self, table: Table) {
        let palette = &{ self.palette };
        const MIN: usize = 4;
        let columns = table.rows.iter().map(Vec::len).max().unwrap_or(0);
        let mut widths = vec![0; columns];
        for row in &table.rows {
            for (i, cell) in row.iter().enumerate() {
                widths[i] = widths[i].max(line_width(cell));
            }
        }
        let (_, used) = self.prefix(false);
        let room = self.w.saturating_sub(used);
        let seps = 3 * columns.saturating_sub(1);
        if columns * MIN + seps > room {
            self.table_rows(&table);
            return;
        }
        while widths.iter().sum::<usize>() + seps > room {
            let widest = (0..columns).max_by_key(|&i| widths[i]).unwrap_or(0);
            if widths[widest] <= MIN {
                break;
            }
            widths[widest] -= 1;
        }
        for (r, row) in table.rows.iter().enumerate() {
            let empty = Vec::new();
            let cells: Vec<Vec<Line>> = (0..columns)
                .map(|i| wrap(row.get(i).unwrap_or(&empty), widths[i]))
                .collect();
            let height = cells.iter().map(Vec::len).max().unwrap_or(1);
            for k in 0..height {
                let (mut line, _) = self.prefix(false);
                for (i, &cw) in widths.iter().enumerate() {
                    if i > 0 {
                        push(&mut line, " │ ", fg(palette.dim));
                    }
                    let cell = cells[i].get(k).cloned().unwrap_or_default();
                    let pad = cw.saturating_sub(line_width(&cell));
                    let (left, right) = match table.aligns.get(i) {
                        Some(Alignment::Right) => (pad, 0),
                        Some(Alignment::Center) => (pad / 2, pad - pad / 2),
                        _ => (0, pad),
                    };
                    push(&mut line, &" ".repeat(left), Style::default());
                    for (text, style) in cell {
                        push(&mut line, &text, style);
                    }
                    push(&mut line, &" ".repeat(right), Style::default());
                }
                self.out.push(line);
            }
            if r + 1 == table.head {
                let (mut line, _) = self.prefix(false);
                let rule = widths
                    .iter()
                    .map(|&cw| "─".repeat(cw))
                    .collect::<Vec<_>>()
                    .join("─┼─");
                push(&mut line, &rule, fg(palette.dim));
                self.out.push(line);
            }
        }
    }

    fn table_rows(&mut self, table: &Table) {
        let palette = &{ self.palette };
        for (r, row) in table.rows.iter().enumerate() {
            let mut joined = Vec::new();
            for (i, cell) in row.iter().enumerate() {
                if i > 0 {
                    push(&mut joined, " · ", fg(palette.dim));
                }
                joined.extend(cell.iter().cloned());
            }
            self.cur = joined;
            self.flush();
            if r + 1 == table.head {
                let (mut line, used) = self.prefix(false);
                push(
                    &mut line,
                    &"─".repeat(self.w.saturating_sub(used)),
                    fg(palette.dim),
                );
                self.out.push(line);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(md: &str, w: usize) -> Vec<String> {
        let palette = &{ crate::tui::theme::Palette::dark() };
        render(md, w, palette.text, palette)
            .iter()
            .map(|line| {
                line.iter()
                    .map(|(text, _)| text.as_str())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect()
    }

    fn style_of(md: &str, needle: &str) -> Style {
        let palette = &{ crate::tui::theme::Palette::dark() };
        render(md, 80, palette.text, palette)
            .iter()
            .flatten()
            .find(|(text, _)| text.contains(needle))
            .map(|(_, style)| *style)
            .unwrap()
    }

    #[test]
    fn paragraphs_wrap_and_keep_inline_styles() {
        let palette = &{ crate::tui::theme::Palette::dark() };
        assert_eq!(
            plain("one **two** three four\n\nnext", 12),
            ["one two", "three four", "", "next"]
        );
        assert!(
            style_of("a **b** c", "b")
                .add_modifier
                .contains(Modifier::BOLD)
        );
        assert_eq!(style_of("a `x` c", "x").fg, Some(col(palette.code)));
    }

    #[test]
    fn lists_hang_under_their_markers() {
        assert_eq!(
            plain("- alpha beta gamma\n- b\n  1. one\n  2. two", 12),
            ["• alpha beta", "  gamma", "• b", "  1. one", "  2. two"]
        );
        assert_eq!(
            plain("- [x] done\n- [ ] todo", 20),
            ["• ☑ done", "• ☐ todo"]
        );
    }

    #[test]
    fn code_blocks_keep_lines_on_a_panel() {
        let palette = &{ crate::tui::theme::Palette::dark() };
        let lines = plain("text\n\n```rust\nfn a() {}\n    indented\n```", 30);
        assert_eq!(lines[0], "text");
        assert_eq!(lines[2], " fn a() {}");
        assert_eq!(lines[3], "     indented");
        assert_eq!(
            style_of("```\nfn a\n```", "fn a").bg,
            Some(col(palette.code_bg))
        );
        assert_eq!(plain("```\nstill streaming", 30), [" still streaming"]);
    }

    #[test]
    fn quotes_headings_links_and_rules() {
        assert_eq!(plain("> quoted text", 30), ["│ quoted text"]);
        assert_eq!(plain("# Title\nbody", 30), ["Title", "", "body"]);
        assert!(
            style_of("# Title", "Title")
                .add_modifier
                .contains(Modifier::BOLD)
        );
        assert_eq!(
            plain("[docs](https://x.dev) and https://y.dev", 60),
            ["docs (https://x.dev) and https://y.dev"]
        );
        assert_eq!(plain("a\n\n---\n\nb", 5), ["a", "", "─────", "", "b"]);
    }

    #[test]
    fn tables_align_or_fall_back_to_rows() {
        let md = "| a | bb |\n|---|---:|\n| ccc | d |";
        assert_eq!(plain(md, 40), ["a   │ bb", "────┼───", "ccc │  d"]);
        assert_eq!(plain(md, 6), ["a · bb", "──────", "ccc ·", "d"]);
        let wide = "| k | text |\n|---|---|\n| x | one two three four |";
        assert_eq!(
            plain(wide, 14),
            [
                "k │ text",
                "──┼───────────",
                "x │ one two",
                "  │ three four"
            ]
        );
    }

    #[test]
    fn inline_flattens_blocks_to_one_line() {
        let palette = &{ crate::tui::theme::Palette::dark() };
        let line = inline("**Done.** Next:\n\n- `a`", palette.text, palette);
        let text: String = line.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(text, "Done. Next: a");
    }

    #[test]
    fn the_cache_drops_the_least_recently_used_rather_than_everything() {
        let palette = &{ crate::tui::theme::Palette::dark() };
        clear_cache();
        let kept = render("kept", 40, palette.text, palette);
        for i in 0..MAX_CACHED * 2 {
            render(&format!("text {i}"), 40, palette.text, palette);
            render("kept", 40, palette.text, palette);
            assert!(cached() <= MAX_CACHED);
        }
        assert!(cached() > MAX_CACHED / 2, "not cleared wholesale");
        let again = render("kept", 40, palette.text, palette);
        assert!(Rc::ptr_eq(&kept, &again), "the reused text stayed cached");
    }
}
