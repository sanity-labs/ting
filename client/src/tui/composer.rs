//! Composer editing state, ported from Spinor's TUI. Uses `ratatui-textarea`
//! with grapheme-safe motion and deletion.

use std::cell::RefCell;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::KeyEvent;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::widgets::Widget;
use ratatui_textarea::{CursorMove, TextArea, WrapMode};
use unicode_segmentation::UnicodeSegmentation;

use crate::tui::theme::*;

struct Cache {
    revision: u64,
    width: usize,
    rows: Vec<String>,
    cursor: (usize, usize),
}

pub struct Composer {
    palette: Box<Palette>,
    pub text: String,
    area: Box<TextArea<'static>>,
    revision: u64,
    cache: RefCell<Option<Cache>>,
}

impl Default for Composer {
    fn default() -> Self {
        let mut area: TextArea<'static> = TextArea::default();
        configure(&mut area, &Palette::dark());
        Self {
            palette: Box::new(Palette::dark()),
            text: String::new(),
            area: Box::new(area),
            revision: 0,
            cache: RefCell::new(None),
        }
    }
}

impl Composer {
    pub fn set_palette(&mut self, palette: Palette) {
        if *self.palette != palette {
            *self.palette = palette;
            configure(&mut self.area, &palette);
        }
    }

    pub fn is_blank(&self) -> bool {
        self.text.trim().is_empty()
    }

    pub fn clear(&mut self) {
        self.area.cancel_selection();
        self.area.clear();
        self.area.move_cursor(CursorMove::Jump(0, 0));
        self.sync();
    }

    /// Replace the draft, cursor at the end.
    pub fn set(&mut self, s: &str) {
        self.area.cancel_selection();
        self.area.clear();
        self.area.move_cursor(CursorMove::Jump(0, 0));
        self.area.insert_str(s);
        self.sync();
    }

    pub fn insert(&mut self, s: &str) {
        self.area.insert_str(s);
        self.sync();
    }

    /// Bracketed paste: normalise line endings and insert literally.
    pub fn paste(&mut self, s: &str) {
        self.insert(&s.replace("\r\n", "\n").replace('\r', "\n"));
    }

    pub fn insert_newline(&mut self) {
        self.area.insert_newline();
        self.sync();
    }

    /// Delegate a key to the widget's key map. Plain Backspace/Delete/Left/Right
    /// are handled by the grapheme-safe methods below instead.
    pub fn input(&mut self, k: KeyEvent) -> bool {
        let modified = self.area.input(k);
        self.sync();
        modified
    }

