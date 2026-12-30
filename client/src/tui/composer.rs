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

pub type StyledRow = Vec<(String, bool)>;

/// An inline atomic recipient token in the composer draft.
///
/// Offsets are character indices in `Composer::text` (`start < end`).
/// Identity is by `actor_id`, never by display name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecipientToken {
    pub start: usize,
    pub end: usize,
    pub actor_id: String,
}

#[derive(Debug, Clone)]
struct Snapshot {
    text: String,
    tokens: Vec<RecipientToken>,
    cursor: (usize, usize),
}

struct Cache {
    revision: u64,
    width: usize,
    rows: Vec<String>,
    cursor: (usize, usize),
}

pub struct Composer {
    palette: Box<Palette>,
    pub text: String,
    tokens: Vec<RecipientToken>,
    undo_stack: Vec<Snapshot>,
    redo_stack: Vec<Snapshot>,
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
            tokens: Vec::new(),
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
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

    pub fn tokens(&self) -> &[RecipientToken] {
        &self.tokens
    }

    /// Unique actor IDs currently referenced by inline tokens, in order of appearance.
    pub fn recipient_actor_ids(&self) -> Vec<String> {
        let mut out = Vec::new();
        for tok in &self.tokens {
            if !out.contains(&tok.actor_id) {
                out.push(tok.actor_id.clone());
            }
        }
        out
    }

    pub fn clear(&mut self) {
        self.tokens.clear();
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.area.cancel_selection();
        self.area.clear();
        self.area.move_cursor(CursorMove::Jump(0, 0));
        self.sync();
    }

    /// Replace the draft (with no tokens), cursor at the end.
    #[cfg(test)]
    pub fn set(&mut self, s: &str) {
        self.set_with_tokens(s, Vec::new());
    }

    /// Replace the draft and its inline recipient tokens, cursor at the end.
    pub fn set_with_tokens(&mut self, s: &str, tokens: Vec<RecipientToken>) {
        self.tokens = tokens;
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.load_text_raw(s);
        let end_row = self.line_count().saturating_sub(1);
        let end_col = self.line_at(end_row).chars().count();
        self.jump(end_row, end_col);
        self.sync();
    }

    fn load_text_raw(&mut self, s: &str) {
        self.area.cancel_selection();
        self.area.clear();
        self.area.move_cursor(CursorMove::Jump(0, 0));
        self.area.insert_str(s);
    }

    fn push_undo(&mut self) {
        self.undo_stack.push(Snapshot {
            text: self.text.clone(),
            tokens: self.tokens.clone(),
            cursor: self.cursor(),
        });
        if self.undo_stack.len() > 200 {
            self.undo_stack.remove(0);
        }
        self.redo_stack.clear();
    }

    pub fn undo(&mut self) -> bool {
        let Some(prev) = self.undo_stack.pop() else {
            return false;
        };
        self.redo_stack.push(Snapshot {
            text: self.text.clone(),
            tokens: self.tokens.clone(),
            cursor: self.cursor(),
        });
        self.tokens = prev.tokens;
        self.load_text_raw(&prev.text);
        self.jump(prev.cursor.0, prev.cursor.1);
        self.sync();
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(next) = self.redo_stack.pop() else {
            return false;
        };
        self.undo_stack.push(Snapshot {
            text: self.text.clone(),
            tokens: self.tokens.clone(),
            cursor: self.cursor(),
        });
        self.tokens = next.tokens;
        self.load_text_raw(&next.text);
        self.jump(next.cursor.0, next.cursor.1);
        self.sync();
        true
    }

    pub fn insert(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        self.push_undo();
        let pos = self.cursor_char_offset();
        let added = s.chars().count();
        self.area.insert_str(s);
        self.shift_tokens_after_insert(pos, added);
        self.sync();
    }

    /// Bracketed paste: normalise line endings and insert literally.
    pub fn paste(&mut self, s: &str) {
        self.insert(&s.replace("\r\n", "\n").replace('\r', "\n"));
    }

