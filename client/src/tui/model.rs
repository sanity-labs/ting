//! Typed rows and live view state for the TUI. Pure data: no I/O or drawing.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde_json::{Value, json};

use crate::tui::text::{sanitize_inline, sanitize_multiline};

pub const VIEW_TINGS: &str = "tings";
pub const VIEW_ACTORS: &str = "actors";
pub const VIEW_WORKFLOWS: &str = "workflows";
pub const VIEW_ROOT: &str = "root";
pub const VIEW_FOLDER_PREFIX: &str = "folder:";
pub const VIEW_CHAT_PREFIX: &str = "chat:";
pub const VIEW_FILE_PREFIX: &str = "file:";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResourceKind {
    Folder,
    File,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MessageCount {
    pub count: i64,
    /// For folders, distinct visible messages at or below the folder (all
    /// visible messages in the ting for `/`).
    pub total: Option<i64>,
    pub latest_ms: Option<i64>,
    pub seq: Option<i64>,
    pub subtree_sig: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WorkflowRollup {
    pub in_progress: usize,
    pub pending: usize,
}

impl WorkflowRollup {
    pub fn total(self) -> usize {
        self.in_progress + self.pending
    }

    pub fn push(&mut self, wf: &WorkflowRow) {
        if wf.is_in_progress() {
            self.in_progress += 1;
        } else {
            self.pending += 1;
        }
    }

    pub fn with_own(mut self, own: Option<&WorkflowRow>) -> Self {
        if let Some(wf) = own {
            self.push(wf);
        }
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TingRow {
    pub id: String,
    pub slug: Option<String>,
    pub title: String,
    pub description: String,
    pub state: String,
    pub joined: Option<bool>,
}

impl TingRow {
    pub fn handle(&self) -> &str {
        self.slug.as_deref().unwrap_or(&self.id)
    }

    pub fn matches_selector(&self, selector: &str) -> bool {
        self.id == selector || self.slug.as_deref() == Some(selector)
    }

    pub fn parse(v: &Value) -> Option<Self> {
        let id = sanitize_inline(v["id"].as_str()?);
        if id.is_empty() {
            return None;
        }
        Some(Self {
            id,
            slug: v["slug"]
                .as_str()
                .map(sanitize_inline)
                .filter(|s| !s.is_empty()),
            title: sanitize_inline(v["title"].as_str().unwrap_or_default()),
            description: sanitize_inline(v["description"].as_str().unwrap_or_default()),
            state: sanitize_inline(v["state"].as_str().unwrap_or("live")),
            joined: v["joined"].as_bool(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActorRow {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub connected: bool,
    pub closed_ms: Option<i64>,
    pub description: Option<String>,
}

impl ActorRow {
    pub fn parse(v: &Value) -> Option<Self> {
        let id = sanitize_inline(v["id"].as_str().or_else(|| v["actor_id"].as_str())?);
        if id.is_empty() {
            return None;
        }
        let name = sanitize_inline(v["name"].as_str().unwrap_or(&id));
        Some(Self {
            id,
            name,
            kind: sanitize_inline(v["kind"].as_str().unwrap_or_default()),
            connected: v["connected"].as_bool().unwrap_or(false),
            closed_ms: v["closed_ms"].as_i64(),
            description: v["description"]
                .as_str()
                .map(sanitize_inline)
                .filter(|s| !s.is_empty()),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkflowRow {
    pub id: String,
    pub resource: String,
    pub path: String,
    pub state: String,
    pub assignee: Option<String>,
    pub description: Option<String>,
    pub kind: String,
}

impl WorkflowRow {
    pub fn glyph(&self) -> &'static str {
        match self.state.as_str() {
            "in-progress" => "◐",
            "pending" => "○",
            _ => "○",
        }
    }

    pub fn is_in_progress(&self) -> bool {
        self.state == "in-progress"
    }

    pub fn state_label(&self) -> &str {
        match self.state.as_str() {
            "in-progress" => "in progress",
            "pending" => "pending",
            other => other,
        }
    }

    pub fn parse(v: &Value) -> Option<Self> {
        if v.is_null() {
            return None;
        }
        let id = sanitize_inline(v["id"].as_str()?);
        if id.is_empty() {
            return None;
        }
        Some(Self {
            id,
            resource: sanitize_inline(v["resource"].as_str().unwrap_or_default()),
            path: sanitize_inline(v["path"].as_str().unwrap_or_default()),
            state: sanitize_inline(v["state"].as_str().unwrap_or("pending")),
            assignee: v["assignee"]
                .as_str()
                .map(sanitize_inline)
                .filter(|s| !s.is_empty()),
            description: v["description"]
                .as_str()
                .map(sanitize_inline)
                .filter(|s| !s.is_empty()),
            kind: sanitize_inline(v["type"].as_str().unwrap_or("task")),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceRow {
    pub id: String,
    pub path: String,
    pub kind: ResourceKind,
    pub children: Option<i64>,
    pub messages: MessageCount,
    pub workflow: Option<WorkflowRow>,
    pub size: Option<i64>,
    pub format: Option<String>,
    pub storage: Option<String>,
    pub owner: Option<String>,
    pub revision: Option<i64>,
    pub updated_ms: Option<i64>,
    /// Populated by the File view (`include: ["content"]`).
    pub content: Option<String>,
}

impl ResourceRow {
    pub fn name(&self) -> &str {
        if self.path == "/" {
            "/"
        } else {
            self.path.rsplit('/').next().unwrap_or(&self.path)
        }
    }

    pub fn is_markdown(&self) -> bool {
        let lower = self.name().to_ascii_lowercase();
        lower.ends_with(".md") || lower.ends_with(".markdown")
    }

    pub fn parse(v: &Value) -> Option<Self> {
        let id = sanitize_inline(v["id"].as_str()?);
        let path = sanitize_inline(v["path"].as_str()?);
        if id.is_empty() || path.is_empty() {
            return None;
        }
        let kind = match v["kind"].as_str() {
            Some("folder") => ResourceKind::Folder,
            _ => ResourceKind::File,
        };
        let messages = MessageCount {
            count: v["messages"]["count"].as_i64().unwrap_or(0),
            total: v["messages"]["total"].as_i64(),
            latest_ms: v["messages"]["latest_ms"].as_i64(),
            seq: v["messages"]["seq"].as_i64(),
            subtree_sig: v["messages"]["subtree_sig"].as_str().map(ToOwned::to_owned),
        };
        let workflow = v.get("workflow").and_then(WorkflowRow::parse);
        Some(Self {
            id,
            path,
            kind,
            children: v["children"].as_i64(),
            messages,
            workflow,
            size: v["size"].as_i64(),
            format: v["format"].as_str().map(sanitize_inline),
            storage: v["storage"].as_str().map(sanitize_inline),
            owner: v["owner"].as_str().map(sanitize_inline),
            revision: v
                .get("revision")
                .and_then(Value::as_i64)
                .or_else(|| v["updated_ms"].as_i64()),
            updated_ms: v["updated_ms"].as_i64(),
            content: v["content"].as_str().map(sanitize_multiline),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageResource {
    pub id: String,
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageRow {
    pub id: String,
    pub reference: String,
    pub seq: i64,
    pub sender: String,
    pub sender_name: Option<String>,
    pub created_ms: i64,
    pub tldr: String,
    pub body: Option<String>,
    pub reply_to: Option<String>,
    pub thread_id: Option<String>,
    pub to: Vec<String>,
    pub resources: Vec<MessageResource>,
}

impl MessageRow {
    pub fn parse(v: &Value) -> Option<Self> {
        let id = sanitize_inline(v["id"].as_str()?);
        let seq = v["seq"].as_i64()?;
        let sender = sanitize_inline(v["sender"].as_str().unwrap_or_default());
        let sender_name = v["sender_name"]
            .as_str()
            .map(sanitize_inline)
            .filter(|s| !s.is_empty());
        let reference = sanitize_inline(v["reference"].as_str().unwrap_or(&id));
        let created_ms = v["created_ms"].as_i64().unwrap_or(0);
        let tldr = sanitize_inline(v["tldr"].as_str().unwrap_or_default());
        let body = v["body"]
            .as_str()
            .map(sanitize_multiline)
            .filter(|s| !s.trim().is_empty());
        let reply_to = v["reply_to"]
            .as_str()
            .map(sanitize_inline)
            .filter(|s| !s.is_empty());
        let thread_id = v["thread_id"]
            .as_str()
            .map(sanitize_inline)
            .filter(|s| !s.is_empty());
        let to = v["to"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x.as_str().map(sanitize_inline))
            .filter(|s| !s.is_empty())
            .collect();
        let resources = v["resources"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|r| {
                let rid = sanitize_inline(r["id"].as_str()?);
                let path = r["current_path"].as_str().or_else(|| {
                    let raw_ref = r["reference"].as_str()?;
                    Some(raw_ref.split_once(':').map(|(_, p)| p).unwrap_or(raw_ref))
                })?;
                Some(MessageResource {
                    id: rid,
                    path: sanitize_inline(path),
                })
            })
            .collect();
        Some(Self {
            id,
            reference,
            seq,
            sender,
            sender_name,
            created_ms,
            tldr,
            body,
            reply_to,
            thread_id,
            to,
            resources,
        })
    }

    pub fn display_sender<'a>(&'a self, actors: &'a BTreeMap<String, ActorRow>) -> &'a str {
        if let Some(name) = &self.sender_name {
            return name;
        }
        if let Some(actor) = actors.get(&self.sender) {
            return &actor.name;
        }
        &self.sender
    }
}

#[derive(Clone, Debug, Default)]
pub struct FolderListing {
    pub rows: Vec<ResourceRow>,
    pub more: bool,
    pub loaded: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct ChatState {
    pub view_id: String,
    pub messages: Vec<MessageRow>,
    pub through: Option<i64>,
    pub more_older: bool,
    pub loading_older: bool,
    pub loaded: bool,
    pub error: Option<String>,
    pub subtree_sig: Option<String>,
    pub replace_on_next_snapshot: bool,
}

impl ChatState {
    pub fn reset(&mut self, view_id: String) {
        self.view_id = view_id;
        self.messages.clear();
        self.through = None;
        self.more_older = false;
        self.loading_older = false;
        self.loaded = false;
        self.error = None;
        self.subtree_sig = None;
        self.replace_on_next_snapshot = false;
    }

    pub fn oldest_seq(&self) -> Option<i64> {
        self.messages.first().map(|m| m.seq)
    }

    /// Merge rows in ascending `seq` order, deduplicating by `seq`.
    /// Returns the number of newly inserted rows.
    pub fn merge_rows(&mut self, incoming: Vec<MessageRow>) -> usize {
        if incoming.is_empty() {
            return 0;
        }
        let mut by_seq: BTreeMap<i64, MessageRow> = std::mem::take(&mut self.messages)
            .into_iter()
            .map(|m| (m.seq, m))
            .collect();
        let before = by_seq.len();
        for row in incoming {
            by_seq.insert(row.seq, row);
        }
        let added = by_seq.len().saturating_sub(before);
        self.messages = by_seq.into_values().collect();
        added
    }

    pub fn find_by_reply_ref(&self, reply_ref: &str) -> Option<&MessageRow> {
        let msg_id = reply_ref
            .split_once('.')
            .map(|(_, id)| id)
            .unwrap_or(reply_ref);
        self.messages
            .iter()
            .find(|m| m.reference == reply_ref || m.id == msg_id)
    }
}

#[derive(Clone, Debug, Default)]
pub struct FileState {
    pub view_id: String,
    pub resource: Option<ResourceRow>,
    pub loaded: bool,
    pub error: Option<String>,
}

impl FileState {
    pub fn reset(&mut self, view_id: String) {
        self.view_id = view_id;
        self.resource = None;
        self.loaded = false;
        self.error = None;
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NameEntry {
    pub id: String,
    pub path: String,
    pub kind: ResourceKind,
}

impl NameEntry {
    pub fn parse(v: &Value) -> Option<Self> {
        let id = sanitize_inline(v["id"].as_str()?);
        let path = sanitize_inline(v["path"].as_str()?);
        if id.is_empty() || path.is_empty() {
            return None;
        }
        let kind = match v["kind"].as_str() {
            Some("folder") => ResourceKind::Folder,
            _ => ResourceKind::File,
        };
        Some(Self { id, path, kind })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchHit {
    pub id: String,
    pub path: String,
    pub kind: ResourceKind,
    pub excerpt: String,
}

impl SearchHit {
    pub fn parse(v: &Value) -> Option<Self> {
        let id = sanitize_inline(v["id"].as_str()?);
        let path = sanitize_inline(v["path"].as_str()?);
        if id.is_empty() || path.is_empty() {
            return None;
        }
        let kind = match v["kind"].as_str() {
            Some("folder") => ResourceKind::Folder,
            _ => ResourceKind::File,
        };
        let excerpt = sanitize_inline(v["excerpt"].as_str().unwrap_or_default());
        Some(Self {
            id,
            path,
            kind,
            excerpt,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TreeRow {
    Node {
        id: Option<String>,
        path: String,
        name: String,
        kind: ResourceKind,
        depth: usize,
        expanded: bool,
        messages: i64,
        messages_total: Option<i64>,
        workflow: Option<Box<WorkflowRow>>,
        workflow_rollup: WorkflowRollup,
    },
    More {
        parent: String,
        depth: usize,
    },
    Error {
        parent: String,
        depth: usize,
        message: String,
    },
}

impl TreeRow {
    pub fn path(&self) -> Option<&str> {
        match self {
            Self::Node { path, .. } => Some(path),
            Self::More { .. } | Self::Error { .. } => None,
        }
    }

    /// Message count shown on this row: own count for files and open folders,
    /// subtree total for closed folders.
    pub fn display_messages(&self) -> i64 {
        match self {
            Self::Node {
                kind,
                expanded,
                messages,
                messages_total,
                ..
            } => {
                if *kind == ResourceKind::Folder && !*expanded {
                    messages_total.unwrap_or(*messages)
                } else {
                    *messages
                }
            }
            Self::More { .. } | Self::Error { .. } => 0,
        }
    }

    pub fn id(&self) -> Option<&str> {
        match self {
            Self::Node { id, .. } => id.as_deref(),
            Self::More { .. } | Self::Error { .. } => None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Model {
    pub tings: Vec<TingRow>,
    pub tings_loaded: bool,
    pub tings_error: Option<String>,

    pub actors: BTreeMap<String, ActorRow>,
    pub actors_loaded: bool,
    pub actors_error: Option<String>,

    pub root: Option<ResourceRow>,
    pub root_error: Option<String>,

    pub folders: BTreeMap<String, FolderListing>,

    pub workflows: Vec<WorkflowRow>,
    pub workflows_error: Option<String>,
    pub folder_workflow_counts: BTreeMap<String, WorkflowRollup>,

    pub chat: ChatState,
    pub file: FileState,
}

/// Summary of what a live batch changed so `App` can preserve selection & scroll.
#[derive(Clone, Debug, Default)]
pub struct BatchEffect {
    pub tings_changed: bool,
    pub tree_changed: bool,
    pub chat_snapshot: bool,
    pub chat_appended: usize,
    pub transient_closed_views: Vec<String>,
}

impl Model {
    pub fn clear_ting_data(&mut self) {
        self.actors.clear();
        self.actors_loaded = false;
        self.actors_error = None;
        self.root = None;
        self.root_error = None;
        self.folders.clear();
        self.workflows.clear();
        self.workflows_error = None;
        self.folder_workflow_counts.clear();
        self.chat = ChatState::default();
        self.file = FileState::default();
    }

    pub fn online_count(&self) -> usize {
        self.actors.values().filter(|a| a.connected).count()
    }

    pub fn actor_name<'a>(&'a self, id: &'a str) -> &'a str {
        self.actors.get(id).map(|a| a.name.as_str()).unwrap_or(id)
    }

    pub fn find_resource_by_path(&self, path: &str) -> Option<&ResourceRow> {
        if path == "/" {
            return self.root.as_ref();
        }
        let parent = parent_path(path);
        if let Some(listing) = self.folders.get(parent)
            && let Some(row) = listing.rows.iter().find(|r| r.path == path)
        {
            return Some(row);
        }
        self.folders
            .values()
            .flat_map(|l| l.rows.iter())
            .find(|r| r.path == path)
    }

    /// Drop listings for folders that are no longer subscribed so moved or
    /// removed nodes in collapsed folders cannot leak stale paths.
    pub fn retain_folders(&mut self, active: &BTreeSet<String>) {
        self.folders.retain(|path, _| active.contains(path));
    }

    pub fn find_resource_by_id(&self, id: &str) -> Option<&ResourceRow> {
        if let Some(root) = &self.root
            && root.id == id
        {
            return Some(root);
        }
        self.folders
            .values()
            .flat_map(|l| l.rows.iter())
            .find(|r| r.id == id)
    }

    pub fn apply_changes(&mut self, changes: &[Value], active_chat_view: &str) -> BatchEffect {
        let mut effect = BatchEffect::default();
        for change in changes {
            let Some(view) = change["view"].as_str() else {
                continue;
            };
            if change["closed"] == true && change["error"].as_str() == Some("unavailable") {
                effect.transient_closed_views.push(view.to_owned());
            }
            if view == VIEW_TINGS {
                apply_state_vec(
                    &mut self.tings,
                    &mut self.tings_error,
                    change,
                    TingRow::parse,
                    |r| r.id.as_str(),
                );
                self.tings_loaded = true;
                effect.tings_changed = true;
            } else if view == VIEW_ACTORS {
                let mut rows: Vec<ActorRow> = self.actors.values().cloned().collect();
                apply_state_vec(
                    &mut rows,
                    &mut self.actors_error,
                    change,
                    ActorRow::parse,
                    |r| r.id.as_str(),
                );
                self.actors = rows.into_iter().map(|r| (r.id.clone(), r)).collect();
                self.actors_loaded = true;
            } else if view == VIEW_WORKFLOWS {
                apply_state_vec(
                    &mut self.workflows,
                    &mut self.workflows_error,
                    change,
                    WorkflowRow::parse,
                    |r| r.id.as_str(),
                );
                self.recompute_workflow_rollups();
                effect.tree_changed = true;
            } else if view == VIEW_ROOT {
                let mut rows: Vec<ResourceRow> = self.root.clone().into_iter().collect();
                apply_state_vec(
                    &mut rows,
                    &mut self.root_error,
                    change,
                    ResourceRow::parse,
                    |r| r.id.as_str(),
                );
                self.root = rows.into_iter().next();
                effect.tree_changed = true;
            } else if let Some(folder_path) = view.strip_prefix(VIEW_FOLDER_PREFIX) {
                let listing = self.folders.entry(folder_path.to_owned()).or_default();
                let more = apply_state_vec(
                    &mut listing.rows,
                    &mut listing.error,
                    change,
                    ResourceRow::parse,
                    |r| r.id.as_str(),
                );
                if let Some(more) = more {
                    listing.more = more;
                }
                listing.loaded = true;
                effect.tree_changed = true;
            } else if view == active_chat_view && view.starts_with(VIEW_CHAT_PREFIX) {
                self.apply_chat_change(change, &mut effect);
            } else if view == self.file.view_id && view.starts_with(VIEW_FILE_PREFIX) {
                let mut rows: Vec<ResourceRow> = self.file.resource.clone().into_iter().collect();
                apply_state_vec(
                    &mut rows,
                    &mut self.file.error,
                    change,
                    ResourceRow::parse,
                    |r| r.id.as_str(),
                );
                self.file.resource = rows.into_iter().next();
                self.file.loaded = true;
            }
        }
        effect
    }

    fn apply_chat_change(&mut self, change: &Value, effect: &mut BatchEffect) {
        if change["closed"] == true {
            let msg = format_view_error(change);
            self.chat.messages.clear();
            self.chat.more_older = false;
            self.chat.loading_older = false;
            self.chat.loaded = true;
            self.chat.error = Some(msg);
            effect.chat_snapshot = true;
            return;
        }
        if let Some(items) = change["snapshot"].as_array() {
            let mut rows: Vec<MessageRow> = items.iter().filter_map(MessageRow::parse).collect();
            rows.sort_by_key(|m| m.seq);
            let snapshot_more = change["more"].as_bool().unwrap_or(false);
            let prev_max_seq = self
                .chat
                .loaded
                .then(|| self.chat.messages.last().map(|m| m.seq))
                .flatten();
            let newly_appended = prev_max_seq
                .map(|max_old| rows.iter().filter(|m| m.seq > max_old).count())
                .unwrap_or(0);
            if self.chat.replace_on_next_snapshot {
                // A move or deletion changed this folder's subtree membership;
                // discard any previously loaded older history so moved-out
                // messages below the snapshot window cannot linger.
                self.chat.replace_on_next_snapshot = false;
                self.chat.messages.clear();
                self.chat.merge_rows(rows);
                self.chat.more_older = snapshot_more;
                effect.chat_appended += newly_appended;
            } else if rows.is_empty() || !snapshot_more {
                // Snapshot covers the entire history of this view; replace authoritatively.
                self.chat.messages.clear();
                self.chat.merge_rows(rows);
                self.chat.more_older = false;
                effect.chat_appended += newly_appended;
            } else {
                let min_new = rows[0].seq;
                let overlaps = self.chat.loaded
                    && self
                        .chat
                        .messages
                        .last()
                        .is_some_and(|max_old| min_new <= max_old.seq);
                if overlaps {
                    // Snapshot is authoritative for seq >= min_new; preserve older
                    // history already loaded below min_new.
                    self.chat.messages.retain(|m| m.seq < min_new);
                    self.chat.merge_rows(rows);
                    if self.chat.oldest_seq() == Some(min_new) {
                        self.chat.more_older = snapshot_more;
                    }
                    effect.chat_appended += newly_appended;
                } else {
                    self.chat.messages.clear();
                    self.chat.merge_rows(rows);
                    self.chat.more_older = snapshot_more;
                }
            }
            self.chat.through = change["through"].as_i64();
            self.chat.loading_older = false;
            self.chat.loaded = true;
            self.chat.error = None;
            effect.chat_snapshot = true;
        } else if let Some(items) = change["append"].as_array() {
            let rows: Vec<MessageRow> = items.iter().filter_map(MessageRow::parse).collect();
            let existing_seqs: BTreeSet<i64> = self.chat.messages.iter().map(|m| m.seq).collect();
            let newly_added_seqs: Vec<i64> = rows
                .iter()
                .map(|m| m.seq)
                .filter(|s| !existing_seqs.contains(s))
                .collect();
            let added = self.chat.merge_rows(rows);
            if !newly_added_seqs.is_empty()
                && let Some((mut total, mut max_seq, mut sum_seq)) =
                    self.chat.subtree_sig.as_deref().and_then(parse_subtree_sig)
            {
                for s in newly_added_seqs {
                    total += 1;
                    max_seq = max_seq.max(s);
                    sum_seq += s;
                }
                self.chat.subtree_sig = Some(format!("{total}:{max_seq}:{sum_seq}"));
            }
            if let Some(t) = change["through"].as_i64() {
                self.chat.through = Some(t);
            }
            self.chat.loaded = true;
            self.chat.error = None;
            effect.chat_appended += added;
        }
    }

    pub fn recompute_workflow_rollups(&mut self) {
        let mut counts: BTreeMap<String, WorkflowRollup> = BTreeMap::new();
        for wf in &self.workflows {
            if wf.path.is_empty() || wf.path == "/" {
                continue;
            }
            // Count strictly below each folder; closed folders combine this
            // with their own workflow via `with_own`.
            counts.entry("/".to_owned()).or_default().push(wf);
            let mut cur = wf.path.as_str();
            while let Some((dir, _)) = cur.rsplit_once('/') {
                if dir.is_empty() {
                    break;
                }
                counts.entry(dir.to_owned()).or_default().push(wf);
                cur = dir;
            }
        }
        self.folder_workflow_counts = counts;
    }

    pub fn flatten_tree(&self, expanded: &BTreeSet<String>) -> Vec<TreeRow> {
        let mut out = Vec::new();
        let root_expanded = expanded.contains("/");
        let (root_id, root_msgs, root_total, root_wf) = match &self.root {
            Some(r) => (
                Some(r.id.clone()),
                r.messages.count,
                r.messages.total,
                r.workflow.clone(),
            ),
            None => (None, 0, None, None),
        };
        out.push(TreeRow::Node {
            id: root_id,
            path: "/".to_owned(),
            name: "/".to_owned(),
            kind: ResourceKind::Folder,
            depth: 0,
            expanded: root_expanded,
            messages: root_msgs,
            messages_total: root_total,
            workflow: root_wf.map(Box::new),
            workflow_rollup: self
                .folder_workflow_counts
                .get("/")
                .copied()
                .unwrap_or_default(),
        });
        if root_expanded {
            self.push_children("/", 1, expanded, &mut out);
        }
        out
    }

    fn push_children(
        &self,
        folder: &str,
        depth: usize,
        expanded: &BTreeSet<String>,
        out: &mut Vec<TreeRow>,
    ) {
        let Some(listing) = self.folders.get(folder) else {
            return;
        };
        if let Some(err) = &listing.error {
            out.push(TreeRow::Error {
                parent: folder.to_owned(),
                depth,
                message: err.clone(),
            });
            return;
        }
        let mut sorted: Vec<&ResourceRow> = listing.rows.iter().collect();
        sorted.sort_by(|a, b| {
            let ka = matches!(a.kind, ResourceKind::File);
            let kb = matches!(b.kind, ResourceKind::File);
            ka.cmp(&kb).then_with(|| a.name().cmp(b.name()))
        });
        for row in sorted {
            let is_dir = row.kind == ResourceKind::Folder;
            let is_exp = is_dir && expanded.contains(&row.path);
            let rollup = if is_dir {
                self.folder_workflow_counts
                    .get(&row.path)
                    .copied()
                    .unwrap_or_default()
            } else {
                WorkflowRollup::default()
            };
            out.push(TreeRow::Node {
                id: Some(row.id.clone()),
                path: row.path.clone(),
                name: row.name().to_owned(),
                kind: row.kind,
                depth,
                expanded: is_exp,
                messages: row.messages.count,
                messages_total: row.messages.total,
                workflow: row.workflow.clone().map(Box::new),
                workflow_rollup: rollup,
            });
            if is_exp {
                self.push_children(&row.path, depth + 1, expanded, out);
            }
        }
        if listing.more {
            out.push(TreeRow::More {
                parent: folder.to_owned(),
                depth,
            });
        }
    }
}

/// Apply a live state view change (`snapshot`, `upsert`/`remove`/`order`, or `closed`).
/// Returns `Some(more)` when the frame carries a `more` flag.
fn apply_state_vec<T>(
    rows: &mut Vec<T>,
    error: &mut Option<String>,
    change: &Value,
    parse: fn(&Value) -> Option<T>,
    id_of: fn(&T) -> &str,
) -> Option<bool> {
    if change["closed"] == true {
        rows.clear();
        *error = Some(format_view_error(change));
        return Some(false);
    }
    let more = change["more"].as_bool();
    if let Some(items) = change["snapshot"].as_array() {
        *rows = items.iter().filter_map(parse).collect();
        *error = None;
        return more;
    }
    if change["upsert"].is_array() || change["remove"].is_array() || change["order"].is_array() {
        let mut map: HashMap<String, T> = std::mem::take(rows)
            .into_iter()
            .map(|r| (id_of(&r).to_owned(), r))
            .collect();
        if let Some(rem) = change["remove"].as_array() {
            for id in rem.iter().filter_map(Value::as_str) {
                map.remove(&sanitize_inline(id));
            }
        }
        if let Some(ups) = change["upsert"].as_array() {
            for item in ups {
                if let Some(parsed) = parse(item) {
                    map.insert(id_of(&parsed).to_owned(), parsed);
                }
            }
        }
        if let Some(order) = change["order"].as_array() {
            let mut ordered = Vec::with_capacity(order.len());
            for id in order.iter().filter_map(Value::as_str) {
                if let Some(item) = map.remove(&sanitize_inline(id)) {
                    ordered.push(item);
                }
            }
            *rows = ordered;
        } else {
            *rows = map.into_values().collect();
        }
        *error = None;
        return more;
    }
    more
}

fn format_view_error(change: &Value) -> String {
    let err = sanitize_inline(change["error"].as_str().unwrap_or("error"));
    let msg = sanitize_inline(change["message"].as_str().unwrap_or_default());
    if msg.is_empty() { err } else { msg }
}

/// Parent directory of an absolute resource path.
pub fn parent_path(path: &str) -> &str {
    if path == "/" {
        return "/";
    }
    match path.rsplit_once('/') {
        Some(("", _)) | None => "/",
        Some((dir, _)) => dir,
    }
}

/// Escape glob metacharacters (`* ? [ ] { } \`) in a real resource path.
pub fn glob_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '*' | '?' | '[' | ']' | '{' | '}' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Pattern for direct children of `folder`: `/*` for root, `<escaped>/*` otherwise.
pub fn folder_children_pattern(folder: &str) -> String {
    if folder == "/" {
        "/*".to_owned()
    } else {
        format!("{}/{}", glob_escape(folder), "*")
    }
}

/// `to` filter for Chat on a node:
/// - Root `/`: `None` (all messages in the ting, including direct ones)
/// - File: `Some(resource_id)` (survives moves)
/// - Folder `/a/b`: `Some("/{a/b,a/b/**}")` (with glob chars escaped)
pub fn chat_to_filter(
    path: &str,
    kind: ResourceKind,
    resource_id: Option<&str>,
    include_below: bool,
) -> Option<String> {
    if kind == ResourceKind::File {
        if let Some(id) = resource_id {
            return Some(id.to_owned());
        }
        return Some(path.to_owned());
    }
    if path == "/" {
        return if include_below {
            None
        } else {
            Some("/".to_owned())
        };
    }
    let _ = include_below;
    Some(
        resource_id
            .map(str::to_owned)
            .unwrap_or_else(|| path.to_owned()),
    )
}

/// Build a `POST /v1/query` or live `messages` query object.
pub fn messages_query(
    ting_id: &str,
    to: Option<&str>,
    subtree: bool,
    before: Option<i64>,
    limit: usize,
) -> Value {
    let mut q = json!({
        "type": "messages",
        "ting": ting_id,
        "limit": limit,
        "bodies": true,
    });
    if let Some(target) = to {
        q["to"] = json!(target);
        if subtree {
            q["subtree"] = json!(true);
        }
    }
    if let Some(seq) = before {
        q["before"] = json!(seq);
    }
    q
}

/// Parse a server `messages.subtree_sig` (`"{total}:{max_seq}:{sum_seq}"`).
pub fn parse_subtree_sig(s: &str) -> Option<(i64, i64, i64)> {
    let mut parts = s.split(':');
    let total = parts.next()?.parse().ok()?;
    let max_seq = parts.next()?.parse().ok()?;
    let sum_seq = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((total, max_seq, sum_seq))
}

/// Returns true when `new` is strictly a tail append of one or more brand-new
/// messages (`seq > old_max`) on top of `old`, with no moves, deletions, or
/// older messages inserted.
pub fn is_pure_tail_append(old: Option<&str>, new: Option<&str>) -> bool {
    let (Some(o), Some(n)) = (
        old.and_then(parse_subtree_sig),
        new.and_then(parse_subtree_sig),
    ) else {
        return false;
    };
    let (old_total, old_max, old_sum) = o;
    let (new_total, new_max, new_sum) = n;
    let delta_total = new_total - old_total;
    let delta_sum = new_sum - old_sum;
    if delta_total <= 0 || new_max <= old_max {
        return false;
    }
    if delta_total == 1 {
        delta_sum == new_max
    } else {
        delta_sum > old_max.saturating_mul(delta_total)
            && delta_sum <= new_max.saturating_mul(delta_total)
    }
}

/// Compute relative label for a message's resource targets when viewing a folder or root.
pub fn relative_target_label(folder_path: &str, msg: &MessageRow) -> Option<String> {
    if msg.resources.is_empty() {
        return (!msg.to.is_empty()).then(|| "direct".to_owned());
    }
    let mut labels = Vec::new();
    for r in &msg.resources {
        if r.path == folder_path {
            continue;
        }
        let rel = if folder_path == "/" {
            r.path.clone()
        } else if let Some(rest) = r
            .path
            .strip_prefix(folder_path)
            .and_then(|s| s.strip_prefix('/'))
        {
            rest.to_owned()
        } else {
            r.path.clone()
        };
        if !labels.contains(&rel) {
            labels.push(rel);
        }
    }
    if labels.is_empty() {
        None
    } else {
        Some(labels.join(", "))
    }
}

/// Case-insensitive fuzzy path scorer. Returns higher scores for better matches
/// (basename hits, segment-boundary starts, consecutive characters, shorter paths).
pub fn fuzzy_score(query: &str, path: &str) -> Option<i32> {
    let q: Vec<char> = query
        .chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(|c| c.to_lowercase())
        .collect();
    if q.is_empty() {
        return Some(-(path.len() as i32));
    }
    let target: Vec<char> = path.chars().flat_map(|c| c.to_lowercase()).collect();
    let basename_start = path
        .rfind('/')
        .map(|byte_idx| path[..=byte_idx].chars().count())
        .unwrap_or(0);

    let mut qi = 0usize;
    let mut score = 0i32;
    let mut prev_match: Option<usize> = None;

    for (ti, &ch) in target.iter().enumerate() {
        if ch == q[qi] {
            score += 10;
            if ti >= basename_start {
                score += 8;
            }
            if ti == 0 || matches!(target[ti - 1], '/' | '-' | '_' | '.') {
                score += 12;
            }
            if prev_match.is_some_and(|p| p + 1 == ti) {
                score += 15;
            }
            prev_match = Some(ti);
            qi += 1;
            if qi == q.len() {
                break;
            }
        }
    }
    if qi < q.len() {
        return None;
    }
    score -= target.len() as i32;
    Some(score)
}

/// Format a byte count for human display (e.g. `128 KiB (131072 bytes)`).
pub fn format_size(bytes: i64) -> String {
    if bytes < 0 {
        return "0 B".to_owned();
    }
    let b = bytes as u64;
    if b < 1024 {
        format!("{b} B")
    } else if b < 1024 * 1024 {
        format!("{:.1} KiB ({b} B)", b as f64 / 1024.0)
    } else if b < 1024 * 1024 * 1024 {
        format!("{:.1} MiB ({b} B)", b as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.1} GiB ({b} B)", b as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_escaping_handles_metacharacters_and_commas() {
        assert_eq!(glob_escape("/a*b?[c]{d}\\e"), r"/a\*b\?\[c\]\{d\}\\e");
        assert_eq!(folder_children_pattern("/"), "/*");
        assert_eq!(folder_children_pattern("/a[1]"), r"/a\[1\]/*");
        assert_eq!(
            chat_to_filter("/", ResourceKind::Folder, Some("res-11111111"), false),
            Some("/".to_owned())
        );
        assert_eq!(
            chat_to_filter("/", ResourceKind::Folder, Some("res-11111111"), true),
            None
        );
        assert_eq!(
            chat_to_filter(
                "/design/review.md",
                ResourceKind::File,
                Some("res-m1asa6vy"),
                false
            ),
            Some("res-m1asa6vy".to_owned())
        );
        assert_eq!(
            chat_to_filter("/design", ResourceKind::Folder, Some("res-qhemcy8a"), false),
            Some("res-qhemcy8a".to_owned())
        );
        assert_eq!(
            chat_to_filter("/design", ResourceKind::Folder, Some("res-qhemcy8a"), true),
            Some("res-qhemcy8a".to_owned())
        );
        assert_eq!(
            chat_to_filter("/a,b/c*", ResourceKind::Folder, None, true),
            Some("/a,b/c*".to_owned())
        );
    }

    #[test]
    fn state_snapshot_upsert_remove_order_and_closed() {
        let mut model = Model::default();
        let snap = json!([{
            "view": "folder:/",
            "snapshot": [
                {"id": "res-2", "path": "/README.md", "kind": "file", "messages": {"count": 1}},
                {"id": "res-1", "path": "/design", "kind": "folder", "messages": {"count": 2}}
            ],
            "more": false
        }]);
        model.apply_changes(snap.as_array().unwrap(), "");
        let expanded = BTreeSet::from(["/".to_owned()]);
        let rows = model.flatten_tree(&expanded);
        // Root, then folder /design before file /README.md
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].path(), Some("/"));
        assert_eq!(rows[1].path(), Some("/design"));
        assert_eq!(rows[2].path(), Some("/README.md"));

        // Upsert + remove + order + more
        let delta = json!([{
            "view": "folder:/",
            "remove": ["res-2"],
            "upsert": [
                {"id": "res-3", "path": "/tasks", "kind": "folder", "messages": {"count": 0}}
            ],
            "order": ["res-1", "res-3"],
            "more": true
        }]);
        model.apply_changes(delta.as_array().unwrap(), "");
        let rows = model.flatten_tree(&expanded);
        assert_eq!(rows.len(), 4); // /, /design, /tasks, More
        assert_eq!(rows[1].path(), Some("/design"));
        assert_eq!(rows[2].path(), Some("/tasks"));
        assert!(matches!(rows[3], TreeRow::More { .. }));

        // Closed error discards rows for that view only
        let closed = json!([{
            "view": "folder:/",
            "closed": true,
            "error": "forbidden",
            "message": "No access"
        }]);
        model.apply_changes(closed.as_array().unwrap(), "");
        assert!(model.folders["/"].rows.is_empty());
        assert_eq!(model.folders["/"].error.as_deref(), Some("No access"));
    }

    #[test]
    fn workflow_rollups_count_nested_active_workflows() {
        let mut model = Model::default();
        let wfs = json!([{
            "view": "workflows",
            "snapshot": [
                {"id": "wf-1", "resource": "res-a", "path": "/design/api/spec.md", "state": "in-progress"},
                {"id": "wf-2", "resource": "res-b", "path": "/design/review.md", "state": "pending"},
                {"id": "wf-3", "resource": "res-c", "path": "/tasks/one.md", "state": "pending"}
            ],
            "more": false
        }]);
        model.apply_changes(wfs.as_array().unwrap(), "");
        assert_eq!(
            model.folder_workflow_counts.get("/").map(|r| r.total()),
            Some(3)
        );
        assert_eq!(
            model
                .folder_workflow_counts
                .get("/design")
                .map(|r| r.total()),
            Some(2)
        );
        assert_eq!(
            model
                .folder_workflow_counts
                .get("/design/api")
                .map(|r| r.total()),
            Some(1)
        );
        assert_eq!(
            model
                .folder_workflow_counts
                .get("/tasks")
                .map(|r| r.total()),
            Some(1)
        );
    }

    #[test]
    fn chat_snapshot_append_and_older_page_deduplicate_by_seq() {
        let mut model = Model::default();
        model.chat.reset("chat:root".to_owned());
        let snap = json!([{
            "view": "chat:root",
            "snapshot": [
                {"id": "msg-2", "seq": 20, "sender": "iam-1", "sender_name": "Bea", "created_ms": 2000, "tldr": "Second"},
                {"id": "msg-3", "seq": 30, "sender": "iam-2", "sender_name": "Luca", "created_ms": 3000, "tldr": "Third"}
            ],
            "through": 30,
            "more": true
        }]);
        let eff = model.apply_changes(snap.as_array().unwrap(), "chat:root");
        assert!(eff.chat_snapshot);
        assert!(model.chat.more_older);
        assert_eq!(model.chat.oldest_seq(), Some(20));

        // Append with one duplicate and one new message; `more: false` on forward append must not clear `more_older`
        let app = json!([{
            "view": "chat:root",
            "append": [
                {"id": "msg-3", "seq": 30, "sender": "iam-2", "sender_name": "Luca", "created_ms": 3000, "tldr": "Third"},
                {"id": "msg-4", "seq": 40, "sender": "iam-2", "sender_name": "Luca", "created_ms": 4000, "tldr": "Fourth"}
            ],
            "through": 40,
            "more": false
        }]);
        let eff = model.apply_changes(app.as_array().unwrap(), "chat:root");
        assert_eq!(eff.chat_appended, 1);
        assert!(model.chat.more_older);
        assert_eq!(
            model
                .chat
                .messages
                .iter()
                .map(|m| m.seq)
                .collect::<Vec<_>>(),
            [20, 30, 40]
        );

        // Prepend older page
        let older = vec![
            MessageRow::parse(&json!({
                "id": "msg-1", "seq": 10, "sender": "iam-1", "sender_name": "Bea", "created_ms": 1000, "tldr": "First"
            }))
            .unwrap(),
        ];
        model.chat.merge_rows(older);
        assert_eq!(
            model
                .chat
                .messages
                .iter()
                .map(|m| m.seq)
                .collect::<Vec<_>>(),
            [10, 20, 30, 40]
        );
    }

    #[test]
    fn relative_target_labels_strip_current_folder() {
        let m = MessageRow::parse(&json!({
            "id": "msg-1",
            "seq": 1,
            "sender": "iam-1",
            "created_ms": 1000,
            "tldr": "hi",
            "resources": [{"id": "res-1", "reference": "t-12345:/design/review.md"}]
        }))
        .unwrap();
        assert_eq!(
            relative_target_label("/design", &m).as_deref(),
            Some("review.md")
        );
        assert_eq!(
            relative_target_label("/", &m).as_deref(),
            Some("/design/review.md")
        );
        assert_eq!(relative_target_label("/design/review.md", &m), None);
    }

    #[test]
    fn fuzzy_score_ranks_basename_and_segment_matches_higher() {
        assert!(fuzzy_score("rev", "/design/review.md").is_some());
        assert!(fuzzy_score("zzz", "/design/review.md").is_none());
        let direct = fuzzy_score("review", "/design/review.md").unwrap();
        let scattered = fuzzy_score("review", "/r/e/v/i/e/w.txt").unwrap();
        assert!(direct > scattered, "expected {direct} > {scattered}");
        let empty = fuzzy_score("", "/a").unwrap();
        let longer = fuzzy_score("", "/a/b/c").unwrap();
        assert!(empty > longer);
    }

    #[test]
    fn format_size_and_markdown_detection() {
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(2048), "2.0 KiB (2048 B)");
        let md = ResourceRow::parse(&json!({"id": "res-1", "path": "/README.MD", "kind": "file"}))
            .unwrap();
        let txt = ResourceRow::parse(&json!({"id": "res-2", "path": "/notes.txt", "kind": "file"}))
            .unwrap();
        assert!(md.is_markdown());
        assert!(!txt.is_markdown());
    }

    #[test]
    fn chat_snapshot_removes_rows_absent_from_covered_range() {
        let mut model = Model::default();
        let msg = |seq: i64, tldr: &str, path: &str| {
            json!({
                "id": format!("m-{seq}"),
                "reference": format!("t-1.m-{seq}"),
                "seq": seq,
                "sender": "iam-a",
                "created_ms": seq * 1000,
                "tldr": tldr,
                "resources": [{"id": "res-1", "reference": format!("t-1:{path}")}]
            })
        };
        // Initial snapshot with 3 messages (10, 20, 30), more = false.
        model.apply_changes(
            &[json!({
                "view": "chat:dir:/mv:below",
                "snapshot": [msg(10, "one", "/mv/a.md"), msg(20, "two", "/mv/b.md"), msg(30, "three", "/mv/c.md")],
                "more": false,
                "through": 30
            })],
            "chat:dir:/mv:below",
        );
        assert_eq!(
            model
                .chat
                .messages
                .iter()
                .map(|m| m.seq)
                .collect::<Vec<_>>(),
            vec![10, 20, 30]
        );

        // Full snapshot (more = false) after seq 20 moved out: must remove seq 20.
        model.apply_changes(
            &[json!({
                "view": "chat:dir:/mv:below",
                "snapshot": [msg(10, "one", "/mv/a.md"), msg(30, "three", "/mv/c.md")],
                "more": false,
                "through": 30
            })],
            "chat:dir:/mv:below",
        );
        assert_eq!(
            model
                .chat
                .messages
                .iter()
                .map(|m| m.seq)
                .collect::<Vec<_>>(),
            vec![10, 30]
        );

        // Partial snapshot (more = true) covering seq >= 20: preserves older seq 10
        // below min_new while replacing seq >= 20 authoritatively.
        model.apply_changes(
            &[json!({
                "view": "chat:dir:/mv:below",
                "snapshot": [msg(25, "moved-in", "/mv/d.md"), msg(30, "three", "/mv/c.md")],
                "more": true,
                "through": 30
            })],
            "chat:dir:/mv:below",
        );
        assert_eq!(
            model
                .chat
                .messages
                .iter()
                .map(|m| m.seq)
                .collect::<Vec<_>>(),
            vec![10, 25, 30]
        );

        // Empty snapshot clears all messages.
        model.apply_changes(
            &[json!({
                "view": "chat:dir:/mv:below",
                "snapshot": [],
                "more": false,
                "through": 30
            })],
            "chat:dir:/mv:below",
        );
        assert!(model.chat.messages.is_empty());
        assert!(!model.chat.more_older);
    }
}