    #[allow(dead_code)]
    pub fn textarea(&self) -> &TextArea<'static> {
        &self.area
    }

    pub fn backspace(&mut self) {
        if self.area.is_selecting() {
            self.area.cut();
            self.sync();
            return;
        }
        let (row, col) = self.cursor();
        if col == 0 {
            if row > 0 {
                self.area.delete_newline();
                self.sync();
            }
            return;
        }
        let start = grapheme_start(&self.line_at(row), col);
        self.jump(row, start);
        self.area.delete_str(col - start);
        self.sync();
    }

    pub fn delete(&mut self) {
        if self.area.is_selecting() {
            self.area.cut();
            self.sync();
            return;
        }
        let (row, col) = self.cursor();
        let line = self.line_at(row);
        if col >= line.chars().count() {
            if row + 1 < self.line_count() {
                self.area.delete_next_char();
                self.sync();
            }
            return;
        }
        let end = grapheme_end(&line, col);
        self.jump(row, col);
        self.area.delete_str(end - col);
        self.sync();
    }

    pub fn left(&mut self) {
        self.area.cancel_selection();
        let (row, col) = self.cursor();
        if col == 0 {
            if row > 0 {
                let end = self.line_at(row - 1).chars().count();
                self.jump(row - 1, end);
                self.touch();
            }
            return;
        }
        let start = grapheme_start(&self.line_at(row), col);
        self.jump(row, start);
        self.touch();
    }

    pub fn right(&mut self) {
        self.area.cancel_selection();
        let (row, col) = self.cursor();
        let line = self.line_at(row);
        let chars = line.chars().count();
        if col >= chars {
            if row + 1 < self.line_count() {
                self.jump(row + 1, 0);
                self.touch();
            }
            return;
        }
        let end = grapheme_end(&line, col);
        self.jump(row, end);
        self.touch();
    }

    pub fn home(&mut self) {
        self.area.cancel_selection();
        self.area.move_cursor(CursorMove::Head);
        self.touch();
    }

    pub fn end(&mut self) {
        self.area.cancel_selection();
        self.area.move_cursor(CursorMove::End);
        self.touch();
    }

    /// Byte offset of the cursor in `self.text`.
    pub fn cursor_byte_offset(&self) -> usize {
        let (row, col) = self.cursor();
        let mut offset = 0usize;
        for (i, line) in self.area.lines().iter().enumerate() {
            if i == row {
                for (ci, (bi, _)) in line.char_indices().enumerate() {
                    if ci == col {
                        return offset + bi;
                    }
                }
                return offset + line.len();
            }
            offset += line.len() + 1; // + '\n'
        }
        self.text.len()
    }

    /// Replace byte range `start..end` in `self.text` with `replacement` and place
    /// the cursor immediately after the inserted text.
    pub fn replace_byte_range(&mut self, start: usize, end: usize, replacement: &str) {
        if start > end || end > self.text.len() {
            return;
        }
        let mut updated = String::with_capacity(self.text.len() + replacement.len());
        updated.push_str(&self.text[..start]);
        updated.push_str(replacement);
        let new_cursor_byte = updated.len();
        updated.push_str(&self.text[end..]);
        self.set(&updated);
        // Move cursor to `new_cursor_byte`.
        let prefix = &updated[..new_cursor_byte];
        let target_row = prefix.matches('\n').count();
        let target_col = prefix
            .rsplit('\n')
            .next()
            .map(|l| l.chars().count())
            .unwrap_or(0);
        self.area
            .move_cursor(CursorMove::Jump(target_row as u16, target_col as u16));
        self.touch();
    }

    /// Move cursor up/down between draft lines. Returns `true` if the cursor
    /// actually changed lines, or `false` if it was already on the first/last line.
    pub fn vertical(&mut self, down: bool) -> bool {
        let before = self.area.cursor().0;
        self.area.cancel_selection();
        self.area.move_cursor(if down {
            CursorMove::Down
        } else {
            CursorMove::Up
        });
        let moved = self.area.cursor().0 != before;
        if moved {
            self.touch();
        }
        moved
    }

    #[allow(dead_code)]
    pub fn layout(&self, max: usize) -> (Vec<String>, (usize, usize)) {
        self.computed(max.max(1))
    }

    #[allow(dead_code)]
    pub fn wrapped_rows(&self, width: usize) -> Vec<String> {
        self.computed(width.max(1)).0
    }

    fn cursor(&self) -> (usize, usize) {
        let c = self.area.cursor();
        (c.0, c.1)
    }

    fn line_at(&self, row: usize) -> String {
        let ta: &TextArea<'_> = &self.area;
        ta.lines().get(row).cloned().unwrap_or_default()
    }

    fn line_count(&self) -> usize {
        let ta: &TextArea<'_> = &self.area;
        ta.lines().len()
    }

    fn jump(&mut self, row: usize, col: usize) {
        self.area
            .move_cursor(CursorMove::Jump(jump(row), jump(col)));
    }

    fn touch(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.cache.borrow_mut().take();
    }

    fn sync(&mut self) {
        let ta: &TextArea<'_> = &self.area;
        self.text = ta.lines().join("\n");
        self.touch();
    }

    fn computed(&self, width: usize) -> (Vec<String>, (usize, usize)) {
        {
            let cache = self.cache.borrow();
            if let Some(c) = cache.as_ref()
                && c.revision == self.revision
                && c.width == width
            {
                return (c.rows.clone(), c.cursor);
            }
        }
        let (rows, cursor) = self.probe(width);
        *self.cache.borrow_mut() = Some(Cache {
            revision: self.revision,
            width,
            rows: rows.clone(),
            cursor,
        });
        (rows, cursor)
    }

    fn probe(&self, width: usize) -> (Vec<String>, (usize, usize)) {
        let width = width.max(1).min(u16::MAX as usize);
        let ta: &TextArea<'_> = &self.area;
        let lines: Vec<String> = ta.lines().to_vec();
        let cursor = ta.cursor();
        let build = |lines: Vec<String>| {
            let mut p: TextArea<'static> = TextArea::new(lines);
            configure(&mut p, &self.palette);
            p.move_cursor(CursorMove::Jump(jump(cursor.0), jump(cursor.1)));
            p
        };

        let measure = build(lines.clone());
        let measure_area = Rect::new(0, 0, width as u16, 1);
        (&measure).render(measure_area, &mut Buffer::empty(measure_area));
        let mut bottom = measure.clone();
        bottom.move_cursor(CursorMove::Bottom);
        bottom.move_cursor(CursorMove::End);
        let total = (bottom.screen_cursor().row + 1).min(u16::MAX as usize);
        let height = total as u16;

        let probe = build(lines);
        let area = Rect::new(0, 0, width as u16, height);
        let mut buf = Buffer::empty(area);
        (&probe).render(area, &mut buf);
        let screen = probe.screen_cursor();

        let mut rows = Vec::with_capacity(total);
        for y in 0..height {
            let mut s = String::new();
            let mut x = 0u16;
            while x < width as u16 {
                let symbol = buf[(x, y)].symbol();
                if symbol.is_empty() {
                    x += 1;
                    continue;
                }
                s.push_str(symbol);
                x += crate::tui::text::width(symbol).max(1) as u16;
            }
            rows.push(s.trim_end().to_string());
        }
        (rows, (screen.row, screen.col))
    }
}