    pub fn insert_newline(&mut self) {
        self.push_undo();
        let pos = self.cursor_char_offset();
        self.area.insert_newline();
        self.shift_tokens_after_insert(pos, 1);
        self.sync();
    }

    /// Replace byte range `start_byte..end_byte` (e.g. `@query`) with an atomic
    /// recipient token for `actor_id` displaying `display_name` followed by a
    /// trailing space, placing the cursor after the space.
    pub fn insert_recipient_token(
        &mut self,
        start_byte: usize,
        end_byte: usize,
        actor_id: String,
        display_name: &str,
    ) {
        if start_byte > end_byte || end_byte > self.text.len() {
            return;
        }
        self.push_undo();
        let start_char = self.text[..start_byte].chars().count();
        let end_char = self.text[..end_byte].chars().count();
        let name_chars = display_name.chars().count();
        let replacement = format!("{display_name} ");
        let rep_chars = name_chars + 1;

        let mut updated = String::with_capacity(self.text.len() + replacement.len());
        updated.push_str(&self.text[..start_byte]);
        updated.push_str(&replacement);
        let new_cursor_char = start_char + rep_chars;
        updated.push_str(&self.text[end_byte..]);

        // Remove any token overlapping the replaced range and shift later ones.
        let delta = rep_chars as isize - (end_char - start_char) as isize;
        self.tokens
            .retain(|t| t.end <= start_char || t.start >= end_char);
        for t in &mut self.tokens {
            if t.start >= end_char {
                t.start = (t.start as isize + delta) as usize;
                t.end = (t.end as isize + delta) as usize;
            }
        }
        if name_chars > 0 {
            self.tokens.push(RecipientToken {
                start: start_char,
                end: start_char + name_chars,
                actor_id,
            });
            self.tokens.sort_by_key(|t| t.start);
        }

        self.load_text_raw(&updated);
        let (row, col) = row_col_of(&updated, new_cursor_char);
        self.jump(row, col);
        self.sync();
    }

    /// Delete from the cursor to the start of the current line (`Cmd+Backspace` / `Ctrl+U`).
    /// Any recipient token touched by the deletion is removed completely.
    pub fn delete_to_line_start(&mut self) {
        let (row, col) = self.cursor();
        if col == 0 {
            return;
        }
        let line_start = char_offset_of(&self.text, row, 0);
        let cursor_pos = line_start + col;
        self.delete_char_range(line_start, cursor_pos);
    }

    /// Delegate a key to the widget's key map. Plain Backspace/Delete/Left/Right
    /// are handled by the grapheme-safe methods below instead.
    pub fn input(&mut self, k: KeyEvent) -> bool {
        let prev_text = self.text.clone();
        let prev_tokens = self.tokens.clone();
        let prev_cursor = self.cursor();
        let prev_cursor_offset = char_offset_of(&prev_text, prev_cursor.0, prev_cursor.1);
        let modified = self.area.input(k);
        if modified {
            let new_text = self.area.lines().join("\n");
            let new_cursor = self.cursor();
            let new_cursor_offset = char_offset_of(&new_text, new_cursor.0, new_cursor.1);
            self.undo_stack.push(Snapshot {
                text: prev_text.clone(),
                tokens: prev_tokens,
                cursor: prev_cursor,
            });
            if self.undo_stack.len() > 200 {
                self.undo_stack.remove(0);
            }
            self.redo_stack.clear();
            self.reconcile_tokens_after_edit(
                &prev_text,
                &new_text,
                prev_cursor_offset,
                new_cursor_offset,
            );
            self.sync();
        } else {
            self.snap_cursor_out_of_token(0);
            self.touch();
        }
        modified
    }

