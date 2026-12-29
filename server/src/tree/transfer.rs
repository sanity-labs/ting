use super::*;
use serde::{Deserialize, Serialize};
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    path: String,
    content: Option<String>,
}
impl Tree {
    fn export(&mut self, p: &str, recursive: bool) -> Result<Vec<Entry>> {
        if self.node(p)?.dir() && !recursive {
            return Err(invalid("Use -r for directories"));
        }
        let mut nodes = vec![];
        self.walk(p, &mut nodes)?;
        let mut size = 0;
        nodes
            .into_iter()
            .map(|(path, n)| {
                size += n.size.unwrap_or(0) + path.len();
                if size > BUDGET {
                    return Err(invalid("Transfer exceeds 8 MiB"));
                }
                let content = if n.dir() {
                    None
                } else {
                    Some(text(&path, &self.content(&n)?)?.into())
                };
                Ok(Entry {
                    path: path[p.len()..].trim_start_matches('/').into(),
                    content,
                })
            })
            .collect()
    }
    fn import(&mut self, p: &str, files: Vec<Entry>) -> Result<()> {
        if files.is_empty() || files.len() > ITEMS || !files[0].path.is_empty() {
            return Err(invalid("Invalid transfer root"));
        }
        let mut seen = Set::new();
        for Entry { path, content } in files {
            let target = if path.is_empty() {
                p.into()
            } else {
                child(p, &path)
            };
            if !seen.insert(target.clone())
                || clean(&target)? != target
                || !below(&target, p)
                || virtual_path(&target)
            {
                return Err(invalid("Invalid transfer path"));
            }
            if let Some(content) = content {
                text(&target, content.as_bytes())?;
                self.put(&target, content.as_bytes())?
            } else {
                self.mkdir(&target, true)?
            }
        }
        Ok(())
    }
    pub(super) fn copy(&mut self, src: &str, dst: &str, recursive: bool) -> Result<()> {
        if below(dst, src) {
            return Err(invalid("Cannot copy resource into itself"));
        }
        if !recursive {
            let n = self.node(src)?;
            let bytes = self.content(&n)?;
            return self.put(dst, &bytes);
        }
        let list = self.export(src, true)?;
        self.import(dst, list)
    }
    pub(super) fn transfer(&mut self, v: &Value) -> Result {
        let src = v["source"].as_str().map(clean).transpose()?;
        let recursive = v["recursive"] == true;
        let Some(dest) = v["dest"].as_str() else {
            let p = src.ok_or_else(|| invalid("Expected source"))?;
            if virtual_path(&p) {
                return Err(invalid("Virtual transfer path"));
            }
            return Ok(json!({"entries":self.export(&p,recursive)?,"name":name(&p)}));
        };
        let mut dst = clean(dest)?;
        let base = src
            .as_deref()
            .map(name)
            .or(v["name"].as_str())
            .unwrap_or("");
        if base.is_empty() || base.contains('/') || matches!(base, "." | "..") {
            return Err(invalid("Expected a source filename"));
        }
        if self.get(&dst)?.is_some_and(|n| n.dir()) {
            dst = clean(&child(&dst, base))?
        }
        if virtual_path(&dst) {
            return Err(invalid("Virtual transfer path"));
        }
        if let Some(src) = src {
            if virtual_path(&src) {
                return Err(invalid("Virtual transfer path"));
            }
            self.copy(&src, &dst, recursive)?
        } else {
            let entries = serde_json::from_value(v["entries"].clone())
                .map_err(|_| invalid("Expected transfer entries"))?;
            self.import(&dst, entries)?
        }
        Ok(json!({"reference":format!("{}:{dst}",self.space)}))
    }
}