fn configure(ta: &mut TextArea<'static>, palette: &Palette) {
    ta.set_wrap_mode(WrapMode::WordOrGlyph);
    ta.set_style(fg(palette.text).bg(col(palette.panel)));
    ta.set_cursor_line_style(Style::default());
    ta.set_cursor_style(Style::default());
    ta.set_selection_style(Style::new().fg(col(palette.panel)).bg(col(palette.soft)));
    ta.set_tab_length(4);
}

fn jump(n: usize) -> u16 {
    n.min(u16::MAX as usize) as u16
}

fn grapheme_start(line: &str, col: usize) -> usize {
    let mut start = 0;
    for g in line.graphemes(true) {
        let end = start + g.chars().count();
        if col <= end {
            return start;
        }
        start = end;
    }
    start
}

fn grapheme_end(line: &str, col: usize) -> usize {
    let mut start = 0;
    for g in line.graphemes(true) {
        let end = start + g.chars().count();
        if col < end {
            return end;
        }
        start = end;
    }
    start
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(text: &str) -> Composer {
        let mut c = Composer::default();
        c.insert(text);
        c
    }

    #[test]
    fn deletes_whole_graphemes() {
        let mut c = with("ok 👍🏽 e\u{301}");
        c.backspace();
        assert_eq!(c.text, "ok 👍🏽 ");
        c.backspace();
        c.backspace();
        assert_eq!(c.text, "ok ");
    }

    #[test]
    fn wraps_wide_characters_by_column() {
        let c = with("日本語テキ");
        let (lines, cursor) = c.layout(4);
        assert_eq!(lines, ["日本", "語", "テキ"]);
        assert_eq!(cursor, (2, 4));
    }

    #[test]
    fn moves_between_lines_by_column() {
        let mut c = with("abcd\nxy");
        c.vertical(false);
        c.right();
        assert_eq!(c.layout(80).1, (0, 3));
        c.vertical(true);
        assert_eq!(c.layout(80).1, (1, 2));
    }
}