    #[allow(dead_code)]
    pub fn textarea(&self) -> &TextArea<'static> {
        &self.area
    }

    pub fn backspace(&mut self) {
        if self.area.is_selecting() {
            let prev_text = self.text.clone();
            let prev_cursor_offset = self.cursor_char_offset();
            self.push_undo();
            self.area.cut();
            let new_text = self.area.lines().join("\n");
            let (r, c) = self.cursor();
            let new_cursor_offset = char_offset_of(&new_text, r, c);
            self.reconcile_tokens_after_edit(
                &prev_text,
                &new_text,
                prev_cursor_offset,
                new_cursor_offset,
            );
            self.sync();
            return;
        }
        let pos = self.cursor_char_offset();
        if pos == 0 {
            return;
        }
        if let Some(tok) = self.tokens.iter().find(|t| t.end == pos).cloned() {
            self.delete_char_range(tok.start, tok.end);
            return;
        }
        let (row, col) = self.cursor();
        if col == 0 {
            self.delete_char_range(pos - 1, pos);
            return;
        }
        let start_col = grapheme_start(&self.line_at(row), col);
        let start_pos = pos - (col - start_col);
        self.delete_char_range(start_pos, pos);
    }

    pub fn delete(&mut self) {
        if self.area.is_selecting() {
            let prev_text = self.text.clone();
            let prev_cursor_offset = self.cursor_char_offset();
            self.push_undo();
            self.area.cut();
            let new_text = self.area.lines().join("\n");
            let (r, c) = self.cursor();
            let new_cursor_offset = char_offset_of(&new_text, r, c);
            self.reconcile_tokens_after_edit(
                &prev_text,
                &new_text,
                prev_cursor_offset,
                new_cursor_offset,
            );
            self.sync();
            return;
        }
        let pos = self.cursor_char_offset();
        let total = self.text.chars().count();
        if pos >= total {
            return;
        }
        if let Some(tok) = self.tokens.iter().find(|t| t.start == pos).cloned() {
            self.delete_char_range(tok.start, tok.end);
            return;
        }
        let (row, col) = self.cursor();
        let line = self.line_at(row);
        if col >= line.chars().count() {
            self.delete_char_range(pos, pos + 1);
            return;
        }
        let end_col = grapheme_end(&line, col);
        let end_pos = pos + (end_col - col);
        self.delete_char_range(pos, end_pos);
    }

    pub fn left(&mut self) {
        self.area.cancel_selection();
        let pos = self.cursor_char_offset();
        if pos == 0 {
            return;
        }
        if let Some(tok) = self
            .tokens
            .iter()
            .find(|t| pos > t.start && pos <= t.end)
            .cloned()
        {
            let (r, c) = row_col_of(&self.text, tok.start);
            self.jump(r, c);
            self.touch();
            return;
        }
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
        self.snap_cursor_out_of_token(-1);
        self.touch();
    }

    pub fn right(&mut self) {
        self.area.cancel_selection();
        let pos = self.cursor_char_offset();
        if let Some(tok) = self
            .tokens
            .iter()
            .find(|t| pos >= t.start && pos < t.end)
            .cloned()
        {
            let (r, c) = row_col_of(&self.text, tok.end);
            self.jump(r, c);
            self.touch();
            return;
        }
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
        self.snap_cursor_out_of_token(1);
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
            self.snap_cursor_out_of_token(0);
            self.touch();
        }
        moved
    }

    pub fn cursor_char_offset(&self) -> usize {
        let (row, col) = self.cursor();
        char_offset_of(&self.text, row, col)
    }

    fn delete_char_range(&mut self, mut start: usize, mut end: usize) {
        if start >= end {
            return;
        }
        // Expand to remove any touched recipient token completely.
        for tok in &self.tokens {
            if tok.start < end && tok.end > start {
                start = start.min(tok.start);
                end = end.max(tok.end);
            }
        }
        self.push_undo();
        let chars: Vec<char> = self.text.chars().collect();
        let end = end.min(chars.len());
        let start = start.min(end);
        let removed = end - start;
        let mut updated = String::with_capacity(self.text.len());
        for &c in &chars[..start] {
            updated.push(c);
        }
        for &c in &chars[end..] {
            updated.push(c);
        }
        self.tokens.retain(|t| t.end <= start || t.start >= end);
        for t in &mut self.tokens {
            if t.start >= end {
                t.start -= removed;
                t.end -= removed;
            }
        }
        self.load_text_raw(&updated);
        let (r, c) = row_col_of(&updated, start);
        self.jump(r, c);
        self.sync();
    }

    fn shift_tokens_after_insert(&mut self, pos: usize, added: usize) {
        if added == 0 {
            return;
        }
        // Any token strictly containing `pos` is invalidated; tokens at or after `pos` shift.
        self.tokens.retain(|t| !(pos > t.start && pos < t.end));
        for t in &mut self.tokens {
            if t.start >= pos {
                t.start += added;
                t.end += added;
            }
        }
    }

    fn reconcile_tokens_after_edit(
        &mut self,
        old_text: &str,
        new_text: &str,
        prev_cursor_offset: usize,
        new_cursor_offset: usize,
    ) {
        if old_text == new_text || self.tokens.is_empty() {
            return;
        }
        let old_chars: Vec<char> = old_text.chars().collect();
        let new_chars: Vec<char> = new_text.chars().collect();
        let max_prefix = prev_cursor_offset.min(new_cursor_offset);
        let mut prefix = 0usize;
        while prefix < max_prefix
            && prefix < old_chars.len()
            && prefix < new_chars.len()
            && old_chars[prefix] == new_chars[prefix]
        {
            prefix += 1;
        }
        let mut old_hi = old_chars.len();
        let mut new_hi = new_chars.len();
        while old_hi > prefix && new_hi > prefix && old_chars[old_hi - 1] == new_chars[new_hi - 1] {
            old_hi -= 1;
            new_hi -= 1;
        }
        // Check if any token was partially or fully touched by `[prefix, old_hi)`.
        let mut extra_start = prefix;
        let mut extra_end = old_hi;
        let mut touched_any = false;
        for tok in &self.tokens {
            let overlaps = if prefix == old_hi {
                // Pure insertion: only invalidates if strictly inside a token.
                prefix > tok.start && prefix < tok.end
            } else {
                tok.start < old_hi && tok.end > prefix
            };
            if overlaps {
                touched_any = true;
                extra_start = extra_start.min(tok.start);
                extra_end = extra_end.max(tok.end);
            }
        }
        if touched_any && (extra_start < prefix || extra_end > old_hi) {
            // Remove the remaining fragments of touched tokens from `new_text`.
            let left_trim = prefix - extra_start;
            let right_trim = extra_end - old_hi;
            let cut_lo = prefix - left_trim;
            let cut_hi = (new_hi + right_trim).min(new_chars.len());
            let mut cleaned = String::with_capacity(new_text.len());
            for &c in &new_chars[..cut_lo] {
                cleaned.push(c);
            }
            for &c in &new_chars[cut_hi..] {
                cleaned.push(c);
            }
            let delta = cut_lo as isize - extra_end as isize;
            self.tokens
                .retain(|t| t.end <= extra_start || t.start >= extra_end);
            for t in &mut self.tokens {
                if t.start >= extra_end {
                    t.start = (t.start as isize + delta) as usize;
                    t.end = (t.end as isize + delta) as usize;
                }
            }
            self.load_text_raw(&cleaned);
            let (r, c) = row_col_of(&cleaned, cut_lo);
            self.jump(r, c);
            return;
        }
        let delta = new_hi as isize - old_hi as isize;
        self.tokens.retain(|t| {
            if prefix == old_hi {
                !(prefix > t.start && prefix < t.end)
            } else {
                t.end <= prefix || t.start >= old_hi
            }
        });
        for t in &mut self.tokens {
            if t.start >= old_hi {
                t.start = (t.start as isize + delta) as usize;
                t.end = (t.end as isize + delta) as usize;
            }
        }
    }

    /// If the cursor landed strictly inside a token, snap it to a boundary.
    /// `dir < 0` snaps left, `dir > 0` snaps right, `0` snaps to the nearer edge.
    fn snap_cursor_out_of_token(&mut self, dir: i8) {
        let pos = self.cursor_char_offset();
        if let Some(tok) = self
            .tokens
            .iter()
            .find(|t| pos > t.start && pos < t.end)
            .cloned()
        {
            let target = if dir < 0 {
                tok.start
            } else if dir > 0 {
                tok.end
            } else if pos - tok.start <= tok.end - pos {
                tok.start
            } else {
                tok.end
            };
            let (r, c) = row_col_of(&self.text, target);
            self.jump(r, c);
        }
    }

    /// Visual wrapped rows split into `(text, is_recipient_token)` runs, plus cursor `(row, col)`.
    pub fn wrapped_styled_rows(&self, width: usize) -> (Vec<StyledRow>, (usize, usize)) {
        let (rows, cursor) = self.computed(width.max(1));
        if self.tokens.is_empty() {
            let styled = rows
                .into_iter()
                .map(|r| {
                    if r.is_empty() {
                        Vec::new()
                    } else {
                        vec![(r, false)]
                    }
                })
                .collect();
            return (styled, cursor);
        }
        let text_chars: Vec<char> = self.text.chars().collect();
        let mut idx = 0usize;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            if row.is_empty() {
                if idx < text_chars.len() && text_chars[idx] == '\n' {
                    idx += 1;
                }
                out.push(Vec::new());
                continue;
            }
            let mut spans: Vec<(String, bool)> = Vec::new();
            for ch in row.chars() {
                while idx < text_chars.len() && text_chars[idx] != ch {
                    idx += 1;
                }
                let is_tok = self.tokens.iter().any(|t| idx >= t.start && idx < t.end);
                if let Some((last_s, last_tok)) = spans.last_mut()
                    && *last_tok == is_tok
                {
                    last_s.push(ch);
                } else {
                    spans.push((ch.to_string(), is_tok));
                }
                if idx < text_chars.len() {
                    idx += 1;
                }
            }
            out.push(spans);
        }
        (out, cursor)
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

