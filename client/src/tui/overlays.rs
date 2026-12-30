//! Overlay state types (Quick open, Registration form, Ting picker, Help),
//! File view scroll state, and layout hit-test rectangles for mouse support.

use std::time::{Duration, Instant};

use ratatui::layout::Rect;

use crate::tui::model::{NameEntry, ResourceKind, SearchHit, fuzzy_score};

pub const SEARCH_DEBOUNCE: Duration = Duration::from_millis(200);
pub const MAX_QUICK_OPEN_NAMES: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Overlay {
    QuickOpen(QuickOpenState),
    Register(RegisterForm),
    TingPicker(TingPickerState),
    Help,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QuickOpenState {
    pub query: String,
    pub cursor: usize,
    pub selected: usize,
    pub search_hits: Vec<SearchHit>,
    pub search_error: Option<String>,
    pub search_loading: bool,
    pub search_seq: u64,
    pub search_debounce_at: Option<Instant>,
}

impl QuickOpenState {
    pub fn filtered_names<'a>(&self, names: &'a [NameEntry]) -> Vec<&'a NameEntry> {
        let mut scored: Vec<(i32, &NameEntry)> = names
            .iter()
            .filter_map(|e| fuzzy_score(&self.query, &e.path).map(|s| (s, e)))
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.path.cmp(&b.1.path)));
        let cap = if self.search_hits.is_empty() && self.query.trim().is_empty() {
            16
        } else {
            MAX_QUICK_OPEN_NAMES
        };
        scored.into_iter().take(cap).map(|(_, e)| e).collect()
    }

    pub fn total_items(&self, names: &[NameEntry]) -> usize {
        self.filtered_names(names).len() + self.search_hits.len()
    }

    pub fn clamp_selection(&mut self, names: &[NameEntry]) {
        let total = self.total_items(names);
        if total == 0 {
            self.selected = 0;
        } else {
            self.selected = self.selected.min(total - 1);
        }
    }

    pub fn selected_target(&self, names: &[NameEntry]) -> Option<(String, String, ResourceKind)> {
        let matched = self.filtered_names(names);
        if self.selected < matched.len() {
            let e = matched[self.selected];
            return Some((e.id.clone(), e.path.clone(), e.kind));
        }
        let si = self.selected - matched.len();
        self.search_hits
            .get(si)
            .map(|h| (h.id.clone(), h.path.clone(), h.kind))
    }

    pub fn insert_char(&mut self, ch: char) {
        let byte_idx = char_to_byte(&self.query, self.cursor);
        self.query.insert(byte_idx, ch);
        self.cursor += 1;
    }

    pub fn insert_str(&mut self, s: &str) {
        let clean: String = s.chars().filter(|c| !c.is_control()).collect();
        if clean.is_empty() {
            return;
        }
        let byte_idx = char_to_byte(&self.query, self.cursor);
        self.query.insert_str(byte_idx, &clean);
        self.cursor += clean.chars().count();
    }

    pub fn backspace(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let end = char_to_byte(&self.query, self.cursor);
        let start = char_to_byte(&self.query, self.cursor - 1);
        self.query.replace_range(start..end, "");
        self.cursor -= 1;
        true
    }

    pub fn delete(&mut self) -> bool {
        let len = self.query.chars().count();
        if self.cursor >= len {
            return false;
        }
        let start = char_to_byte(&self.query, self.cursor);
        let end = char_to_byte(&self.query, self.cursor + 1);
        self.query.replace_range(start..end, "");
        true
    }

    pub fn left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn right(&mut self) {
        let len = self.query.chars().count();
        if self.cursor < len {
            self.cursor += 1;
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RegisterField {
    #[default]
    Name,
    Description,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RegisterForm {
    pub name: String,
    pub description: String,
    pub field: RegisterField,
    pub submitting: bool,
    pub error: Option<String>,
}

impl RegisterForm {
    pub fn active_mut(&mut self) -> &mut String {
        match self.field {
            RegisterField::Name => &mut self.name,
            RegisterField::Description => &mut self.description,
        }
    }

    pub fn toggle_field(&mut self) {
        self.field = match self.field {
            RegisterField::Name => RegisterField::Description,
            RegisterField::Description => RegisterField::Name,
        };
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TingPickerState {
    pub selected: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileScroll {
    pub scroll: usize,
    pub max_scroll: usize,
    pub viewport_height: usize,
}

impl FileScroll {
    pub fn reset(&mut self) {
        self.scroll = 0;
        self.max_scroll = 0;
    }

    pub fn scroll_by(&mut self, delta: isize) {
        if delta < 0 {
            self.scroll = self.scroll.saturating_sub((-delta) as usize);
        } else if delta > 0 {
            self.scroll = self
                .scroll
                .saturating_add(delta as usize)
                .min(self.max_scroll);
        }
    }

    pub fn jump_top(&mut self) {
        self.scroll = 0;
    }

    pub fn jump_bottom(&mut self) {
        self.scroll = self.max_scroll;
    }
}

#[derive(Clone, Debug, Default)]
pub struct UiLayout {
    pub tree_area: Rect,
    pub canvas_area: Rect,
    pub chat_tab: Option<Rect>,
    pub file_tab: Option<Rect>,
    pub overlay_area: Option<Rect>,
    pub overlay_rows: Vec<(Rect, usize)>,
}

impl UiLayout {
    pub fn clear(&mut self) {
        self.tree_area = Rect::default();
        self.canvas_area = Rect::default();
        self.chat_tab = None;
        self.file_tab = None;
        self.overlay_area = None;
        self.overlay_rows.clear();
    }
}

pub fn rect_contains(r: Rect, x: u16, y: u16) -> bool {
    r.width > 0 && r.height > 0 && x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height
}

fn char_to_byte(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(b, _)| b)
        .unwrap_or(s.len())
}
