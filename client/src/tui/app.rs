//! TUI application state: selection, focus, drafts, scroll anchors and key
//! handling. Pure state transitions — no terminal I/O or drawing.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::{Value, json};

use crate::tui::composer::Composer;
use crate::tui::model::{
    Model, ResourceKind, TingRow, TreeRow, VIEW_ACTORS, VIEW_CHAT_PREFIX, VIEW_FILE_PREFIX,
    VIEW_FOLDER_PREFIX, VIEW_ROOT, VIEW_TINGS, VIEW_WORKFLOWS, chat_to_filter,
    folder_children_pattern, messages_query, parent_path,
};
use crate::tui::net::{IdentityCheck, LeaseStatus, NetCommand, NetEvent, random_key};
use crate::tui::text::sanitize_inline;

pub const WIDE_BREAKPOINT: u16 = 100;
pub const MIN_WIDTH: u16 = 40;
pub const MIN_HEIGHT: u16 = 10;
pub const MAX_FOLDER_VIEWS: usize = 50;
pub const CANVAS_FOLLOW_DELAY: Duration = Duration::from_millis(150);
pub const MAX_TLDR_CHARS: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    Tree,
    Canvas,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CanvasView {
    Chat,
    File,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IdentityMode {
    Anonymous,
    Checking,
    Registered {
        actor_id: String,
        name: String,
    },
    /// Clean seam for the registration form overlay (next task).
    Unregistered,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectionState {
    Connecting,
    Live,
    Reconnecting { reason: String },
    Fatal(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeTarget {
    pub path: String,
    pub id: Option<String>,
    pub kind: ResourceKind,
    pub name: String,
}

impl NodeTarget {
    pub fn root() -> Self {
        Self {
            path: "/".to_owned(),
            id: None,
            kind: ResourceKind::Folder,
            name: "/".to_owned(),
        }
    }

    pub fn draft_key(&self) -> String {
        self.id.clone().unwrap_or_else(|| self.path.clone())
    }

    pub fn chat_view_id(&self) -> String {
        if self.path == "/" {
            format!("{VIEW_CHAT_PREFIX}root")
        } else if self.kind == ResourceKind::File
            && let Some(id) = &self.id
        {
            format!("{VIEW_CHAT_PREFIX}{id}")
        } else {
            format!("{VIEW_CHAT_PREFIX}dir:{}", self.path)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollJump {
    Top,
    Bottom,
}

#[derive(Clone, Debug)]
pub struct ChatScroll {
    pub follow_bottom: bool,
    /// `(message_seq, visual_line_offset_inside_message)` of the top visible row.
    pub anchor: Option<(i64, usize)>,
    /// Line delta requested by keys (negative = up/older, positive = down/newer).
    pub pending_delta: isize,
    pub jump: Option<ScrollJump>,
    pub has_new_below: bool,
    pub viewport_height: usize,
    pub near_top: bool,
}

impl Default for ChatScroll {
    fn default() -> Self {
        Self {
            follow_bottom: true,
            anchor: None,
            pending_delta: 0,
            jump: None,
            has_new_below: false,
            viewport_height: 20,
            near_top: false,
        }
    }
}

impl ChatScroll {
    pub fn reset(&mut self) {
        self.follow_bottom = true;
        self.anchor = None;
        self.pending_delta = 0;
        self.jump = None;
        self.has_new_below = false;
        self.near_top = false;
    }

    pub fn scroll_lines(&mut self, delta: isize) {
        if delta < 0 {
            self.follow_bottom = false;
        }
        self.jump = None;
        self.pending_delta = self.pending_delta.saturating_add(delta);
    }

    pub fn jump_top(&mut self) {
        self.follow_bottom = false;
        self.pending_delta = 0;
        self.jump = Some(ScrollJump::Top);
    }

    pub fn jump_bottom(&mut self) {
        self.follow_bottom = true;
        self.anchor = None;
        self.pending_delta = 0;
        self.jump = Some(ScrollJump::Bottom);
        self.has_new_below = false;
    }
}

#[derive(Clone, Debug, Default)]
pub struct Draft {
    pub text: String,
    /// `(text_that_was_sent, idempotency_key)` so retries of identical text
    /// reuse the same idempotency key.
    pub pending_key: Option<(String, String)>,
    pub sending: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub text: String,
    pub is_error: bool,
}

/// Clean seam for overlays added in the next task (QuickOpen, Register,
/// TingPicker, Help).
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum Overlay {
    Placeholder,
}

pub struct App {
    pub quit: bool,
    pub terminal_size: (u16, u16),

    pub identity: IdentityMode,
    pub connection: ConnectionState,
    pub lease: Option<LeaseStatus>,

    pub requested_ting: Option<String>,
    pub active_ting: Option<String>,
    pub joined_tings: BTreeSet<String>,

    pub model: Model,

    pub expanded: BTreeSet<String>,
    pub tree_rows: Vec<TreeRow>,
    pub selected_index: usize,
    pub selected_path: String,
    pub selected_id: Option<String>,
    pub tree_scroll: usize,
    pub tree_viewport_height: usize,

    pub focus: Focus,
    pub canvas_target: NodeTarget,
    pub canvas_view: CanvasView,
    pub canvas_follow_at: Option<Instant>,
    pub chat_scroll: ChatScroll,

    pub composer: Composer,
    pub drafts: HashMap<String, Draft>,
    pub notice: Option<Notice>,
    pub overlay: Option<Overlay>,

    pub outbound: Vec<NetCommand>,
    last_views: BTreeMap<String, Value>,
}

impl App {
    pub fn new(has_identity: bool, requested_ting: Option<String>) -> Self {
        let composer = Composer::default();
        let mut expanded = BTreeSet::new();
        expanded.insert("/".to_owned());

        let mut app = Self {
            quit: false,
            terminal_size: (120, 40),
            identity: if has_identity {
                IdentityMode::Checking
            } else {
                IdentityMode::Anonymous
            },
            connection: ConnectionState::Connecting,
            lease: None,
            requested_ting: requested_ting.filter(|s| !s.trim().is_empty()),
            active_ting: None,
            joined_tings: BTreeSet::new(),
            model: Model::default(),
            expanded,
            tree_rows: Vec::new(),
            selected_index: 0,
            selected_path: "/".to_owned(),
            selected_id: None,
            tree_scroll: 0,
            tree_viewport_height: 20,
            focus: Focus::Tree,
            canvas_target: NodeTarget::root(),
            canvas_view: CanvasView::Chat,
            canvas_follow_at: None,
            chat_scroll: ChatScroll::default(),
            composer,
            drafts: HashMap::new(),
            notice: None,
            overlay: None,
            outbound: Vec::new(),
            last_views: BTreeMap::new(),
        };
        app.tree_rows = app.model.flatten_tree(&app.expanded);
        app.model.chat.reset(app.canvas_target.chat_view_id());
        if has_identity {
            app.outbound.push(NetCommand::CheckStatus);
        }
        // If a ting was specified via CLI arg or TING_IN, we can open views on
        // it right away (server resolves slugs) and also watch `tings`.
        if let Some(sel) = app.requested_ting.clone() {
            app.active_ting = Some(sel);
        }
        app.sync_views();
        app
    }

    pub fn is_too_small(&self) -> bool {
        self.terminal_size.0 < MIN_WIDTH || self.terminal_size.1 < MIN_HEIGHT
    }

    pub fn is_wide(&self) -> bool {
        self.terminal_size.0 >= WIDE_BREAKPOINT
    }

    pub fn can_send(&self) -> bool {
        matches!(self.identity, IdentityMode::Registered { .. })
            && !matches!(self.connection, ConnectionState::Fatal(_))
    }

    pub fn composer_active(&self) -> bool {
        self.overlay.is_none()
            && !self.is_too_small()
            && self.focus == Focus::Canvas
            && self.canvas_view == CanvasView::Chat
            && self.can_send()
    }

    pub fn active_ting_row(&self) -> Option<&TingRow> {
        let sel = self.active_ting.as_deref()?;
        self.model.tings.iter().find(|t| t.matches_selector(sel))
    }

    pub fn active_ting_label(&self) -> (&str, &str) {
        if let Some(row) = self.active_ting_row() {
            (row.handle(), &row.title)
        } else if let Some(sel) = &self.active_ting {
            (sel.as_str(), "")
        } else {
            ("ting", "")
        }
    }

    pub fn identity_label(&self) -> String {
        match &self.identity {
            IdentityMode::Registered { name, .. } => name.clone(),
            IdentityMode::Checking => "connecting…".to_owned(),
            IdentityMode::Anonymous | IdentityMode::Unregistered => "Read-only".to_owned(),
        }
    }

    pub fn composer_placeholder(&self) -> String {
        if self.canvas_target.path == "/" {
            let (handle, _) = self.active_ting_label();
            format!("Message {handle}")
        } else if self.canvas_target.kind == ResourceKind::Folder {
            format!("Message {}", self.canvas_target.path)
        } else {
            format!("Message {}", self.canvas_target.name)
        }
    }

    pub fn active_workflow(&self) -> Option<&crate::tui::model::WorkflowRow> {
        if let Some(id) = &self.canvas_target.id
            && let Some(r) = self.model.find_resource_by_id(id)
            && let Some(wf) = &r.workflow
        {
            return Some(wf);
        }
        if let Some(r) = self.model.find_resource_by_path(&self.canvas_target.path)
            && let Some(wf) = &r.workflow
        {
            return Some(wf);
        }
        self.model
            .workflows
            .iter()
            .find(|w| w.path == self.canvas_target.path)
    }

    pub fn drain_outbound(&mut self) -> Vec<NetCommand> {
        std::mem::take(&mut self.outbound)
    }

    /// Periodic tick: fires the 150 ms canvas follow debounce in wide mode and
    /// triggers older-message paging when scrolled near the top.
    /// Returns `true` if state changed and a redraw is needed.
    pub fn tick(&mut self, now: Instant) -> bool {
        let mut changed = false;
        if let Some(deadline) = self.canvas_follow_at
            && now >= deadline
        {
            self.canvas_follow_at = None;
            if self.open_selected_in_canvas() {
                changed = true;
            }
        }
        if self.maybe_request_older_messages() {
            changed = true;
        }
        changed
    }

    pub fn next_timer_deadline(&self) -> Option<Instant> {
        self.canvas_follow_at
    }

    // ── Network events ───────────────────────────────────────────────────────

    pub fn apply_net_event(&mut self, event: NetEvent) {
        match event {
            NetEvent::StatusChecked(check) => match check {
                IdentityCheck::Anonymous => {
                    self.identity = IdentityMode::Anonymous;
                }
                IdentityCheck::Registered { actor_id, name } => {
                    self.identity = IdentityMode::Registered { actor_id, name };
                    self.outbound.push(NetCommand::StartLease);
                    self.maybe_join_active_ting();
                }
                IdentityCheck::Unregistered => {
                    self.identity = IdentityMode::Unregistered;
                    // Drop identity headers on the live socket so anonymous reads work.
                    self.outbound.push(NetCommand::UseAnonymousLive);
                    self.notice = Some(Notice {
                        text: "Unregistered identity · browsing read-only".to_owned(),
                        is_error: false,
                    });
                }
                IdentityCheck::Fatal(msg) => {
                    self.connection = ConnectionState::Fatal(msg.clone());
                    self.notice = Some(Notice {
                        text: msg,
                        is_error: true,
                    });
                }
                IdentityCheck::Error(msg) => {
                    self.notice = Some(Notice {
                        text: msg,
                        is_error: true,
                    });
                }
            },
            NetEvent::LiveConnected => {
                if !matches!(self.connection, ConnectionState::Fatal(_)) {
                    self.connection = ConnectionState::Live;
                }
            }
            NetEvent::LiveDisconnected { reason } => {
                if !matches!(self.connection, ConnectionState::Fatal(_)) {
                    self.connection = ConnectionState::Reconnecting { reason };
                }
            }
            NetEvent::LiveFatal(msg) => {
                self.connection = ConnectionState::Fatal(msg.clone());
                self.notice = Some(Notice {
                    text: msg,
                    is_error: true,
                });
            }
            NetEvent::LiveBatch {
                changes, warnings, ..
            } => {
                if !matches!(self.connection, ConnectionState::Fatal(_)) {
                    self.connection = ConnectionState::Live;
                }
                for w in warnings {
                    self.notice = Some(Notice {
                        text: format!("Warning: {w}"),
                        is_error: false,
                    });
                }
                let active_chat_id = self.canvas_target.chat_view_id();
                let effect = self.model.apply_changes(&changes, &active_chat_id);
                if effect.tings_changed {
                    self.resolve_active_ting();
                }
                if effect.tree_changed {
                    self.rebuild_tree_and_preserve_selection();
                }
                if effect.chat_appended > 0 && !self.chat_scroll.follow_bottom {
                    self.chat_scroll.has_new_below = true;
                }
                if effect.chat_snapshot && self.chat_scroll.follow_bottom {
                    self.chat_scroll.has_new_below = false;
                }
                self.sync_views();
            }
            NetEvent::LiveTopError { message, .. } => {
                self.notice = Some(Notice {
                    text: message,
                    is_error: true,
                });
            }
            NetEvent::JoinedTing { ting_id, result } => {
                if let Err(err) = result {
                    self.joined_tings.remove(&ting_id);
                    self.notice = Some(Notice {
                        text: format!("Join failed: {err}"),
                        is_error: true,
                    });
                }
            }
            NetEvent::SendResult {
                draft_key,
                sent_text,
                result,
            } => {
                let is_current = self.canvas_target.draft_key() == draft_key;
                match result {
                    Ok(()) => {
                        if is_current {
                            if self.composer.text == sent_text {
                                self.composer.clear();
                            }
                            self.drafts.remove(&draft_key);
                            if self
                                .notice
                                .as_ref()
                                .is_some_and(|n| !n.is_error || n.text.starts_with("Send"))
                            {
                                self.notice = None;
                            }
                        } else if let Some(d) = self.drafts.get_mut(&draft_key) {
                            d.sending = false;
                            d.pending_key = None;
                            if d.text == sent_text {
                                d.text.clear();
                            }
                        }
                        self.notice = None;
                    }
                    Err(reason) => {
                        // Keep the draft and its idempotency key so retrying reuses it.
                        if let Some(d) = self.drafts.get_mut(&draft_key) {
                            d.sending = false;
                        }
                        self.notice = Some(Notice {
                            text: format!("Send failed: {reason}"),
                            is_error: true,
                        });
                    }
                }
            }
            NetEvent::OlderMessages { view_id, result } => {
                if self.model.chat.view_id != view_id {
                    return;
                }
                self.model.chat.loading_older = false;
                match result {
                    Ok((items, more)) => {
                        let parsed = items
                            .iter()
                            .filter_map(crate::tui::model::MessageRow::parse)
                            .collect();
                        self.model.chat.merge_rows(parsed);
                        self.model.chat.more_older = more;
                    }
                    Err(err) => {
                        self.notice = Some(Notice {
                            text: format!("Older messages: {err}"),
                            is_error: true,
                        });
                    }
                }
            }
            NetEvent::LeaseState(status) => {
                if let LeaseStatus::Fatal(ref msg) = status {
                    self.connection = ConnectionState::Fatal(msg.clone());
                    self.notice = Some(Notice {
                        text: msg.clone(),
                        is_error: true,
                    });
                }
                self.lease = Some(status);
            }
            NetEvent::ServerWarning(w) => {
                self.notice = Some(Notice {
                    text: format!("Warning: {w}"),
                    is_error: false,
                });
            }
        }
    }

    fn resolve_active_ting(&mut self) {
        if let Some(sel) = self.active_ting.clone() {
            if let Some(row) = self.model.tings.iter().find(|t| t.matches_selector(&sel)) {
                let canonical = row.id.clone();
                if canonical != sel {
                    self.active_ting = Some(canonical);
                }
                self.maybe_join_active_ting();
            }
            return;
        }
        // No explicit ting yet: open the sole ting if there is just one.
        // (When multiple tings exist, the next task opens the TingPicker overlay.)
        if self.model.tings.len() == 1 {
            self.active_ting = Some(self.model.tings[0].id.clone());
            self.maybe_join_active_ting();
        } else if !self.model.tings.is_empty() && self.requested_ting.is_none() {
            // Seam for TingPicker in task 2: for now open the first live ting so
            // multi-ting servers remain immediately browsable.
            self.active_ting = Some(self.model.tings[0].id.clone());
            self.maybe_join_active_ting();
        }
    }

    fn maybe_join_active_ting(&mut self) {
        if !matches!(self.identity, IdentityMode::Registered { .. }) {
            return;
        }
        let Some(ting_id) = self.active_ting.clone() else {
            return;
        };
        if self
            .active_ting_row()
            .is_some_and(|t| t.joined == Some(true))
        {
            self.joined_tings.insert(ting_id);
            return;
        }
        if self.joined_tings.insert(ting_id.clone()) {
            self.outbound.push(NetCommand::JoinTing { ting_id });
        }
    }

    // ── Input handling ───────────────────────────────────────────────────────

    pub fn on_resize(&mut self, w: u16, h: u16) {
        self.terminal_size = (w, h);
    }

    pub fn on_paste(&mut self, text: &str) {
        if self.is_too_small() || self.overlay.is_some() {
            return;
        }
        if self.composer_active() {
            self.composer.paste(text);
            self.sync_active_draft();
            self.clear_transient_notice();
        }
    }

    pub fn on_key(&mut self, key: KeyEvent, now: Instant) {
        // Ctrl+C quits from anywhere, even when suspended below 40x10.
        if key.code == KeyCode::Char('c') && key.modifiers == KeyModifiers::CONTROL {
            self.quit = true;
            return;
        }
        if self.is_too_small() {
            return;
        }

        // Overlay seam: Esc closes an open overlay.
        if self.overlay.is_some() {
            if key.code == KeyCode::Esc {
                self.overlay = None;
            }
            return;
        }

        // Global Shift+Left / Shift+Right switch Chat / File from either pane.
        if key.modifiers == KeyModifiers::SHIFT {
            match key.code {
                KeyCode::Left => {
                    self.set_canvas_view(CanvasView::Chat);
                    return;
                }
                KeyCode::Right => {
                    self.set_canvas_view(CanvasView::File);
                    return;
                }
                _ => {}
            }
        }

        // Tab flips between tree and canvas.
        if key.code == KeyCode::Tab && key.modifiers.is_empty() {
            if self.focus == Focus::Tree {
                self.canvas_follow_at = None;
                self.open_selected_in_canvas();
                self.focus = Focus::Canvas;
            } else {
                self.focus = Focus::Tree;
            }
            return;
        }

        // Esc returns to the tree when on the canvas.
        if key.code == KeyCode::Esc && key.modifiers.is_empty() {
            if self.focus == Focus::Canvas {
                self.focus = Focus::Tree;
            }
            return;
        }

        // Chat scroll keys work from the composer too (and from the tree in wide mode).
        if self.handle_scroll_key(key) {
            return;
        }

        match self.focus {
            Focus::Tree => self.on_tree_key(key, now),
            Focus::Canvas => self.on_canvas_key(key),
        }
    }

    fn handle_scroll_key(&mut self, key: KeyEvent) -> bool {
        let chat_visible =
            self.canvas_view == CanvasView::Chat && (self.focus == Focus::Canvas || self.is_wide());
        if !chat_visible {
            return false;
        }
        let page = self.chat_scroll.viewport_height.saturating_sub(2).max(1) as isize;
        let half = (page / 2).max(1);

        match (key.code, key.modifiers) {
            (KeyCode::PageUp, KeyModifiers::NONE) => {
                self.chat_scroll.scroll_lines(-page);
                true
            }
            (KeyCode::PageDown, KeyModifiers::NONE) => {
                self.chat_scroll.scroll_lines(page);
                true
            }
            (KeyCode::Char('u'), KeyModifiers::CONTROL) => {
                self.chat_scroll.scroll_lines(-half);
                true
            }
            (KeyCode::Char('d'), KeyModifiers::CONTROL) => {
                self.chat_scroll.scroll_lines(half);
                true
            }
            (KeyCode::Home, KeyModifiers::CONTROL) => {
                self.chat_scroll.jump_top();
                true
            }
            (KeyCode::End, KeyModifiers::CONTROL) => {
                self.chat_scroll.jump_bottom();
                true
            }
            _ => false,
        }
    }

    fn on_tree_key(&mut self, key: KeyEvent, now: Instant) {
        if key.modifiers != KeyModifiers::NONE && key.modifiers != KeyModifiers::SHIFT {
            return;
        }
        match key.code {
            KeyCode::Char('q') => {
                self.quit = true;
            }
            KeyCode::Char('[') => {
                self.set_canvas_view(CanvasView::Chat);
            }
            KeyCode::Char(']') => {
                self.set_canvas_view(CanvasView::File);
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.move_selection(-1, now);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.move_selection(1, now);
            }
            KeyCode::Home => {
                if !self.tree_rows.is_empty() && self.selected_index != 0 {
                    self.select_index(0, now);
                }
            }
            KeyCode::End => {
                if let Some(last) = self.last_selectable_index()
                    && self.selected_index != last
                {
                    self.select_index(last, now);
                }
            }
            KeyCode::Right | KeyCode::Char('l') => {
                self.tree_expand_or_enter(now);
            }
            KeyCode::Left | KeyCode::Char('h') => {
                self.tree_collapse_or_parent(now);
            }
            KeyCode::Enter => {
                self.canvas_follow_at = None;
                self.open_selected_in_canvas();
                self.focus = Focus::Canvas;
            }
            _ => {}
        }
    }

    fn on_canvas_key(&mut self, key: KeyEvent) {
        if !self.composer_active() {
            // Outside a text field: `[` / `]` switch views, j/k/arrows scroll.
            match (key.code, key.modifiers) {
                (KeyCode::Char('['), KeyModifiers::NONE) => self.set_canvas_view(CanvasView::Chat),
                (KeyCode::Char(']'), KeyModifiers::NONE) => self.set_canvas_view(CanvasView::File),
                (KeyCode::Up | KeyCode::Char('k'), KeyModifiers::NONE)
                    if self.canvas_view == CanvasView::Chat =>
                {
                    self.chat_scroll.scroll_lines(-1);
                }
                (KeyCode::Down | KeyCode::Char('j'), KeyModifiers::NONE)
                    if self.canvas_view == CanvasView::Chat =>
                {
                    self.chat_scroll.scroll_lines(1);
                }
                _ => {}
            }
            return;
        }

        // Active Chat composer editing.
        match (key.code, key.modifiers) {
            (KeyCode::Enter, KeyModifiers::NONE) => {
                self.submit_composer();
            }
            (KeyCode::Enter, m)
                if m.contains(KeyModifiers::SHIFT) || m.contains(KeyModifiers::ALT) =>
            {
                self.composer.insert_newline();
                self.sync_active_draft();
                self.clear_transient_notice();
            }
            (KeyCode::Char('j'), KeyModifiers::CONTROL) => {
                self.composer.insert_newline();
                self.sync_active_draft();
                self.clear_transient_notice();
            }
            (KeyCode::Up, KeyModifiers::NONE) => self.composer.vertical(false),
            (KeyCode::Down, KeyModifiers::NONE) => self.composer.vertical(true),
            (KeyCode::Left, KeyModifiers::NONE) => self.composer.left(),
            (KeyCode::Right, KeyModifiers::NONE) => self.composer.right(),
            (KeyCode::Home, KeyModifiers::NONE) => self.composer.home(),
            (KeyCode::End, KeyModifiers::NONE) => self.composer.end(),
            (KeyCode::Backspace, KeyModifiers::NONE) => {
                self.composer.backspace();
                self.sync_active_draft();
                self.clear_transient_notice();
            }
            (KeyCode::Delete, KeyModifiers::NONE) => {
                self.composer.delete();
                self.sync_active_draft();
                self.clear_transient_notice();
            }
            _ => {
                if self.composer.input(key) {
                    self.sync_active_draft();
                    self.clear_transient_notice();
                }
            }
        }
    }

    fn set_canvas_view(&mut self, view: CanvasView) {
        if view == CanvasView::File && self.canvas_target.kind == ResourceKind::Folder {
            // Folders have no File view.
            return;
        }
        if self.canvas_view != view {
            self.canvas_view = view;
            self.sync_views();
        }
    }

    fn default_view_for(kind: ResourceKind) -> CanvasView {
        // Clean seam: task 2 flips `ResourceKind::File` to `CanvasView::File`
        // once File view rendering lands.
        match kind {
            ResourceKind::Folder | ResourceKind::File => CanvasView::Chat,
        }
    }

    // ── Tree navigation & selection stability ────────────────────────────────

    fn last_selectable_index(&self) -> Option<usize> {
        self.tree_rows
            .iter()
            .rposition(|r| matches!(r, TreeRow::Node { .. }))
    }

    fn move_selection(&mut self, delta: isize, now: Instant) {
        if self.tree_rows.is_empty() {
            return;
        }
        let len = self.tree_rows.len();
        let mut idx = self.selected_index;
        loop {
            let next = idx as isize + delta;
            if next < 0 || next as usize >= len {
                return;
            }
            idx = next as usize;
            if matches!(self.tree_rows[idx], TreeRow::Node { .. }) {
                self.select_index(idx, now);
                return;
            }
        }
    }

    fn select_index(&mut self, idx: usize, now: Instant) {
        let Some(TreeRow::Node { id, path, .. }) = self.tree_rows.get(idx) else {
            return;
        };
        self.selected_index = idx;
        self.selected_path = path.clone();
        self.selected_id = id.clone();
        self.ensure_selected_visible();
        if self.is_wide() {
            self.canvas_follow_at = Some(now + CANVAS_FOLLOW_DELAY);
        }
        self.sync_views();
    }

    fn tree_expand_or_enter(&mut self, now: Instant) {
        let Some(TreeRow::Node {
            path,
            kind,
            expanded,
            ..
        }) = self.tree_rows.get(self.selected_index).cloned()
        else {
            return;
        };
        if kind != ResourceKind::Folder {
            return;
        }
        if !expanded {
            self.expanded.insert(path);
            self.rebuild_tree_and_preserve_selection();
            self.sync_views();
        } else if let Some(next) = self.tree_rows.get(self.selected_index + 1)
            && let TreeRow::Node {
                path: child_path, ..
            } = next
            && parent_path(child_path) == path
        {
            self.select_index(self.selected_index + 1, now);
        }
    }

    fn tree_collapse_or_parent(&mut self, now: Instant) {
        let Some(TreeRow::Node {
            path,
            kind,
            expanded,
            ..
        }) = self.tree_rows.get(self.selected_index).cloned()
        else {
            return;
        };
        if kind == ResourceKind::Folder && expanded {
            self.expanded.remove(&path);
            self.rebuild_tree_and_preserve_selection();
            self.sync_views();
        } else if path != "/" {
            let parent = parent_path(&path).to_owned();
            if let Some(pidx) = self
                .tree_rows
                .iter()
                .position(|r| r.path() == Some(&parent))
            {
                self.select_index(pidx, now);
            }
        }
    }

    pub fn ensure_selected_visible(&mut self) {
        let h = self.tree_viewport_height.max(1);
        if self.selected_index < self.tree_scroll {
            self.tree_scroll = self.selected_index;
        } else if self.selected_index >= self.tree_scroll + h {
            self.tree_scroll = self.selected_index + 1 - h;
        }
    }

    pub fn rebuild_tree_and_preserve_selection(&mut self) {
        let prev_rows = std::mem::take(&mut self.tree_rows);
        let prev_idx = self.selected_index;
        let prev_id = self.selected_id.clone();
        let prev_path = self.selected_path.clone();

        let new_rows = self.model.flatten_tree(&self.expanded);

        // 1. Follow by stable resource ID (handles moves across loaded folders).
        let found = prev_id
            .as_deref()
            .and_then(|id| new_rows.iter().position(|r| r.id() == Some(id)))
            // 2. Otherwise stay on the same path.
            .or_else(|| {
                new_rows
                    .iter()
                    .position(|r| r.path() == Some(prev_path.as_str()))
            })
            // 3. Otherwise pick nearest surviving neighbour from previous list.
            .or_else(|| {
                let mut candidates = Vec::new();
                for offset in 1..prev_rows.len() {
                    if prev_idx + offset < prev_rows.len() {
                        candidates.push(&prev_rows[prev_idx + offset]);
                    }
                    if let Some(back) = prev_idx.checked_sub(offset) {
                        candidates.push(&prev_rows[back]);
                    }
                }
                for cand in candidates {
                    if let Some(cid) = cand.id()
                        && let Some(pos) = new_rows.iter().position(|r| r.id() == Some(cid))
                    {
                        return Some(pos);
                    }
                    if let Some(cp) = cand.path()
                        && let Some(pos) = new_rows.iter().position(|r| r.path() == Some(cp))
                    {
                        return Some(pos);
                    }
                }
                None
            })
            // 4. Otherwise walk up to the nearest surviving parent (root `/` always survives).
            .or_else(|| {
                let mut cur = prev_path.as_str();
                while cur != "/" {
                    cur = parent_path(cur);
                    if let Some(pos) = new_rows.iter().position(|r| r.path() == Some(cur)) {
                        return Some(pos);
                    }
                }
                Some(0)
            })
            .unwrap_or(0);

        self.tree_rows = new_rows;
        self.selected_index = found.min(self.tree_rows.len().saturating_sub(1));
        if let Some(TreeRow::Node { id, path, .. }) = self.tree_rows.get(self.selected_index) {
            self.selected_id = id.clone();
            self.selected_path = path.clone();
        }
        self.ensure_selected_visible();

        // Keep canvas target's path/ID up to date if the open node moved or learned its ID.
        if let Some(cid) = self.canvas_target.id.clone() {
            if let Some(res) = self.model.find_resource_by_id(&cid) {
                self.canvas_target.path = res.path.clone();
                self.canvas_target.name = res.name().to_owned();
            }
        } else if let Some(res) = self.model.find_resource_by_path(&self.canvas_target.path) {
            self.canvas_target.id = Some(res.id.clone());
        }
    }

    pub fn open_selected_in_canvas(&mut self) -> bool {
        let Some(TreeRow::Node {
            id,
            path,
            name,
            kind,
            ..
        }) = self.tree_rows.get(self.selected_index).cloned()
        else {
            return false;
        };
        let same = self.canvas_target.path == path && self.canvas_target.id == id;
        if same {
            return false;
        }
        // Stash current node's draft.
        self.sync_active_draft();

        self.canvas_target = NodeTarget {
            path,
            id,
            kind,
            name,
        };
        self.canvas_view = Self::default_view_for(kind);

        // Restore destination node's draft.
        let key = self.canvas_target.draft_key();
        let draft_text = self
            .drafts
            .get(&key)
            .map(|d| d.text.clone())
            .unwrap_or_default();
        self.composer.set(&draft_text);

        // Switch chat view cleanly and reset scroll to bottom.
        let new_view_id = self.canvas_target.chat_view_id();
        if self.model.chat.view_id != new_view_id {
            self.model.chat.reset(new_view_id);
            self.chat_scroll.reset();
        }
        self.notice = None;
        self.sync_views();
        true
    }

    // ── Composer & sending ───────────────────────────────────────────────────

    fn sync_active_draft(&mut self) {
        let key = self.canvas_target.draft_key();
        if self.composer.text.is_empty() {
            if let Some(d) = self.drafts.get_mut(&key) {
                d.text.clear();
                if !d.sending {
                    d.pending_key = None;
                }
            }
        } else {
            let entry = self.drafts.entry(key).or_default();
            entry.text = self.composer.text.clone();
        }
    }

    fn clear_transient_notice(&mut self) {
        if !matches!(self.connection, ConnectionState::Fatal(_)) {
            self.notice = None;
        }
    }

    fn submit_composer(&mut self) {
        if !self.can_send() || self.composer.is_blank() {
            return;
        }
        let Some(ting_id) = self.active_ting.clone() else {
            return;
        };
        let raw = self.composer.text.clone();
        let (tldr, body) = split_tldr_body(&raw);
        if tldr.trim().is_empty() {
            self.notice = Some(Notice {
                text: "First line (TLDR) cannot be blank".to_owned(),
                is_error: true,
            });
            return;
        }
        let tldr_chars = tldr.chars().count();
        if tldr_chars > MAX_TLDR_CHARS {
            self.notice = Some(Notice {
                text: format!(
                    "First line exceeds 1,024 characters ({tldr_chars}). Keep it shorter or move detail to the body."
                ),
                is_error: true,
            });
            return;
        }

        let draft_key = self.canvas_target.draft_key();
        let entry = self.drafts.entry(draft_key.clone()).or_default();
        if entry.sending {
            return;
        }
        entry.text = raw.clone();
        // Reuse the idempotency key if retrying the exact same text.
        let idempotency_key = match &entry.pending_key {
            Some((prev, key)) if *prev == raw => key.clone(),
            _ => {
                let k = random_key();
                entry.pending_key = Some((raw.clone(), k.clone()));
                k
            }
        };
        entry.sending = true;

        // Target `/` by path; files and folders by stable resource ID when known.
        let to = if self.canvas_target.path == "/" {
            "/".to_owned()
        } else {
            self.canvas_target
                .id
                .clone()
                .unwrap_or_else(|| self.canvas_target.path.clone())
        };

        self.notice = Some(Notice {
            text: "Sending…".to_owned(),
            is_error: false,
        });
        self.outbound.push(NetCommand::SendMessage {
            ting_id,
            to,
            tldr,
            body,
            idempotency_key,
            draft_key,
            sent_text: raw,
        });
    }

    // ── Older message paging ─────────────────────────────────────────────────

    pub fn maybe_request_older_messages(&mut self) -> bool {
        if !self.chat_scroll.near_top
            || self.chat_scroll.follow_bottom
            || !self.model.chat.more_older
            || self.model.chat.loading_older
        {
            return false;
        }
        let Some(before) = self.model.chat.oldest_seq() else {
            return false;
        };
        let Some(ting_id) = self.active_ting.clone() else {
            return false;
        };
        self.model.chat.loading_older = true;
        let to = chat_to_filter(
            &self.canvas_target.path,
            self.canvas_target.kind,
            self.canvas_target.id.as_deref(),
        );
        self.outbound.push(NetCommand::LoadOlderMessages {
            ting_id,
            view_id: self.model.chat.view_id.clone(),
            to,
            before,
        });
        true
    }

    // ── Live view set computation ────────────────────────────────────────────

    pub fn compute_views(&self) -> BTreeMap<String, Value> {
        let mut views = BTreeMap::new();
        views.insert(
            VIEW_TINGS.to_owned(),
            json!({ "type": "tings", "filter": "live", "limit": 500 }),
        );

        let Some(ting_id) = &self.active_ting else {
            return views;
        };

        views.insert(
            VIEW_ACTORS.to_owned(),
            json!({ "type": "actors", "ting": ting_id, "filter": "all", "limit": 500 }),
        );
        views.insert(
            VIEW_WORKFLOWS.to_owned(),
            json!({ "type": "workflows", "ting": ting_id, "limit": 500 }),
        );
        views.insert(
            VIEW_ROOT.to_owned(),
            json!({
                "type": "resource",
                "ting": ting_id,
                "path": "/",
                "include": ["children", "workflow", "messages"]
            }),
        );

        // Keep at most 50 folder views, dropping expanded folders farthest from
        // the visible tree rows.
        for folder in self.active_folder_views() {
            views.insert(
                format!("{VIEW_FOLDER_PREFIX}{folder}"),
                json!({
                    "type": "resources",
                    "ting": ting_id,
                    "path": folder_children_pattern(&folder),
                    "include": ["children", "workflow", "messages"],
                    "limit": 500
                }),
            );
        }

        // Active Chat view.
        let chat_id = self.canvas_target.chat_view_id();
        let to = chat_to_filter(
            &self.canvas_target.path,
            self.canvas_target.kind,
            self.canvas_target.id.as_deref(),
        );
        views.insert(chat_id, messages_query(ting_id, to.as_deref(), None, 50));

        // Seam for File view: only request `content` while File view is shown.
        if self.canvas_view == CanvasView::File
            && self.canvas_target.kind == ResourceKind::File
            && let Some(rid) = &self.canvas_target.id
        {
            views.insert(
                format!("{VIEW_FILE_PREFIX}{rid}"),
                json!({
                    "type": "resource",
                    "ting": ting_id,
                    "id": rid,
                    "include": ["content", "workflow", "messages"]
                }),
            );
        }

        views
    }

    /// Select up to `MAX_FOLDER_VIEWS` (50) expanded folders closest to the
    /// visible tree viewport, always retaining `/` when expanded.
    fn active_folder_views(&self) -> Vec<String> {
        if self.expanded.len() <= MAX_FOLDER_VIEWS {
            return self.expanded.iter().cloned().collect();
        }
        let center = self.tree_scroll + self.tree_viewport_height / 2;
        let index_of: HashMap<&str, usize> = self
            .tree_rows
            .iter()
            .enumerate()
            .filter_map(|(i, r)| r.path().map(|p| (p, i)))
            .collect();

        let mut ranked: Vec<(usize, &String)> = self
            .expanded
            .iter()
            .filter(|p| p.as_str() != "/")
            .map(|p| {
                let dist = index_of
                    .get(p.as_str())
                    .map(|&idx| idx.abs_diff(center))
                    .unwrap_or(usize::MAX / 2);
                (dist, p)
            })
            .collect();
        ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));

        let mut out = Vec::with_capacity(MAX_FOLDER_VIEWS);
        if self.expanded.contains("/") {
            out.push("/".to_owned());
        }
        for (_, p) in ranked {
            if out.len() >= MAX_FOLDER_VIEWS {
                break;
            }
            out.push(p.clone());
        }
        out
    }

    pub fn sync_views(&mut self) {
        let views = self.compute_views();
        if views != self.last_views {
            self.last_views = views.clone();
            self.outbound.push(NetCommand::SetViews(views));
        }
    }

    pub fn status_hints(&self) -> String {
        if let ConnectionState::Fatal(ref msg) = self.connection {
            return format!("Stopped: {} · Ctrl+C quit", sanitize_inline(msg));
        }
        let mut parts = Vec::new();
        match self.focus {
            Focus::Tree => {
                if self.is_wide() {
                    parts.push("Tab canvas");
                } else {
                    parts.push("Tab / Enter open");
                }
                parts.push("↑↓ move");
                parts.push("←→ fold");
                parts.push("q quit");
            }
            Focus::Canvas => {
                parts.push("Esc tree");
                if self.composer_active() {
                    parts.push("Enter send");
                    parts.push("Ctrl+J newline");
                }
                parts.push("Ctrl+U/D scroll");
                if self.canvas_target.kind == ResourceKind::File {
                    parts.push("Shift+←→ view");
                }
            }
        }
        parts.join(" · ")
    }
}

/// Split composer text into `(tldr, Option<body>)` like a Git commit message:
/// first line is TLDR, remaining lines (stripping leading blank lines) are body.
pub fn split_tldr_body(raw: &str) -> (String, Option<String>) {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    match normalized.split_once('\n') {
        None => (normalized, None),
        Some((first, rest)) => {
            let trimmed = rest.trim_start_matches('\n');
            let body = (!trimmed.trim().is_empty()).then(|| trimmed.to_owned());
            (first.to_owned(), body)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn key_mod(code: KeyCode, m: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, m)
    }

    fn seed_tree(app: &mut App) {
        let batch = json!([
            {
                "view": "tings",
                "snapshot": [{"id": "t-61tyx", "slug": "release-review", "title": "Release review", "state": "live", "joined": true}],
                "more": false
            },
            {
                "view": "root",
                "snapshot": [{"id": "res-root", "path": "/", "kind": "folder", "messages": {"count": 1}}],
                "more": false
            },
            {
                "view": "folder:/",
                "snapshot": [
                    {"id": "res-readme", "path": "/README.md", "kind": "file", "messages": {"count": 0}},
                    {"id": "res-design", "path": "/design", "kind": "folder", "messages": {"count": 2}}
                ],
                "more": false
            }
        ]);
        app.apply_net_event(NetEvent::LiveBatch {
            generation: Some(1),
            ting: Some("t-61tyx".into()),
            changes: batch.as_array().unwrap().clone(),
            warnings: vec![],
        });
        app.drain_outbound();
    }

    #[test]
    fn tree_navigation_expand_collapse_and_debounce() {
        let mut app = App::new(false, Some("t-61tyx".into()));
        seed_tree(&mut app);
        let t0 = Instant::now();

        assert_eq!(app.selected_path, "/");
        app.on_key(key(KeyCode::Down), t0);
        assert_eq!(app.selected_path, "/design");
        // Wide mode debounces canvas switch by 150ms.
        assert_eq!(app.canvas_target.path, "/");
        assert!(app.canvas_follow_at.is_some());
        assert!(!app.tick(t0 + Duration::from_millis(100)));
        assert_eq!(app.canvas_target.path, "/");
        assert!(app.tick(t0 + Duration::from_millis(160)));
        assert_eq!(app.canvas_target.path, "/design");

        // Right expands /design
        app.on_key(key(KeyCode::Right), t0);
        assert!(app.expanded.contains("/design"));
        // Left collapses /design
        app.on_key(key(KeyCode::Left), t0);
        assert!(!app.expanded.contains("/design"));
        // Left again goes to parent `/`
        app.on_key(key(KeyCode::Left), t0);
        assert_eq!(app.selected_path, "/");
    }

    #[test]
    fn selection_follows_moved_node_and_falls_back_on_removal() {
        let mut app = App::new(false, Some("t-61tyx".into()));
        seed_tree(&mut app);
        let t0 = Instant::now();
        // Select /README.md (index 2: /, /design, /README.md)
        app.on_key(key(KeyCode::Down), t0);
        app.on_key(key(KeyCode::Down), t0);
        assert_eq!(app.selected_path, "/README.md");
        assert_eq!(app.selected_id.as_deref(), Some("res-readme"));

        // Expand /design and move res-readme into /design/README.md
        app.expanded.insert("/design".into());
        let move_batch = json!([
            {
                "view": "folder:/",
                "snapshot": [{"id": "res-design", "path": "/design", "kind": "folder"}],
                "more": false
            },
            {
                "view": "folder:/design",
                "snapshot": [{"id": "res-readme", "path": "/design/README.md", "kind": "file"}],
                "more": false
            }
        ]);
        app.apply_net_event(NetEvent::LiveBatch {
            generation: Some(2),
            ting: Some("t-61tyx".into()),
            changes: move_batch.as_array().unwrap().clone(),
            warnings: vec![],
        });
        assert_eq!(app.selected_path, "/design/README.md");
        assert_eq!(app.selected_id.as_deref(), Some("res-readme"));

        // Now remove /design/README.md -> falls back to parent /design
        let rm_batch = json!([
            {"view": "folder:/design", "snapshot": [], "more": false}
        ]);
        app.apply_net_event(NetEvent::LiveBatch {
            generation: Some(3),
            ting: Some("t-61tyx".into()),
            changes: rm_batch.as_array().unwrap().clone(),
            warnings: vec![],
        });
        assert_eq!(app.selected_path, "/design");
    }

    #[test]
    fn composer_send_validation_and_idempotency_retry_reuse() {
        let mut app = App::new(true, Some("t-61tyx".into()));
        app.apply_net_event(NetEvent::StatusChecked(IdentityCheck::Registered {
            actor_id: "iam-1".into(),
            name: "Simen".into(),
        }));
        seed_tree(&mut app);
        let t0 = Instant::now();
        app.on_key(key(KeyCode::Enter), t0);
        assert_eq!(app.focus, Focus::Canvas);

        // Overlong first line rejected, draft kept.
        app.composer.set(&"a".repeat(1025));
        app.on_key(key(KeyCode::Enter), t0);
        assert!(app.drain_outbound().is_empty());
        assert_eq!(app.composer.text.len(), 1025);
        assert!(app.notice.as_ref().is_some_and(|n| n.is_error));

        // Valid multiline send with paste (paste must NOT send).
        app.composer.clear();
        app.on_paste("First line\n\nBody text");
        assert!(app.drain_outbound().is_empty());

        app.on_key(key(KeyCode::Enter), t0);
        let cmds = app.drain_outbound();
        assert_eq!(cmds.len(), 1);
        let first_key = match &cmds[0] {
            NetCommand::SendMessage {
                tldr,
                body,
                idempotency_key,
                ..
            } => {
                assert_eq!(tldr, "First line");
                assert_eq!(body.as_deref(), Some("Body text"));
                idempotency_key.clone()
            }
            other => panic!("expected SendMessage, got {other:?}"),
        };

        // Failure keeps draft and reuses idempotency key on retry.
        app.apply_net_event(NetEvent::SendResult {
            draft_key: app.canvas_target.draft_key(),
            sent_text: "First line\n\nBody text".into(),
            result: Err("structure rejected".into()),
        });
        assert_eq!(app.composer.text, "First line\n\nBody text");
        assert!(app.notice.as_ref().is_some_and(|n| n.is_error));

        app.on_key(key(KeyCode::Enter), t0);
        let retry_cmds = app.drain_outbound();
        assert_eq!(retry_cmds.len(), 1);
        match &retry_cmds[0] {
            NetCommand::SendMessage {
                idempotency_key, ..
            } => assert_eq!(idempotency_key, &first_key),
            other => panic!("expected retry SendMessage, got {other:?}"),
        }

        // Success clears draft.
        app.apply_net_event(NetEvent::SendResult {
            draft_key: app.canvas_target.draft_key(),
            sent_text: "First line\n\nBody text".into(),
            result: Ok(()),
        });
        assert!(app.composer.text.is_empty());
    }

    #[test]
    fn folder_views_capped_at_50() {
        let mut app = App::new(false, Some("t-61tyx".into()));
        for i in 0..70 {
            app.expanded.insert(format!("/dir-{i:03}"));
        }
        let views = app.compute_views();
        let folder_count = views
            .keys()
            .filter(|k| k.starts_with(VIEW_FOLDER_PREFIX))
            .count();
        assert_eq!(folder_count, MAX_FOLDER_VIEWS);
        assert!(views.contains_key("folder:/"));
        assert!(views.len() <= 64);
    }

    #[test]
    fn folders_reject_file_view_and_files_allow_view_switch() {
        let mut app = App::new(false, Some("t-61tyx".into()));
        seed_tree(&mut app);
        let t0 = Instant::now();

        // On `/` (folder), Shift+Right does not switch to File view.
        app.on_key(key_mod(KeyCode::Right, KeyModifiers::SHIFT), t0);
        assert_eq!(app.canvas_view, CanvasView::Chat);

        // Open `/README.md` (file), Shift+Right switches to File, Shift+Left back to Chat.
        app.on_key(key(KeyCode::Down), t0);
        app.on_key(key(KeyCode::Down), t0);
        app.on_key(key(KeyCode::Enter), t0);
        assert_eq!(app.canvas_target.path, "/README.md");
        app.on_key(key_mod(KeyCode::Right, KeyModifiers::SHIFT), t0);
        assert_eq!(app.canvas_view, CanvasView::File);
        app.on_key(key_mod(KeyCode::Left, KeyModifiers::SHIFT), t0);
        assert_eq!(app.canvas_view, CanvasView::Chat);
    }

    #[test]
    fn ctrl_j_and_shift_enter_insert_newline_without_sending() {
        let mut app = App::new(true, Some("t-61tyx".into()));
        app.apply_net_event(NetEvent::StatusChecked(IdentityCheck::Registered {
            actor_id: "iam-1".into(),
            name: "Simen".into(),
        }));
        seed_tree(&mut app);
        let t0 = Instant::now();
        app.on_key(key(KeyCode::Enter), t0);

        app.composer.insert("line1");
        app.on_key(key_mod(KeyCode::Char('j'), KeyModifiers::CONTROL), t0);
        app.composer.insert("line2");
        app.on_key(key_mod(KeyCode::Enter, KeyModifiers::SHIFT), t0);
        app.composer.insert("line3");
        assert_eq!(app.composer.text, "line1\nline2\nline3");
        assert!(app.drain_outbound().is_empty());
    }
}