fn char_offset_of(text: &str, row: usize, col: usize) -> usize {
    let mut offset = 0usize;
    for (i, line) in text.split('\n').enumerate() {
        if i == row {
            return offset + col.min(line.chars().count());
        }
        offset += line.chars().count() + 1;
    }
    text.chars().count()
}

fn row_col_of(text: &str, char_offset: usize) -> (usize, usize) {
    let mut remaining = char_offset;
    for (row, line) in text.split('\n').enumerate() {
        let len = line.chars().count();
        if remaining <= len {
            return (row, remaining);
        }
        remaining = remaining.saturating_sub(len + 1);
    }
    let last_row = text.matches('\n').count();
    let last_col = text
        .rsplit('\n')
        .next()
        .map(|l| l.chars().count())
        .unwrap_or(0);
    (last_row, last_col)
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
    fn cmd_backspace_deletes_to_line_start_and_removes_touched_tokens() {
        let mut c = Composer::default();
        c.insert("hello ");
        let pos = c.text.len();
        c.insert_recipient_token(pos, pos, "iam-bea".into(), "Bea");
        c.insert("world");
        assert_eq!(c.text, "hello Bea world");
        assert_eq!(c.recipient_actor_ids(), vec!["iam-bea"]);

        // Cmd+Backspace / Ctrl+U from end of line removes whole line and token.
        c.delete_to_line_start();
        assert_eq!(c.text, "");
        assert!(c.recipient_actor_ids().is_empty());

        // Undo restores both text and token!
        assert!(c.undo());
        assert_eq!(c.text, "hello Bea world");
        assert_eq!(c.recipient_actor_ids(), vec!["iam-bea"]);

        // Multi-line: Cmd+Backspace only clears current line, keeping line 1's token.
        c.insert_newline();
        c.insert("second line");
        c.delete_to_line_start();
        assert_eq!(c.text, "hello Bea world\n");
        assert_eq!(c.recipient_actor_ids(), vec!["iam-bea"]);
    }

    #[test]
    fn inline_recipient_tokens_are_atomic_and_identity_is_by_actor_id() {
        let mut c = Composer::default();
        c.insert("hi ");
        let p1 = c.text.len();
        c.insert_recipient_token(p1, p1, "iam-bea-1".into(), "Bea");
        let p2 = c.text.len();
        c.insert_recipient_token(p2, p2, "iam-bea-2".into(), "Bea");
        assert_eq!(c.text, "hi Bea Bea ");
        // Two actors with the same display name both stay addressed by actor_id.
        assert_eq!(c.recipient_actor_ids(), vec!["iam-bea-1", "iam-bea-2"]);

        // Backspace removes the trailing space, then next Backspace removes the whole second token.
        c.backspace();
        assert_eq!(c.text, "hi Bea Bea");
        assert_eq!(c.recipient_actor_ids(), vec!["iam-bea-1", "iam-bea-2"]);
        c.backspace();
        assert_eq!(c.text, "hi Bea ");
        assert_eq!(c.recipient_actor_ids(), vec!["iam-bea-1"]);

        // Left steps over the space, then steps over the entire first token in one step.
        c.left();
        assert_eq!(c.cursor_char_offset(), 6); // right after "Bea"
        c.left();
        assert_eq!(c.cursor_char_offset(), 3); // right before "Bea"

        // Delete before the token removes the entire token atomically.
        c.delete();
        assert_eq!(c.text, "hi  ");
        assert!(c.recipient_actor_ids().is_empty());

        // Undo brings back the token and actor_id; redo removes it again.
        assert!(c.undo());
        assert_eq!(c.text, "hi Bea ");
        assert_eq!(c.recipient_actor_ids(), vec!["iam-bea-1"]);
        assert!(c.redo());
        assert_eq!(c.text, "hi  ");
        assert!(c.recipient_actor_ids().is_empty());
    }

    #[test]
    fn inline_tokens_wrap_with_wide_chars_and_plain_name_addresses_nobody() {
        let mut c = Composer::default();
        c.insert("Bea "); // typed by hand: plain text, no token
        assert!(c.recipient_actor_ids().is_empty());
        let p = c.text.len();
        c.insert_recipient_token(p, p, "iam-wide".into(), "花子");
        c.insert("please check");
        let (rows, _) = c.wrapped_styled_rows(10);
        let token_text: String = rows
            .iter()
            .flatten()
            .filter(|(_, is_tok)| *is_tok)
            .map(|(s, _)| s.as_str())
            .collect();
        assert_eq!(token_text, "花子");
        assert_eq!(c.recipient_actor_ids(), vec!["iam-wide"]);
    }

    #[test]
    fn typing_first_letter_before_token_preserves_token_and_recipient() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let key_ch = |ch: char| KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE);

        // Case 1: Pick Anna, press Home, type "Ask ".
        let mut c = Composer::default();
        c.insert_recipient_token(0, 0, "iam-anna".into(), "Anna");
        c.home();
        for (i, ch) in "Ask ".chars().enumerate() {
            let before_len = c.text.chars().count();
            let before_pos = c.cursor_char_offset();
            c.input(key_ch(ch));
            assert_eq!(c.text.chars().count(), before_len + 1);
            assert_eq!(c.cursor_char_offset(), before_pos + 1);
            assert_eq!(
                c.recipient_actor_ids(),
                vec!["iam-anna"],
                "after typing char {i} ({ch:?})"
            );
        }
        assert_eq!(c.text, "Ask Anna ");
        assert_eq!(c.recipient_actor_ids(), vec!["iam-anna"]);

        // Case 2: Type 'B' directly before "Bea Lie".
        let mut c2 = Composer::default();
        c2.insert_recipient_token(0, 0, "iam-bea".into(), "Bea Lie");
        c2.home();
        c2.input(key_ch('B'));
        assert_eq!(c2.text, "BBea Lie ");
        assert_eq!(c2.cursor_char_offset(), 1);
        assert_eq!(c2.recipient_actor_ids(), vec!["iam-bea"]);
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
