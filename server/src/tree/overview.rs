//! Read the visible directory map without loading file bodies or walking the entire ting.
use super::*;
use std::collections::VecDeque;

const DIRECTORIES: usize = 40;
const DEPTH: usize = 3;
const ENTRIES: usize = 16_384;

impl Tree {
    pub(super) fn overview(&mut self) -> Result {
        policy::require(self.policy.actions.allows("resource.read"))?;
        let mut out = crate::catalog::metadata(&*self.app.db()?, &self.ting)?;
        out.as_object_mut().unwrap().remove("id");
        out["ting"] = json!(self.ting);
        out["current"] = json!(self.base);
        let mut truncated = false;
        out["rules"] = self.overview_rules(&mut truncated)?;
        out["commands"] = self.overview_commands(&mut truncated)?;
        out["directories"] = self.overview_directories(&mut truncated)?;
        out["truncated"] = json!(truncated);
        Ok(out)
    }

    fn overview_commands(&mut self, truncated: &mut bool) -> Result {
        let dir = shell::COMMAND_DIR;
        let mut commands = Vec::new();
        if self.get(dir)?.is_some_and(|n| n.dir()) {
            for path in self.children(dir)? {
                if commands.len() == 4 {
                    *truncated = true;
                    break;
                }
                let node = self.node(&path)?;
                let Some(file) = node.file else { continue };
                if file.binary || file.size > FILE as u64 {
                    *truncated = true;
                    continue;
                }
                let command = name(&path);
                let doc = self.scripts(Some(command.to_owned()))?;
                let usage: Vec<_> = doc["description"]
                    .as_str()
                    .unwrap_or_default()
                    .lines()
                    .filter(|s| {
                        s.strip_prefix(command)
                            .is_some_and(|rest| rest.starts_with(' ') && !rest.starts_with(" - "))
                    })
                    .take(3)
                    .collect();
                commands.push(json!({"command":command,"summary":doc["summary"],"usage":usage}));
            }
        }
        Ok(Value::Array(commands))
    }

    fn overview_directories(&mut self, truncated: &mut bool) -> Result {
        let mut pending = VecDeque::from([("/".to_owned(), 0)]);
        let mut remaining = ENTRIES;
        let mut result = vec![];
        let mut query = self.db.prepare_cached(
            "SELECT path,content_rev IS NULL,updated FROM resources WHERE parent=? LIMIT ?",
        )?;
        while let Some((path, depth)) = pending.pop_front() {
            // Register each directory just like ls, including in a writable Bashkit script.
            self.dirs.insert(path.clone());
            let mut entries = Map::new();
            let mut rows = query.query(params![path, remaining + 1])?;
            let mut partial = false;
            while let Some(row) = rows.next()? {
                if remaining == 0 {
                    partial = true;
                    *truncated = true;
                    break;
                }
                remaining -= 1;
                entries.insert(
                    row.get::<_, String>(0)?,
                    (row.get::<_, bool>(1)?, row.get::<_, i64>(2)?),
                );
            }
            for (p, n) in &self.staged {
                if parent(p) == path && p != &path {
                    if let Some(n) = n {
                        entries.insert(p.clone(), (n.dir(), n.updated));
                    } else {
                        entries.remove(p);
                    }
                }
            }
            let mut files = vec![];
            let mut omitted = 0;
            for (p, (dir, updated)) in entries {
                if name(&p).starts_with('.') || virtual_path(&p) {
                    continue;
                }
                if !dir {
                    files.push((std::cmp::Reverse(updated), p));
                } else if depth < DEPTH
                    && result.len() + pending.len() + 1 < DIRECTORIES
                    && remaining > 0
                {
                    pending.push_back((p, depth + 1));
                } else {
                    omitted += 1;
                    *truncated = true;
                }
            }
            files.sort_unstable();
            let latest: Vec<_> = files.iter().take(3).map(|(_, p)| name(p)).collect();
            result.push(json!({"path":path,"files":files.len(),"latest":latest,
                "omitted_folders":omitted,"partial":partial}));
        }
        Ok(Value::Array(result))
    }
}
