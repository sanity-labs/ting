//! A structure is read from the same snapshot (or writer) as the resources
//! it describes. No separate publication step or mutable schema registry.
use super::*;
use regex::Regex;
use ting_skills::structure::Query;
mod inspect;
mod rules;
mod templates;
mod validate;
use rules::{Binding, Rule, Rules};
use templates::Template;

const BASE: &str = "/.config/structure";
const ROOT: &str = "/.config/structure/root.yaml";
const TEMPLATES: &str = "/.config/structure/templates";

type Findings = Vec<Value>;
fn finding(code: &str, path: &str, source: &str, message: impl Into<String>) -> Value {
    json!({"code":code,"severity":"error","path":path,"source":source,"message":message.into()})
}
fn blocking(items: &Findings) -> bool {
    items.iter().any(|v| v["severity"] == "error")
}
fn rejection(items: Findings) -> Error {
    Error(
        422,
        "structure",
        json!({"error":"structure","committed":false,"findings":items}).to_string(),
    )
}
fn problem(path: &str, msg: impl Into<String>) -> Error {
    rejection(vec![finding("structure", path, ROOT, msg)])
}
fn segment(s: &str) -> bool {
    !matches!(s, "" | "." | "..")
        && s.len() <= 255
        && !s.contains('/')
        && !s.chars().any(char::is_control)
}
fn yaml(data: &str) -> std::result::Result<Value, String> {
    let value: serde_norway::Value = serde_norway::from_str(data).map_err(|e| e.to_string())?;
    serde_json::to_value(value).map_err(|e| e.to_string())
}

// Fingerprint the ordered definition paths and immutable content digests.
// A rolled-back migration can never poison the cache for the next commit.
type Revisions = Map<String, (blake3::Hash, Arc<Rules>)>;
#[derive(Clone, Default)]
pub(crate) struct Cache(Arc<Mutex<Revisions>>);

