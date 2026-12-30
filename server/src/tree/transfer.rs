//! Manifest construction and tree operations shared by local and HTTP copies.
use super::*;
use ting_skills::resources::Entry;

#[derive(Default)]
pub(super) struct Snapshot {
    pub entries: Vec<Entry>,
    pub files: Vec<FileData>,
    pub total: u64,
    inline: u64,
}
impl Snapshot {
    fn add(&mut self, path: String, file: Option<FileData>) -> Result<()> {
        if self.entries.len() >= ITEMS {
            return Err(invalid("Copy exceeds 8192 entries. Split the tree."));
        }
        self.entries.push(Entry {
            provenance: None,
            path,
            dir: file.is_none(),
            size: file.as_ref().map(|f| f.size),
            digest: file.as_ref().map(|f| f.digest.clone()),
        });
        if let Some(f) = file {
            if !f.blob() {
                self.inline += f.size;
                if self.inline > BUDGET as u64 {
                    return Err(invalid(
                        "Copy exceeds 8 MiB of inline text. Split the tree.",
                    ));
                }
            }
            self.total = self
                .total
                .checked_add(f.size)
                .ok_or_else(|| invalid("Transfer size overflow"))?;
            self.files.push(f);
        }
        Ok(())
    }
}
pub(super) fn version(v: &Value) -> Result<Option<i64>> {
    v.get("at")
        .filter(|a| !a.is_null())
        .map(|a| {
            a.as_i64()
                .ok_or_else(|| invalid("Expected integer version"))
        })
        .transpose()
}
impl Tree {
    pub(super) fn export(&mut self, p: &str, recursive: bool, at: Option<i64>) -> Result<Snapshot> {
        if virtual_path(p) {
            return Err(invalid("Virtual transfer path"));
        }
        let mut out = Snapshot::default();
        let relative = |path: &str| path[p.len()..].trim_start_matches('/').to_string();
        if let Some(at) = at {
            self.check_version(at)?;
            let dir = p == "/" || self.at_path(p, at)?.2;
            if dir && !recursive {
                return Err(invalid("Use -r for directories"));
            }
            if p == "/" {
                out.add(String::new(), None)?;
            }
            let mut stmt=self.db.prepare("SELECT resource,path,directory FROM changes c WHERE commit_seq<=?1
             AND (path=?2 OR substr(path,1,length(?3))=?3)
             AND commit_seq=(SELECT max(commit_seq) FROM changes WHERE resource=c.resource AND commit_seq<=?1)
             ORDER BY path LIMIT 8193")?;
            let mut rows = stmt.query(params![at, p, child(p, "")])?;
            while let Some(r) = rows.next()? {
                let path: String = r.get(1)?;
                let id: String = r.get(0)?;
                let f = if r.get(2)? {
                    None
                } else {
                    Some(self.version(&id, self.content_revision(&id, at)?)?)
                };
                out.add(relative(&path), f)?;
            }
        } else {
            if self.node(p)?.dir() && !recursive {
                return Err(invalid("Use -r for directories"));
            }
            let mut nodes = Vec::new();
            self.walk(p, &mut nodes)?;
            for (path, n) in nodes {
                let file = if n.dir() { None } else { Some(self.file(&n)?) };
                out.add(relative(&path), file)?;
            }
        }
        Ok(out)
    }
    pub(super) fn dest(&mut self, dest: &str, base: &str) -> Result<String> {
        let mut dst = clean(dest)?;
        if base.contains('/') || matches!(base, "." | "..") {
            return Err(invalid("Invalid source filename"));
        }
        if self.get(&dst)?.is_some_and(|n| n.dir()) {
            if base.is_empty() {
                return Err(invalid("Specify a destination filename"));
            }
            dst = clean(&child(&dst, base))?;
        }
        if virtual_path(&dst) {
            return Err(invalid("Virtual transfer path"));
        }
        Ok(dst)
    }
    // With `parents`, an upload creates missing parent folders like mkdir -p.
    // Rules still apply, because each folder is staged like any other write.
    // An existing file in the way is left for the import to reject.
    pub(super) fn upload(
        &mut self,
        p: &str,
        entries: &[Entry],
        files: Option<&[FileData]>,
        parents: bool,
    ) -> Result<()> {
        if p != "/" && !virtual_path(p) && self.get(parent(p))?.is_none() {
            if !parents {
                let up = parent(p);
                return Err(Error(
                    404,
                    "not_found",
                    format!(
                        "Parent folder {up} not found or inaccessible. Create it first (ting exec 'mkdir -p {up}'), or add --parents to ting cp."
                    ),
                ));
            }
            self.mkdir(parent(p), true)?;
        }
        self.import(p, entries, files)
    }
    // A dry run resolves the same paths before any network bytes arrive.
    pub(super) fn import(
        &mut self,
        p: &str,
        entries: &[Entry],
        files: Option<&[FileData]>,
    ) -> Result<()> {
        if entries.is_empty() || entries.len() > ITEMS || !entries[0].path.is_empty() {
            return Err(invalid("Expected one copy root and at most 8192 entries"));
        }
        let mut dirs = Set::new();
        let mut seen = Set::new();
        let mut i = 0;
        for entry in entries {
            let target = if entry.path.is_empty() {
                p.to_string()
            } else {
                child(p, &entry.path)
            };
            if !seen.insert(target.clone())
                || clean(&target)? != target
                || virtual_path(&target)
                || (target != p && !dirs.contains(parent(&target)))
            {
                return Err(invalid(
                    "Expected unique paths under the copy root, parents first",
                ));
            }
            if entry.dir {
                if entry.size.is_some() {
                    return Err(invalid("Directory has a byte length"));
                }
                // Folders inside the copied tree are created. A missing
                // destination ancestor is not, unless `parents` made it above.
                if !self.get(&target)?.is_some_and(|n| n.dir()) {
                    self.mkdir(&target, false)?;
                }
                dirs.insert(target);
            } else {
                if entry.size.is_none() && entries.len() != 1 {
                    return Err(invalid("Missing file length"));
                }
                let f = match files {
                    Some(files) => files
                        .get(i)
                        .ok_or_else(|| invalid("Incomplete upload"))?
                        .clone(),
                    None => FileData::new(&[]),
                };
                self.install_file(&target, f)?;
                if let Some(doc) = &entry.provenance {
                    self.note_provenance(&target, doc)?;
                }
                i += 1;
            }
        }
        Ok(())
    }
    // An upload records where it came from in the same commit as its content.
    // The server fills in the uploader and the content digest, so neither can be
    // claimed by the client.
    fn note_provenance(&mut self, p: &str, doc: &Value) -> Result<()> {
        let mut doc = doc
            .as_object()
            .cloned()
            .ok_or_else(|| invalid("Provenance must be an object"))?;
        doc.retain(|k, _| matches!(k.as_str(), "host" | "git"));
        let mut n = self.node(p)?;
        doc.insert("by".into(), json!(self.actor));
        doc.insert("digest".into(), json!(n.file.as_ref().map(|f| &f.digest)));
        let text = Value::Object(doc).to_string();
        if text.len() > 4096 {
            return Err(invalid("Provenance exceeds 4 KiB"));
        }
        n.meta["fields"]["provenance"] = json!(text);
        self.stage(p, Some(n))
    }
    pub(super) fn copy(&mut self, src: &str, dst: &str, recursive: bool) -> Result<()> {
        if below(dst, src) {
            return Err(invalid("Cannot copy resource into itself"));
        }
        if !recursive {
            let n = self.node(src)?;
            let f = self.file(&n)?;
            if f.blob()
                && let Some(bytes) = &f.data
            {
                return self.put(dst, bytes);
            }
            return self.install_file(dst, f);
        }
        self.copy_at(src, dst, true, None)
    }
    fn copy_at(&mut self, src: &str, dst: &str, recursive: bool, at: Option<i64>) -> Result<()> {
        if below(dst, src) {
            return Err(invalid("Cannot copy resource into itself"));
        }
        let batch = self.export(src, recursive, at)?;
        self.import(dst, &batch.entries, Some(&batch.files))
    }
    pub(super) fn transfer(&mut self, v: &Value) -> Result {
        let src = clean(
            v["source"]
                .as_str()
                .ok_or_else(|| invalid("Expected source"))?,
        )?;
        let dst = self.dest(
            v["dest"]
                .as_str()
                .ok_or_else(|| invalid("Expected destination"))?,
            name(&src),
        )?;
        self.copy_at(&src, &dst, v["recursive"] == true, version(v)?)?;
        Ok(json!({"reference":format!("{}:{dst}",self.ting)}))
    }
}
