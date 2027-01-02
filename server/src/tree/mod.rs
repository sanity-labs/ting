//! One short-lived snapshot and a sparse, private write set per request.
use super::*;
use api::Call;
use service::{Authority, Kind, TingCall, Work};
use std::collections::{BTreeMap as Map, BTreeSet as Set};
use std::path::Path;
use ting_skills::resources::{Action, Search, Subscription, qualifier};

pub(crate) mod automation;
pub(crate) use automation::calls::answer::run as answer;
mod blob;
pub(crate) mod models;
mod stream;
use blob::FileData;
#[cfg(test)]
pub(crate) use stream::TransferLimits;
pub(crate) use stream::{Transfers, control, raw};
mod commit;
mod decide_shell;
mod files;
pub(crate) use files::file;
mod history;
mod monty;
mod ops;
mod overview;
mod shell;
mod structure;
pub(crate) use structure::Cache;
mod subscriptions;
pub(crate) use subscriptions::source_subscriptions;
pub use subscriptions::{explanation, list};
mod transfer;
mod vfs;
pub(crate) mod views;
mod workflow;

const FILE: usize = 65536;
const BUDGET: usize = 8 * 1024 * 1024;
const READ_BUDGET: usize = 32 * 1024 * 1024;
const ITEMS: usize = 8192;
fn text<'a>(path: &str, data: &'a [u8]) -> Result<&'a str> {
    if data.len() > FILE {
        return Err(invalid(format!("{path}: exceeds 65536 bytes")));
    }
    std::str::from_utf8(data)
        .ok()
        .filter(|s| !s.contains('\0'))
        .ok_or_else(|| invalid(format!("{path}: expected UTF-8 text without NUL bytes")))
}
fn parent(path: &str) -> &str {
    path.rsplit_once('/')
        .map(|(dir, _)| if dir.is_empty() { "/" } else { dir })
        .unwrap_or("/")
}
fn name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or("")
}
fn child(dir: &str, n: &str) -> String {
    format!("{}/{n}", dir.trim_end_matches('/'))
}
fn below(path: &str, dir: &str) -> bool {
    path == dir
        || path
            .strip_prefix(dir.trim_end_matches('/'))
            .is_some_and(|r| r.starts_with('/'))
}
fn virtual_path(p: &str) -> bool {
    below(p, "/tmp") || below(p, "/.actors")
}
fn clean(path: &str) -> Result<String> {
    if !path.starts_with('/') || path.len() > 2048 || path.chars().any(char::is_control) {
        return Err(invalid("Expected absolute ting path up to 2048 bytes"));
    }
    let mut parts = vec![];
    for s in path.split('/') {
        match s {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err(invalid("Path escapes ting"));
                }
            }
            _ => {
                if s.len() > 255 || parts.len() >= 96 {
                    return Err(invalid("Path too deep or name too long"));
                }
                parts.push(s)
            }
        }
    }
    Ok(format!("/{}", parts.join("/")))
}

#[derive(Clone, PartialEq)]
struct Node {
    id: String,
    rev: i64,
    created: i64,
    updated: i64,
    meta: Value,
    file: Option<FileData>,
    content_rev: Option<i64>,
}
impl Node {
    fn new(actor: &str, dir: bool, at: i64) -> Self {
        Self {
            id: id("res-", 8),
            rev: 0,
            created: at,
            updated: at,
            meta: json!({"owner":actor,"creator":actor,"fields":{}}),
            file: (!dir).then(|| FileData::new(&[])),
            content_rev: None,
        }
    }
    fn dir(&self) -> bool {
        self.file.is_none()
    }
    fn row(r: &rusqlite::Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get(0)?,
            rev: r.get(1)?,
            created: r.get("created")?,
            updated: r.get(2)?,
            meta: serde_json::from_str(&r.get::<_, String>(3)?)
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
            content_rev: r.get(4)?,
            file: if r.get::<_, Option<i64>>(4)?.is_some() {
                Some(FileData::row(r, 5)?)
            } else {
                None
            },
        })
    }
}
enum ReadMode {
    Whole,
    Segmented,
}