struct View<'a> {
    tree: &'a Tree,
    db: &'a Connection,
}
impl View<'_> {
    fn get(&self, path: &str) -> Result<Option<Node>> {
        match self.tree.staged.get(path) {
            Some(n) => Ok(n.clone()),
            None => Tree::lookup(self.db, path),
        }
    }
    fn children(&self, path: &str) -> Result<Vec<String>> {
        let mut entries: Set<_> =
            strings(self.db, "SELECT path FROM resources WHERE parent=?", [path])?
                .into_iter()
                .collect();
        let prefix = child(path, "");
        for (p, n) in self
            .tree
            .staged
            .range(prefix.clone()..)
            .take_while(|(p, _)| p.starts_with(&prefix))
        {
            if parent(p) == path && p != path && !virtual_path(p) {
                if n.is_some() {
                    entries.insert(p.clone());
                } else {
                    entries.remove(p);
                }
            }
        }
        Ok(entries.into_iter().collect())
    }
    fn files(&self, dir: &str, definitions: bool) -> Result<Map<String, Node>> {
        let mut files = Map::new();
        let mut q=self.db.prepare_cached(
            "SELECT r.id,r.revision,updated,meta,content_rev,v.size,v.digest,v.binary,path,r.created
             FROM resources r LEFT JOIN versions v ON v.id=r.id AND v.revision=r.content_rev
             WHERE path >= ?1 AND path < ?2 AND (NOT ?3 OR path NOT GLOB '/.config/structure/templates/*') LIMIT 8193")?;
        let mut rows = q.query(params![format!("{dir}/"), format!("{dir}0"), definitions])?;
        while let Some(row) = rows.next()? {
            files.insert(row.get(8)?, Node::row(row)?);
            if files.len() > ITEMS {
                return Err(problem(dir, "More than 8192 structure entries"));
            }
        }
        for (p, n) in &self.tree.staged {
            if p != dir && below(p, dir) && !(definitions && below(p, TEMPLATES)) {
                if let Some(n) = n {
                    files.insert(p.clone(), n.clone());
                } else {
                    files.remove(p);
                }
            }
        }
        if files.len() > ITEMS {
            return Err(problem(dir, "More than 8192 structure entries"));
        }
        Ok(files)
    }
    fn file(&self, n: &Node) -> Result<FileData> {
        Tree::file_at(self.db, n)
    }
    fn text(&self, p: &str, n: &Node) -> Result<String> {
        let file = self.file(n)?;
        if file.size > READ_BUDGET as u64 || file.binary {
            return Err(invalid(format!("{p} needs UTF-8 text up to 32 MiB")));
        }
        String::from_utf8(file.read(&self.tree.blob_dir())?).map_err(|_| invalid("Expected UTF-8"))
    }
    fn rules(&self, items: &mut Findings) -> Result<Option<Arc<Rules>>> {
        if self.get(ROOT)?.is_none() {
            return Ok(None);
        }
        let files = self.files(BASE, true)?;
        let mut hash = blake3::Hasher::new();
        for (p, n) in &files {
            hash.update(p.as_bytes()).update(&[0]);
            if let Some(f) = &n.file {
                hash.update(f.digest.as_bytes());
            }
            hash.update(&[0]);
        }
        let key = hash.finalize();
        let cache = &self.tree.app.structures.0;
        if let Some((k, rules)) = cache
            .lock()
            .map_err(|_| unavailable())?
            .get(&self.tree.ting)
            && key == *k
        {
            return Ok(Some(rules.clone()));
        }
        let rules = Arc::new(Rules::compile(self, files, items)?);
        if !blocking(items) {
            let mut guard = cache.lock().map_err(|_| unavailable())?;
            if guard.len() >= 32 {
                guard.clear()
            }
            guard.insert(self.tree.ting.clone(), (key, rules.clone()));
        }
        Ok(Some(rules))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Target<'a> {
    Message,
    Workflow(&'a str),
}

impl Tree {
    // Called under BEGIN IMMEDIATE, after conflict detection and before
    // publishing any resource, message, version or idempotency receipt.
    pub(super) fn enforce_structure(&self, tx: &Connection, out: &mut Value) -> Result<()> {
        let mut targets = Set::new();
        for op in &self.actions {
            match op {
                commit::Effect::Send { resources, .. } => {
                    targets.extend(resources.iter().map(|id| (id.as_str(), Target::Message)));
                }
                commit::Effect::Workflow(record) => {
                    if let Some((id, kind)) = record.start_target() {
                        targets.insert((id, Target::Workflow(kind)));
                    }
                }
                _ => (),
            }
        }
        if targets.is_empty() && self.staged.is_empty() {
            return Ok(());
        }
        let view = View { tree: self, db: tx };
        let mut items = vec![];
        let Some(rules) = view.rules(&mut items)? else {
            return Ok(());
        };
        let full = self
            .staged
            .keys()
            .any(|p| below(p, BASE) && !below(p, TEMPLATES));
        if full || self.staged.keys().any(|p| below(p, TEMPLATES)) {
            view.templates(&rules, &mut items, !full)?;
        }
        if rules.types.contains_key("root") {
            view.validate(&rules, full, &mut items)?;
            for (id, target) in targets {
                let path = if let Some((p, _)) = self
                    .staged
                    .iter()
                    .find(|(_, n)| n.as_ref().is_some_and(|n| n.id == id))
                {
                    p.clone()
                } else {
                    let p = Self::live(tx, id)?;
                    if self.staged.contains_key(&p) {
                        return Err(conflict("A staged target disappeared"));
                    }
                    p
                };
                if !below(&path, "/.config") {
                    view.check_target(&rules, &path, target, &mut items)?;
                }
            }
        }
        if blocking(&items) {
            return Err(rejection(items));
        }
        if !items.is_empty() {
            out["findings"] = json!(items);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
