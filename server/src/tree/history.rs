//! Historical queries use committed transitions in the reader's snapshot.
//! Looking up today's occupant would lose deletions, swaps and reused paths.
use super::*;
use nuum_skills::resources::{History, Range};
use std::time::Instant;

struct Change {
    id: String,
    revision: i64,
    directory: bool,
    before: Option<String>,
    after: Option<String>,
    // A resource can pass through the glob without remaining there.
    matched: String,
}

impl Change {
    fn path(&self) -> &str {
        self.after
            .as_deref()
            .or(self.before.as_deref())
            .unwrap_or(&self.matched)
    }
    fn summary(&self) -> Value {
        let kind = match (&self.before, &self.after) {
            (None, Some(_)) => "A",
            (Some(_), None) => "D",
            (Some(a), Some(b)) if a != b => "R",
            (Some(_), Some(_)) => "M",
            (None, None) => "T",
        };
        json!({"change":kind,"id":self.id,"revision":self.revision,
            "kind":if self.directory {"folder"} else {"file"},
            "path":self.path(),"from":self.before.as_ref().filter(|_|kind=="R"),
            "matched":self.matched})
    }
}

impl Tree {
    pub(super) fn review(&mut self, query: History) -> Result {
        match query {
            History::Current { space } => {
                if space.is_some_and(|s| s != self.space) {
                    return Err(invalid("Expected the current space"));
                }
                self.scopes.insert("/".into());
                Ok(json!({"space":self.space,"current":self.base}))
            }
            History::Show { target, at } => self.show_at(&target, at),
            History::Changed(range) => self.range(range, false),
            History::Diff(range) => self.range(range, true),
        }
    }
    pub(super) fn check_version(&self, at: i64) -> Result<()> {
        if !(0..=self.base).contains(&at) {
            return Err(invalid(format!(
                "Expected a space version from 0 through {}",
                self.base
            )));
        }
        Ok(())
    }
    pub(super) fn content_revision(&self, id: &str, at: i64) -> Result<i64> {
        Ok(self.db.prepare_cached(
            "SELECT revision FROM versions WHERE id=? AND revision<=? ORDER BY revision DESC LIMIT 1"
        )?.query_row(params![id,at],|r|r.get(0))?)
    }
    pub(super) fn at_path(&self, target: &str, at: i64) -> Result<(String, String, bool)> {
        self.check_version(at)?;
        let target = self.local(target)?;
        let (id, expected) = if target.starts_with('/') {
            let path = clean(target)?;
            let id: String = self.db.query_row(
                "SELECT resource FROM changes WHERE path=? AND commit_seq<=? ORDER BY commit_seq DESC LIMIT 1",
                params![path,at],|r| r.get(0))?;
            (id, Some(path))
        } else if valid(target, "res-", 8) {
            (target.into(), None)
        } else {
            return Err(invalid("Expected an absolute path or resource ID"));
        };
        // Its last binding at that path may have been followed by a move or deletion.
        let (path, dir): (Option<String>, bool) = self.db.query_row(
            "SELECT path,directory FROM changes WHERE resource=? AND commit_seq<=?
             ORDER BY commit_seq DESC LIMIT 1",
            params![id, at],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let path = path
            .filter(|p| expected.as_ref().is_none_or(|e| p == e))
            .ok_or_else(missing)?;
        Ok((id, path, dir))
    }
    fn show_at(&self, target: &str, at: i64) -> Result {
        let (id, path, dir) = self.at_path(target, at)?;
        if dir {
            return Err(invalid("Expected a file"));
        }
        let revision = self.content_revision(&id, at)?;
        let mut result = self.version_value(&id, revision)?;
        result["path"] = json!(path);
        result["at"] = json!(at);
        Ok(result)
    }

    fn range(&mut self, range: Range, diff: bool) -> Result {
        let since = range.since;
        let until = range.until.unwrap_or(self.base);
        self.check_version(until)?;
        if since < 0 || since > until {
            return Err(invalid("Expected 0 <= since <= until"));
        }
        let glob = clean(self.local(&range.glob)?)?;
        let matcher = ops::pattern(&glob)?;
        if range.until.is_none() {
            // An open-ended read followed by writes depends on this scope.
            let scope = glob
                .find(ops::META)
                .map_or(glob.as_str(), |i| parent(&glob[..i]));
            self.scopes.insert(scope.into());
        }
        let changes = self.changes(&matcher, since, until)?;
        let mut result = json!({"space":self.space,"since":since,"until":until});
        if diff {
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut output = String::new();
            for change in changes {
                if change.directory {
                    continue;
                }
                let before = change.before.as_deref().filter(|p| matcher.is_match(p));
                let after = change.after.as_deref().filter(|p| matcher.is_match(p));
                let old = before
                    .map(|_| self.content_revision(&change.id, since))
                    .transpose()?;
                let new = after
                    .map(|_| self.content_revision(&change.id, until))
                    .transpose()?;
                if old == new && before == after {
                    continue;
                }
                let read = |rev: Option<i64>| rev.map(|r| self.version(&change.id, r)).transpose();
                let (left, right) = if old == new {
                    (None, None)
                } else {
                    (read(old)?, read(new)?)
                };
                let a = left.as_ref().and_then(FileData::inline).unwrap_or_default();
                let b = right
                    .as_ref()
                    .and_then(FileData::inline)
                    .unwrap_or_default();
                self.reads += a.len() + b.len();
                if self.reads > BUDGET * 4 || Instant::now() >= deadline {
                    return Err(invalid(
                        "Diff exceeds execution limit. Narrow the glob or version range",
                    ));
                }
                if [left.as_ref(), right.as_ref()]
                    .into_iter()
                    .flatten()
                    .any(FileData::blob)
                {
                    let label = |f: Option<&FileData>| {
                        f.map(|v| format!("{} ({} bytes)", v.kind(), v.size))
                            .unwrap_or_else(|| "absent".into())
                    };
                    output.push_str(&format!(
                        "diff --nuum {} {}\nBlob changed: {} → {}\n",
                        before.unwrap_or("/dev/null"),
                        after.unwrap_or("/dev/null"),
                        label(left.as_ref()),
                        label(right.as_ref())
                    ));
                } else {
                    append_diff(&mut output, before, after, a, b, deadline);
                }

                if output.len() > BUDGET {
                    return Err(invalid(
                        "Diff exceeds 8 MiB. Narrow the glob or version range",
                    ));
                }
            }
            result["diff"] = Value::String(output);
        } else {
            result["items"] = Value::Array(changes.iter().map(Change::summary).collect());
        }
        Ok(result)
    }

    fn changes(&self, matcher: &globset::GlobSet, since: i64, until: i64) -> Result<Vec<Change>> {
        // Scan only this commit interval. Resolve the outermost transitions
        // by ID even if other edits in the interval occurred outside the glob.
        let mut q = self.db.prepare(
            "SELECT resource,old_path,path FROM changes WHERE commit_seq>? AND commit_seq<=?
             ORDER BY commit_seq",
        )?;
        let mut touched = Map::new();
        let mut rows = q.query(params![since, until])?;
        while let Some(row) = rows.next()? {
            for col in [2, 1] {
                if let Ok(path) = row.get_ref(col)?.as_str()
                    && matcher.is_match(path)
                {
                    let id: String = row.get(0)?;
                    touched.insert(id, path.to_owned());
                    if touched.len() > ITEMS {
                        return Err(invalid(
                            "Too many resources. Narrow the glob or version range",
                        ));
                    }
                    break;
                }
            }
        }
        let mut endpoints = self.db.prepare(
            "SELECT commit_seq,directory,path,
               (SELECT old_path FROM changes WHERE resource=?1 AND commit_seq>?2 ORDER BY commit_seq LIMIT 1)
             FROM changes WHERE resource=?1 AND commit_seq<=?3 ORDER BY commit_seq DESC LIMIT 1")?;
        let mut changes = Vec::with_capacity(touched.len());
        for (id, matched) in touched {
            let (revision, directory, after, before) = endpoints
                .query_row(params![id, since, until], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })?;
            changes.push(Change {
                id,
                revision,
                directory,
                before,
                after,
                matched,
            });
        }
        changes.sort_by(|a, b| a.path().cmp(b.path()).then(a.after.cmp(&b.after)));
        Ok(changes)
    }
}

// Unified hunks alone cannot represent a pure rename or an empty file.
fn append_diff(
    out: &mut String,
    before: Option<&str>,
    after: Option<&str>,
    old: &str,
    new: &str,
    deadline: Instant,
) {
    if old == new && before == after {
        return;
    }
    let Some(a) = before.or(after) else { return };
    let b = after.unwrap_or(a);
    out.push_str(&format!("diff --git a{a} b{b}\n"));
    match (before, after) {
        (None, _) => out.push_str("new file mode 100644\n"),
        (_, None) => out.push_str("deleted file mode 100644\n"),
        (Some(a), Some(b)) if a != b => {
            out.push_str(&format!("rename from {}\nrename to {}\n", &a[1..], &b[1..]))
        }
        _ => {}
    }
    if old != new {
        let a = before.map_or_else(|| "/dev/null".into(), |p| format!("a{p}"));
        let b = after.map_or_else(|| "/dev/null".into(), |p| format!("b{p}"));
        let diff = similar::TextDiff::configure()
            .deadline(deadline)
            .diff_lines(old, new);
        out.push_str(&diff.unified_diff().header(&a, &b).to_string());
    }
}
