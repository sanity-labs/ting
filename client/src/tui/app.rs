//! TUI application state: selection, focus, drafts, scroll anchors and key
//! handling. Pure state transitions — no terminal I/O or drawing.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use serde_json::{Value, json};

use crate::tui::composer::Composer;
use crate::tui::model::{
    Model, NameEntry, ResourceKind, SearchHit, TingRow, TreeRow, VIEW_ACTORS, VIEW_CHAT_PREFIX,
    VIEW_FILE_PREFIX, VIEW_FOLDER_PREFIX, VIEW_ROOT, VIEW_TINGS, VIEW_WORKFLOWS, chat_to_filter,
    folder_children_pattern, messages_query, parent_path,
};
use crate::tui::net::{IdentityCheck, LeaseStatus, NetCommand, NetEvent, random_key};
use crate::tui::overlays::{
    FileScroll, Overlay, QuickOpenState, RegisterField, RegisterForm, SEARCH_DEBOUNCE,
    TingPickerState, UiLayout, rect_contains,
};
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorStop {
    Name,
    Chat,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorDir {
    Up,
    Down,
    Left,
    Right,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IdentityMode {
    Anonymous,
    Checking,
    Registered { actor_id: String, name: String },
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
        if self.path == "/" {
            "/".to_owned()
        } else {
            self.id.clone().unwrap_or_else(|| self.path.clone())
        }
    }

    pub fn chat_view_id(&self) -> String {
        self.chat_view_id_for_scope(false)
    }

    pub fn chat_view_id_for_scope(&self, include_below: bool) -> String {
        let suffix = if include_below { ":below" } else { ":self" };
        if self.path == "/" {
            format!("{VIEW_CHAT_PREFIX}root{suffix}")
        } else if self.kind == ResourceKind::File
            && let Some(id) = &self.id
        {
            format!("{VIEW_CHAT_PREFIX}{id}")
        } else {
            format!("{VIEW_CHAT_PREFIX}dir:{}{suffix}", self.path)
        }
    }

    pub fn file_view_id(&self) -> String {
        let key = self.id.as_deref().unwrap_or(&self.path);
        format!("{VIEW_FILE_PREFIX}{key}")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollJump {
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

    pub fn jump_bottom(&mut self) {
        self.follow_bottom = true;
        self.anchor = None;
        self.pending_delta = 0;
        self.jump = Some(ScrollJump::Bottom);
        self.has_new_below = false;
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recipient {
    pub actor_id: String,
    pub display_name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MentionPicker {
    pub trigger_start: usize,
    pub filter: String,
    pub selected: usize,
}

#[derive(Clone, Debug, Default)]
pub struct Draft {
    pub text: String,
    pub recipients: Vec<Recipient>,
    /// `(text_that_was_sent, to_list, idempotency_key)` so retries of identical
    /// text and recipients reuse the same idempotency key.
    pub pending_key: Option<(String, Vec<String>, String)>,
    pub sending: bool,
}

const CACHE_TTL: Duration = Duration::from_secs(30 * 60);
const CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;
const LOADING_DELAY: Duration = Duration::from_secs(1);
const NOTICE_TTL: Duration = Duration::from_secs(4);

#[derive(Clone, Debug)]
struct CachedChat {
    chat: crate::tui::model::ChatState,
    scroll: ChatScroll,
    last_viewed: Instant,
    approx_bytes: usize,
}

#[derive(Clone, Debug)]
struct CachedFile {
    file: crate::tui::model::FileState,
    scroll: FileScroll,
    last_viewed: Instant,
    approx_bytes: usize,
}

fn approx_chat_bytes(chat: &crate::tui::model::ChatState) -> usize {
    let mut bytes = 256usize;
    for m in &chat.messages {
        bytes += m.tldr.len()
            + m.body.as_deref().map_or(0, str::len)
            + m.sender.len()
            + m.sender_name.as_deref().map_or(0, str::len)
            + 96;
    }
    bytes
}

fn approx_file_bytes(file: &crate::tui::model::FileState) -> usize {
    let mut bytes = 256usize;
    if let Some(res) = &file.resource {
        bytes += res.path.len() + res.id.len() + res.content.as_deref().map_or(0, str::len) + 128;
    }
    bytes
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub text: String,
    pub is_error: bool,
    pub expires_at: Option<Instant>,
}

pub struct App {
    pub quit: bool,
    pub terminal_size: (u16, u16),

    pub has_identity: bool,
    pub identity: IdentityMode,
    pub connection: ConnectionState,
    pub lease: Option<LeaseStatus>,

    pub requested_ting: Option<String>,
    pub active_ting: Option<String>,
    pub joined_tings: BTreeSet<String>,
    pub joining_tings: BTreeSet<String>,

    pub model: Model,

    pub expanded: BTreeSet<String>,
    pub tree_rows: Vec<TreeRow>,
    pub selected_index: usize,
    pub selected_path: String,
    pub selected_id: Option<String>,
    pub tree_scroll: usize,
    pub tree_viewport_height: usize,

    pub focus: Focus,
    pub header_selected: bool,
    pub cursor_stop: CursorStop,
    pub pending_first_chat_in: Option<String>,
    pub canvas_target: NodeTarget,
    pub canvas_view: CanvasView,
    pub canvas_follow_at: Option<Instant>,
    pub chat_scroll: ChatScroll,
    pub file_scroll: FileScroll,
    chat_cache: HashMap<(String, String), CachedChat>,
    file_cache: HashMap<(String, String), CachedFile>,
    pub chat_loading_since: Option<Instant>,
    pub file_loading_since: Option<Instant>,
    pub chat_loading_shown: bool,
    pub file_loading_shown: bool,
    chat_refresh_nonce: u64,

    pub composer: Composer,
    pub active_recipients: Vec<Recipient>,
    pub mention_picker: Option<MentionPicker>,
    pub dismissed_mention_start: Option<usize>,
    pub drafts: HashMap<(String, String), Draft>,
    pub notice: Option<Notice>,
    pub overlay: Option<Overlay>,
    pub layout: UiLayout,

    pub names_index: Vec<NameEntry>,
    names_pending: Vec<NameEntry>,
    pub names_loading: bool,
    pub names_error: Option<String>,
    names_ting: Option<String>,
    names_generation: u64,
    next_search_seq: u64,
    pending_select: Option<(String, String)>,

    pub outbound: Vec<NetCommand>,
    last_views: BTreeMap<String, Value>,
    view_opened_gen: HashMap<String, u64>,
    views_generation: u64,
    view_retry_at: Option<Instant>,
    transient_closed_views: Vec<String>,
    older_retry_at: Option<Instant>,
}

impl App {
    pub fn new(has_identity: bool, requested_ting: Option<String>) -> Self {
        let composer = Composer::default();
        let mut expanded = BTreeSet::new();
        expanded.insert("/".to_owned());

        let mut app = Self {
            quit: false,
            terminal_size: (120, 40),
            has_identity,
            identity: if has_identity {
                IdentityMode::Checking
            } else {
                IdentityMode::Anonymous
            },
            connection: ConnectionState::Connecting,
            lease: None,
            requested_ting: requested_ting
                .map(|s| sanitize_inline(s.trim()))
                .filter(|s| !s.is_empty()),
            active_ting: None,
            joined_tings: BTreeSet::new(),
            joining_tings: BTreeSet::new(),
            model: Model::default(),
            expanded,
            tree_rows: Vec::new(),
            selected_index: 0,
            selected_path: "/".to_owned(),
            selected_id: None,
            tree_scroll: 0,
            tree_viewport_height: 20,
            focus: Focus::Tree,
            header_selected: false,
            cursor_stop: CursorStop::Name,
            pending_first_chat_in: None,
            canvas_target: NodeTarget::root(),
            canvas_view: CanvasView::Chat,
            canvas_follow_at: None,
            chat_scroll: ChatScroll::default(),
            file_scroll: FileScroll::default(),
            chat_cache: HashMap::new(),
            file_cache: HashMap::new(),
            chat_loading_since: None,
            file_loading_since: None,
            chat_loading_shown: false,
            file_loading_shown: false,
            chat_refresh_nonce: 0,
            composer,
            active_recipients: Vec::new(),
            mention_picker: None,
            dismissed_mention_start: None,
            drafts: HashMap::new(),
            notice: None,
            overlay: None,
            layout: UiLayout::default(),
            names_index: Vec::new(),
            names_pending: Vec::new(),
            names_loading: false,
            names_error: None,
            names_ting: None,
            names_generation: 0,
            next_search_seq: 0,
            pending_select: None,
            outbound: Vec::new(),
            last_views: BTreeMap::new(),
            view_opened_gen: HashMap::new(),
            views_generation: 0,
            view_retry_at: None,
            transient_closed_views: Vec::new(),
            older_retry_at: None,
        };
        app.tree_rows = app.model.flatten_tree(&app.expanded);
        app.model.chat.reset(app.canvas_target.chat_view_id());
        if has_identity {
            // Check identity before opening a ting so an unregistered identity
            // sees the registration form first.
            app.outbound.push(NetCommand::CheckStatus);
        } else {
            // Always load `tings` first so a requested slug is resolved to its
            // canonical ID before opening ting-scoped views.
            app.sync_views();
        }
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

    pub fn active_notice(&self) -> Option<(&str, bool)> {
        if let Some(ref n) = self.notice {
            return Some((&n.text, n.is_error));
        }
        [
            self.model.tings_error.as_deref(),
            self.model.root_error.as_deref(),
            self.model.actors_error.as_deref(),
            self.model.workflows_error.as_deref(),
        ]
        .into_iter()
        .flatten()
        .next()
        .map(|msg| (msg, true))
    }

    pub fn drain_outbound(&mut self) -> Vec<NetCommand> {
        std::mem::take(&mut self.outbound)
    }

    /// Periodic tick: fires the 150 ms canvas follow debounce in wide mode,
    /// fires Quick open's 200 ms search debounce, and triggers older-message
    /// paging when scrolled near the top.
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
        if let Some(Overlay::QuickOpen(ref mut state)) = self.overlay
            && let Some(deadline) = state.search_debounce_at
            && now >= deadline
        {
            state.search_debounce_at = None;
            let text = state.query.clone();
            if text.trim().is_empty() {
                state.search_hits.clear();
                state.search_error = None;
                state.search_loading = false;
            } else if let Some(ting_id) = self.active_ting.clone() {
                self.next_search_seq = self.next_search_seq.wrapping_add(1);
                state.search_seq = self.next_search_seq;
                state.search_loading = true;
                state.search_error = None;
                let seq = state.search_seq;
                self.outbound
                    .push(NetCommand::Search { ting_id, text, seq });
            }
            changed = true;
        }
        if let Some(deadline) = self.view_retry_at
            && now >= deadline
        {
            self.view_retry_at = None;
            for view_id in self.transient_closed_views.drain(..) {
                self.last_views.remove(&view_id);
            }
            self.sync_views();
            changed = true;
        }
        if let Some(deadline) = self.older_retry_at
            && now >= deadline
        {
            self.older_retry_at = None;
        }
        if let Some(ref notice) = self.notice
            && let Some(exp) = notice.expires_at
            && now >= exp
        {
            self.notice = None;
            changed = true;
        }
        if self.active_ting.is_some()
            && !self.chat_loading_shown
            && let Some(since) = self.chat_loading_since
            && !self.model.chat.loaded
            && self.model.chat.error.is_none()
            && now >= since + LOADING_DELAY
        {
            self.chat_loading_shown = true;
            changed = true;
        }
        if self.active_ting.is_some()
            && !self.file_loading_shown
            && let Some(since) = self.file_loading_since
            && !self.model.file.loaded
            && self.model.file.error.is_none()
            && now >= since + LOADING_DELAY
        {
            self.file_loading_shown = true;
            changed = true;
        }
        if self.maybe_request_older_messages() {
            changed = true;
        }
        changed
    }

    pub fn next_timer_deadline(&self) -> Option<Instant> {
        let search_at = match &self.overlay {
            Some(Overlay::QuickOpen(s)) => s.search_debounce_at,
            _ => None,
        };
        let notice_at = self.notice.as_ref().and_then(|n| n.expires_at);
        let chat_load_at = if self.active_ting.is_some()
            && !self.chat_loading_shown
            && !self.model.chat.loaded
            && self.model.chat.error.is_none()
        {
            self.chat_loading_since.map(|t| t + LOADING_DELAY)
        } else {
            None
        };
        let file_load_at = if self.active_ting.is_some()
            && !self.file_loading_shown
            && self.canvas_view == CanvasView::File
            && !self.model.file.loaded
            && self.model.file.error.is_none()
        {
            self.file_loading_since.map(|t| t + LOADING_DELAY)
        } else {
            None
        };
        [
            self.canvas_follow_at,
            search_at,
            self.view_retry_at,
            notice_at,
            chat_load_at,
            file_load_at,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub fn show_chat_loading(&self, now: Instant) -> bool {
        !self.model.chat.loaded
            && self.model.chat.error.is_none()
            && self
                .chat_loading_since
                .is_some_and(|t| now.saturating_duration_since(t) >= LOADING_DELAY)
    }

    pub fn show_file_loading(&self, now: Instant) -> bool {
        !self.model.file.loaded
            && self.model.file.error.is_none()
            && self
                .file_loading_since
                .is_some_and(|t| now.saturating_duration_since(t) >= LOADING_DELAY)
    }

    // ── Network events ───────────────────────────────────────────────────────

    pub fn apply_net_event(&mut self, event: NetEvent) {
        match event {
            NetEvent::StatusChecked(check) => match check {
                IdentityCheck::Anonymous => {
                    self.identity = IdentityMode::Anonymous;
                    self.resolve_active_ting();
                    self.sync_views();
                }
                IdentityCheck::Registered { actor_id, name } => {
                    self.identity = IdentityMode::Registered { actor_id, name };
                    self.outbound.push(NetCommand::StartLease);
                    self.resolve_active_ting();
                    self.sync_views();
                }
                IdentityCheck::Unregistered => {
                    self.identity = IdentityMode::Unregistered;
                    // Ask to register before opening a ting. Esc continues read-only.
                    self.overlay = Some(Overlay::Register(RegisterForm::default()));
                }
                IdentityCheck::Fatal(msg) => {
                    self.connection = ConnectionState::Fatal(msg.clone());
                    self.notice = Some(Notice {
                        text: msg,
                        is_error: true,
                        expires_at: None,
                    });
                }
                IdentityCheck::Error(msg) => {
                    self.notice = Some(Notice {
                        text: msg,
                        is_error: true,
                        expires_at: None,
                    });
                    // Kick off live socket so reconnect loop runs; LiveConnected will re-check status.
                    self.sync_views();
                }
            },
            NetEvent::IamRegistered(res) => match res {
                Ok((actor_id, name)) => {
                    self.overlay = None;
                    self.identity = IdentityMode::Registered { actor_id, name };
                    self.outbound.push(NetCommand::ReloadIdentityLive);
                    self.outbound.push(NetCommand::StartLease);
                    if self.active_ting.is_none()
                        && let Some(sel) = self.requested_ting.clone()
                    {
                        self.active_ting = Some(sel);
                    }
                    self.resolve_active_ting();
                    self.sync_views();
                }
                Err(err) => {
                    if let Some(Overlay::Register(ref mut form)) = self.overlay {
                        form.submitting = false;
                        form.error = Some(err);
                    } else {
                        self.notice = Some(Notice {
                            text: format!("Registration failed: {err}"),
                            is_error: true,
                            expires_at: None,
                        });
                    }
                }
            },
            NetEvent::LiveConnected => {
                if !matches!(self.connection, ConnectionState::Fatal(_)) {
                    self.connection = ConnectionState::Live;
                }
                if self.identity == IdentityMode::Checking {
                    self.outbound.push(NetCommand::CheckStatus);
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
                    expires_at: None,
                });
            }
            NetEvent::LiveBatch {
                generation,
                ting,
                changes,
                warnings,
            } => {
                if let Some(ref t) = ting
                    && self.active_ting.as_deref() != Some(t.as_str())
                {
                    return;
                }
                if !matches!(self.connection, ConnectionState::Fatal(_)) {
                    self.connection = ConnectionState::Live;
                }
                for w in warnings {
                    self.notice = Some(Notice {
                        text: format!("Warning: {w}"),
                        is_error: false,
                        expires_at: Some(Instant::now() + NOTICE_TTL),
                    });
                }
                // Decide per view: the server keeps unchanged views open across
                // a `replace` and sends each change once, so only drop changes
                // older than the generation at which that specific view was
                // last opened or its query changed.
                let filtered: Vec<Value> = changes
                    .into_iter()
                    .filter(|c| {
                        let Some(view) = c["view"].as_str() else {
                            return false;
                        };
                        let Some(g) = generation else {
                            return true;
                        };
                        match self.view_opened_gen.get(view) {
                            Some(&opened) => g >= opened,
                            None => view == VIEW_TINGS,
                        }
                    })
                    .collect();
                // Invalidate cached chats/files for any deleted resources or closed views.
                if let Some(tid) = self.active_ting.clone() {
                    for change in &filtered {
                        if let Some(removed) = change.get("remove").and_then(|v| v.as_array()) {
                            for item in removed {
                                if let Some(rid) = item.as_str() {
                                    let path = self
                                        .model
                                        .find_resource_by_id(rid)
                                        .map(|r| r.path.clone())
                                        .unwrap_or_default();
                                    self.invalidate_node_cache(&tid, rid, &path);
                                }
                            }
                        }
                        if let Some(closed) = change.get("closed").and_then(|v| v.as_str())
                            && let Some(view_id) = change.get("view").and_then(|v| v.as_str())
                        {
                            self.chat_cache.remove(&(tid.clone(), view_id.to_owned()));
                            self.file_cache.remove(&(tid.clone(), view_id.to_owned()));
                            if closed == "forbidden" || closed == "unauthorized" {
                                self.invalidate_ting_cache(&tid);
                            }
                        }
                    }
                }
                let active_chat_id = self.live_chat_view_id();
                let effect = self.model.apply_changes(&filtered, &active_chat_id);
                if self.model.chat.loaded {
                    self.chat_loading_since = None;
                    self.chat_loading_shown = false;
                }
                if self.model.file.loaded {
                    self.file_loading_since = None;
                    self.file_loading_shown = false;
                }
                if !effect.transient_closed_views.is_empty() {
                    self.transient_closed_views
                        .extend(effect.transient_closed_views);
                    if self.view_retry_at.is_none() {
                        self.view_retry_at = Some(Instant::now() + Duration::from_secs(2));
                    }
                }
                if effect.tings_changed {
                    self.resolve_active_ting();
                }
                if effect.tree_changed {
                    self.rebuild_tree_and_preserve_selection();
                    self.reconcile_closed_folder_chats();
                    if let Some(folder_path) = self.pending_first_chat_in.clone()
                        && self.model.folders.contains_key(&folder_path)
                    {
                        self.pending_first_chat_in = None;
                        if self.cursor_stop == CursorStop::Chat
                            && self.selected_path == folder_path
                            && let Some(TreeRow::Node { depth, .. }) =
                                self.tree_rows.get(self.selected_index)
                            && let Some(child_idx) =
                                self.first_chat_descendant(self.selected_index, *depth)
                        {
                            self.select_index(child_idx, Instant::now());
                            self.canvas_follow_at = None;
                            self.open_selected_in_canvas();
                        }
                    }
                }
                if effect.chat_appended > 0 && !self.chat_scroll.follow_bottom {
                    self.chat_scroll.has_new_below = true;
                }
                if effect.chat_snapshot {
                    if self.chat_scroll.follow_bottom {
                        self.chat_scroll.has_new_below = false;
                    }
                    if self.canvas_target.kind == ResourceKind::Folder
                        && self.canvas_target.path != "/"
                        && self.current_chat_include_below()
                        && let Some(row) =
                            self.model.find_resource_by_path(&self.canvas_target.path)
                    {
                        self.model.chat.subtree_sig = row.messages.subtree_sig.clone();
                    }
                    if !self.chat_scroll.follow_bottom
                        && self.model.chat.more_older
                        && let Some((anchor_seq, _)) = self.chat_scroll.anchor
                        && self
                            .model
                            .chat
                            .oldest_seq()
                            .is_some_and(|old| anchor_seq < old)
                    {
                        self.maybe_request_older_messages();
                    }
                }
                self.sync_views();
            }
            NetEvent::LiveTopError { message, .. } => {
                self.notice = Some(Notice {
                    text: message,
                    is_error: true,
                    expires_at: None,
                });
            }
            NetEvent::JoinedTing { ting_id, result } => {
                self.joining_tings.remove(&ting_id);
                match result {
                    Ok(()) => {
                        self.joined_tings.insert(ting_id);
                        self.sync_views();
                    }
                    Err(err) => {
                        self.joined_tings.remove(&ting_id);
                        self.notice = Some(Notice {
                            text: format!("Join failed: {err}"),
                            is_error: true,
                            expires_at: None,
                        });
                    }
                }
            }
            NetEvent::SendResult {
                ting_id,
                draft_key,
                sent_text,
                result,
            } => {
                let full_key = (ting_id.clone(), draft_key.clone());
                let is_current = self.active_ting.as_deref() == Some(ting_id.as_str())
                    && self.canvas_target.draft_key() == draft_key;
                match result {
                    Ok(()) => {
                        if is_current {
                            if self.composer.text == sent_text {
                                self.composer.clear();
                                self.active_recipients.clear();
                                self.mention_picker = None;
                                self.dismissed_mention_start = None;
                            }
                            self.drafts.remove(&full_key);
                            self.chat_scroll.jump_bottom();
                        } else if let Some(d) = self.drafts.get_mut(&full_key) {
                            d.sending = false;
                            d.pending_key = None;
                            if d.text == sent_text {
                                d.text.clear();
                                d.recipients.clear();
                            }
                        }
                        if self
                            .notice
                            .as_ref()
                            .is_some_and(|n| n.text.starts_with("Send"))
                        {
                            self.notice = None;
                        }
                    }
                    Err(reason) => {
                        // Keep the draft and its idempotency key so retrying reuses it.
                        let closed_names: Vec<String> = self
                            .drafts
                            .get(&full_key)
                            .map(|d| {
                                d.recipients
                                    .iter()
                                    .filter(|m| {
                                        reason.contains(&m.actor_id)
                                            || self
                                                .model
                                                .actors
                                                .get(&m.actor_id)
                                                .is_some_and(|a| a.closed_ms.is_some())
                                    })
                                    .map(|m| m.display_name.clone())
                                    .collect()
                            })
                            .unwrap_or_default();
                        if let Some(d) = self.drafts.get_mut(&full_key) {
                            d.sending = false;
                        }
                        let text = if !closed_names.is_empty() {
                            format!(
                                "Send failed ({} closed/unavailable): {reason}",
                                closed_names.join(", ")
                            )
                        } else {
                            format!("Send failed: {reason}")
                        };
                        self.notice = Some(Notice {
                            text,
                            is_error: true,
                            expires_at: None,
                        });
                    }
                }
            }
            NetEvent::OlderMessages {
                ting_id,
                view_id,
                before,
                result,
            } => {
                if self.active_ting.as_deref() != Some(ting_id.as_str())
                    || self.model.chat.view_id != view_id
                {
                    return;
                }
                self.model.chat.loading_older = false;
                match result {
                    Ok((items, more)) => {
                        if self.model.chat.oldest_seq() != Some(before) {
                            // A newer snapshot replaced the chat while this page was in flight.
                            return;
                        }
                        self.older_retry_at = None;
                        let parsed = items
                            .iter()
                            .filter_map(crate::tui::model::MessageRow::parse)
                            .collect();
                        self.model.chat.merge_rows(parsed);
                        self.model.chat.more_older = more;
                    }
                    Err(err) => {
                        self.older_retry_at = Some(Instant::now() + Duration::from_secs(5));
                        self.notice = Some(Notice {
                            text: format!("Older messages: {err}"),
                            is_error: true,
                            expires_at: None,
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
                        expires_at: None,
                    });
                }
                self.lease = Some(status);
            }
            NetEvent::NamesPage {
                ting_id,
                generation,
                items,
                done,
                error,
            } => {
                if generation != self.names_generation
                    || self.active_ting.as_deref() != Some(ting_id.as_str())
                {
                    return;
                }
                let mut seen: BTreeSet<String> =
                    self.names_pending.iter().map(|e| e.path.clone()).collect();
                for item in &items {
                    if let Some(entry) = NameEntry::parse(item)
                        && seen.insert(entry.path.clone())
                    {
                        self.names_pending.push(entry);
                    }
                }
                if done && (!self.names_pending.is_empty() || error.is_none()) {
                    self.names_index = std::mem::take(&mut self.names_pending);
                } else if self.names_index.is_empty() {
                    self.names_index = self.names_pending.clone();
                }
                self.names_loading = !done;
                self.names_error = error;
                if let Some(Overlay::QuickOpen(ref mut state)) = self.overlay {
                    state.clamp_selection(&self.names_index);
                }
            }
            NetEvent::SearchResult { seq, result } => {
                let Some(Overlay::QuickOpen(ref mut state)) = self.overlay else {
                    return;
                };
                if state.search_seq != seq {
                    // Drop responses for superseded input.
                    return;
                }
                state.search_loading = false;
                match result {
                    Ok(items) => {
                        state.search_hits = items.iter().filter_map(SearchHit::parse).collect();
                        state.search_error = None;
                    }
                    Err(err) => {
                        state.search_hits.clear();
                        state.search_error = Some(err);
                    }
                }
                state.clamp_selection(&self.names_index);
            }
            NetEvent::ServerWarning(w) => {
                self.notice = Some(Notice {
                    text: format!("Warning: {w}"),
                    is_error: false,
                    expires_at: Some(Instant::now() + NOTICE_TTL),
                });
            }
        }
    }

    fn resolve_active_ting(&mut self) {
        if self.identity == IdentityMode::Checking
            || matches!(self.overlay, Some(Overlay::Register(_)))
            || !self.model.tings_loaded
        {
            return;
        }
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
        if let Some(req) = self.requested_ting.take() {
            if let Some(row) = self.model.tings.iter().find(|t| t.matches_selector(&req)) {
                self.active_ting = Some(row.id.clone());
                self.load_active_draft();
                self.maybe_join_active_ting();
            } else {
                self.notice = Some(Notice {
                    text: format!("Unknown ting: {req}"),
                    is_error: true,
                    expires_at: None,
                });
                if self.overlay.is_none() {
                    self.overlay = Some(Overlay::TingPicker(TingPickerState { selected: 0 }));
                }
            }
            return;
        }
        // No explicit ting yet: open the sole ting if there is just one, or
        // show the picker when multiple live tings exist.
        if self.model.tings.len() == 1 {
            self.active_ting = Some(self.model.tings[0].id.clone());
            self.load_active_draft();
            self.maybe_join_active_ting();
        } else if self.model.tings.len() > 1 && self.overlay.is_none() {
            self.overlay = Some(Overlay::TingPicker(TingPickerState { selected: 0 }));
        }
    }

    pub fn switch_ting(&mut self, ting_id: String) {
        let same = self.active_ting.as_deref() == Some(ting_id.as_str());
        self.overlay = None;
        if same {
            // Allow retrying a failed join by picking the same ting again.
            self.maybe_join_active_ting();
            self.sync_views();
            return;
        }
        // Preserve any draft and loaded views in the outgoing ting.
        self.sync_active_draft();
        let now = Instant::now();
        self.stash_current_views(now);
        self.prune_caches(now);

        self.model.clear_ting_data();
        self.active_ting = Some(ting_id);
        self.expanded.clear();
        self.expanded.insert("/".to_owned());
        self.selected_index = 0;
        self.selected_path = "/".to_owned();
        self.selected_id = None;
        self.tree_scroll = 0;
        self.focus = Focus::Tree;
        self.header_selected = false;
        self.canvas_target = NodeTarget::root();
        self.canvas_view = CanvasView::Chat;
        self.canvas_follow_at = None;
        self.file_scroll.reset();
        self.model.file.reset(self.canvas_target.file_view_id());
        self.file_loading_since = None;
        let root_chat_id = self.current_chat_view_id();
        if let Some(tid) = self.active_ting.as_ref()
            && let Some(c) = self
                .chat_cache
                .get_mut(&(tid.clone(), root_chat_id.clone()))
            && now.saturating_duration_since(c.last_viewed) < CACHE_TTL
        {
            c.last_viewed = now;
            self.model.chat = c.chat.clone();
            self.chat_scroll = c.scroll.clone();
            self.chat_loading_since = None;
        } else {
            self.chat_scroll.reset();
            self.model.chat.reset(root_chat_id);
            self.chat_loading_since = Some(now);
            self.chat_loading_shown = false;
        }
        self.load_active_draft();
        self.names_index.clear();
        self.names_pending.clear();
        self.names_loading = false;
        self.names_error = None;
        self.names_ting = None;
        self.pending_select = None;
        self.notice = None;
        self.view_retry_at = None;
        self.transient_closed_views.clear();
        self.older_retry_at = None;
        self.tree_rows = self.model.flatten_tree(&self.expanded);
        self.maybe_join_active_ting();
        self.sync_views();
    }

    fn maybe_join_active_ting(&mut self) {
        if !matches!(self.identity, IdentityMode::Registered { .. }) {
            return;
        }
        let Some(ting_id) = self.active_ting.clone() else {
            return;
        };
        if self.joined_tings.contains(&ting_id) {
            return;
        }
        if self
            .active_ting_row()
            .is_some_and(|t| t.joined == Some(true))
        {
            self.joined_tings.insert(ting_id);
            return;
        }
        if self.joining_tings.insert(ting_id.clone()) {
            self.outbound.push(NetCommand::JoinTing { ting_id });
        }
    }

    // ── Input handling ───────────────────────────────────────────────────────

    pub fn on_resize(&mut self, w: u16, h: u16) {
        self.terminal_size = (w, h);
    }

    pub fn on_paste(&mut self, text: &str, now: Instant) {
        if self.is_too_small() {
            return;
        }
        if let Some(ref mut overlay) = self.overlay {
            match overlay {
                Overlay::QuickOpen(state) => {
                    state.insert_str(text);
                    state.selected = 0;
                    state.clamp_selection(&self.names_index);
                    Self::schedule_quick_open_search(state, now);
                }
                Overlay::Register(form) if !form.submitting => {
                    let clean: String = text.chars().filter(|c| !c.is_control()).collect();
                    form.active_mut().push_str(&clean);
                    form.error = None;
                }
                _ => {}
            }
            return;
        }
        if self.composer_active() {
            self.composer.paste(text);
            self.mention_picker = None;
            self.dismissed_mention_start = None;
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

        // F1 toggles Help anywhere (unless submitting registration).
        if key.code == KeyCode::F(1) && key.modifiers.is_empty() {
            if matches!(self.overlay, Some(Overlay::Help)) {
                self.overlay = None;
            } else if !matches!(self.overlay, Some(Overlay::Register(_))) {
                self.overlay = Some(Overlay::Help);
            }
            return;
        }

        // Any key cancels a pending jump into a loading folder's first chat.
        self.pending_first_chat_in = None;

        // Modal overlays take priority over normal navigation.
        if self.overlay.is_some() {
            self.on_overlay_key(key, now);
            return;
        }

        // Ctrl+P opens Quick open from anywhere.
        if key.code == KeyCode::Char('p') && key.modifiers == KeyModifiers::CONTROL {
            self.open_quick_open();
            return;
        }

        // Ctrl+T opens Ting picker from anywhere.
        if key.code == KeyCode::Char('t') && key.modifiers == KeyModifiers::CONTROL {
            self.open_ting_picker();
            return;
        }

        // `?` outside the composer opens Help.
        if key.code == KeyCode::Char('?') && !self.composer_active() {
            self.overlay = Some(Overlay::Help);
            return;
        }

        // Global Shift+arrows move the tree cursor from anywhere (including
        // while typing), keeping focus where it is.
        if key.modifiers == KeyModifiers::SHIFT {
            let dir = match key.code {
                KeyCode::Up => Some(CursorDir::Up),
                KeyCode::Down => Some(CursorDir::Down),
                KeyCode::Left => Some(CursorDir::Left),
                KeyCode::Right => Some(CursorDir::Right),
                _ => None,
            };
            if let Some(dir) = dir {
                self.move_tree_cursor(dir, now, true);
                return;
            }
        }

        // When the composer's @-mention picker is open, Tab inserts the mention
        // and Esc closes the picker only (without returning to the tree).
        if self.composer_active() && self.mention_picker.is_some() {
            if key.code == KeyCode::Tab && key.modifiers.is_empty() {
                self.insert_selected_mention();
                return;
            }
            if key.code == KeyCode::Esc && key.modifiers.is_empty() {
                self.dismissed_mention_start =
                    self.mention_picker.as_ref().map(|p| p.trigger_start);
                self.mention_picker = None;
                return;
            }
        }

        // Tab switches focus between tree and canvas.
        if key.code == KeyCode::Tab && key.modifiers.is_empty() {
            match self.focus {
                Focus::Tree => {
                    self.header_selected = false;
                    self.canvas_follow_at = None;
                    self.open_selected_in_canvas();
                    self.focus = Focus::Canvas;
                }
                Focus::Canvas => {
                    self.focus = Focus::Tree;
                }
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

        // Canvas scroll keys (PgUp/PgDn/Home/End) act on the canvas from either pane.
        if self.handle_scroll_key(key) {
            return;
        }

        match self.focus {
            Focus::Tree => self.on_tree_key(key, now),
            Focus::Canvas => self.on_canvas_key(key, now),
        }
    }

    pub fn on_mouse(&mut self, mouse: MouseEvent, now: Instant) -> bool {
        if self.is_too_small() {
            return false;
        }
        let x = mouse.column;
        let y = mouse.row;
        match mouse.kind {
            MouseEventKind::ScrollUp => self.on_mouse_wheel(-3, x, y),
            MouseEventKind::ScrollDown => self.on_mouse_wheel(3, x, y),
            MouseEventKind::Down(MouseButton::Left) => self.on_mouse_left_click(x, y, now),
            _ => false,
        }
    }

    fn on_mouse_wheel(&mut self, delta: isize, x: u16, y: u16) -> bool {
        if let Some(ref mut overlay) = self.overlay {
            match overlay {
                Overlay::QuickOpen(state) => {
                    let total = state.total_items(&self.names_index);
                    if total == 0 {
                        return false;
                    }
                    let step = if delta < 0 { -1isize } else { 1isize };
                    state.selected =
                        (state.selected as isize + step).clamp(0, (total - 1) as isize) as usize;
                    return true;
                }
                Overlay::TingPicker(picker) => {
                    let total = self.model.tings.len();
                    if total == 0 {
                        return false;
                    }
                    let step = if delta < 0 { -1isize } else { 1isize };
                    picker.selected =
                        (picker.selected as isize + step).clamp(0, (total - 1) as isize) as usize;
                    return true;
                }
                _ => return false,
            }
        }

        if rect_contains(self.layout.tree_area, x, y) {
            let max_scroll = self
                .tree_rows
                .len()
                .saturating_sub(self.tree_viewport_height.max(1));
            let next = if delta < 0 {
                self.tree_scroll.saturating_sub((-delta) as usize)
            } else {
                self.tree_scroll
                    .saturating_add(delta as usize)
                    .min(max_scroll)
            };
            if next != self.tree_scroll {
                self.tree_scroll = next;
                self.sync_views();
                return true;
            }
            return false;
        }

        if rect_contains(self.layout.canvas_area, x, y) {
            match self.canvas_view {
                CanvasView::Chat => {
                    self.chat_scroll.scroll_lines(delta);
                    return true;
                }
                CanvasView::File => {
                    let prev = self.file_scroll.scroll;
                    self.file_scroll.scroll_by(delta);
                    return self.file_scroll.scroll != prev;
                }
            }
        }
        false
    }

    fn on_mouse_left_click(&mut self, x: u16, y: u16, now: Instant) -> bool {
        if self.overlay.is_some() {
            for &(r, idx) in &self.layout.overlay_rows.clone() {
                if rect_contains(r, x, y) {
                    match self.overlay {
                        Some(Overlay::QuickOpen(ref mut state)) => {
                            state.selected = idx;
                            let target = state.selected_target(&self.names_index);
                            if let Some((id, path, kind)) = target {
                                self.overlay = None;
                                self.jump_to_target(id, path, kind);
                            }
                            return true;
                        }
                        Some(Overlay::TingPicker(ref mut picker)) => {
                            picker.selected = idx;
                            if let Some(ting) = self.model.tings.get(idx).cloned() {
                                self.switch_ting(ting.id);
                            }
                            return true;
                        }
                        _ => {}
                    }
                }
            }
            if let Some(area) = self.layout.overlay_area
                && !rect_contains(area, x, y)
            {
                match self.overlay {
                    Some(Overlay::Help) | Some(Overlay::QuickOpen(_)) => {
                        self.overlay = None;
                        return true;
                    }
                    Some(Overlay::TingPicker(_)) if self.active_ting.is_some() => {
                        self.overlay = None;
                        return true;
                    }
                    _ => {}
                }
            }
            return false;
        }

        // View tabs in canvas header.
        if let Some(r) = self.layout.chat_tab
            && rect_contains(r, x, y)
        {
            self.set_canvas_view(CanvasView::Chat);
            self.focus = Focus::Canvas;
            return true;
        }
        if let Some(r) = self.layout.file_tab
            && rect_contains(r, x, y)
        {
            self.set_canvas_view(CanvasView::File);
            self.focus = Focus::Canvas;
            return true;
        }

        // Tree clicks: select row, toggle folder marker, or open in narrow mode.
        if rect_contains(self.layout.tree_area, x, y) {
            self.focus = Focus::Tree;
            let idx = self.tree_scroll + (y - self.layout.tree_area.y) as usize;
            if let Some(TreeRow::Node {
                path, kind, depth, ..
            }) = self.tree_rows.get(idx).cloned()
            {
                let marker_x = self.layout.tree_area.x + 1 + (depth * 2) as u16;
                let clicked_marker =
                    kind == ResourceKind::Folder && x >= marker_x && x < marker_x + 2;
                let was_selected = self.selected_index == idx;
                self.pending_select = None;
                self.select_index(idx, now);
                if clicked_marker {
                    if self.expanded.contains(&path) {
                        self.expanded.remove(&path);
                    } else {
                        self.expanded.insert(path);
                    }
                    self.rebuild_tree_and_preserve_selection();
                    self.sync_views();
                } else if self.is_wide() {
                    self.canvas_follow_at = None;
                    self.open_selected_in_canvas();
                } else if was_selected {
                    self.canvas_follow_at = None;
                    self.open_selected_in_canvas();
                    self.focus = Focus::Canvas;
                }
            }
            return true;
        }

        // Canvas click focuses the canvas pane.
        if rect_contains(self.layout.canvas_area, x, y) {
            self.focus = Focus::Canvas;
            return true;
        }
        false
    }

    fn on_overlay_key(&mut self, key: KeyEvent, now: Instant) {
        let Some(overlay) = self.overlay.as_ref() else {
            return;
        };
        match overlay {
            Overlay::Help => {
                if matches!(
                    key.code,
                    KeyCode::Esc | KeyCode::Char('?') | KeyCode::Char('q')
                ) {
                    self.overlay = None;
                }
            }
            Overlay::TingPicker(_) => self.on_ting_picker_key(key),
            Overlay::Register(_) => self.on_register_key(key),
            Overlay::QuickOpen(_) => self.on_quick_open_key(key, now),
        }
    }

    fn on_ting_picker_key(&mut self, key: KeyEvent) {
        let Some(Overlay::TingPicker(ref mut picker)) = self.overlay else {
            return;
        };
        let count = self.model.tings.len();
        match (key.code, key.modifiers) {
            (KeyCode::Esc, _) => {
                self.overlay = None;
            }
            (KeyCode::Char('q'), KeyModifiers::NONE) => {
                if self.active_ting.is_none() {
                    self.quit = true;
                } else {
                    self.overlay = None;
                }
            }
            (KeyCode::Up | KeyCode::Char('k'), KeyModifiers::NONE) => {
                if count > 0 {
                    picker.selected = picker.selected.saturating_sub(1);
                }
            }
            (KeyCode::Down | KeyCode::Char('j'), KeyModifiers::NONE) => {
                if count > 0 {
                    picker.selected = (picker.selected + 1).min(count - 1);
                }
            }
            (KeyCode::Home, KeyModifiers::NONE) => {
                picker.selected = 0;
            }
            (KeyCode::End, KeyModifiers::NONE) => {
                if count > 0 {
                    picker.selected = count - 1;
                }
            }
            (KeyCode::Enter, KeyModifiers::NONE) => {
                if let Some(ting) = self.model.tings.get(picker.selected).cloned() {
                    self.switch_ting(ting.id);
                }
            }
            _ => {}
        }
    }

    fn on_register_key(&mut self, key: KeyEvent) {
        let Some(Overlay::Register(ref mut form)) = self.overlay else {
            return;
        };
        if form.submitting {
            return;
        }
        match (key.code, key.modifiers) {
            (KeyCode::Esc, _) => {
                // Continue read-only for this run.
                self.overlay = None;
                self.identity = IdentityMode::Unregistered;
                self.outbound.push(NetCommand::UseAnonymousLive);
                self.notice = Some(Notice {
                    text: "Unregistered identity · browsing read-only".to_owned(),
                    is_error: false,
                    expires_at: Some(Instant::now() + NOTICE_TTL),
                });
                if self.active_ting.is_none()
                    && let Some(sel) = self.requested_ting.clone()
                {
                    self.active_ting = Some(sel);
                }
                self.resolve_active_ting();
                self.sync_views();
            }
            (KeyCode::Tab | KeyCode::BackTab | KeyCode::Up | KeyCode::Down, _) => {
                form.toggle_field();
            }
            (KeyCode::Enter, KeyModifiers::NONE) => {
                let name = form.name.trim().to_owned();
                if name.is_empty() {
                    form.field = RegisterField::Name;
                    form.error = Some("Name is required".to_owned());
                    return;
                }
                let description = form.description.trim().to_owned();
                form.submitting = true;
                form.error = None;
                self.outbound
                    .push(NetCommand::RegisterIam { name, description });
            }
            (KeyCode::Backspace, KeyModifiers::NONE) => {
                form.active_mut().pop();
                form.error = None;
            }
            (KeyCode::Char(c), m)
                if !m.contains(KeyModifiers::CONTROL)
                    && !m.contains(KeyModifiers::ALT)
                    && !c.is_control() =>
            {
                form.active_mut().push(c);
                form.error = None;
            }
            _ => {}
        }
    }

    fn on_quick_open_key(&mut self, key: KeyEvent, now: Instant) {
        let Some(Overlay::QuickOpen(ref mut state)) = self.overlay else {
            return;
        };
        match (key.code, key.modifiers) {
            (KeyCode::Esc, _) => {
                self.overlay = None;
            }
            (KeyCode::Up, _) | (KeyCode::Char('p'), KeyModifiers::CONTROL) => {
                state.selected = state.selected.saturating_sub(1);
            }
            (KeyCode::Down, _) | (KeyCode::Char('n'), KeyModifiers::CONTROL) => {
                let total = state.total_items(&self.names_index);
                if total > 0 {
                    state.selected = (state.selected + 1).min(total - 1);
                }
            }
            (KeyCode::Enter, KeyModifiers::NONE) => {
                let target = state.selected_target(&self.names_index);
                if let Some((id, path, kind)) = target {
                    self.overlay = None;
                    self.jump_to_target(id, path, kind);
                }
            }
            (KeyCode::Left, KeyModifiers::NONE) => state.left(),
            (KeyCode::Right, KeyModifiers::NONE) => state.right(),
            (KeyCode::Home, KeyModifiers::NONE) => state.cursor = 0,
            (KeyCode::End, KeyModifiers::NONE) => state.cursor = state.query.chars().count(),
            (KeyCode::Backspace, KeyModifiers::NONE) => {
                if state.backspace() {
                    state.selected = 0;
                    state.clamp_selection(&self.names_index);
                    Self::schedule_quick_open_search(state, now);
                }
            }
            (KeyCode::Delete, KeyModifiers::NONE) => {
                if state.delete() {
                    state.selected = 0;
                    state.clamp_selection(&self.names_index);
                    Self::schedule_quick_open_search(state, now);
                }
            }
            (KeyCode::Char(c), m)
                if !m.contains(KeyModifiers::CONTROL)
                    && !m.contains(KeyModifiers::ALT)
                    && !c.is_control() =>
            {
                state.insert_char(c);
                state.selected = 0;
                state.clamp_selection(&self.names_index);
                Self::schedule_quick_open_search(state, now);
            }
            _ => {}
        }
    }

    fn schedule_quick_open_search(state: &mut QuickOpenState, now: Instant) {
        // Invalidate any in-flight search response immediately while debouncing.
        state.search_seq = 0;
        if state.query.trim().is_empty() {
            state.search_debounce_at = None;
            state.search_hits.clear();
            state.search_error = None;
            state.search_loading = false;
        } else {
            state.search_debounce_at = Some(now + SEARCH_DEBOUNCE);
        }
    }

    pub fn open_quick_open(&mut self) {
        if self.active_ting.is_none() {
            return;
        }
        let mut state = QuickOpenState::default();
        if let Some(ting_id) = self.active_ting.clone() {
            if self.names_ting.as_deref() != Some(ting_id.as_str()) {
                self.names_index.clear();
                self.names_ting = Some(ting_id.clone());
            }
            self.names_pending.clear();
            // Seed with currently subscribed tree nodes only when the index is
            // empty so removed/moved nodes aren't resurrected.
            if self.names_index.is_empty() {
                let mut seen: BTreeSet<String> = BTreeSet::new();
                if let Some(root) = &self.model.root
                    && seen.insert(root.path.clone())
                {
                    self.names_index.push(NameEntry {
                        id: root.id.clone(),
                        path: root.path.clone(),
                        kind: root.kind,
                    });
                }
                for listing in self.model.folders.values() {
                    for row in &listing.rows {
                        if seen.insert(row.path.clone()) {
                            self.names_index.push(NameEntry {
                                id: row.id.clone(),
                                path: row.path.clone(),
                                kind: row.kind,
                            });
                        }
                    }
                }
            }
            self.names_generation = self.names_generation.wrapping_add(1);
            self.names_loading = true;
            self.names_error = None;
            self.outbound.push(NetCommand::LoadAllNames {
                ting_id,
                generation: self.names_generation,
            });
        }
        state.clamp_selection(&self.names_index);
        self.overlay = Some(Overlay::QuickOpen(state));
    }

    pub fn open_ting_picker(&mut self) {
        let selected = self
            .active_ting
            .as_deref()
            .and_then(|id| self.model.tings.iter().position(|t| t.id == id))
            .unwrap_or(0);
        self.overlay = Some(Overlay::TingPicker(TingPickerState { selected }));
    }

    fn jump_to_target(&mut self, id: String, path: String, kind: ResourceKind) {
        self.canvas_follow_at = None;
        // Expand root and every ancestor folder of `path`.
        self.expanded.insert("/".to_owned());
        let mut cur = path.as_str();
        while cur != "/" {
            cur = parent_path(cur);
            self.expanded.insert(cur.to_owned());
        }

        let name = if path == "/" {
            "/".to_owned()
        } else {
            path.rsplit('/').next().unwrap_or(&path).to_owned()
        };
        self.open_target_in_canvas(NodeTarget {
            path: path.clone(),
            id: Some(id.clone()),
            kind,
            name,
        });
        self.focus = Focus::Canvas;

        // Try to select in the tree now; if parent folder hasn't loaded yet,
        // remember `pending_select` so selection lands as soon as it arrives.
        self.pending_select = Some((id, path));
        self.rebuild_tree_and_preserve_selection();
        self.sync_views();
    }

    fn handle_scroll_key(&mut self, key: KeyEvent) -> bool {
        let canvas_visible = self.focus == Focus::Canvas || self.is_wide();
        if !canvas_visible {
            return false;
        }
        // When the composer has text, Home/End edit the line instead of scrolling.
        let editing_text = self.composer_active() && !self.composer.text.is_empty();
        match self.canvas_view {
            CanvasView::Chat => {
                let page = self.chat_scroll.viewport_height.saturating_sub(2).max(1) as isize;
                match (key.code, key.modifiers) {
                    (KeyCode::PageUp, KeyModifiers::NONE) => {
                        self.chat_scroll.scroll_lines(-page);
                        true
                    }
                    (KeyCode::PageDown, KeyModifiers::NONE) => {
                        self.chat_scroll.scroll_lines(page);
                        true
                    }
                    (KeyCode::Home | KeyCode::End, KeyModifiers::NONE) if !editing_text => {
                        self.chat_scroll.jump_bottom();
                        true
                    }
                    _ => false,
                }
            }
            CanvasView::File => {
                let page = self.file_scroll.viewport_height.saturating_sub(2).max(1) as isize;
                match (key.code, key.modifiers) {
                    (KeyCode::PageUp, KeyModifiers::NONE) => {
                        self.file_scroll.scroll_by(-page);
                        true
                    }
                    (KeyCode::PageDown, KeyModifiers::NONE) => {
                        self.file_scroll.scroll_by(page);
                        true
                    }
                    (KeyCode::Home, KeyModifiers::NONE) => {
                        self.file_scroll.jump_top();
                        true
                    }
                    (KeyCode::End, KeyModifiers::NONE) => {
                        self.file_scroll.jump_bottom();
                        true
                    }
                    _ => false,
                }
            }
        }
    }

    fn on_tree_key(&mut self, key: KeyEvent, now: Instant) {
        if key.modifiers != KeyModifiers::NONE && key.modifiers != KeyModifiers::SHIFT {
            return;
        }
        if self.header_selected {
            match key.code {
                KeyCode::Char('q') => self.quit = true,
                KeyCode::Char('/') => {
                    self.header_selected = false;
                    self.open_quick_open();
                }
                KeyCode::Down | KeyCode::Esc => {
                    self.header_selected = false;
                }
                KeyCode::Enter => {
                    self.header_selected = false;
                    self.open_ting_picker();
                }
                _ => {}
            }
            return;
        }
        match (key.code, key.modifiers) {
            (KeyCode::Char('q'), KeyModifiers::NONE) => {
                self.quit = true;
            }
            (KeyCode::Char('/'), _) => {
                self.open_quick_open();
            }
            (KeyCode::Up, KeyModifiers::NONE) => {
                self.move_tree_cursor(CursorDir::Up, now, false);
            }
            (KeyCode::Down, KeyModifiers::NONE) => {
                self.move_tree_cursor(CursorDir::Down, now, false);
            }
            (KeyCode::Right, KeyModifiers::NONE) => {
                self.move_tree_cursor(CursorDir::Right, now, false);
            }
            (KeyCode::Left, KeyModifiers::NONE) => {
                self.move_tree_cursor(CursorDir::Left, now, false);
            }
            (KeyCode::Enter, KeyModifiers::NONE) => {
                self.pending_select = None;
                self.canvas_follow_at = None;
                self.open_selected_in_canvas();
                self.focus = Focus::Canvas;
            }
            _ => {}
        }
    }

    fn on_canvas_key(&mut self, key: KeyEvent, now: Instant) {
        if !self.composer_active() {
            // Outside a text field: `/` opens Quick open in File view,
            // Up/Down scroll, Left/Right move the tree cursor.
            match (key.code, key.modifiers) {
                (KeyCode::Char('/'), KeyModifiers::NONE)
                    if self.canvas_view == CanvasView::File =>
                {
                    self.open_quick_open();
                }
                (KeyCode::Up, KeyModifiers::NONE) => match self.canvas_view {
                    CanvasView::Chat => self.chat_scroll.scroll_lines(-1),
                    CanvasView::File => self.file_scroll.scroll_by(-1),
                },
                (KeyCode::Down, KeyModifiers::NONE) => match self.canvas_view {
                    CanvasView::Chat => self.chat_scroll.scroll_lines(1),
                    CanvasView::File => self.file_scroll.scroll_by(1),
                },
                (KeyCode::Left, KeyModifiers::NONE) => {
                    self.move_tree_cursor(CursorDir::Left, now, true);
                }
                (KeyCode::Right, KeyModifiers::NONE) => {
                    self.move_tree_cursor(CursorDir::Right, now, true);
                }
                _ => {}
            }
            return;
        }

        // If the @-mention picker is open, Up/Down navigate and Enter inserts.
        if let Some(filter) = self.mention_picker.as_ref().map(|p| p.filter.clone()) {
            let count = self.mention_candidates(&filter).len();
            match (key.code, key.modifiers) {
                (KeyCode::Up, KeyModifiers::NONE) => {
                    if let Some(ref mut p) = self.mention_picker
                        && p.selected > 0
                    {
                        p.selected -= 1;
                    }
                    return;
                }
                (KeyCode::Down, KeyModifiers::NONE) => {
                    if let Some(ref mut p) = self.mention_picker
                        && count > 0
                        && p.selected + 1 < count
                    {
                        p.selected += 1;
                    }
                    return;
                }
                (KeyCode::Enter, KeyModifiers::NONE) => {
                    if count > 0 {
                        self.insert_selected_mention();
                    } else {
                        self.mention_picker = None;
                    }
                    return;
                }
                _ => {}
            }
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
                self.after_composer_edit();
            }
            (KeyCode::Char('j'), KeyModifiers::CONTROL) => {
                self.composer.insert_newline();
                self.after_composer_edit();
            }
            (KeyCode::Up, KeyModifiers::NONE) => {
                if !self.composer.vertical(false) {
                    self.chat_scroll.scroll_lines(-1);
                } else {
                    self.update_mention_picker();
                }
            }
            (KeyCode::Down, KeyModifiers::NONE) => {
                if !self.composer.vertical(true) {
                    self.chat_scroll.scroll_lines(1);
                } else {
                    self.update_mention_picker();
                }
            }
            (KeyCode::Left, KeyModifiers::NONE) => {
                if self.composer.text.is_empty() {
                    self.move_tree_cursor(CursorDir::Left, now, true);
                } else {
                    self.composer.left();
                    self.update_mention_picker();
                }
            }
            (KeyCode::Right, KeyModifiers::NONE) => {
                if self.composer.text.is_empty() {
                    self.move_tree_cursor(CursorDir::Right, now, true);
                } else {
                    self.composer.right();
                    self.update_mention_picker();
                }
            }
            (KeyCode::Home, KeyModifiers::NONE) => {
                self.composer.home();
                self.update_mention_picker();
            }
            (KeyCode::End, KeyModifiers::NONE) => {
                self.composer.end();
                self.update_mention_picker();
            }
            (KeyCode::Backspace, KeyModifiers::NONE) => {
                if self.composer.cursor_byte_offset() == 0 && !self.active_recipients.is_empty() {
                    self.active_recipients.pop();
                    self.sync_active_draft();
                    self.clear_transient_notice();
                } else {
                    self.composer.backspace();
                    self.after_composer_edit();
                }
            }
            (KeyCode::Delete, KeyModifiers::NONE) => {
                self.composer.delete();
                self.after_composer_edit();
            }
            _ => {
                if self.composer.input(key) {
                    self.after_composer_edit();
                }
            }
        }
    }

    fn set_canvas_view(&mut self, view: CanvasView) {
        if view == CanvasView::File && self.canvas_target.kind == ResourceKind::Folder {
            return;
        }
        self.cursor_stop = match view {
            CanvasView::Chat => CursorStop::Chat,
            CanvasView::File => CursorStop::Name,
        };
        if self.canvas_view != view {
            self.canvas_view = view;
            self.sync_views();
        }
    }

    // ── Tree navigation & selection stability ────────────────────────────────

    /// Single code path for all tree cursor movement: plain arrows in the tree,
    /// Shift+arrows from anywhere, and Left/Right from File or an empty composer.
    /// When `immediate` is true (or when focus is on the canvas), the canvas
    /// updates immediately without waiting for the 150 ms follow debounce.
    fn move_tree_cursor(&mut self, dir: CursorDir, now: Instant, immediate: bool) {
        self.pending_select = None;
        self.pending_first_chat_in = None;
        let instant_canvas = immediate || self.focus == Focus::Canvas;

        if self.header_selected {
            if dir == CursorDir::Down {
                self.header_selected = false;
                self.cursor_stop = CursorStop::Name;
                if instant_canvas {
                    self.canvas_follow_at = None;
                    self.open_selected_in_canvas();
                }
            }
            return;
        }

        let Some(TreeRow::Node {
            path,
            kind,
            depth,
            expanded,
            messages,
            ..
        }) = self.tree_rows.get(self.selected_index).cloned()
        else {
            return;
        };

        match dir {
            CursorDir::Up => match self.cursor_stop {
                CursorStop::Name => {
                    if self.selected_index == 0 {
                        if self.focus == Focus::Tree && !immediate {
                            self.header_selected = true;
                        }
                    } else if let Some(prev) = self.prev_node_index(self.selected_index) {
                        self.select_index(prev, now);
                        if instant_canvas {
                            self.canvas_follow_at = None;
                            self.open_selected_in_canvas();
                        }
                    }
                }
                CursorStop::Chat => {
                    if let Some(prev) = self.prev_chat_index(self.selected_index) {
                        self.select_index(prev, now);
                        if instant_canvas {
                            self.canvas_follow_at = None;
                            self.open_selected_in_canvas();
                        }
                    }
                }
            },
            CursorDir::Down => match self.cursor_stop {
                CursorStop::Name => {
                    if let Some(next) = self.next_node_index(self.selected_index) {
                        self.select_index(next, now);
                        if instant_canvas {
                            self.canvas_follow_at = None;
                            self.open_selected_in_canvas();
                        }
                    }
                }
                CursorStop::Chat => {
                    if let Some(next) = self.next_chat_index(self.selected_index) {
                        self.select_index(next, now);
                        if instant_canvas {
                            self.canvas_follow_at = None;
                            self.open_selected_in_canvas();
                        }
                    }
                }
            },
            CursorDir::Right => match self.cursor_stop {
                CursorStop::Name => {
                    if kind == ResourceKind::Folder && !expanded {
                        self.expanded.insert(path.clone());
                        self.rebuild_tree_and_preserve_selection();
                        self.refresh_folder_chat_scope(&path, now);
                        self.sync_views();
                    } else {
                        self.cursor_stop = CursorStop::Chat;
                        self.canvas_follow_at = None;
                        self.open_selected_in_canvas();
                    }
                }
                CursorStop::Chat => {
                    if kind == ResourceKind::Folder && !expanded {
                        self.expanded.insert(path.clone());
                        self.rebuild_tree_and_preserve_selection();
                        if messages > 0 {
                            // Folder's own chat marker comes first if it has messages of its own.
                            self.refresh_folder_chat_scope(&path, now);
                            self.sync_views();
                        } else if let Some(child_idx) =
                            self.first_chat_descendant(self.selected_index, depth)
                        {
                            self.select_index(child_idx, now);
                            self.canvas_follow_at = None;
                            self.open_selected_in_canvas();
                        } else {
                            if !self.model.folders.contains_key(&path) {
                                self.pending_first_chat_in = Some(path.clone());
                            }
                            self.refresh_folder_chat_scope(&path, now);
                            self.sync_views();
                        }
                    }
                }
            },
            CursorDir::Left => match self.cursor_stop {
                CursorStop::Chat => {
                    self.cursor_stop = CursorStop::Name;
                    self.canvas_follow_at = None;
                    self.open_selected_in_canvas();
                }
                CursorStop::Name => {
                    if kind == ResourceKind::Folder && expanded {
                        self.expanded.remove(&path);
                        self.rebuild_tree_and_preserve_selection();
                        self.refresh_folder_chat_scope(&path, now);
                        self.sync_views();
                    } else if path != "/" {
                        let parent = parent_path(&path).to_owned();
                        if let Some(pidx) = self
                            .tree_rows
                            .iter()
                            .position(|r| r.path() == Some(&parent))
                        {
                            self.select_index(pidx, now);
                            if instant_canvas {
                                self.canvas_follow_at = None;
                                self.open_selected_in_canvas();
                            }
                        }
                    }
                }
            },
        }
    }

    fn prev_node_index(&self, from: usize) -> Option<usize> {
        (0..from)
            .rev()
            .find(|&i| matches!(self.tree_rows[i], TreeRow::Node { .. }))
    }

    fn next_node_index(&self, from: usize) -> Option<usize> {
        ((from + 1)..self.tree_rows.len())
            .find(|&i| matches!(self.tree_rows[i], TreeRow::Node { .. }))
    }

    fn prev_chat_index(&self, from: usize) -> Option<usize> {
        (0..from)
            .rev()
            .find(|&i| self.tree_rows[i].display_messages() > 0)
    }

    fn next_chat_index(&self, from: usize) -> Option<usize> {
        ((from + 1)..self.tree_rows.len()).find(|&i| self.tree_rows[i].display_messages() > 0)
    }

    fn first_chat_descendant(&self, folder_idx: usize, folder_depth: usize) -> Option<usize> {
        for (i, row) in self.tree_rows.iter().enumerate().skip(folder_idx + 1) {
            let row_depth = match row {
                TreeRow::Node { depth, .. }
                | TreeRow::More { depth, .. }
                | TreeRow::Error { depth, .. } => *depth,
            };
            if row_depth <= folder_depth {
                break;
            }
            if row.display_messages() > 0 {
                return Some(i);
            }
        }
        None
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
        let prev_top_path = prev_rows
            .get(self.tree_scroll)
            .and_then(|r| r.path())
            .map(str::to_owned);
        let prev_idx = self.selected_index;
        let prev_id = self.selected_id.clone();
        let prev_path = self.selected_path.clone();

        let new_rows = self.model.flatten_tree(&self.expanded);

        // 0. If a Quick open jump is waiting for a newly-expanded parent folder,
        // land selection on it as soon as it appears.
        let pending_hit = self.pending_select.as_ref().and_then(|(pid, ppath)| {
            new_rows
                .iter()
                .position(|r| r.id() == Some(pid.as_str()) || r.path() == Some(ppath.as_str()))
        });
        if pending_hit.is_some() {
            self.pending_select = None;
        }

        // 1. Follow by stable resource ID (handles moves across loaded folders).
        let found = pending_hit
            .or_else(|| {
                prev_id
                    .as_deref()
                    .and_then(|id| new_rows.iter().position(|r| r.id() == Some(id)))
            })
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
        // Preserve the visible top row when folders above the viewport are evicted or change.
        if let Some(top_path) = prev_top_path
            && let Some(new_top) = self
                .tree_rows
                .iter()
                .position(|r| r.path() == Some(&top_path))
        {
            self.tree_scroll = new_top;
        } else if !self.tree_rows.is_empty() {
            self.tree_scroll = self.tree_scroll.min(self.tree_rows.len() - 1);
        } else {
            self.tree_scroll = 0;
        }
        self.ensure_selected_visible();

        // Keep canvas target's path/ID up to date if the open node moved, learned its ID,
        // or was replaced at the same path while open.
        if let Some(cid) = self.canvas_target.id.clone() {
            if let Some(res) = self.model.find_resource_by_id(&cid) {
                self.canvas_target.path = res.path.clone();
                self.canvas_target.name = res.name().to_owned();
            } else if let Some(res) = self
                .model
                .find_resource_by_path(&self.canvas_target.path)
                .cloned()
            {
                let old_path = self.canvas_target.path.clone();
                if let Some(ting_id) = self.active_ting.clone() {
                    self.invalidate_node_cache(&ting_id, &cid, &old_path);
                }
                self.canvas_target.id = Some(res.id.clone());
                self.canvas_target.kind = res.kind;
                self.canvas_target.path = res.path.clone();
                self.canvas_target.name = res.name().to_owned();
                if res.kind == ResourceKind::Folder && self.canvas_view == CanvasView::File {
                    self.canvas_view = CanvasView::Chat;
                }
                let chat_vid = self.current_chat_view_id();
                self.model.chat.reset(chat_vid);
                self.model.file.reset(self.canvas_target.file_view_id());
                let now = Instant::now();
                self.chat_loading_since = Some(now);
                self.chat_loading_shown = false;
                self.file_loading_since = if self.canvas_view == CanvasView::File {
                    Some(now)
                } else {
                    None
                };
                self.file_loading_shown = false;
                let msg = if !self.composer.text.is_empty() {
                    "Node replaced — draft kept; review before sending"
                } else {
                    "Node replaced"
                };
                self.notice = Some(Notice {
                    text: msg.to_owned(),
                    is_error: false,
                    expires_at: Some(now + NOTICE_TTL),
                });
                self.sync_views();
            }
        } else if let Some(res) = self.model.find_resource_by_path(&self.canvas_target.path) {
            self.canvas_target.id = Some(res.id.clone());
            self.model.file.view_id = self.canvas_target.file_view_id();
        }
    }

    pub fn open_selected_in_canvas(&mut self) -> bool {
        self.open_selected_in_canvas_with_view(None)
    }

    pub fn open_selected_in_canvas_with_view(&mut self, view_override: Option<CanvasView>) -> bool {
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
        self.open_target_in_canvas_with_view(
            NodeTarget {
                path,
                id,
                kind,
                name,
            },
            view_override,
            Instant::now(),
        )
    }

    fn open_target_in_canvas(&mut self, target: NodeTarget) -> bool {
        self.open_target_in_canvas_with_view(target, None, Instant::now())
    }

    pub fn open_target_in_canvas_with_view(
        &mut self,
        target: NodeTarget,
        view_override: Option<CanvasView>,
        now: Instant,
    ) -> bool {
        let desired_view = match (target.kind, view_override) {
            (ResourceKind::Folder, _) => CanvasView::Chat,
            (ResourceKind::File, Some(v)) => v,
            (ResourceKind::File, None) => match self.cursor_stop {
                CursorStop::Name => CanvasView::File,
                CursorStop::Chat => CanvasView::Chat,
            },
        };
        let same = self.canvas_target.path == target.path && self.canvas_target.id == target.id;
        if same {
            if self.canvas_view != desired_view {
                self.canvas_view = desired_view;
                if self.canvas_view == CanvasView::File && !self.model.file.loaded {
                    self.file_loading_since = Some(now);
                    self.file_loading_shown = false;
                }
                self.sync_views();
                return true;
            }
            return false;
        }
        // Stash current node's draft and loaded views.
        self.sync_active_draft();
        self.stash_current_views(now);
        self.prune_caches(now);

        self.canvas_target = target;
        self.canvas_view = desired_view;

        // Restore destination node's draft.
        self.load_active_draft();

        let ting_id = self.active_ting.clone();

        // Restore cached chat (if fresh) or reset.
        let new_view_id = self.current_chat_view_id();
        if self.model.chat.view_id != new_view_id {
            self.chat_refresh_nonce = 0;
            self.older_retry_at = None;
            let cached = ting_id
                .as_ref()
                .and_then(|t| self.chat_cache.get_mut(&(t.clone(), new_view_id.clone())))
                .filter(|c| now.saturating_duration_since(c.last_viewed) < CACHE_TTL);
            if let Some(c) = cached {
                c.last_viewed = now;
                self.model.chat = c.chat.clone();
                self.chat_scroll = c.scroll.clone();
                self.chat_loading_since = None;
            } else {
                self.model.chat.reset(new_view_id);
                self.chat_scroll.reset();
                self.chat_loading_since = Some(now);
                self.chat_loading_shown = false;
            }
        }

        // Restore cached file (if fresh and revision matches the tree row) or reset.
        let new_file_id = self.canvas_target.file_view_id();
        if self.model.file.view_id != new_file_id {
            let tree_rev = self
                .canvas_target
                .id
                .as_deref()
                .and_then(|id| self.model.find_resource_by_id(id))
                .or_else(|| self.model.find_resource_by_path(&self.canvas_target.path))
                .and_then(|r| r.revision);
            let cache_key = ting_id.as_ref().map(|t| (t.clone(), new_file_id.clone()));
            let valid = cache_key
                .as_ref()
                .and_then(|k| self.file_cache.get(k))
                .is_some_and(|c| {
                    if now.saturating_duration_since(c.last_viewed) >= CACHE_TTL {
                        return false;
                    }
                    if let (Some(tr), Some(cr)) =
                        (tree_rev, c.file.resource.as_ref().and_then(|r| r.revision))
                    {
                        tr == cr
                    } else {
                        true
                    }
                });
            if valid
                && let Some(ref k) = cache_key
                && let Some(c) = self.file_cache.get_mut(k)
            {
                c.last_viewed = now;
                self.model.file = c.file.clone();
                self.file_scroll = c.scroll.clone();
                self.file_loading_since = None;
            } else {
                if let Some(k) = cache_key {
                    self.file_cache.remove(&k);
                }
                self.model.file.reset(new_file_id);
                self.file_scroll.reset();
                self.file_loading_since = if self.canvas_view == CanvasView::File {
                    Some(now)
                } else {
                    None
                };
            }
        }
        self.notice = None;
        self.sync_views();
        true
    }

    fn stash_current_views(&mut self, now: Instant) {
        let Some(ting_id) = self.active_ting.clone() else {
            return;
        };
        if self.model.chat.loaded && self.model.chat.error.is_none() {
            let approx_bytes = approx_chat_bytes(&self.model.chat);
            self.chat_cache.insert(
                (ting_id.clone(), self.model.chat.view_id.clone()),
                CachedChat {
                    chat: self.model.chat.clone(),
                    scroll: self.chat_scroll.clone(),
                    last_viewed: now,
                    approx_bytes,
                },
            );
        }
        if self.model.file.loaded && self.model.file.error.is_none() {
            let approx_bytes = approx_file_bytes(&self.model.file);
            self.file_cache.insert(
                (ting_id, self.model.file.view_id.clone()),
                CachedFile {
                    file: self.model.file.clone(),
                    scroll: self.file_scroll.clone(),
                    last_viewed: now,
                    approx_bytes,
                },
            );
        }
        self.prune_caches(now);
    }

    pub fn prune_caches(&mut self, now: Instant) {
        self.chat_cache
            .retain(|_, c| now.saturating_duration_since(c.last_viewed) < CACHE_TTL);
        self.file_cache
            .retain(|_, c| now.saturating_duration_since(c.last_viewed) < CACHE_TTL);
        loop {
            let total: usize = self
                .chat_cache
                .values()
                .map(|c| c.approx_bytes)
                .sum::<usize>()
                + self
                    .file_cache
                    .values()
                    .map(|c| c.approx_bytes)
                    .sum::<usize>();
            if total <= CACHE_MAX_BYTES {
                break;
            }
            let oldest_chat = self
                .chat_cache
                .iter()
                .min_by_key(|(_, c)| c.last_viewed)
                .map(|(k, c)| (k.clone(), c.last_viewed));
            let oldest_file = self
                .file_cache
                .iter()
                .min_by_key(|(_, c)| c.last_viewed)
                .map(|(k, c)| (k.clone(), c.last_viewed));
            match (oldest_chat, oldest_file) {
                (Some((ck, ct)), Some((fk, ft))) => {
                    if ct <= ft {
                        self.chat_cache.remove(&ck);
                    } else {
                        self.file_cache.remove(&fk);
                    }
                }
                (Some((ck, _)), None) => {
                    self.chat_cache.remove(&ck);
                }
                (None, Some((fk, _))) => {
                    self.file_cache.remove(&fk);
                }
                (None, None) => break,
            }
        }
    }

    pub fn invalidate_ting_cache(&mut self, ting_id: &str) {
        self.chat_cache.retain(|(t, _), _| t != ting_id);
        self.file_cache.retain(|(t, _), _| t != ting_id);
    }

    pub fn invalidate_node_cache(&mut self, ting_id: &str, resource_id: &str, path: &str) {
        let t = ting_id.to_owned();
        self.chat_cache
            .remove(&(t.clone(), format!("chat:{resource_id}")));
        self.chat_cache.remove(&(t.clone(), format!("chat:{path}")));
        self.chat_cache
            .remove(&(t.clone(), format!("chat:dir:{path}:self")));
        self.chat_cache
            .remove(&(t.clone(), format!("chat:dir:{path}:below")));
        if path == "/" {
            self.chat_cache
                .remove(&(t.clone(), "chat:root:self".to_owned()));
            self.chat_cache
                .remove(&(t.clone(), "chat:root:below".to_owned()));
        }
        self.file_cache
            .remove(&(t.clone(), format!("file:{resource_id}")));
        self.file_cache.remove(&(t, format!("file:{path}")));
    }

    // ── Composer & sending ───────────────────────────────────────────────────

    fn current_draft_key(&self) -> Option<(String, String)> {
        let ting_id = self.active_ting.clone()?;
        Some((ting_id, self.canvas_target.draft_key()))
    }

    pub fn own_actor_id(&self) -> Option<&str> {
        match &self.identity {
            IdentityMode::Registered { actor_id, .. } => Some(actor_id.as_str()),
            _ => None,
        }
    }

    pub fn current_chat_include_below(&self) -> bool {
        self.canvas_target.kind == ResourceKind::Folder
            && !self.expanded.contains(&self.canvas_target.path)
    }

    pub fn current_chat_view_id(&self) -> String {
        self.canvas_target
            .chat_view_id_for_scope(self.current_chat_include_below())
    }

    pub fn live_chat_view_id(&self) -> String {
        let base = self.current_chat_view_id();
        if self.chat_refresh_nonce == 0 {
            base
        } else {
            format!("{base}#{}", self.chat_refresh_nonce)
        }
    }

    /// Reconcile cached and active closed-folder subtree chats against the
    /// latest tree message rollups. Moves and deletes change a folder's
    /// subtree without emitting a new message event, so we drop stale cache
    /// entries and re-open the active closed-folder view to get a fresh
    /// authoritative snapshot while preserving reading position.
    fn reconcile_closed_folder_chats(&mut self) {
        if let Some(tid) = self.active_ting.clone() {
            let model = &self.model;
            self.chat_cache.retain(|(t, view_id), cached| {
                if t != &tid {
                    return true;
                }
                let Some(path) = view_id
                    .strip_prefix("chat:dir:")
                    .and_then(|s| s.strip_suffix(":below"))
                else {
                    return true;
                };
                let Some(row) = model.find_resource_by_path(path) else {
                    return false;
                };
                cached.chat.subtree_sig == row.messages.subtree_sig
                    || crate::tui::model::is_pure_tail_append(
                        cached.chat.subtree_sig.as_deref(),
                        row.messages.subtree_sig.as_deref(),
                    )
            });
        }
        if self.canvas_target.kind == ResourceKind::Folder
            && self.canvas_target.path != "/"
            && self.current_chat_include_below()
            && self.model.chat.loaded
            && let Some(new_sig) = self
                .model
                .find_resource_by_path(&self.canvas_target.path)
                .map(|row| row.messages.subtree_sig.clone())
            && self.model.chat.subtree_sig != new_sig
        {
            if crate::tui::model::is_pure_tail_append(
                self.model.chat.subtree_sig.as_deref(),
                new_sig.as_deref(),
            ) {
                // Pure tail append: the live messages view delivers the new
                // message(s) via `append` without disturbing older history or
                // reading position.
                return;
            }
            self.model.chat.subtree_sig = new_sig;
            self.model.chat.replace_on_next_snapshot = true;
            self.chat_refresh_nonce = self.chat_refresh_nonce.wrapping_add(1);
        }
    }

    /// When a folder is expanded or collapsed while it is the active canvas
    /// target, its chat view switches between `:self` (open) and `:below` (closed).
    fn refresh_folder_chat_scope(&mut self, folder_path: &str, now: Instant) {
        if self.canvas_target.kind != ResourceKind::Folder || self.canvas_target.path != folder_path
        {
            return;
        }
        let Some(tid) = self.active_ting.clone() else {
            return;
        };
        let new_view_id = self.current_chat_view_id();
        if self.model.chat.view_id == new_view_id {
            return;
        }
        self.stash_current_views(now);
        self.prune_caches(now);
        self.chat_refresh_nonce = 0;
        self.older_retry_at = None;
        if let Some(c) = self
            .chat_cache
            .get_mut(&(tid, new_view_id.clone()))
            .filter(|c| now.saturating_duration_since(c.last_viewed) < CACHE_TTL)
        {
            c.last_viewed = now;
            self.model.chat = c.chat.clone();
            self.chat_scroll = c.scroll.clone();
            self.chat_loading_since = None;
        } else {
            self.model.chat.reset(new_view_id);
            self.chat_scroll.reset();
            self.chat_loading_since = Some(now);
            self.chat_loading_shown = false;
        }
    }

    pub fn mention_candidates(&self, filter: &str) -> Vec<&crate::tui::model::ActorRow> {
        let own = self.own_actor_id();
        let needle = filter.to_ascii_lowercase();
        let mut list: Vec<&crate::tui::model::ActorRow> = self
            .model
            .actors
            .values()
            .filter(|a| a.closed_ms.is_none())
            .filter(|a| own != Some(a.id.as_str()))
            .filter(|a| {
                needle.is_empty()
                    || a.name.to_ascii_lowercase().contains(&needle)
                    || a.id.to_ascii_lowercase().contains(&needle)
                    || a.description
                        .as_deref()
                        .is_some_and(|d| d.to_ascii_lowercase().contains(&needle))
            })
            .collect();
        list.sort_by(|a, b| {
            b.connected
                .cmp(&a.connected)
                .then_with(|| {
                    a.name
                        .to_ascii_lowercase()
                        .cmp(&b.name.to_ascii_lowercase())
                })
                .then_with(|| a.id.cmp(&b.id))
        });
        list
    }

    pub fn has_duplicate_actor_name(&self, name: &str) -> bool {
        self.model
            .actors
            .values()
            .filter(|a| a.closed_ms.is_none() && a.name == name)
            .count()
            > 1
    }

    pub fn recipient_label(&self, r: &Recipient) -> String {
        let same_name = self.has_duplicate_actor_name(&r.display_name)
            || self
                .active_recipients
                .iter()
                .filter(|other| other.display_name.eq_ignore_ascii_case(&r.display_name))
                .count()
                > 1;
        if same_name {
            let short: String = r.actor_id.chars().take(7).collect();
            format!("{} ({short})", r.display_name)
        } else {
            r.display_name.clone()
        }
    }

    fn after_composer_edit(&mut self) {
        self.update_mention_picker();
        self.sync_active_draft();
        self.clear_transient_notice();
    }

    fn update_mention_picker(&mut self) {
        let cursor = self.composer.cursor_byte_offset();
        let before = &self.composer.text[..cursor.min(self.composer.text.len())];
        // Find the start of the current word (after last whitespace or start of string).
        let word_start = before
            .rfind(|c: char| c.is_whitespace())
            .map(|i| i + before[i..].chars().next().map_or(1, char::len_utf8))
            .unwrap_or(0);
        if self
            .dismissed_mention_start
            .is_some_and(|s| s != word_start)
        {
            self.dismissed_mention_start = None;
        }
        let word = &before[word_start..];
        if let Some(filter) = word.strip_prefix('@') {
            if self.dismissed_mention_start == Some(word_start) {
                self.mention_picker = None;
                return;
            }
            let count = self.mention_candidates(filter).len();
            if count == 0 {
                self.mention_picker = None;
                self.dismissed_mention_start = Some(word_start);
                return;
            }
            let prev_sel = self
                .mention_picker
                .as_ref()
                .filter(|p| p.trigger_start == word_start)
                .map(|p| p.selected)
                .unwrap_or(0);
            self.mention_picker = Some(MentionPicker {
                trigger_start: word_start,
                filter: filter.to_owned(),
                selected: prev_sel.min(count - 1),
            });
        } else {
            self.mention_picker = None;
            self.dismissed_mention_start = None;
        }
    }

    fn insert_selected_mention(&mut self) {
        let Some(picker) = self.mention_picker.clone() else {
            return;
        };
        let candidates = self.mention_candidates(&picker.filter);
        let Some(actor) = candidates.get(picker.selected).copied().cloned() else {
            self.mention_picker = None;
            return;
        };
        let cursor = self.composer.cursor_byte_offset();
        // Remove the typed `@query` from the draft; nothing about the recipient enters the text.
        self.composer
            .replace_byte_range(picker.trigger_start, cursor, "");
        if !self
            .active_recipients
            .iter()
            .any(|r| r.actor_id == actor.id)
        {
            self.active_recipients.push(Recipient {
                actor_id: actor.id,
                display_name: actor.name,
            });
        }
        self.mention_picker = None;
        self.dismissed_mention_start = None;
        self.sync_active_draft();
        self.clear_transient_notice();
    }

    fn load_active_draft(&mut self) {
        let (draft_text, recipients) = self
            .current_draft_key()
            .and_then(|k| self.drafts.get(&k))
            .map(|d| (d.text.clone(), d.recipients.clone()))
            .unwrap_or_default();
        self.composer.set(&draft_text);
        self.active_recipients = recipients;
        self.mention_picker = None;
        self.dismissed_mention_start = None;
    }

    fn sync_active_draft(&mut self) {
        let Some(key) = self.current_draft_key() else {
            return;
        };
        if self.composer.text.is_empty() && self.active_recipients.is_empty() {
            if let Some(d) = self.drafts.get_mut(&key) {
                d.text.clear();
                d.recipients.clear();
                if !d.sending {
                    d.pending_key = None;
                }
            }
        } else {
            let entry = self.drafts.entry(key).or_default();
            entry.text = self.composer.text.clone();
            entry.recipients = self.active_recipients.clone();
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
                expires_at: None,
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
                expires_at: None,
            });
            return;
        }

        // Target `/` by path; files and folders by stable resource ID when known,
        // plus any explicit recipients in the recipient line.
        let primary_to = if self.canvas_target.path == "/" {
            "/".to_owned()
        } else {
            self.canvas_target
                .id
                .clone()
                .unwrap_or_else(|| self.canvas_target.path.clone())
        };
        let mut to = vec![primary_to];
        for r in &self.active_recipients {
            if !to.iter().any(|existing| existing == &r.actor_id) {
                to.push(r.actor_id.clone());
            }
        }

        let draft_key = self.canvas_target.draft_key();
        let entry = self
            .drafts
            .entry((ting_id.clone(), draft_key.clone()))
            .or_default();
        if entry.sending {
            return;
        }
        entry.text = raw.clone();
        entry.recipients = self.active_recipients.clone();
        // Reuse the idempotency key only when both text and full `to` list match.
        let idempotency_key = match &entry.pending_key {
            Some((prev_text, prev_to, key)) if *prev_text == raw && *prev_to == to => key.clone(),
            _ => {
                let k = random_key();
                entry.pending_key = Some((raw.clone(), to.clone(), k.clone()));
                k
            }
        };
        entry.sending = true;

        self.notice = Some(Notice {
            text: "Sending…".to_owned(),
            is_error: false,
            expires_at: None,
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
            || self.older_retry_at.is_some_and(|t| Instant::now() < t)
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
            self.current_chat_include_below(),
        );
        let subtree = self.current_chat_include_below() && self.canvas_target.path != "/";
        self.outbound.push(NetCommand::LoadOlderMessages {
            ting_id,
            view_id: self.model.chat.view_id.clone(),
            to,
            subtree,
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
        // Wait for join to succeed before opening ting-scoped views when
        // authenticated, so the server never rejects them with 403.
        if matches!(self.identity, IdentityMode::Registered { .. })
            && !self.joined_tings.contains(ting_id)
        {
            return views;
        }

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
        let chat_id = self.live_chat_view_id();
        let to = chat_to_filter(
            &self.canvas_target.path,
            self.canvas_target.kind,
            self.canvas_target.id.as_deref(),
            self.current_chat_include_below(),
        );
        let subtree = self.current_chat_include_below() && self.canvas_target.path != "/";
        views.insert(
            chat_id,
            messages_query(ting_id, to.as_deref(), subtree, None, 50),
        );

        // File view: only request `content` while File view is shown.
        if self.canvas_view == CanvasView::File && self.canvas_target.kind == ResourceKind::File {
            let file_id = self.canvas_target.file_view_id();
            let q = if let Some(rid) = &self.canvas_target.id {
                json!({
                    "type": "resource",
                    "ting": ting_id,
                    "id": rid,
                    "include": ["content", "workflow", "messages"]
                })
            } else {
                json!({
                    "type": "resource",
                    "ting": ting_id,
                    "path": self.canvas_target.path,
                    "include": ["content", "workflow", "messages"]
                })
            };
            views.insert(file_id, q);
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
        let active_folders: BTreeSet<String> = self.active_folder_views().into_iter().collect();
        self.model.retain_folders(&active_folders);
        let views = self.compute_views();
        if views != self.last_views {
            self.views_generation = self.views_generation.wrapping_add(1);
            let gen_now = self.views_generation;
            for (k, v) in &views {
                if self.last_views.get(k) != Some(v) {
                    self.view_opened_gen.insert(k.clone(), gen_now);
                }
            }
            self.view_opened_gen.retain(|k, _| views.contains_key(k));
            self.last_views = views.clone();
            self.outbound.push(NetCommand::SetViews {
                generation: gen_now,
                views,
            });
        }
    }

    pub fn status_hints(&self) -> String {
        if let ConnectionState::Fatal(ref msg) = self.connection {
            return format!("Stopped: {} · Ctrl+C quit", sanitize_inline(msg));
        }
        let mut parts = Vec::new();
        match self.focus {
            Focus::Tree if self.header_selected => {
                parts.push("Enter switch ting");
                parts.push("↓ tree");
                parts.push("? help");
            }
            Focus::Tree => {
                let on_file = matches!(
                    self.tree_rows.get(self.selected_index),
                    Some(TreeRow::Node {
                        kind: ResourceKind::File,
                        ..
                    })
                );
                if on_file {
                    parts.push("←→ file/chat");
                } else {
                    parts.push("←→ open/close");
                }
                if on_file && self.cursor_stop == CursorStop::Name {
                    parts.push("Enter read");
                } else {
                    parts.push("Enter write");
                }
                parts.push("Ctrl+P find");
                parts.push("? help");
            }
            Focus::Canvas if self.canvas_view == CanvasView::File => {
                parts.push("Esc tree");
                parts.push("→ chat");
                parts.push("/ find");
                parts.push("? help");
            }
            Focus::Canvas => {
                parts.push("Esc tree");
                if self.composer_active() {
                    parts.push("Enter send");
                    parts.push("@ recipient");
                }
                parts.push("F1 help");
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
        app.apply_net_event(NetEvent::LiveBatch {
            generation: None,
            ting: None,
            changes: vec![json!({
                "view": "tings",
                "snapshot": [{"id": "t-61tyx", "slug": "release-review", "title": "Release review", "state": "live", "joined": true}],
                "more": false
            })],
            warnings: vec![],
        });
        let batch = json!([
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
            generation: None,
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
            generation: None,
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
        app.on_paste("First line\n\nBody text", t0);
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
            ting_id: app.active_ting.clone().unwrap(),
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
            ting_id: app.active_ting.clone().unwrap(),
            draft_key: app.canvas_target.draft_key(),
            sent_text: "First line\n\nBody text".into(),
            result: Ok(()),
        });
        assert!(app.composer.text.is_empty());
    }

    #[test]
    fn folder_views_capped_at_50() {
        let mut app = App::new(false, Some("t-61tyx".into()));
        seed_tree(&mut app);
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

        // On `/` (folder), both stops show Chat.
        assert_eq!(app.canvas_view, CanvasView::Chat);
        app.on_key(key(KeyCode::Right), t0);
        assert_eq!(app.cursor_stop, CursorStop::Chat);
        assert_eq!(app.canvas_view, CanvasView::Chat);
        app.on_key(key(KeyCode::Left), t0);
        assert_eq!(app.cursor_stop, CursorStop::Name);

        // Open `/README.md` (file): Name stop = File; Right moves to Chat stop = Chat; Left returns to File.
        app.on_key(key(KeyCode::Down), t0);
        app.on_key(key(KeyCode::Down), t0);
        app.on_key(key(KeyCode::Enter), t0);
        assert_eq!(app.canvas_target.path, "/README.md");
        assert_eq!(app.canvas_view, CanvasView::File);
        app.on_key(key(KeyCode::Right), t0);
        assert_eq!(app.canvas_view, CanvasView::Chat);
        app.on_key(key(KeyCode::Left), t0);
        assert_eq!(app.canvas_view, CanvasView::File);
    }

    #[test]
    fn one_cursor_transitions_table() {
        // Tree layout:
        //   /            (folder, open, own=0, total=5)
        //   /design      (folder, closed, own=0, total=3)
        //     /design/a.md (file, own=0)
        //     /design/b.md (file, own=3)
        //   /notes       (folder, closed, own=2, total=2)
        //     /notes/n.md  (file, own=0)
        //   /README.md   (file, own=2)
        //   /empty.md    (file, own=0)
        fn make_app() -> App {
            let mut app = App::new(false, Some("t-61tyx".into()));
            app.terminal_size = (120, 40);
            let changes = vec![
                serde_json::json!({
                    "view": "root",
                    "snapshot": [{"id":"res-root","path":"/","kind":"folder","messages":{"count":0,"total":5}}]
                }),
                serde_json::json!({
                    "view": "folder:/",
                    "snapshot": [
                        {"id":"res-design","path":"/design","kind":"folder","messages":{"count":0,"total":3}},
                        {"id":"res-notes","path":"/notes","kind":"folder","messages":{"count":2,"total":2}},
                        {"id":"res-readme","path":"/README.md","kind":"file","messages":{"count":2}},
                        {"id":"res-empty","path":"/empty.md","kind":"file","messages":{"count":0}}
                    ]
                }),
                serde_json::json!({
                    "view": "folder:/design",
                    "snapshot": [
                        {"id":"res-a","path":"/design/a.md","kind":"file","messages":{"count":0}},
                        {"id":"res-b","path":"/design/b.md","kind":"file","messages":{"count":3}}
                    ]
                }),
                serde_json::json!({
                    "view": "folder:/notes",
                    "snapshot": [
                        {"id":"res-n","path":"/notes/n.md","kind":"file","messages":{"count":0}}
                    ]
                }),
            ];
            app.model.apply_changes(&changes, "");
            app.rebuild_tree_and_preserve_selection();
            app
        }

        struct Case {
            name: &'static str,
            start_path: &'static str,
            start_stop: CursorStop,
            start_expanded: &'static [&'static str],
            dir: KeyCode,
            want_path: &'static str,
            want_stop: CursorStop,
            want_expanded: &'static [&'static str],
            want_view: CanvasView,
        }

        let cases = [
            Case {
                name: "Right on closed folder name opens it",
                start_path: "/design",
                start_stop: CursorStop::Name,
                start_expanded: &["/"],
                dir: KeyCode::Right,
                want_path: "/design",
                want_stop: CursorStop::Name,
                want_expanded: &["/", "/design"],
                want_view: CanvasView::Chat,
            },
            Case {
                name: "Left on open folder name closes it (reverse of Right)",
                start_path: "/design",
                start_stop: CursorStop::Name,
                start_expanded: &["/", "/design"],
                dir: KeyCode::Left,
                want_path: "/design",
                want_stop: CursorStop::Name,
                want_expanded: &["/"],
                want_view: CanvasView::Chat,
            },
            Case {
                name: "Right on open folder name moves to its chat marker",
                start_path: "/design",
                start_stop: CursorStop::Name,
                start_expanded: &["/", "/design"],
                dir: KeyCode::Right,
                want_path: "/design",
                want_stop: CursorStop::Chat,
                want_expanded: &["/", "/design"],
                want_view: CanvasView::Chat,
            },
            Case {
                name: "Left on folder chat marker returns to name",
                start_path: "/design",
                start_stop: CursorStop::Chat,
                start_expanded: &["/", "/design"],
                dir: KeyCode::Left,
                want_path: "/design",
                want_stop: CursorStop::Name,
                want_expanded: &["/", "/design"],
                want_view: CanvasView::Chat,
            },
            Case {
                name: "Right on file name moves to its chat marker (File -> Chat)",
                start_path: "/README.md",
                start_stop: CursorStop::Name,
                start_expanded: &["/"],
                dir: KeyCode::Right,
                want_path: "/README.md",
                want_stop: CursorStop::Chat,
                want_expanded: &["/"],
                want_view: CanvasView::Chat,
            },
            Case {
                name: "Left on file chat marker returns to name (Chat -> File)",
                start_path: "/README.md",
                start_stop: CursorStop::Chat,
                start_expanded: &["/"],
                dir: KeyCode::Left,
                want_path: "/README.md",
                want_stop: CursorStop::Name,
                want_expanded: &["/"],
                want_view: CanvasView::File,
            },
            Case {
                name: "Left on file name moves to parent folder name",
                start_path: "/design/b.md",
                start_stop: CursorStop::Name,
                start_expanded: &["/", "/design"],
                dir: KeyCode::Left,
                want_path: "/design",
                want_stop: CursorStop::Name,
                want_expanded: &["/", "/design"],
                want_view: CanvasView::Chat,
            },
            Case {
                name: "Right on closed folder chat marker (own=0) opens and jumps to first chat inside",
                start_path: "/design",
                start_stop: CursorStop::Chat,
                start_expanded: &["/"],
                dir: KeyCode::Right,
                want_path: "/design/b.md",
                want_stop: CursorStop::Chat,
                want_expanded: &["/", "/design"],
                want_view: CanvasView::Chat,
            },
            Case {
                name: "Right on closed folder chat marker (own>0) opens and stays on folder own chat",
                start_path: "/notes",
                start_stop: CursorStop::Chat,
                start_expanded: &["/"],
                dir: KeyCode::Right,
                want_path: "/notes",
                want_stop: CursorStop::Chat,
                want_expanded: &["/", "/notes"],
                want_view: CanvasView::Chat,
            },
            Case {
                name: "Down on names moves to next visible row",
                start_path: "/design",
                start_stop: CursorStop::Name,
                start_expanded: &["/"],
                dir: KeyCode::Down,
                want_path: "/notes",
                want_stop: CursorStop::Name,
                want_expanded: &["/"],
                want_view: CanvasView::Chat,
            },
            Case {
                name: "Up on names moves to previous visible row",
                start_path: "/README.md",
                start_stop: CursorStop::Name,
                start_expanded: &["/"],
                dir: KeyCode::Up,
                want_path: "/notes",
                want_stop: CursorStop::Name,
                want_expanded: &["/"],
                want_view: CanvasView::Chat,
            },
            Case {
                name: "Down on chat markers skips rows without messages",
                start_path: "/design/b.md",
                start_stop: CursorStop::Chat,
                start_expanded: &["/", "/design"],
                dir: KeyCode::Down,
                want_path: "/notes",
                want_stop: CursorStop::Chat,
                want_expanded: &["/", "/design"],
                want_view: CanvasView::Chat,
            },
            Case {
                name: "Down on chat markers stays put at last row with messages",
                start_path: "/README.md",
                start_stop: CursorStop::Chat,
                start_expanded: &["/"],
                dir: KeyCode::Down,
                want_path: "/README.md",
                want_stop: CursorStop::Chat,
                want_expanded: &["/"],
                want_view: CanvasView::Chat,
            },
            Case {
                name: "Up on chat markers skips rows without messages and stays put at top",
                start_path: "/design",
                start_stop: CursorStop::Chat,
                start_expanded: &["/"],
                dir: KeyCode::Up,
                want_path: "/design",
                want_stop: CursorStop::Chat,
                want_expanded: &["/"],
                want_view: CanvasView::Chat,
            },
            Case {
                name: "Right on zero-message file name reaches empty chat stop",
                start_path: "/empty.md",
                start_stop: CursorStop::Name,
                start_expanded: &["/"],
                dir: KeyCode::Right,
                want_path: "/empty.md",
                want_stop: CursorStop::Chat,
                want_expanded: &["/"],
                want_view: CanvasView::Chat,
            },
        ];

        let modes = [
            (Focus::Tree, KeyModifiers::NONE),
            (Focus::Tree, KeyModifiers::SHIFT),
            (Focus::Canvas, KeyModifiers::SHIFT),
        ];

        for (focus, mods) in modes {
            for c in &cases {
                let mut app = make_app();
                app.expanded = c.start_expanded.iter().map(|s| (*s).to_owned()).collect();
                app.rebuild_tree_and_preserve_selection();
                let idx = app
                    .tree_rows
                    .iter()
                    .position(|r| r.path() == Some(c.start_path))
                    .unwrap_or_else(|| panic!("{}: start_path {} not found", c.name, c.start_path));
                let t0 = Instant::now();
                app.cursor_stop = c.start_stop;
                app.select_index(idx, t0);
                app.canvas_follow_at = None;
                app.open_selected_in_canvas();
                app.focus = focus;
                // Re-seed closed subfolder listings that `retain_folders` pruned during setup.
                let sub_changes = vec![
                    serde_json::json!({
                        "view": "folder:/design",
                        "snapshot": [
                            {"id":"res-a","path":"/design/a.md","kind":"file","messages":{"count":0}},
                            {"id":"res-b","path":"/design/b.md","kind":"file","messages":{"count":3}}
                        ]
                    }),
                    serde_json::json!({
                        "view": "folder:/notes",
                        "snapshot": [
                            {"id":"res-n","path":"/notes/n.md","kind":"file","messages":{"count":0}}
                        ]
                    }),
                ];
                app.model.apply_changes(&sub_changes, "");

                app.on_key(key_mod(c.dir, mods), t0);
                // Flush follow debounce if in Tree focus with plain arrows.
                if let Some(at) = app.canvas_follow_at {
                    app.tick(at + Duration::from_millis(1));
                }

                assert_eq!(
                    app.focus, focus,
                    "{} ({focus:?}, {mods:?}): focus changed",
                    c.name
                );
                assert_eq!(
                    app.selected_path, c.want_path,
                    "{} ({focus:?}, {mods:?}): path",
                    c.name
                );
                assert_eq!(
                    app.cursor_stop, c.want_stop,
                    "{} ({focus:?}, {mods:?}): stop",
                    c.name
                );
                assert_eq!(
                    app.canvas_view, c.want_view,
                    "{} ({focus:?}, {mods:?}): view",
                    c.name
                );
                let want_exp: BTreeSet<String> =
                    c.want_expanded.iter().map(|s| (*s).to_owned()).collect();
                assert_eq!(
                    app.expanded, want_exp,
                    "{} ({focus:?}, {mods:?}): expanded",
                    c.name
                );
            }
        }
    }

    #[test]
    fn view_cache_restores_content_and_scroll_and_expires_after_30m() {
        let mut app = App::new(false, Some("t-61tyx".into()));
        seed_tree(&mut app);
        let t0 = Instant::now();

        // Open `/README.md` and deliver a file snapshot, then scroll down.
        app.on_key(key(KeyCode::Down), t0);
        app.on_key(key(KeyCode::Down), t0);
        app.open_target_in_canvas_with_view(
            NodeTarget {
                path: "/README.md".into(),
                id: Some("res-readme".into()),
                kind: ResourceKind::File,
                name: "README.md".into(),
            },
            None,
            t0,
        );
        let file_vid = app.canvas_target.file_view_id();
        app.model.file.loaded = true;
        app.model.file.resource = Some(crate::tui::model::ResourceRow {
            id: "res-readme".into(),
            path: "/README.md".into(),
            kind: ResourceKind::File,
            children: None,
            messages: crate::tui::model::MessageCount::default(),
            workflow: None,
            size: Some(12),
            format: Some("text".into()),
            storage: Some("inline".into()),
            owner: None,
            revision: Some(1),
            updated_ms: Some(1000),
            content: Some("hello cached".into()),
        });
        app.file_scroll.max_scroll = 50;
        app.file_scroll.scroll = 17;
        assert_eq!(app.model.file.view_id, file_vid);

        // Switch away to `/` and back within 5 minutes -> restored immediately with scroll 17.
        app.open_target_in_canvas_with_view(NodeTarget::root(), None, t0 + Duration::from_secs(10));
        app.open_target_in_canvas_with_view(
            NodeTarget {
                path: "/README.md".into(),
                id: Some("res-readme".into()),
                kind: ResourceKind::File,
                name: "README.md".into(),
            },
            None,
            t0 + Duration::from_secs(300),
        );
        assert!(app.model.file.loaded);
        assert_eq!(
            app.model
                .file
                .resource
                .as_ref()
                .and_then(|r| r.content.as_deref()),
            Some("hello cached")
        );
        assert_eq!(app.file_scroll.scroll, 17);

        // Switch away and return after 31 minutes -> cache expired, content & scroll reset.
        app.open_target_in_canvas_with_view(
            NodeTarget::root(),
            None,
            t0 + Duration::from_secs(301),
        );
        app.open_target_in_canvas_with_view(
            NodeTarget {
                path: "/README.md".into(),
                id: Some("res-readme".into()),
                kind: ResourceKind::File,
                name: "README.md".into(),
            },
            None,
            t0 + Duration::from_secs(301 + 31 * 60),
        );
        assert!(!app.model.file.loaded);
        assert_eq!(app.file_scroll.scroll, 0);
    }

    #[test]
    fn right_on_closed_folder_chat_jumps_when_children_arrive_late() {
        let t0 = Instant::now();

        // Case A: closed `/src` (own=0, total=2) not yet loaded; Right on chat marker
        // opens it and jumps to `/src/b.md` when `folder:/src` arrives later.
        let mut app = App::new(false, Some("t-61tyx".into()));
        app.active_ting = Some("t-61tyx".into());
        app.terminal_size = (120, 40);
        app.sync_views();
        app.apply_net_event(NetEvent::LiveBatch {
            generation: Some(app.views_generation),
            ting: Some("t-61tyx".into()),
            changes: vec![
                json!({"view": "root", "snapshot": [{"id":"res-root","path":"/","kind":"folder","messages":{"count":0,"total":2}}]}),
                json!({"view": "folder:/", "snapshot": [{"id":"res-src","path":"/src","kind":"folder","messages":{"count":0,"total":2}}]}),
            ],
            warnings: vec![],
        });
        app.on_key(key(KeyCode::Down), t0); // `/src` Name
        app.cursor_stop = CursorStop::Chat;
        app.on_key(key(KeyCode::Right), t0); // opens `/src`, sets pending_first_chat_in
        assert!(app.expanded.contains("/src"));
        assert_eq!(app.pending_first_chat_in.as_deref(), Some("/src"));
        assert_eq!(app.selected_path, "/src");

        app.apply_net_event(NetEvent::LiveBatch {
            generation: Some(app.views_generation),
            ting: Some("t-61tyx".into()),
            changes: vec![json!({
                "view": "folder:/src",
                "snapshot": [
                    {"id":"res-a","path":"/src/a.md","kind":"file","messages":{"count":0}},
                    {"id":"res-b","path":"/src/b.md","kind":"file","messages":{"count":2}}
                ]
            })],
            warnings: vec![],
        });
        assert_eq!(app.selected_path, "/src/b.md");
        assert_eq!(app.cursor_stop, CursorStop::Chat);
        assert_eq!(app.canvas_target.path, "/src/b.md");
        assert!(app.pending_first_chat_in.is_none());

        // Case B: folder has no direct file chats, only a closed subfolder with messages.
        let mut app = App::new(false, Some("t-61tyx".into()));
        app.active_ting = Some("t-61tyx".into());
        app.terminal_size = (120, 40);
        app.sync_views();
        app.apply_net_event(NetEvent::LiveBatch {
            generation: Some(app.views_generation),
            ting: Some("t-61tyx".into()),
            changes: vec![
                json!({"view": "root", "snapshot": [{"id":"res-root","path":"/","kind":"folder","messages":{"count":0,"total":3}}]}),
                json!({"view": "folder:/", "snapshot": [{"id":"res-src","path":"/src","kind":"folder","messages":{"count":0,"total":3}}]}),
            ],
            warnings: vec![],
        });
        app.on_key(key(KeyCode::Down), t0);
        app.cursor_stop = CursorStop::Chat;
        app.on_key(key(KeyCode::Right), t0);
        app.apply_net_event(NetEvent::LiveBatch {
            generation: Some(app.views_generation),
            ting: Some("t-61tyx".into()),
            changes: vec![json!({
                "view": "folder:/src",
                "snapshot": [
                    {"id":"res-sub","path":"/src/sub","kind":"folder","messages":{"count":0,"total":3}},
                    {"id":"res-empty","path":"/src/empty.md","kind":"file","messages":{"count":0}}
                ]
            })],
            warnings: vec![],
        });
        assert_eq!(app.selected_path, "/src/sub");
        assert_eq!(app.cursor_stop, CursorStop::Chat);

        // Case C: pressing a key while waiting cancels the pending jump.
        let mut app = App::new(false, Some("t-61tyx".into()));
        app.active_ting = Some("t-61tyx".into());
        app.terminal_size = (120, 40);
        app.sync_views();
        app.apply_net_event(NetEvent::LiveBatch {
            generation: Some(app.views_generation),
            ting: Some("t-61tyx".into()),
            changes: vec![
                json!({"view": "root", "snapshot": [{"id":"res-root","path":"/","kind":"folder","messages":{"count":0,"total":2}}]}),
                json!({"view": "folder:/", "snapshot": [{"id":"res-src","path":"/src","kind":"folder","messages":{"count":0,"total":2}}]}),
            ],
            warnings: vec![],
        });
        app.on_key(key(KeyCode::Down), t0);
        app.cursor_stop = CursorStop::Chat;
        app.on_key(key(KeyCode::Right), t0);
        assert_eq!(app.pending_first_chat_in.as_deref(), Some("/src"));
        app.on_key(key(KeyCode::Left), t0); // user moves back to Name while waiting
        assert!(app.pending_first_chat_in.is_none());
        app.apply_net_event(NetEvent::LiveBatch {
            generation: Some(app.views_generation),
            ting: Some("t-61tyx".into()),
            changes: vec![json!({
                "view": "folder:/src",
                "snapshot": [{"id":"res-b","path":"/src/b.md","kind":"file","messages":{"count":2}}]
            })],
            warnings: vec![],
        });
        assert_eq!(app.selected_path, "/src");
        assert_eq!(app.cursor_stop, CursorStop::Name);
    }

    #[test]
    fn folder_chat_scope_follows_open_and_closed_state() {
        let mut app = App::new(false, Some("t-61tyx".into()));
        seed_tree(&mut app);
        let t0 = Instant::now();

        // Root `/` starts open -> own messages only (`chat:root:self`).
        assert!(!app.current_chat_include_below());
        assert_eq!(app.current_chat_view_id(), "chat:root:self");

        // Closing `/` switches it to all messages in the ting (`chat:root:below`).
        app.on_key(key(KeyCode::Left), t0);
        assert!(app.current_chat_include_below());
        assert_eq!(app.current_chat_view_id(), "chat:root:below");

        // Opening `/` returns to own messages only.
        app.on_key(key(KeyCode::Right), t0);
        assert!(!app.current_chat_include_below());
        assert_eq!(app.current_chat_view_id(), "chat:root:self");
        seed_tree(&mut app);

        // `/design` starts closed -> includes everything below (`chat:dir:/design:below`).
        app.on_key(key(KeyCode::Down), t0);
        app.on_key(key(KeyCode::Enter), t0);
        assert_eq!(app.canvas_target.path, "/design");
        assert!(app.current_chat_include_below());
        assert_eq!(app.current_chat_view_id(), "chat:dir:/design:below");
    }

    #[test]
    fn recipient_picker_adds_removes_and_sends_without_inserting_at_name_in_text() {
        let mut app = App::new(true, Some("t-61tyx".into()));
        app.apply_net_event(NetEvent::StatusChecked(IdentityCheck::Registered {
            actor_id: "i-self".into(),
            name: "Simen".into(),
        }));
        seed_tree(&mut app);
        app.joined_tings.insert("t-61tyx".into());
        app.apply_net_event(NetEvent::LiveBatch {
            generation: None,
            ting: Some("t-61tyx".into()),
            changes: vec![json!({
                "view": "actors",
                "snapshot": [
                    {"id": "i-self", "name": "Simen", "kind": "human", "connected": true},
                    {"id": "i-bea", "name": "Bea", "kind": "human", "connected": true, "description": "Release lead"},
                    {"id": "i-mira", "name": "Mira", "kind": "agent", "connected": true, "description": "Reviewer"},
                    {"id": "i-closed", "name": "Old", "kind": "human", "connected": false, "closed_ms": 12345}
                ]
            })],
            warnings: vec![],
        });
        let t0 = Instant::now();
        app.focus = Focus::Canvas;

        // Type `@B` -> picker opens with Bea only (self and closed excluded).
        app.on_key(key(KeyCode::Char('@')), t0);
        app.on_key(key(KeyCode::Char('B')), t0);
        let picker = app.mention_picker.as_ref().expect("picker open");
        let cands = app.mention_candidates(&picker.filter);
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].id, "i-bea");

        // Tab removes `@B` from the draft and adds Bea to recipients (no `@Bea` in text).
        app.on_key(key(KeyCode::Tab), t0);
        assert!(app.mention_picker.is_none());
        assert_eq!(app.composer.text, "");
        assert_eq!(app.active_recipients.len(), 1);
        assert_eq!(app.active_recipients[0].actor_id, "i-bea");

        // Choosing Bea again changes nothing (no duplicate).
        app.on_key(key(KeyCode::Char('@')), t0);
        app.on_key(key(KeyCode::Char('B')), t0);
        app.on_key(key(KeyCode::Enter), t0);
        assert_eq!(app.active_recipients.len(), 1);
        assert_eq!(app.composer.text, "");

        // Add Mira too, then type body text; editing text never changes recipients.
        app.on_key(key(KeyCode::Char('@')), t0);
        app.on_key(key(KeyCode::Char('M')), t0);
        app.on_key(key(KeyCode::Enter), t0);
        assert_eq!(app.active_recipients.len(), 2);
        for ch in "please check".chars() {
            app.on_key(key(KeyCode::Char(ch)), t0);
        }
        assert_eq!(app.composer.text, "please check");
        assert_eq!(app.active_recipients.len(), 2);

        // Backspace at the very start of the text removes the last recipient (Mira).
        app.on_key(key(KeyCode::Home), t0);
        app.on_key(key(KeyCode::Backspace), t0);
        assert_eq!(app.active_recipients.len(), 1);
        assert_eq!(app.active_recipients[0].actor_id, "i-bea");
        assert_eq!(app.composer.text, "please check");

        // Send -> `to` holds `["/", "i-bea"]`, `tldr` is `"please check"` (no `@Name`), `body` is None.
        app.outbound.clear();
        app.on_key(key(KeyCode::Enter), t0);
        let sent = app.outbound.iter().find_map(|c| match c {
            NetCommand::SendMessage { to, tldr, body, .. } => {
                Some((to.clone(), tldr.clone(), body.clone()))
            }
            _ => None,
        });
        assert_eq!(
            sent,
            Some((
                vec!["/".to_owned(), "i-bea".to_owned()],
                "please check".to_owned(),
                None
            ))
        );

        // Failed send keeps draft and recipients.
        app.apply_net_event(NetEvent::SendResult {
            ting_id: "t-61tyx".into(),
            draft_key: "/".into(),
            sent_text: app.composer.text.clone(),
            result: Err("actor i-bea is closed".into()),
        });
        assert_eq!(app.active_recipients.len(), 1);
        assert_eq!(app.composer.text, "please check");

        // Successful send clears both text and recipients.
        app.apply_net_event(NetEvent::SendResult {
            ting_id: "t-61tyx".into(),
            draft_key: "/".into(),
            sent_text: app.composer.text.clone(),
            result: Ok(()),
        });
        assert!(app.active_recipients.is_empty());
        assert!(app.composer.text.is_empty());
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

    #[test]
    fn folder_eviction_drops_farthest_and_reloads_on_scroll_back() {
        let mut app = App::new(false, Some("t-61tyx".into()));
        seed_tree(&mut app);
        let mut root_items = Vec::new();
        for i in 0..65 {
            let path = format!("/d-{i:03}");
            app.expanded.insert(path.clone());
            root_items.push(json!({"id": format!("res-{i:03}"), "path": path, "kind": "folder"}));
        }
        app.apply_net_event(NetEvent::LiveBatch {
            generation: None,
            ting: Some("t-61tyx".into()),
            changes: vec![
                json!({"view": "root", "snapshot": [{"id": "res-root", "path": "/", "kind": "folder"}], "more": false}),
                json!({"view": "folder:/", "snapshot": root_items, "more": false}),
            ],
            warnings: vec![],
        });
        app.tree_viewport_height = 10;
        app.tree_scroll = 0;
        let top_views = app.compute_views();
        assert!(top_views.contains_key("folder:/d-000"));
        assert!(!top_views.contains_key("folder:/d-064"));

        // Scroll to the bottom: far top folders are evicted, bottom folders loaded.
        app.tree_scroll = 56;
        let bottom_views = app.compute_views();
        assert!(!bottom_views.contains_key("folder:/d-000"));
        assert!(bottom_views.contains_key("folder:/d-064"));

        // Scrolling back to top re-subscribes `/d-000`.
        app.tree_scroll = 0;
        app.sync_views();
        let cmds = app.drain_outbound();
        assert!(
            cmds.iter()
                .any(|c| matches!(c, NetCommand::SetViews { views: v, .. } if v.contains_key("folder:/d-000")))
        );
    }

    #[test]
    fn file_view_live_update_preserves_scroll() {
        let mut app = App::new(false, Some("t-61tyx".into()));
        seed_tree(&mut app);
        let t0 = Instant::now();
        app.on_key(key(KeyCode::Down), t0);
        app.on_key(key(KeyCode::Down), t0);
        app.on_key(key(KeyCode::Enter), t0);
        assert_eq!(app.canvas_view, CanvasView::File);

        let file_view_id = app.canvas_target.file_view_id();
        app.apply_net_event(NetEvent::LiveBatch {
            generation: Some(2),
            ting: Some("t-61tyx".into()),
            changes: vec![json!({
                "view": file_view_id,
                "snapshot": [{
                    "id": "res-readme",
                    "path": "/README.md",
                    "kind": "file",
                    "format": "text",
                    "storage": "inline",
                    "content": (0..60).map(|i| format!("Line {i}")).collect::<Vec<_>>().join("\n")
                }],
                "more": false
            })],
            warnings: vec![],
        });
        app.file_scroll.max_scroll = 40;
        app.file_scroll.scroll = 15;

        // Live content update must preserve scroll position.
        app.apply_net_event(NetEvent::LiveBatch {
            generation: Some(3),
            ting: Some("t-61tyx".into()),
            changes: vec![json!({
                "view": file_view_id,
                "upsert": [{
                    "id": "res-readme",
                    "path": "/README.md",
                    "kind": "file",
                    "format": "text",
                    "storage": "inline",
                    "content": (0..65).map(|i| format!("Updated {i}")).collect::<Vec<_>>().join("\n")
                }]
            })],
            warnings: vec![],
        });
        assert_eq!(app.file_scroll.scroll, 15);
        assert!(
            app.model
                .file
                .resource
                .as_ref()
                .unwrap()
                .content
                .as_deref()
                .unwrap()
                .starts_with("Updated 0")
        );
    }

    #[test]
    fn quick_open_names_search_debounce_supersede_and_parent_expansion() {
        let mut app = App::new(false, Some("t-61tyx".into()));
        seed_tree(&mut app);
        let t0 = Instant::now();

        app.on_key(key_mod(KeyCode::Char('p'), KeyModifiers::CONTROL), t0);
        assert!(matches!(app.overlay, Some(Overlay::QuickOpen(_))));
        let cmds = app.drain_outbound();
        assert!(
            cmds.iter()
                .any(|c| matches!(c, NetCommand::LoadAllNames { .. }))
        );

        // Deliver a deep unloaded path via NamesPage.
        app.apply_net_event(NetEvent::NamesPage {
            ting_id: "t-61tyx".into(),
            generation: 1,
            items: vec![
                json!({"id": "res-api", "path": "/design/api", "kind": "folder"}),
                json!({"id": "res-spec", "path": "/design/api/spec.md", "kind": "file"}),
            ],
            done: true,
            error: None,
        });

        // Type `spec` -> debounced 200ms before sending Search.
        for ch in "spec".chars() {
            app.on_key(key(KeyCode::Char(ch)), t0);
        }
        assert!(app.drain_outbound().is_empty());
        assert!(!app.tick(t0 + Duration::from_millis(100)));
        assert!(app.tick(t0 + Duration::from_millis(210)));
        let search_cmds = app.drain_outbound();
        assert_eq!(search_cmds.len(), 1);
        let seq1 = match &search_cmds[0] {
            NetCommand::Search { text, seq, .. } => {
                assert_eq!(text, "spec");
                *seq
            }
            other => panic!("expected Search, got {other:?}"),
        };

        // Typing another char and firing debounce supersedes seq1.
        app.on_key(key(KeyCode::Char('x')), t0 + Duration::from_millis(220));
        assert!(app.tick(t0 + Duration::from_millis(450)));
        let _ = app.drain_outbound();

        // Superseded response for seq1 is dropped!
        app.apply_net_event(NetEvent::SearchResult {
            seq: seq1,
            result: Ok(vec![
                json!({"id": "res-old", "path": "/old.md", "kind": "file", "excerpt": "stale"}),
            ]),
        });
        if let Some(Overlay::QuickOpen(s)) = &app.overlay {
            assert!(s.search_hits.is_empty());
        } else {
            panic!("expected QuickOpen");
        }

        // Backspace back to `spec` and press Enter to open `/design/api/spec.md`.
        app.on_key(key(KeyCode::Backspace), t0 + Duration::from_millis(460));
        app.on_key(key(KeyCode::Enter), t0 + Duration::from_millis(460));
        assert!(app.overlay.is_none());
        assert_eq!(app.canvas_target.path, "/design/api/spec.md");
        assert_eq!(app.canvas_view, CanvasView::File);
        assert!(app.expanded.contains("/design"));
        assert!(app.expanded.contains("/design/api"));
        assert_eq!(app.focus, Focus::Canvas);
    }

    #[test]
    fn registration_overlay_submit_and_esc_read_only() {
        let t0 = Instant::now();
        // Path 1: Esc continues read-only.
        let mut app = App::new(true, Some("t-61tyx".into()));
        let _ = app.drain_outbound();
        app.apply_net_event(NetEvent::StatusChecked(IdentityCheck::Unregistered));
        assert!(matches!(app.overlay, Some(Overlay::Register(_))));
        assert!(app.active_ting.is_none());

        app.on_key(key(KeyCode::Esc), t0);
        assert!(app.overlay.is_none());
        assert_eq!(app.identity, IdentityMode::Unregistered);
        assert_eq!(app.active_ting.as_deref(), Some("t-61tyx"));
        let cmds = app.drain_outbound();
        assert!(
            cmds.iter()
                .any(|c| matches!(c, NetCommand::UseAnonymousLive))
        );

        // Path 2: Empty name rejected, valid name submits and registers.
        let mut app2 = App::new(true, Some("t-61tyx".into()));
        let _ = app2.drain_outbound();
        app2.apply_net_event(NetEvent::StatusChecked(IdentityCheck::Unregistered));
        app2.on_key(key(KeyCode::Enter), t0);
        assert!(matches!(
            &app2.overlay,
            Some(Overlay::Register(f)) if f.error.is_some()
        ));
        for ch in "Simen".chars() {
            app2.on_key(key(KeyCode::Char(ch)), t0);
        }
        app2.on_key(key(KeyCode::Tab), t0);
        for ch in "Reviewer".chars() {
            app2.on_key(key(KeyCode::Char(ch)), t0);
        }
        app2.on_key(key(KeyCode::Enter), t0);
        let cmds = app2.drain_outbound();
        assert!(cmds.iter().any(|c| matches!(
            c,
            NetCommand::RegisterIam { name, description } if name == "Simen" && description == "Reviewer"
        )));

        app2.apply_net_event(NetEvent::IamRegistered(Ok((
            "iam-9".into(),
            "Simen".into(),
        ))));
        assert!(app2.overlay.is_none());
        assert_eq!(
            app2.identity,
            IdentityMode::Registered {
                actor_id: "iam-9".into(),
                name: "Simen".into()
            }
        );
        let cmds = app2.drain_outbound();
        assert!(
            cmds.iter()
                .any(|c| matches!(c, NetCommand::ReloadIdentityLive))
        );
        assert!(cmds.iter().any(|c| matches!(c, NetCommand::StartLease)));
    }

    #[test]
    fn ting_picker_auto_opens_for_multiple_tings_and_switches_on_ctrl_t() {
        let mut app = App::new(false, None);
        let t0 = Instant::now();
        app.apply_net_event(NetEvent::LiveBatch {
            generation: Some(1),
            ting: None,
            changes: vec![json!({
                "view": "tings",
                "snapshot": [
                    {"id": "t-1", "slug": "alpha", "title": "Alpha", "description": "First", "state": "live"},
                    {"id": "t-2", "slug": "beta", "title": "Beta", "description": "Second", "state": "live"}
                ],
                "more": false
            })],
            warnings: vec![],
        });
        assert!(matches!(app.overlay, Some(Overlay::TingPicker(_))));
        assert!(app.active_ting.is_none());

        // Move down to beta and press Enter.
        app.on_key(key(KeyCode::Down), t0);
        app.on_key(key(KeyCode::Enter), t0);
        assert!(app.overlay.is_none());
        assert_eq!(app.active_ting.as_deref(), Some("t-2"));

        // Ctrl+T reopens picker with beta highlighted; move up to alpha and switch.
        app.on_key(key_mod(KeyCode::Char('t'), KeyModifiers::CONTROL), t0);
        assert!(matches!(app.overlay, Some(Overlay::TingPicker(ref p)) if p.selected == 1));
        app.on_key(key(KeyCode::Up), t0);
        app.on_key(key(KeyCode::Enter), t0);
        assert_eq!(app.active_ting.as_deref(), Some("t-1"));
    }

    #[test]
    fn help_toggle_and_question_mark_in_composer() {
        let mut app = App::new(true, Some("t-61tyx".into()));
        app.apply_net_event(NetEvent::StatusChecked(IdentityCheck::Registered {
            actor_id: "iam-1".into(),
            name: "Simen".into(),
        }));
        seed_tree(&mut app);
        let t0 = Instant::now();

        // `?` in tree opens Help; `Esc` closes.
        app.on_key(key(KeyCode::Char('?')), t0);
        assert_eq!(app.overlay, Some(Overlay::Help));
        app.on_key(key(KeyCode::Esc), t0);
        assert!(app.overlay.is_none());

        // Enter composer on `/` -> `?` inserts into composer, `F1` opens Help.
        app.on_key(key(KeyCode::Enter), t0);
        assert!(app.composer_active());
        app.on_key(key(KeyCode::Char('?')), t0);
        assert!(app.overlay.is_none());
        assert_eq!(app.composer.text, "?");
        app.on_key(key(KeyCode::F(1)), t0);
        assert_eq!(app.overlay, Some(Overlay::Help));
        app.on_key(key(KeyCode::F(1)), t0);
        assert!(app.overlay.is_none());
    }

    #[test]
    fn authenticated_join_gates_ting_views_until_joined() {
        let mut app = App::new(true, Some("release-review".into()));
        app.apply_net_event(NetEvent::StatusChecked(IdentityCheck::Registered {
            actor_id: "iam-1".into(),
            name: "Simen".into(),
        }));
        app.drain_outbound();
        // Ting is not joined yet.
        app.apply_net_event(NetEvent::LiveBatch {
            generation: None,
            ting: None,
            changes: vec![json!({
                "view": "tings",
                "snapshot": [{"id": "t-1", "slug": "release-review", "title": "Release", "state": "live", "joined": false}],
                "more": false
            })],
            warnings: vec![],
        });
        let cmds = app.drain_outbound();
        assert!(
            cmds.iter()
                .any(|c| matches!(c, NetCommand::JoinTing { ting_id } if ting_id == "t-1"))
        );
        // Ting-scoped views must NOT be subscribed before join completes.
        assert!(!app.compute_views().contains_key(VIEW_ROOT));

        // Once JoinedTing succeeds, ting-scoped views are subscribed.
        app.apply_net_event(NetEvent::JoinedTing {
            ting_id: "t-1".into(),
            result: Ok(()),
        });
        assert!(app.compute_views().contains_key(VIEW_ROOT));
    }

    #[test]
    fn switch_ting_preserves_drafts_per_ting_and_node() {
        let mut app = App::new(false, Some("t-1".into()));
        app.apply_net_event(NetEvent::LiveBatch {
            generation: None,
            ting: None,
            changes: vec![json!({
                "view": "tings",
                "snapshot": [
                    {"id": "t-1", "slug": "one", "title": "One", "state": "live"},
                    {"id": "t-2", "slug": "two", "title": "Two", "state": "live"}
                ],
                "more": false
            })],
            warnings: vec![],
        });
        app.composer.set("Draft in ting one");
        app.sync_active_draft();
        app.switch_ting("t-2".into());
        assert!(app.composer.text.is_empty());
        app.composer.set("Draft in ting two");
        app.sync_active_draft();
        app.switch_ting("t-1".into());
        assert_eq!(app.composer.text, "Draft in ting one");
    }

    #[test]
    fn unknown_ting_shows_notice_and_opens_picker() {
        let mut app = App::new(false, Some("nosuch".into()));
        app.apply_net_event(NetEvent::LiveBatch {
            generation: None,
            ting: None,
            changes: vec![json!({
                "view": "tings",
                "snapshot": [{"id": "t-1", "slug": "real", "title": "Real", "state": "live"}],
                "more": false
            })],
            warnings: vec![],
        });
        assert!(app.active_ting.is_none());
        assert!(matches!(app.overlay, Some(Overlay::TingPicker(_))));
        assert!(
            app.active_notice()
                .is_some_and(|(m, err)| err && m.contains("nosuch"))
        );
    }

    #[test]
    fn failed_older_paging_backs_off_and_stale_replies_are_dropped() {
        let mut app = App::new(false, Some("t-61tyx".into()));
        seed_tree(&mut app);
        let chat_id = app.canvas_target.chat_view_id();
        app.apply_net_event(NetEvent::LiveBatch {
            generation: None,
            ting: Some("t-61tyx".into()),
            changes: vec![json!({
                "view": chat_id,
                "snapshot": [{"id": "m-10", "seq": 10, "tldr": "ten", "from": "a", "created_ms": 1}],
                "more": true
            })],
            warnings: vec![],
        });
        app.chat_scroll.follow_bottom = false;
        app.chat_scroll.near_top = true;
        assert!(app.maybe_request_older_messages());
        app.drain_outbound();

        // Wrong ting reply is ignored.
        app.apply_net_event(NetEvent::OlderMessages {
            ting_id: "t-other".into(),
            view_id: chat_id.clone(),
            before: 10,
            result: Ok((
                vec![json!({"id": "m-5", "seq": 5, "tldr": "wrong", "from": "a", "created_ms": 1})],
                false,
            )),
        });
        assert_eq!(app.model.chat.messages.len(), 1);

        // Error backs off retries.
        app.apply_net_event(NetEvent::OlderMessages {
            ting_id: "t-61tyx".into(),
            view_id: chat_id,
            before: 10,
            result: Err("timeout".into()),
        });
        assert!(!app.maybe_request_older_messages());
    }

    #[test]
    fn reconnect_snapshot_keeps_older_loaded_messages_and_marks_new() {
        let mut app = App::new(false, Some("t-61tyx".into()));
        seed_tree(&mut app);
        let chat_id = app.canvas_target.chat_view_id();
        app.apply_net_event(NetEvent::LiveBatch {
            generation: None,
            ting: Some("t-61tyx".into()),
            changes: vec![json!({
                "view": chat_id,
                "snapshot": [
                    {"id": "m-1", "seq": 1, "tldr": "old", "from": "a", "created_ms": 1},
                    {"id": "m-2", "seq": 2, "tldr": "mid", "from": "a", "created_ms": 2}
                ],
                "more": true
            })],
            warnings: vec![],
        });
        app.chat_scroll.follow_bottom = false;
        // Reconnect sends an overlapping snapshot with a newer message (seq 3).
        app.apply_net_event(NetEvent::LiveBatch {
            generation: None,
            ting: Some("t-61tyx".into()),
            changes: vec![json!({
                "view": chat_id,
                "snapshot": [
                    {"id": "m-2", "seq": 2, "tldr": "mid", "from": "a", "created_ms": 2},
                    {"id": "m-3", "seq": 3, "tldr": "new", "from": "a", "created_ms": 3}
                ],
                "more": true
            })],
            warnings: vec![],
        });
        assert_eq!(app.model.chat.messages.len(), 3);
        assert_eq!(app.model.chat.oldest_seq(), Some(1));
        assert!(app.chat_scroll.has_new_below);
    }

    #[test]
    fn stale_generation_and_wrong_ting_batches_are_dropped() {
        let mut app = App::new(false, Some("t-61tyx".into()));
        seed_tree(&mut app);
        let gen_now = app.views_generation;
        app.apply_net_event(NetEvent::LiveBatch {
            generation: Some(gen_now.saturating_sub(1)),
            ting: Some("t-61tyx".into()),
            changes: vec![json!({
                "view": "root",
                "snapshot": [{"id": "res-stale", "path": "/", "kind": "folder"}],
                "more": false
            })],
            warnings: vec![],
        });
        assert_eq!(app.model.root.as_ref().unwrap().id, "res-root");

        app.apply_net_event(NetEvent::LiveBatch {
            generation: Some(gen_now),
            ting: Some("t-other".into()),
            changes: vec![json!({
                "view": "root",
                "snapshot": [{"id": "res-other", "path": "/", "kind": "folder"}],
                "more": false
            })],
            warnings: vec![],
        });
        assert_eq!(app.model.root.as_ref().unwrap().id, "res-root");
    }

    #[test]
    fn names_index_replaces_removed_nodes_on_completion() {
        let mut app = App::new(false, Some("t-61tyx".into()));
        seed_tree(&mut app);
        app.open_quick_open();
        let g = app.names_generation;
        app.apply_net_event(NetEvent::NamesPage {
            ting_id: "t-61tyx".into(),
            generation: g,
            items: vec![json!({"id": "r1", "path": "/only-new.md", "kind": "file"})],
            done: true,
            error: None,
        });
        assert_eq!(app.names_index.len(), 1);
        assert_eq!(app.names_index[0].path, "/only-new.md");
    }

    #[test]
    fn older_generation_change_for_unchanged_view_is_applied() {
        let mut app = App::new(false, Some("t-61tyx".into()));
        seed_tree(&mut app);
        let root_gen = app.view_opened_gen["folder:/"];

        // Expand `/design` so `views_generation` advances while `folder:/` stays open.
        app.expanded.insert("/design".into());
        app.sync_views();
        assert!(app.views_generation > root_gen);

        // An update for `folder:/` stamped with the earlier generation must STILL be applied.
        app.apply_net_event(NetEvent::LiveBatch {
            generation: Some(root_gen),
            ting: Some("t-61tyx".into()),
            changes: vec![json!({
                "view": "folder:/",
                "upsert": [{"id": "res-added", "path": "/added.txt", "kind": "file", "messages": {"count": 0}}]
            })],
            warnings: vec![],
        });
        assert!(app.model.find_resource_by_path("/added.txt").is_some());
    }

    #[test]
    fn expired_older_retry_does_not_spin_next_timer_deadline() {
        let mut app = App::new(false, Some("t-61tyx".into()));
        seed_tree(&mut app);
        let chat_id = app.canvas_target.chat_view_id();
        app.apply_net_event(NetEvent::LiveBatch {
            generation: None,
            ting: Some("t-61tyx".into()),
            changes: vec![json!({
                "view": chat_id,
                "snapshot": [{"id": "m-10", "seq": 10, "tldr": "ten", "from": "a", "created_ms": 1}],
                "more": true
            })],
            warnings: vec![],
        });
        app.apply_net_event(NetEvent::OlderMessages {
            ting_id: "t-61tyx".into(),
            view_id: chat_id,
            before: 10,
            result: Err("timeout".into()),
        });
        assert!(app.next_timer_deadline().is_none());
        let future = Instant::now() + Duration::from_secs(10);
        app.tick(future);
        assert!(app.older_retry_at.is_none());
    }

    #[test]
    fn opening_node_in_canvas_does_not_drop_in_flight_tree_updates() {
        let mut app = App::new(false, Some("t-61tyx".into()));
        seed_tree(&mut app);
        let root_gen = app.view_opened_gen["folder:/"];

        // Select `/design` (index 1 in tree_rows) and expand it.
        let t0 = Instant::now();
        app.on_key(key(KeyCode::Down), t0);
        assert_eq!(app.selected_path, "/design");
        app.on_key(key(KeyCode::Right), t0);
        let design_gen = app.view_opened_gen["folder:/design"];
        assert!(design_gen > root_gen);

        // Now open `/design` in the canvas (advancing `views_generation` for the new chat view).
        assert!(app.open_selected_in_canvas());
        assert!(app.views_generation > design_gen);

        // 1) Deliver `/design`'s snapshot stamped with the expansion generation.
        app.apply_net_event(NetEvent::LiveBatch {
            generation: Some(design_gen),
            ting: Some("t-61tyx".into()),
            changes: vec![json!({
                "view": "folder:/design",
                "snapshot": [{"id": "res-notes", "path": "/design/notes.txt", "kind": "file", "messages": {"count": 0}}],
                "more": false
            })],
            warnings: vec![],
        });
        // 2) Deliver an update for `folder:/` stamped with the still-older root generation.
        app.apply_net_event(NetEvent::LiveBatch {
            generation: Some(root_gen),
            ting: Some("t-61tyx".into()),
            changes: vec![json!({
                "view": "folder:/",
                "upsert": [{"id": "res-added", "path": "/added.txt", "kind": "file", "messages": {"count": 0}}]
            })],
            warnings: vec![],
        });

        assert!(
            app.model
                .find_resource_by_path("/design/notes.txt")
                .is_some()
        );
        assert!(app.model.find_resource_by_path("/added.txt").is_some());
    }

    #[test]
    fn at_picker_never_gets_in_the_way_of_literal_at_text() {
        let mut app = App::new(true, Some("t-61tyx".into()));
        let now = Instant::now();
        app.apply_net_event(NetEvent::StatusChecked(IdentityCheck::Registered {
            actor_id: "iam-me".into(),
            name: "Ada".into(),
        }));
        seed_tree(&mut app);
        app.joined_tings.insert("t-61tyx".into());
        app.apply_net_event(NetEvent::LiveBatch {
            generation: Some(app.views_generation),
            ting: Some("t-61tyx".into()),
            changes: vec![json!({
                "view": "actors",
                "snapshot": [
                    {"id": "iam-bea", "name": "Bea", "kind": "agent", "connected": true, "active": true, "description": "Dev"}
                ]
            })],
            warnings: vec![],
        });
        app.focus = Focus::Canvas;
        app.canvas_view = CanvasView::Chat;

        // 1. `@` inside a word (email address) never opens the picker.
        for ch in "user@example.com".chars() {
            app.on_key(key(KeyCode::Char(ch)), now);
            assert!(app.mention_picker.is_none());
        }
        assert_eq!(app.composer.text, "user@example.com");

        // 2. Esc closes picker, leaves `@B` literal, and does not reopen while editing that word.
        app.composer.set("");
        app.on_key(key(KeyCode::Char('@')), now);
        assert!(app.mention_picker.is_some());
        app.on_key(key(KeyCode::Esc), now);
        assert!(app.mention_picker.is_none());
        app.on_key(key(KeyCode::Char('B')), now);
        assert!(
            app.mention_picker.is_none(),
            "dismissed @word must not reopen"
        );
        assert_eq!(app.composer.text, "@B");

        // 3. Space closes picker, leaving text untouched.
        app.composer.set("");
        app.after_composer_edit();
        app.on_key(key(KeyCode::Char('@')), now);
        assert!(app.mention_picker.is_some());
        app.on_key(key(KeyCode::Char(' ')), now);
        assert!(app.mention_picker.is_none());
        assert_eq!(app.composer.text, "@ ");

        // 4. Non-matching query auto-closes picker, does not reopen for that word, and Enter sends.
        app.composer.set("");
        app.on_key(key(KeyCode::Char('@')), now);
        assert!(app.mention_picker.is_some());
        app.on_key(key(KeyCode::Char('z')), now);
        assert!(app.mention_picker.is_none());
        // Backspacing `z` back to `@` stays closed for that word.
        app.on_key(key(KeyCode::Backspace), now);
        assert!(app.mention_picker.is_none());
        let _ = app.drain_outbound();
        app.on_key(key(KeyCode::Enter), now);
        let cmds = app.drain_outbound();
        let sent = cmds.iter().find_map(|c| match c {
            NetCommand::SendMessage { tldr, to, .. } => Some((tldr.clone(), to.clone())),
            _ => None,
        });
        assert_eq!(sent, Some(("@".to_owned(), vec!["/".to_owned()])));

        // 5. Pasted `@Bea` never opens the picker.
        app.composer.set("");
        app.on_paste("@Bea", now);
        assert!(app.mention_picker.is_none());
        assert_eq!(app.composer.text, "@Bea");
    }

    #[test]
    fn paste_after_at_updates_picker_and_enter_does_not_replace_pasted_text() {
        let mut app = App::new(true, Some("t-61tyx".into()));
        let now = Instant::now();
        app.apply_net_event(NetEvent::StatusChecked(IdentityCheck::Registered {
            actor_id: "iam-me".into(),
            name: "Ada".into(),
        }));
        seed_tree(&mut app);
        app.joined_tings.insert("t-61tyx".into());
        app.apply_net_event(NetEvent::LiveBatch {
            generation: Some(app.views_generation),
            ting: Some("t-61tyx".into()),
            changes: vec![json!({
                "view": "actors",
                "snapshot": [
                    {"id": "iam-bea", "name": "Bea", "kind": "agent", "connected": true, "active": true, "description": "Dev"}
                ]
            })],
            warnings: vec![],
        });
        app.focus = Focus::Canvas;
        app.canvas_view = CanvasView::Chat;

        app.on_key(key(KeyCode::Char('@')), now);
        assert!(app.mention_picker.is_some());
        app.on_paste("todo list", now);
        assert!(app.mention_picker.is_none());
        assert_eq!(app.composer.text, "@todo list");

        let _ = app.drain_outbound();
        app.on_key(key(KeyCode::Enter), now);
        let cmds = app.drain_outbound();
        let sent = cmds.iter().find_map(|c| match c {
            NetCommand::SendMessage { tldr, to, .. } => Some((tldr.clone(), to.clone())),
            _ => None,
        });
        assert_eq!(sent, Some(("@todo list".to_owned(), vec!["/".to_owned()])));
    }

    #[test]
    fn replaced_folder_while_open_clears_old_chat_updates_target_and_keeps_draft() {
        let mut app = App::new(true, Some("t-61tyx".into()));
        let now = Instant::now();
        app.apply_net_event(NetEvent::StatusChecked(IdentityCheck::Registered {
            actor_id: "iam-me".into(),
            name: "Ada".into(),
        }));
        seed_tree(&mut app);
        app.joined_tings.insert("t-61tyx".into());
        // Load `/fold` with old ID `res-old`, open it, load a message, and type a draft.
        app.apply_net_event(NetEvent::LiveBatch {
            generation: Some(app.views_generation),
            ting: Some("t-61tyx".into()),
            changes: vec![json!({
                "view": "folder:/",
                "snapshot": [
                    {"id": "res-old", "path": "/fold", "kind": "folder", "messages": {"count": 1}}
                ],
                "more": false
            })],
            warnings: vec![],
        });
        app.expanded.insert("/fold".into());
        app.rebuild_tree_and_preserve_selection();
        app.selected_index = 1; // `/fold`
        assert!(app.open_selected_in_canvas());
        assert_eq!(app.canvas_target.id.as_deref(), Some("res-old"));

        app.apply_net_event(NetEvent::LiveBatch {
            generation: Some(app.views_generation),
            ting: Some("t-61tyx".into()),
            changes: vec![json!({
                "view": "chat:dir:/fold:self",
                "snapshot": [{"seq": 1, "id": "m-1", "tldr": "old msg", "sender": "iam-bea", "sender_name": "Bea", "targets": ["/fold"], "created_ms": 1}],
                "more": false
            })],
            warnings: vec![],
        });
        assert_eq!(app.model.chat.messages.len(), 1);
        app.composer.set("unsent draft");
        app.after_composer_edit();

        // Replace `/fold` with `res-new` in a live snapshot.
        let _ = app.drain_outbound();
        app.apply_net_event(NetEvent::LiveBatch {
            generation: Some(app.views_generation),
            ting: Some("t-61tyx".into()),
            changes: vec![json!({
                "view": "folder:/",
                "snapshot": [
                    {"id": "res-new", "path": "/fold", "kind": "folder", "messages": {"count": 0}}
                ],
                "more": false
            })],
            warnings: vec![],
        });

        assert_eq!(app.canvas_target.id.as_deref(), Some("res-new"));
        assert!(app.model.chat.messages.is_empty());
        assert!(!app.model.chat.loaded);
        assert_eq!(app.composer.text, "unsent draft");
        assert!(app.active_notice().is_some());
        let cmds = app.drain_outbound();
        assert!(
            cmds.iter()
                .any(|c| matches!(c, NetCommand::SetViews { .. })),
            "expected live views resync after folder replacement"
        );
        let _ = now;
    }

    #[test]
    fn loading_timer_fires_once_and_does_not_spin_when_no_ting_selected() {
        let mut app = App::new(false, None);
        // No ting selected yet -> no loading timer deadline.
        assert_eq!(app.next_timer_deadline(), None);

        // Select a ting -> loading timer is scheduled once.
        let t0 = Instant::now();
        seed_tree(&mut app);
        app.chat_loading_since = Some(t0);
        app.chat_loading_shown = false;
        let deadline = app.next_timer_deadline();
        assert!(deadline.is_some());

        // Once the 1s delay fires in tick(), next_timer_deadline must not keep returning a past deadline.
        let after = t0 + LOADING_DELAY + Duration::from_millis(50);
        assert!(app.tick(after));
        assert!(
            app.next_timer_deadline().is_none_or(|d| d > after),
            "loading timer should not spin after firing"
        );
    }

    #[test]
    fn recipients_without_text_survive_node_and_ting_switches() {
        let mut app = App::new(true, Some("t-61tyx".into()));
        let now = Instant::now();
        app.apply_net_event(NetEvent::StatusChecked(IdentityCheck::Registered {
            actor_id: "iam-me".into(),
            name: "Ada".into(),
        }));
        seed_tree(&mut app);
        app.joined_tings.insert("t-61tyx".into());
        app.apply_net_event(NetEvent::LiveBatch {
            generation: Some(app.views_generation),
            ting: Some("t-61tyx".into()),
            changes: vec![json!({
                "view": "actors",
                "snapshot": [
                    {"id": "iam-bea", "name": "Bea", "kind": "agent", "connected": true, "active": true, "description": "Dev"}
                ]
            })],
            warnings: vec![],
        });
        app.focus = Focus::Canvas;
        app.canvas_view = CanvasView::Chat;

        // Pick Bea without typing any text.
        app.on_key(key(KeyCode::Char('@')), now);
        app.on_key(key(KeyCode::Enter), now);
        assert!(app.composer.text.is_empty());
        assert_eq!(app.active_recipients.len(), 1);
        assert_eq!(app.active_recipients[0].actor_id, "iam-bea");

        // Switch to another node and back -> recipient must still be there.
        app.selected_index = 1;
        assert!(app.open_selected_in_canvas());
        assert!(app.active_recipients.is_empty());
        app.selected_index = 0;
        assert!(app.open_selected_in_canvas());
        assert_eq!(app.active_recipients.len(), 1);
        assert_eq!(app.active_recipients[0].actor_id, "iam-bea");

        // Switch to another ting and back -> recipient must still be there.
        app.active_ting = Some("t-other".into());
        app.load_active_draft();
        assert!(app.active_recipients.is_empty());
        app.active_ting = Some("t-61tyx".into());
        app.load_active_draft();
        assert_eq!(app.active_recipients.len(), 1);
        assert_eq!(app.active_recipients[0].actor_id, "iam-bea");
    }

    #[test]
    fn changing_recipients_after_failed_send_rotates_idempotency_key() {
        let mut app = App::new(true, Some("t-61tyx".into()));
        let now = Instant::now();
        app.apply_net_event(NetEvent::StatusChecked(IdentityCheck::Registered {
            actor_id: "iam-me".into(),
            name: "Ada".into(),
        }));
        seed_tree(&mut app);
        app.joined_tings.insert("t-61tyx".into());
        app.apply_net_event(NetEvent::LiveBatch {
            generation: Some(app.views_generation),
            ting: Some("t-61tyx".into()),
            changes: vec![json!({
                "view": "actors",
                "snapshot": [
                    {"id": "iam-bea", "name": "Bea", "kind": "agent", "connected": true, "active": true, "description": "Dev"}
                ]
            })],
            warnings: vec![],
        });
        app.focus = Focus::Canvas;
        app.canvas_view = CanvasView::Chat;

        // First send: `"same text"` to `["/"]`.
        app.composer.set("same text");
        let _ = app.drain_outbound();
        app.on_key(key(KeyCode::Enter), now);
        let key1 = app
            .drain_outbound()
            .into_iter()
            .find_map(|c| match c {
                NetCommand::SendMessage {
                    idempotency_key, ..
                } => Some(idempotency_key),
                _ => None,
            })
            .expect("first send");

        // Simulate lost response / failed send.
        app.apply_net_event(NetEvent::SendResult {
            ting_id: "t-61tyx".into(),
            draft_key: "/".into(),
            sent_text: "same text".into(),
            result: Err("connection reset".into()),
        });

        // Unchanged retry must reuse the exact same idempotency key.
        app.on_key(key(KeyCode::Enter), now);
        let key2 = app
            .drain_outbound()
            .into_iter()
            .find_map(|c| match c {
                NetCommand::SendMessage {
                    idempotency_key, ..
                } => Some(idempotency_key),
                _ => None,
            })
            .expect("unchanged retry");
        assert_eq!(key1, key2);

        // Fail again, then add Bea as a recipient -> must get a fresh idempotency key.
        app.apply_net_event(NetEvent::SendResult {
            ting_id: "t-61tyx".into(),
            draft_key: "/".into(),
            sent_text: "same text".into(),
            result: Err("connection reset".into()),
        });
        app.active_recipients.push(Recipient {
            actor_id: "iam-bea".into(),
            display_name: "Bea".into(),
        });
        app.on_key(key(KeyCode::Enter), now);
        let key3 = app
            .drain_outbound()
            .into_iter()
            .find_map(|c| match c {
                NetCommand::SendMessage {
                    idempotency_key, ..
                } => Some(idempotency_key),
                _ => None,
            })
            .expect("retry with new recipient");
        assert_ne!(key1, key3);
    }

    #[test]
    fn closed_folder_chat_refreshes_on_move_in_move_out_and_delete_preserving_scroll() {
        let batch = |generation: u64, changes: Vec<serde_json::Value>| NetEvent::LiveBatch {
            generation: Some(generation),
            ting: Some("t-1".into()),
            changes,
            warnings: Vec::new(),
        };
        let mut app = App::new(false, None);
        let now = Instant::now();
        app.apply_net_event(NetEvent::LiveConnected);
        let init_gen = app.views_generation;
        app.apply_net_event(NetEvent::LiveBatch {
            generation: Some(init_gen),
            ting: None,
            changes: vec![json!({
                "view": "tings",
                "snapshot": [{"id": "t-1", "name": "Demo", "role": "member", "state": "open"}]
            })],
            warnings: Vec::new(),
        });
        let gen0 = app.views_generation;
        app.apply_net_event(batch(
            gen0,
            vec![
                json!({
                    "view": "root",
                    "snapshot": [{"id": "res-root", "path": "/", "kind": "folder", "messages": {"count": 0, "total": 2, "subtree_sig": "2:20:30"}}]
                }),
                json!({
                    "view": "folder:/",
                    "snapshot": [
                        {"id": "res-mv", "path": "/mv", "kind": "folder", "messages": {"count": 0, "total": 2, "subtree_sig": "2:20:30"}},
                        {"id": "res-other", "path": "/other", "kind": "folder", "messages": {"count": 0, "total": 1, "subtree_sig": "1:15:15"}}
                    ]
                }),
            ],
        ));
        app.drain_outbound();

        // Select closed /mv and open its subtree chat.
        app.on_key(key(KeyCode::Down), now);
        assert_eq!(app.selected_path, "/mv");
        app.open_selected_in_canvas();
        app.drain_outbound();

        let msg = |seq: i64, tldr: &str, path: &str| {
            json!({
                "id": format!("m-{seq}"),
                "reference": format!("t-1.m-{seq}"),
                "seq": seq,
                "sender": "iam-a",
                "created_ms": seq * 1000,
                "tldr": tldr,
                "resources": [{"id": format!("res-{seq}"), "reference": format!("t-1:{path}"), "current_path": path}]
            })
        };
        let gen1 = app.views_generation;
        app.apply_net_event(batch(
            gen1,
            vec![json!({
                "view": app.live_chat_view_id(),
                "snapshot": [msg(10, "m1", "/mv/x.md"), msg(20, "m2", "/mv/y.md")],
                "more": false,
                "through": 20
            })],
        ));
        assert_eq!(app.model.chat.messages.len(), 2);

        // Simulate a user scrolled up reading message 10.
        app.chat_scroll.follow_bottom = false;
        app.chat_scroll.anchor = Some((10, 2));

        // 1. Move a file WITH a message (seq 15) INTO closed /mv: subtree_sig changes.
        app.drain_outbound();
        app.apply_net_event(batch(
            gen1,
            vec![json!({
                "view": "folder:/",
                "snapshot": [
                    {"id": "res-mv", "path": "/mv", "kind": "folder", "messages": {"count": 0, "total": 3, "subtree_sig": "3:20:45"}},
                    {"id": "res-other", "path": "/other", "kind": "folder", "messages": {"count": 0, "total": 0, "subtree_sig": "0:0:0"}}
                ]
            })],
        ));
        assert!(
            app.drain_outbound()
                .iter()
                .any(|c| matches!(c, NetCommand::SetViews { .. }))
        );
        let gen2 = app.views_generation;
        app.apply_net_event(batch(
            gen2,
            vec![json!({
                "view": app.live_chat_view_id(),
                "snapshot": [msg(10, "m1", "/mv/x.md"), msg(15, "moved-in", "/mv/a.md"), msg(20, "m2", "/mv/y.md")],
                "more": false,
                "through": 20
            })],
        ));
        assert_eq!(
            app.model
                .chat
                .messages
                .iter()
                .map(|m| m.seq)
                .collect::<Vec<_>>(),
            vec![10, 15, 20]
        );
        assert!(!app.chat_scroll.follow_bottom);
        assert_eq!(app.chat_scroll.anchor, Some((10, 2)));

        // 2. Move out an older message even when more_older == true (e.g. > 50 msgs loaded):
        //    replace_on_next_snapshot must discard older loaded rows too.
        app.model.chat.more_older = true;
        app.drain_outbound();
        app.apply_net_event(batch(
            gen2,
            vec![json!({
                "view": "folder:/",
                "snapshot": [
                    {"id": "res-mv", "path": "/mv", "kind": "folder", "messages": {"count": 0, "total": 2, "subtree_sig": "2:20:30"}},
                    {"id": "res-other", "path": "/other", "kind": "folder", "messages": {"count": 0, "total": 1, "subtree_sig": "1:15:15"}}
                ]
            })],
        ));
        assert!(
            app.drain_outbound()
                .iter()
                .any(|c| matches!(c, NetCommand::SetViews { .. }))
        );
        let gen3 = app.views_generation;
        app.apply_net_event(batch(
            gen3,
            vec![json!({
                "view": app.live_chat_view_id(),
                "snapshot": [msg(20, "m2", "/mv/y.md")],
                "more": true,
                "through": 20
            })],
        ));
        assert_eq!(
            app.model
                .chat
                .messages
                .iter()
                .map(|m| m.seq)
                .collect::<Vec<_>>(),
            vec![20]
        );
        assert!(!app.chat_scroll.follow_bottom);
        assert_eq!(app.chat_scroll.anchor, Some((10, 2)));

        // 3. Navigate away (caching /mv's chat). An UNRELATED change in /other
        //    must NOT evict /mv from chat_cache (reading position preserved).
        app.on_key(key(KeyCode::Down), now);
        app.open_selected_in_canvas();
        assert!(
            app.chat_cache
                .contains_key(&("t-1".into(), "chat:dir:/mv:below".into()))
        );
        let gen4 = app.views_generation;
        app.apply_net_event(batch(
            gen4,
            vec![json!({
                "view": "folder:/",
                "snapshot": [
                    {"id": "res-mv", "path": "/mv", "kind": "folder", "messages": {"count": 0, "total": 2, "subtree_sig": "2:20:30"}},
                    {"id": "res-other", "path": "/other", "kind": "folder", "messages": {"count": 0, "total": 2, "subtree_sig": "2:25:40"}}
                ]
            })],
        ));
        assert!(
            app.chat_cache
                .contains_key(&("t-1".into(), "chat:dir:/mv:below".into()))
        );

        // 4. Delete a file inside /mv while away (subtree_sig changes):
        //    cached entry for /mv must be invalidated.
        app.apply_net_event(batch(
            gen4,
            vec![json!({
                "view": "folder:/",
                "snapshot": [
                    {"id": "res-mv", "path": "/mv", "kind": "folder", "messages": {"count": 0, "total": 1, "subtree_sig": "1:10:10"}},
                    {"id": "res-other", "path": "/other", "kind": "folder", "messages": {"count": 0, "total": 2, "subtree_sig": "2:25:40"}}
                ]
            })],
        ));
        assert!(
            !app.chat_cache
                .contains_key(&("t-1".into(), "chat:dir:/mv:below".into()))
        );
    }

    #[test]
    fn new_message_in_closed_folder_with_unloaded_history_preserves_reading_position() {
        let batch = |generation: u64, changes: Vec<serde_json::Value>| NetEvent::LiveBatch {
            generation: Some(generation),
            ting: Some("t-1".into()),
            changes,
            warnings: Vec::new(),
        };
        let mut app = App::new(false, None);
        let now = Instant::now();
        app.apply_net_event(NetEvent::LiveConnected);
        let init_gen = app.views_generation;
        app.apply_net_event(NetEvent::LiveBatch {
            generation: Some(init_gen),
            ting: None,
            changes: vec![json!({
                "view": "tings",
                "snapshot": [{"id": "t-1", "name": "Demo", "role": "member", "state": "open"}]
            })],
            warnings: Vec::new(),
        });
        let gen0 = app.views_generation;
        // Simulate 200 messages (seqs 1..=200), sum = 20100.
        app.apply_net_event(batch(
            gen0,
            vec![
                json!({
                    "view": "root",
                    "snapshot": [{"id": "res-root", "path": "/", "kind": "folder", "messages": {"count": 0, "total": 200, "subtree_sig": "200:200:20100"}}]
                }),
                json!({
                    "view": "folder:/",
                    "snapshot": [
                        {"id": "res-mv", "path": "/mv", "kind": "folder", "messages": {"count": 0, "total": 200, "subtree_sig": "200:200:20100"}},
                        {"id": "res-other", "path": "/other", "kind": "folder", "messages": {"count": 0, "total": 0, "subtree_sig": "0:0:0"}}
                    ]
                }),
            ],
        ));
        app.drain_outbound();

        app.on_key(key(KeyCode::Down), now);
        app.open_selected_in_canvas();
        app.drain_outbound();

        let msg = |seq: i64| {
            json!({
                "id": format!("m-{seq}"),
                "reference": format!("t-1.m-{seq}"),
                "seq": seq,
                "sender": "iam-a",
                "created_ms": seq * 1000,
                "tldr": format!("msg {seq}"),
                "resources": [{"id": "res-a", "reference": "t-1:/mv/a.md", "current_path": "/mv/a.md"}]
            })
        };
        let gen1 = app.views_generation;
        // Loaded messages 101..=200, with 1..=100 still unloaded (more_older = true).
        let initial_msgs: Vec<_> = (101..=200).map(msg).collect();
        app.apply_net_event(batch(
            gen1,
            vec![json!({
                "view": app.live_chat_view_id(),
                "snapshot": initial_msgs,
                "more": true,
                "through": 200
            })],
        ));
        app.chat_scroll.follow_bottom = false;
        app.chat_scroll.anchor = Some((120, 0));

        // 1. New message 201 arrives: folder:/ updates BEFORE append.
        app.drain_outbound();
        app.apply_net_event(batch(
            gen1,
            vec![json!({
                "view": "folder:/",
                "snapshot": [
                    {"id": "res-mv", "path": "/mv", "kind": "folder", "messages": {"count": 0, "total": 201, "subtree_sig": "201:201:20301"}},
                    {"id": "res-other", "path": "/other", "kind": "folder", "messages": {"count": 0, "total": 0, "subtree_sig": "0:0:0"}}
                ]
            })],
        ));
        // Must NOT re-open chat view or discard older messages!
        assert!(
            !app.drain_outbound()
                .iter()
                .any(|c| matches!(c, NetCommand::SetViews { .. }))
        );
        app.apply_net_event(batch(
            gen1,
            vec![json!({
                "view": app.live_chat_view_id(),
                "append": [msg(201)],
                "through": 201
            })],
        ));
        assert_eq!(app.model.chat.messages.first().map(|m| m.seq), Some(101));
        assert_eq!(app.model.chat.messages.last().map(|m| m.seq), Some(201));
        assert_eq!(app.chat_scroll.anchor, Some((120, 0)));

        // 2. New message 202 arrives: append arrives BEFORE folder:/.
        app.drain_outbound();
        app.apply_net_event(batch(
            gen1,
            vec![json!({
                "view": app.live_chat_view_id(),
                "append": [msg(202)],
                "through": 202
            })],
        ));
        app.apply_net_event(batch(
            gen1,
            vec![json!({
                "view": "folder:/",
                "snapshot": [
                    {"id": "res-mv", "path": "/mv", "kind": "folder", "messages": {"count": 0, "total": 202, "subtree_sig": "202:202:20503"}},
                    {"id": "res-other", "path": "/other", "kind": "folder", "messages": {"count": 0, "total": 0, "subtree_sig": "0:0:0"}}
                ]
            })],
        ));
        assert!(
            !app.drain_outbound()
                .iter()
                .any(|c| matches!(c, NetCommand::SetViews { .. }))
        );
        assert_eq!(app.model.chat.messages.first().map(|m| m.seq), Some(101));
        assert_eq!(app.model.chat.messages.last().map(|m| m.seq), Some(202));
        assert_eq!(app.chat_scroll.anchor, Some((120, 0)));

        // 3. Navigate away (caching /mv), a new message 203 arrives in /mv while away:
        //    cache entry must survive so returning preserves reading position.
        app.on_key(key(KeyCode::Down), now);
        app.open_selected_in_canvas();
        let gen2 = app.views_generation;
        app.apply_net_event(batch(
            gen2,
            vec![json!({
                "view": "folder:/",
                "snapshot": [
                    {"id": "res-mv", "path": "/mv", "kind": "folder", "messages": {"count": 0, "total": 203, "subtree_sig": "203:203:20706"}},
                    {"id": "res-other", "path": "/other", "kind": "folder", "messages": {"count": 0, "total": 0, "subtree_sig": "0:0:0"}}
                ]
            })],
        ));
        assert!(
            app.chat_cache
                .contains_key(&("t-1".into(), "chat:dir:/mv:below".into()))
        );
    }
}