struct Tree {
    db: Connection,
    pin: Arc<()>,
    ting: String,
    actor: String,
    at: i64,
    base: i64,
    automation: Option<String>,
    boundary: Option<automation::calls::Boundary>,
    readonly: bool,
    async_shell: Option<shell::AsyncShell>,
    // Only a direct exec can read the caller's private delivery copies.
    personal_feed: bool,
    write: bool,
    send: bool,
    subscribe: bool,
    app: App,
    policy: policy::Policy,
    authority: Option<Authority>,
    paths: Set<String>,
    observed: Map<String, Option<i64>>,
    content_reads: Set<String>,
    addressed: Set<String>,
    subscription_snapshot: std::cell::Cell<Option<i64>>,
    event_snapshot: Option<i64>,
    dirs: Set<String>,
    scopes: Set<String>,
    staged: Map<String, Option<Node>>,
    actions: Vec<commit::Effect>,
    workflow_reads: workflow::Reads,
    bytes: usize,
    reads: usize,
    failed: Option<String>,
    warnings: std::cell::RefCell<Set<String>>,
}
fn access(reg: &Connection, req: &Call, ting: &str, a: &str) -> Result<policy::Policy> {
    Ok(TingCall::local(reg, req, ting, a)?.policy)
}
impl Tree {
    fn open(app: &App, req: &Call, ting: &str, a: &str, readonly: bool) -> Result<Self> {
        let caller = TingCall::local(&*app.db()?, req, ting, a)?;
        Self::admitted(app, &caller, readonly)
    }
    fn admitted(app: &App, caller: &TingCall, readonly: bool) -> Result<Self> {
        policy::require(readonly || !caller.actor.is_empty())?;
        let mut tree = Self::snapshot(
            app,
            &caller.ting,
            &caller.actor,
            readonly,
            caller.policy.clone(),
        )?;
        tree.authority = Some(caller.authority.clone());
        Ok(tree)
    }
    fn visiting(&self) -> bool {
        self.authority.as_ref().is_some_and(Authority::visiting)
    }
    fn recheck(&self, reg: &Connection) -> Result<()> {
        self.authority
            .as_ref()
            .ok_or_else(unavailable)?
            .check(reg, &self.ting, &self.actor)
    }
    fn snapshot(
        app: &App,
        ting: &str,
        a: &str,
        readonly: bool,
        policy: policy::Policy,
    ) -> Result<Self> {
        let pin = app.transfers.pin(ting)?;
        let db = app.workers.reader(ting)?;
        db.execute_batch("BEGIN")?;
        let base = db
            .prepare_cached("SELECT coalesce(max(commit_seq),0) FROM changes")?
            .query_row([], |r| r.get(0))?;
        Ok(Self {
            db,
            pin,
            actor: a.into(),
            ting: ting.into(),
            at: now(),
            base,
            automation: None,
            boundary: None,
            readonly,
            async_shell: None,
            personal_feed: false,
            write: policy.actions.allows("resource.write"),
            send: policy.actions.allows("message.send"),
            subscribe: policy.manage.subscriptions,
            policy,
            authority: None,
            app: app.clone(),
            paths: Set::new(),
            observed: Map::new(),
            content_reads: Set::new(),
            addressed: Set::new(),
            subscription_snapshot: Default::default(),
            event_snapshot: None,
            dirs: Set::new(),
            scopes: Set::new(),
            staged: Map::new(),
            actions: vec![],
            workflow_reads: Default::default(),
            bytes: 0,
            reads: 0,
            failed: None,
            warnings: Default::default(),
        })
    }
    // A shell builtin can receive a qualified reference after the outer
    // request was resolved. Never let that switch the execution's ting.
    fn check_ting(&self, name: &str) -> Result<()> {
        if name == self.ting {
            return Ok(());
        }
        if ting_skills::resources::is_slug(name) {
            let db = self.app.db()?;
            let current: Option<String> = db.prepare_cached(
                "SELECT t.slug FROM tings t JOIN ting_slugs s ON s.ting_id=t.id WHERE t.id=? AND s.slug=?"
            )?.query_row(params![self.ting, name], |r| r.get(0)).optional()?;
            if let Some(current) = current {
                if current != name {
                    self.warnings
                        .borrow_mut()
                        .insert(slugs::deprecated(name, &current));
                }
                return Ok(());
            }
        }
        Err(invalid("Reference belongs to another ting"))
    }
    fn local<'a>(&self, s: &'a str) -> Result<&'a str> {
        if let Some(ting) = qualifier(s) {
            self.check_ting(ting)?;
            return Ok(&s[ting.len() + 1..]);
        }
        Ok(s.strip_prefix(':').unwrap_or(s))
    }
    fn resolve(&mut self, s: &str) -> Result<String> {
        let s = self.local(s)?;
        if s.starts_with('/') {
            return clean(s);
        }
        if !valid(s, "res-", 8) {
            return Err(invalid(format!(
                "{s} is not a resource. Use an absolute path starting with / or a res- ID"
            )));
        }
        if let Some((p, _)) = self
            .staged
            .iter()
            .find(|(_, v)| v.as_ref().is_some_and(|n| n.id == s))
        {
            return Ok(p.clone());
        }
        let p: String = self
            .db
            .query_row("SELECT path FROM resources WHERE id=?", [s], |r| r.get(0))?;
        if self.staged.contains_key(&p) {
            return Err(missing());
        }
        // Resolving a stable ID observes its path even if the caller only
        // uses the path as a filter and never opens the resource.
        self.paths.insert(p.clone());
        Ok(p)
    }
    fn visible(&self, actor: &str) -> bool {
        actor == self.actor || self.policy.users.allows(actor)
    }
    /// Resolve a guest's aliases inside this ting, never in the installation
    /// directory. Historical sender IDs in the ledger need not still be joined.
    fn actor_name(&self, db: &Connection, s: &str) -> Result<String> {
        if self.visiting() && ting_skills::actors::slug(s) {
            return slugs::origin_actor(db, &self.ting, &self.actor, &self.policy, s);
        }
        actors::resolve(db, s)
    }
    fn actor_selector(&self, s: &mut String) -> Result<()> {
        if ting_skills::actors::slug(s) {
            *s = self.actor_name(&*self.app.db()?, s)?;
        }
        Ok(())
    }
    fn profile(&self, p: &str) -> Result<Option<Node>> {
        let mut n = Node::new(&self.actor, true, self.at);
        n.id = p.into();
        if let Some(a) = p.strip_prefix("/.actors/") {
            let db = self.app.db()?;
            let Ok(id) = self.actor_name(&db, a) else {
                return Ok(None);
            };
            let a = id.as_str();
            if !valid(a, "iam-", 5)
                || !self.visible(a)
                || (self.visiting()
                    && !db
                        .prepare_cached(
                            "SELECT 1 FROM joined_tings WHERE ting_id=? AND agent_id=?",
                        )?
                        .exists(params![self.ting, a])?)
            {
                return Ok(None);
            }
            let profile = db.query_row(
                    "SELECT display_name,description,kind,closed_ms,reason,slug,EXISTS(SELECT 1 FROM dismissed_actors d WHERE d.agent_id=agents.agent_id) FROM agents LEFT JOIN actor_slugs USING(agent_id) WHERE agent_id=?",
                    [a],
                    |r| {
                        Ok(json!({
                            "id": a, "name": r.get::<_,String>(0)?,
                            "description": r.get::<_,String>(1)?, "kind": r.get::<_,String>(2)?,
                            "dismissed": r.get::<_,bool>(6)?, "closed_ms": r.get::<_,Option<i64>>(3)?,
                            "close_reason": r.get::<_,Option<String>>(4)?, "slug":r.get::<_,Option<String>>(5)?
                        }))
                    },
                )
                .optional()?;
            let Some(mut profile) = profile else {
                return Ok(None);
            };
            profile["commands"] = json!(actors::declaration(&db, a)?.commands);
            let bytes = format!("{profile}\n");
            n.file = Some(FileData::new(bytes.as_bytes()));
        }
        Ok(Some(n))
    }
    fn original(&self, p: &str) -> Result<Option<Node>> {
        Self::lookup(&self.db, p)
    }
    fn lookup(db: &Connection, p: &str) -> Result<Option<Node>> {
        Ok(db.prepare_cached("SELECT r.id,r.revision,updated,meta,content_rev,v.size,v.digest,v.binary,r.created
        FROM resources r LEFT JOIN versions v ON v.id=r.id AND v.revision=r.content_rev WHERE path=?")?.query_row([p],Node::row).optional()?)
    }
    fn get(&mut self, p: &str) -> Result<Option<Node>> {
        if self.paths.len() > ITEMS * 4 {
            return Err(invalid("Too many paths"));
        }
        self.paths.insert(p.into());
        if let Some(v) = self.staged.get(p) {
            return Ok(v.clone());
        }
        if virtual_path(p) {
            return if p == "/tmp" || below(p, "/.actors") {
                self.profile(p)
            } else {
                Ok(None)
            };
        }
        let n = self.original(p)?;
        self.observed.insert(p.into(), n.as_ref().map(|e| e.rev));
        Ok(n)
    }
    fn node(&mut self, p: &str) -> Result<Node> {
        self.get(p)?.ok_or_else(missing)
    }
    fn blob_dir(&self) -> PathBuf {
        self.app.workers.dir.join(&self.ting)
    }
    fn file(&self, n: &Node) -> Result<FileData> {
        Self::file_at(&self.db, n)
    }
    fn file_at(db: &Connection, n: &Node) -> Result<FileData> {
        let mut f = n.file.clone().ok_or_else(|| invalid("Is a directory"))?;
        if !f.blob() && f.data.is_none() {
            f.data = Some(
                db.prepare_cached(
                    "SELECT CAST(content AS BLOB) FROM versions WHERE id=? AND revision=?",
                )?
                .query_row(params![n.id, n.content_rev], |r| r.get::<_, Vec<u8>>(0))?
                .into(),
            );
        }
        Ok(f)
    }
    fn content(&mut self, n: &Node) -> Result<Vec<u8>> {
        self.read_file(n, &n.id)
    }
    fn text_size(&mut self, n: &Node, p: &str) -> Result<u64> {
        let f = n.file.as_ref().ok_or_else(|| invalid("Is a directory"))?;
        if f.binary {
            return self.fail(&format!("{p} is binary. Download with ting cp instead."));
        }
        Ok(f.size)
    }
    fn charge_read(&mut self, label: &str, bytes: u64, mode: ReadMode) -> Result<usize> {
        let left = READ_BUDGET.saturating_sub(self.reads) as u64;
        if bytes > left && (matches!(mode, ReadMode::Whole) || left == 0) {
            return self.fail(&format!(
                "{label} exceeds the remaining shell read budget (32 MiB total, {} bytes used). Narrow the inputs or use ting cp.", self.reads
            ));
        }
        let n = bytes.min(left) as usize;
        self.reads += n;
        Ok(n)
    }
    fn reserve_read(&mut self, p: &str, bytes: u64, mode: ReadMode) -> Result<usize> {
        let n = self.charge_read(p, bytes, mode)?;
        if self.automation.is_some() && !virtual_path(p) {
            self.content_reads.insert(p.into());
        }
        Ok(n)
    }
    fn read_file(&mut self, n: &Node, p: &str) -> Result<Vec<u8>> {
        let size = self.text_size(n, p)?;
        self.reserve_read(p, size, ReadMode::Whole)?;
        self.file(n)?.read(&self.blob_dir())
    }
    fn fail<T>(&mut self, msg: &str) -> Result<T> {
        self.failed = Some(msg.into());
        Err(invalid(msg))
    }
    fn children(&mut self, p: &str) -> Result<Vec<String>> {
        if !self.node(p)?.dir() {
            return Err(invalid("Not a directory"));
        }
        self.dirs.insert(p.into());
        let mut paths = Set::new();
        if p == "/.actors" {
            let ids = if self.visiting() {
                strings(
                    &*self.app.db()?,
                    "SELECT agent_id FROM joined_tings WHERE ting_id=? LIMIT 8193",
                    [&self.ting],
                )?
            } else {
                strings(
                    &*self.app.db()?,
                    "SELECT agent_id FROM agents LIMIT 8193",
                    [],
                )?
            };
            for a in ids {
                if self.visible(&a) {
                    paths.insert(child(p, &a));
                }
            }
        } else {
            paths.extend(strings(
                &self.db,
                "SELECT path FROM resources WHERE parent=? LIMIT 8193",
                [p],
            )?);
            if p == "/" {
                paths.extend(["/tmp".into(), "/.actors".into()]);
            }
        }
        for (path, n) in &self.staged {
            if parent(path) == p && path != p {
                if n.is_some() {
                    paths.insert(path.clone());
                } else {
                    paths.remove(path);
                }
            }
        }
        if paths.len() > ITEMS {
            return self.fail(&format!(
                "{p} exceeds the 8192 entry listing limit. Use a narrower directory."
            ));
        }
        Ok(paths.into_iter().collect())
    }
    fn writable(&mut self, p: &str) -> Result<()> {
        if !below(p, "/tmp") {
            self.check_shared_effect()?;
        }
        if self.visiting() && below(p, "/.config") {
            return self.fail("Visitors cannot write origin configuration");
        }
        if self.automation.is_some() && below(p, "/.config") {
            return self.fail("Automations cannot write configuration");
        }
        if p == "/tmp" || below(p, "/.actors") {
            return self.fail("Reserved virtual path");
        }
        if !below(p, "/tmp") && (self.readonly || !self.write) {
            return self.fail("Read-only execution or missing resource.write");
        }
        if !virtual_path(p) {
            let mut ancestor = p;
            loop {
                if self
                    .get(ancestor)?
                    .is_some_and(|n| n.meta["archived"] == true)
                {
                    return self.fail(&format!("Archived resource: {ancestor}"));
                }
                if ancestor == "/" {
                    break;
                }
                ancestor = parent(ancestor);
            }
        }
        Ok(())
    }
    fn stage(&mut self, p: &str, mut n: Option<Node>) -> Result<()> {
        self.writable(p)?;
        if self.staged.len() >= ITEMS {
            return self.fail("More than 8192 staged paths. Split the operation.");
        }
        self.paths.insert(p.into());
        // Scripts see the transaction time until publication assigns the commit time.
        if let Some(node) = &mut n {
            node.updated = self.at;
        }
        self.staged.insert(p.into(), n);
        Ok(())
    }
    fn create(&mut self, p: &str, dir: bool) -> Result<Node> {
        self.writable(p)?;
        let up = parent(p);
        let Some(folder) = self.get(up)? else {
            // The wording keeps the non-disclosure: absent and inaccessible look alike.
            return Err(Error(
                404,
                "not_found",
                format!(
                    "Parent folder {up} not found or inaccessible. Create it first with mkdir -p {up}."
                ),
            ));
        };
        if !folder.dir() {
            return Err(invalid("Parent is not a directory"));
        }
        Ok(Node::new(&self.actor, dir, self.at))
    }
    fn check_staging(&mut self, p: &str, size: u64) -> Result<()> {
        if size > BUDGET.saturating_sub(self.bytes) as u64 {
            return self.fail(&format!(
                "{p} exceeds the 8 MiB shell staging limit. Use ting cp or split the script."
            ));
        }
        Ok(())
    }
    fn put(&mut self, p: &str, data: &[u8]) -> Result<()> {
        self.writable(p)?;
        self.check_staging(p, data.len() as u64)?;
        self.bytes += data.len();
        self.put_file(p, FileData::new(data))
    }
    fn install_file(&mut self, p: &str, file: FileData) -> Result<()> {
        if !file.blob() {
            self.bytes += file.size as usize;
            if self.bytes > BUDGET {
                return self.fail(&format!(
                    "{p}: more than 8 MiB of inline text. Split the copy."
                ));
            }
        }
        self.put_file(p, file)
    }
    fn put_file(&mut self, p: &str, f: FileData) -> Result<()> {
        let mut n = match self.get(p)? {
            Some(n) if n.dir() => return Err(invalid("Is a directory")),
            Some(n) => n,
            None => self.create(p, false)?,
        };
        if n.file.as_ref().is_none_or(|old| old.digest != f.digest) {
            n.content_rev = None;
        }
        n.file = Some(f);
        self.stage(p, Some(n))
    }
    fn mkdir(&mut self, p: &str, recursive: bool) -> Result<()> {
        if let Some(n) = self.get(p)? {
            return if n.dir() && recursive {
                Ok(())
            } else {
                Err(invalid("Already exists"))
            };
        }
        if recursive {
            self.mkdir(parent(p), true)?
        }
        let n = self.create(p, true)?;
        self.stage(p, Some(n))
    }
    fn walk(&mut self, p: &str, out: &mut Vec<(String, Node)>) -> Result<()> {
        if out.len() >= ITEMS {
            return Err(invalid("Tree too large"));
        }
        let n = self.node(p)?;
        let dir = n.dir();
        out.push((p.into(), n));
        if dir {
            for path in self.children(p)? {
                if !virtual_path(&path) || virtual_path(p) {
                    self.walk(&path, out)?
                }
            }
        }
        Ok(())
    }
}

impl Tree {
    // Everyone besides the sender who will be sent this message: explicit
    // addresses, owners, subscribers and assignees of the target resources.
    fn audience(
        &mut self,
        resources: &Set<String>,
        direct: &Set<String>,
        mut who: Set<String>,
    ) -> Result<Value> {
        for rid in resources {
            let path = self.resolve(rid)?;
            // Pin the subscription view so a concurrent change fails the commit.
            if self.subscription_snapshot.get().is_none() {
                self.subscription_snapshot
                    .set(Some(Self::subscription_seq(&self.db)?));
            }
            let found = strings(
                &self.db,
                "SELECT s.actor FROM subscriptions s WHERE s.end_seq IS NULL
                    AND ting_accepts(s.filters,'message')
                    AND (s.target=?1 OR (s.glob=0 AND s.target=?2) OR (s.glob=1 AND ting_match(s.target,?2)))",
                params![rid, path],
            )?;
            who.extend(found);
            // The assignment as staged so far in this operation, not the stored one.
            if let Some(r) = self.active_work(rid)?
                && let Some(a) = r.assignee
            {
                who.insert(a);
            }
        }
        who.remove(&self.actor);
        let reg = self.app.db()?;
        let mut members: Set<String> = direct.clone();
        for a in who {
            if direct.contains(&a) {
                continue;
            }
            let joined: bool = reg
                .prepare_cached(
                    "SELECT EXISTS(SELECT 1 FROM joined_tings WHERE ting_id=? AND agent_id=?)",
                )?
                .query_row(params![self.ting, a], |r| r.get(0))?;
            if joined {
                members.insert(a);
            }
        }
        let mut out = json!({"count":members.len()});
        // Name a handful of recipients. A long list is only a count.
        if members.len() <= 5 && members.iter().all(|a| self.visible(a)) {
            let names = messages::names(&reg, members.iter().map(String::as_str))?;
            out["actors"] = json!(
                members
                    .iter()
                    .map(|a| json!({"id":a,"name":names.get(a)}))
                    .collect::<Vec<_>>()
            );
        }
        Ok(out)
    }
    fn post(
        &mut self,
        to: Vec<String>,
        tldr: String,
        body: Option<String>,
        reply: Option<String>,
    ) -> Result {
        self.post_message(messages::SendInput {
            to: Some(to),
            tldr,
            body,
            reply_to: reply,
            command: None,
            result: None,
        })
    }

    fn post_message(&mut self, msg: messages::SendInput) -> Result {
        let messages::SendInput {
            to,
            tldr,
            body,
            reply_to: mut reply,
            command,
            result,
        } = msg;
        let to = to.unwrap_or_default();
        if command.is_some() && (to.len() != 1 || reply.is_some() || result.is_some()) {
            return Err(invalid("Commands require exactly one direct recipient"));
        }
        if result.is_some() && reply.is_none() {
            return Err(invalid("A result must reply to a command"));
        }
        self.check_shared_effect()?;
        if !self.send || self.readonly {
            return self.fail("Sending requires message.send and writable execution");
        }
        check_text(&tldr, 1024, "TLDR")?;
        let mid = id("msg-", 12);
        let mut direct = Set::new();
        let mut resources = Set::new();
        let mut owners: Map<String, String> = Map::new();
        let mut paths: Map<String, String> = Map::new();
        let mut thread = mid.clone();
        let mut parent = None;
        if let Some(reference) = &mut reply {
            if let Some((ting, _)) = reference.split_once('.')
                && ting != self.ting
            {
                self.check_ting(ting)?;
                reference.replace_range(..ting.len(), &self.ting);
            }
            if !to.is_empty() {
                return Err(invalid("Cannot combine to and reply"));
            }
            let p = messages::parent(&self.ting, reference)?;
            let addr = messages::reply_address(&self.db, &p, &self.actor, &self.policy)?;
            direct = addr.direct;
            thread = addr.thread;
            for rid in strings(
                &self.db,
                "SELECT DISTINCT resource FROM event_targets JOIN events USING(seq) WHERE events.id=?",
                [&thread],
            )? {
                policy::require(self.policy.actions.allows("resource.read"))?;
                let path = self.resolve(&rid)?;
                let node = self.node(&path)?;
                owners
                    .entry(node.meta["owner"].as_str().unwrap_or_default().to_owned())
                    .or_insert(path.clone());
                paths.insert(node.id.clone(), path.clone());
                resources.insert(node.id);
            }
            parent = Some(p);
        } else {
            for dest in to {
                let s = if let Some(ting) = ting_skills::actors::qualifier(&dest) {
                    self.check_ting(ting)?;
                    &dest[ting.len() + 1..]
                } else {
                    self.local(&dest)?
                };
                if valid(s, "iam-", 5) || ting_skills::actors::slug(s) {
                    let mut actor = s.to_owned();
                    self.actor_selector(&mut actor)?;
                    let s = actor.as_str();
                    if s == self.actor {
                        return Err(invalid("Cannot send to yourself"));
                    }
                    direct.insert(s.to_owned());
                } else {
                    policy::require(self.policy.actions.allows("resource.read"))?;
                    let path = self.resolve(&dest)?;
                    if virtual_path(&path) {
                        return Err(invalid("Use an IAM address for actors"));
                    }
                    let node = self.node(&path)?;
                    owners
                        .entry(node.meta["owner"].as_str().unwrap_or_default().to_owned())
                        .or_insert(path.clone());
                    paths.insert(node.id.clone(), path.clone());
                    resources.insert(node.id);
                }
            }
        }
        if resources.is_empty() && direct.is_empty() {
            return Err(invalid("Missing recipients"));
        }
        if self.visiting() {
            let reg = self.app.db()?;
            for actor in &direct {
                self.require_member(&reg, actor)?;
            }
        }
        for a in &direct {
            policy::require(self.policy.users.allows(a))?;
        }
        let data = if let Some(call) = command {
            let actor = direct
                .first()
                .ok_or_else(|| invalid("A command must address an actor"))?;
            actors::validate(&*self.app.db()?, actor, &call)?;
            Some(json!({"command":call}).to_string())
        } else if let Some(result) = result {
            let sql = "SELECT 1 FROM events e JOIN message_data d USING(seq)
                JOIN event_recipients r ON r.event_seq=e.seq
                WHERE e.id=? AND r.actor_id=? AND json_type(d.data,'$.command')='object'";
            if !self
                .db
                .prepare_cached(sql)?
                .exists(params![parent, self.actor])?
            {
                return Err(invalid(
                    "Only the recipient can return a result to a command",
                ));
            }
            Some(json!({"result":result}).to_string())
        } else {
            None
        };
        if data.as_ref().is_some_and(|s| s.len() > 65536) {
            return Err(invalid("Command or result exceeds 64 KiB"));
        }
        self.bytes += data.as_ref().map_or(0, String::len);
        self.bytes += body.as_ref().map_or(0, String::len) + tldr.len();
        if self.bytes > BUDGET {
            return self.fail(
                "Staged data exceeds 8 MiB. Split the operation or transfer the file with ting cp.",
            );
        }
        // Owners hear about messages on their resources without a subscription.
        // Only a live ting member the sender may address qualifies, and only
        // when the owner's own credential can read resources at delivery.
        let owners: Map<String, String> = owners
            .into_iter()
            .filter(|(o, _)| {
                valid(o, "iam-", 5)
                    && *o != self.actor
                    && !direct.contains(o)
                    && self.policy.users.allows(o)
                    && self.app.db().is_ok_and(|reg| self.current_member(&reg, o))
            })
            .collect();
        let who: Set<String> = direct.iter().chain(owners.keys()).cloned().collect();
        let notified = self.audience(&resources, &direct, who)?;
        let mut result = json!({"id":mid,"reference":format!("{}.{mid}",self.ting),"thread_id":thread,"reply_to":reply,"resources":resources});
        result["notified"] = notified;
        self.actions.push(commit::Effect::Send {
            mid,
            once: None,
            data,
            direct,
            owners,
            resources,
            paths,
            tldr,
            body,
            thread,
            reply: parent,
        });
        Ok(result)
    }
}

#[cfg(test)]
fn request(app: &App, req: &Call, ting: &str, _actor: &str, kind: &str) -> Result {
    service::local_execute(app, req, ting, Kind::parse(kind)?)
}

pub(crate) fn execute(
    app: &App,
    caller: &TingCall,
    kind: Kind,
    read_only: bool,
    op: Work<'_>,
) -> Result {
    let mut tree = Tree::admitted(app, caller, read_only)?;
    if let Some(saved) = tree.replay(&tree.db, &op)? {
        tree.db.execute_batch("ROLLBACK")?;
        app.workers.recycle(tree.ting, tree.db);
        return Ok(saved);
    }
    let v = match kind {
        Kind::Exec => return shell::execute_operation(tree, &op),
        Kind::Copy => tree.transfer(op.body)?,
        Kind::Files => tree.file_batch(op.body)?,
        Kind::Subscriptions => tree
            .change(serde_json::from_value(op.body.clone()).map_err(|e| invalid(e.to_string()))?)?,
        Kind::Resources => tree
            .action(serde_json::from_value(op.body.clone()).map_err(|e| invalid(e.to_string()))?)?,
        Kind::Messages => {
            let msg: messages::SendInput =
                serde_json::from_value(op.body.clone()).map_err(|_| invalid("Invalid message"))?;
            if msg.to.is_some() == msg.reply_to.is_some() {
                return Err(invalid("Supply either to or reply_to"));
            }
            let mut v = tree.post_message(msg)?;
            let mut warnings: Vec<String> = tree.warnings.borrow().iter().cloned().collect();
            if !tree.visiting() {
                warnings.extend(sessions::unconnected_warning(app, &tree.ting, &tree.actor)?);
            }
            if !warnings.is_empty() {
                v["warnings"] = json!(warnings);
            }
            v
        }
    };
    if v.to_string().len() > 32 * 1024 * 1024 {
        return Err(invalid("Result too large. Narrow the request"));
    }
    let result = tree.commit(commit::Origin::Request(&op), v);
    app.workers.recycle(tree.ting, tree.db);
    result
}

// Match historical subscription patterns against the path at publication.
pub fn register(db: &Connection) -> Result<()> {
    use rusqlite::functions::FunctionFlags;
    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    db.create_scalar_function("ting_parent", 1, flags, |ctx| {
        Ok(parent(ctx.get_raw(0).as_str()?).to_owned())
    })?;
    db.create_scalar_function("ting_accepts", 2, flags, |ctx| {
        Ok(subscriptions::accepts(
            ctx.get_raw(0).as_str()?,
            ctx.get_raw(1).as_str()?,
        ))
    })?;
    db.create_scalar_function("ting_is_glob", 1, flags, |ctx| {
        Ok(ctx.get_raw(0).as_str()?.contains(ops::META))
    })?;
    // SQLite auxiliary data is discarded when the pattern comes from a
    // column. Reuse compiled globs across event rows on this connection.
    for (function, count) in [("ting_match", 2), ("ting_hook", 3)] {
        let patterns = std::cell::RefCell::new(Map::<String, globset::GlobSet>::new());
        db.create_scalar_function(function, count, flags, move |ctx| {
            let key = ctx.get_raw(0).as_str()?;
            let path = ctx.get_raw(if count == 3 { 2 } else { 1 }).as_str()?;
            if count == 3 {
                if key == ctx.get_raw(1).as_str()? {
                    return Ok(true);
                }
                if below(path, "/.config") && !below(key, "/.config") {
                    return Ok(false);
                }
            }
            if !key.contains(ops::META) {
                return Ok(key == path);
            }
            let mut cache = patterns.borrow_mut();
            if let Some(matcher) = cache.get(key) {
                return Ok(matcher.is_match(path));
            }
            let matcher = ops::pattern(key).map_err(|_| rusqlite::Error::InvalidQuery)?;
            let matched = matcher.is_match(path);
            if cache.len() >= 512 {
                cache.clear()
            }
            cache.insert(key.to_owned(), matcher);
            Ok(matched)
        })?;
    }
    Ok(())
}

pub fn initialize(db: &Connection, creator: Option<&str>) -> Result<()> {
    let owner = creator.unwrap_or("system");
    let root = Node::new(owner, true, now());
    db.execute(
        "INSERT INTO resources VALUES(?, '/', '',0,?,?,?,NULL)",
        params![root.id, root.created, owner, root.meta.to_string()],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests;

/// Run after the registry has stopped new writes to and from the closed actor.
pub(crate) fn release_actor(app: &App, ting: &str, a: &str) -> Result<()> {
    app.workers.run(ting, |db| {
        // An archived ledger is immutable and no longer routes events.
        let live: bool =
            app.db()?
                .query_row("SELECT state='live' FROM tings WHERE id=?", [ting], |r| {
                    r.get(0)
                })?;
        if !live {
            return Ok(());
        }
        let tx = db.transaction()?;
        let before: i64 =
            tx.query_row("SELECT coalesce(max(seq),0) FROM events", [], |r| r.get(0))?;
        let at = now();
        subscriptions::release(&tx, a, at)?;
        workflow::release(&tx, a, at)?;
        automation::release(&tx, a)?;
        let changed: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM events WHERE seq>?)",
            [before],
            |r| r.get(0),
        )?;
        if !changed {
            return Ok(());
        }
        tx.execute(
            "INSERT INTO event_text(rowid,tldr)
             SELECT seq,tldr FROM events WHERE seq>? AND tldr IS NOT NULL ORDER BY seq",
            [before],
        )?;
        let wake = commit::listeners(&tx, before)?;
        tx.commit()?;
        app.automations.wake(app, ting);
        messages::published(app, ting, None, at)?;
        for actor in wake {
            app.waits.wake(&actor)
        }
        app.live.ting(ting);
        Ok(())
    })
}

#[cfg(test)]
mod visitor_tests;
