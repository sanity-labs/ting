use super::*;

pub(super) struct Match<'a> {
    pub rule: &'a Rule,
    pub binding: Option<&'a Binding>,
}
impl<'a> Match<'a> {
    fn workflow_rule(&self) -> &'a Rule {
        self.binding
            .map(|b| &b.rule)
            .filter(|r| r.workflows.is_some())
            .unwrap_or(self.rule)
    }
    pub fn workflows(&self) -> &'a [String] {
        self.workflow_rule()
            .workflows
            .as_deref()
            .unwrap_or_default()
    }
    pub fn addressable(&self) -> bool {
        self.binding
            .and_then(|b| b.addressable)
            .unwrap_or(self.rule.addressable)
    }
}
impl Rules {
    pub fn accepted(&self, r: &Rule) -> String {
        let mut names = vec![];
        let mut patterns = Map::new();
        for b in &r.children {
            let mut label = b.key.clone();
            if let Some(example) = &b.example
                && r.matches(example)
                    .ok()
                    .flatten()
                    .is_some_and(|m| m.key == b.key)
            {
                label += &format!(" (e.g. {example}{})", if b.rule.dir { "/" } else { "" })
            }
            names.push(label);
            for k in &b.captures {
                patterns.insert(k, &self.patterns[k]);
            }
        }
        let mut s = if names.is_empty() {
            "No children allowed".to_owned()
        } else {
            format!("Expected {}", names.join(", "))
        };
        for (k, p) in patterns {
            s += &format!("  {k} = {p}")
        }
        s
    }
    pub fn locate(&self, path: &str) -> std::result::Result<Option<Match<'_>>, Value> {
        let mut current = Match {
            rule: &self.types["root"],
            binding: None,
        };
        let mut at = "/".to_string();
        for part in path.split('/').filter(|v| !v.is_empty()) {
            let next = child(&at, part);
            if next == BASE {
                return Ok(None);
            }
            let rule = current.rule;
            let b = rule
                .matches(part)
                .map_err(|msg| finding("ambiguous", &next, &rule.source, msg))?;
            let Some(b) = b else {
                if next == "/.config" {
                    // The structure directory itself is implicit. Siblings
                    // still need declarations unless the root is open.
                    if path == next || below(path, BASE) || rule.additional {
                        return Ok(None);
                    }
                    return Err(finding(
                        "unexpected",
                        path,
                        ROOT,
                        "Declare .config/ and its children in root.yaml. Only .config/structure/ is implicit.",
                    ));
                } else if rule.additional {
                    return Ok(None);
                }
                let mut f = finding(
                    "unexpected",
                    &next,
                    &rule.source,
                    format!("Unexpected in {at}. {}", self.accepted(rule)),
                );
                f["expected"] = json!(self.accepted(rule));
                f["actual"] = json!(part);
                return Err(f);
            };
            let Some(target) = b.resolve(self) else {
                return Err(finding(
                    "unchecked",
                    &next,
                    &b.rule.source,
                    "Unchecked until the referenced type is fixed",
                ));
            };
            current = Match {
                rule: target,
                binding: Some(b),
            };
            at = next;
        }
        Ok(Some(current))
    }
    pub fn summary(&self, r: &Rule) -> String {
        let format = match r.format.as_deref() {
            Some("markdown") if r.schema.is_some() => "Markdown with YAML frontmatter",
            Some("markdown") => "Markdown",
            Some("json") => "JSON",
            Some("yaml") => "YAML",
            _ if r.dir => "folder",
            _ => "file",
        };
        let mut s = format.to_string();
        if let Some((doc, _)) = r.schema.as_ref().and_then(|k| self.schemas.get(k)) {
            for k in doc["required"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                let p = &doc["properties"][k];
                let expected = if let Some(options) = p["enum"].as_array() {
                    options
                        .iter()
                        .map(|v| {
                            v.as_str()
                                .map(str::to_owned)
                                .unwrap_or_else(|| v.to_string())
                        })
                        .collect::<Vec<_>>()
                        .join(" | ")
                } else {
                    p["type"].as_str().unwrap_or("required").to_owned()
                };
                s += &format!("  {k} {expected}");
            }
        }
        s
    }
    pub fn presence(&self, r: &Rule, path: &str, children: &[String], items: &mut Findings) {
        let mut seen = Set::new();
        for p in children {
            if p != BASE
                && let Ok(Some(b)) = r.matches(name(p))
            {
                seen.insert(&b.key);
            }
        }
        for b in &r.children {
            if b.presence == "allowed" || seen.contains(&b.key) {
                continue;
            }
            let Some(t) = b.resolve(self) else { continue };
            let dest = child(path, b.key.trim_end_matches('/'));
            let mut expected = self.summary(t);
            if !b.captures.is_empty() {
                expected += &format!(". {}", self.accepted(r))
            }
            if !t.purpose.is_empty() {
                expected += &format!(". {}", t.purpose)
            }
            let mut f = finding(
                "missing",
                &dest,
                &b.rule.source,
                format!("Missing {expected}"),
            );
            f["expected"] = json!(expected);
            f["suggestion"] = json!(format!("Create {}", b.key));
            if b.presence == "recommended" {
                f["severity"] = json!("recommended")
            }
            items.push(f)
        }
    }
    fn check_file(&self, r: &Rule, path: &str, text: &str, items: &mut Findings) {
        let parsed = match r.format.as_deref() {
            Some("json") => serde_json::from_str(text).map_err(|e| e.to_string()),
            Some("yaml") => yaml(text),
            Some("markdown") if r.schema.is_some() => {
                let mut lines = text.lines();
                let header = lines.next() == Some("---");
                let mut buf = String::new();
                let mut closed = false;
                for line in lines {
                    if line == "---" {
                        closed = true;
                        break;
                    }
                    buf += line;
                    buf.push('\n');
                }
                if !header || !closed {
                    Err(format!("Expected {} between --- lines", self.summary(r)))
                } else {
                    yaml(&buf)
                }
            }
            _ => return,
        };
        let value = match parsed {
            Ok(v) => v,
            Err(msg) => {
                let mut f = finding("format", path, &r.source, msg);
                f["expected"] = json!(self.summary(r));
                items.push(f);
                return;
            }
        };
        let Some(key) = &r.schema else { return };
        let Some((schema, validator)) = self.schemas.get(key) else {
            items.push(finding(
                "unchecked",
                path,
                &r.source,
                format!("Unchecked until {key} is fixed"),
            ));
            return;
        };
        for e in validator.iter_errors(&value) {
            let mut field = e.instance_path().to_string();
            let key = e
                .absolute_keyword_location()
                .and_then(|uri| uri.as_str().strip_prefix("ting://structure/"))
                .and_then(|s| s.split('#').next())
                .unwrap_or(key);
            let schema = self.documents.get(key).unwrap_or(schema);
            let mut expected = schema
                .pointer(e.schema_path().as_str())
                .cloned()
                .unwrap_or(Value::Null);
            let actual = e.instance().as_ref();
            let safe = !actual.is_object() && !actual.is_array() && actual.to_string().len() <= 128;
            let msg =
                if let jsonschema::error::ValidationErrorKind::Required { property } = e.kind() {
                    let k = property.as_str().unwrap_or_default();
                    field += &format!("/{k}");
                    if let Some((base, _)) = e.schema_path().as_str().rsplit_once('/') {
                        expected = schema
                            .pointer(base)
                            .map(|v| v["properties"][k].clone())
                            .unwrap_or_default();
                    }
                    if expected.is_null() {
                        format!("Missing {field}")
                    } else {
                        format!("Missing {field}  expected {expected}")
                    }
                } else {
                    let detail = if safe {
                        e.to_string()
                    } else {
                        e.masked().to_string()
                    };
                    format!("{field} {detail}")
                };
            let mut f = finding("schema", path, &child(BASE, key), msg.trim());
            f["suggestion"] = json!(format!(
                "Correct {field} to satisfy {key}{}",
                e.schema_path()
            ));
            f["field"] = json!(field);
            f["expected"] = expected;
            if safe {
                f["actual"] = actual.clone()
            }
            items.push(f)
        }
    }
}

// Template samples, previews and stored trees share the same checks. A
// rendered instance is isolated from existing resources at its destination.
pub(super) type Rendered = Map<String, Option<FileData>>;
impl View<'_> {
    pub fn validate(&self, rules: &Rules, full: bool, items: &mut Findings) -> Result<()> {
        let mut paths = Set::new();
        if !full {
            for (p, n) in &self.tree.staged {
                if below(p, BASE) || virtual_path(p) {
                    continue;
                }
                if n.is_some() {
                    paths.insert(p.as_str());
                }
                if n.is_none() || Tree::lookup(self.db, p)?.is_none() {
                    paths.insert(parent(p));
                }
            }
        }
        let mut pending = if full {
            vec!["/".to_string()]
        } else {
            paths.iter().map(|p| p.to_string()).collect()
        };
        let mut skipped = Set::new();
        while let Some(path) = pending.pop() {
            if below(&path, BASE) {
                continue;
            }
            let Some(n) = self.get(&path)? else { continue };
            let matched = match rules.locate(&path) {
                Ok(m) => m,
                Err(mut f) => {
                    if n.dir() || f["path"] != path {
                        f["message"] = json!(format!(
                            "{}. Contents unchecked.",
                            f["message"].as_str().unwrap()
                        ));
                    }
                    if skipped.insert(f["path"].to_string()) {
                        items.push(f)
                    }
                    continue;
                }
            };
            let Some(m) = matched else {
                if path == "/.config" && full {
                    pending.extend(self.children(&path)?)
                }
                continue;
            };
            if m.rule.dir != n.dir() {
                wrong_kind(&path, m.rule, items);
                continue;
            }
            if n.dir() {
                if !full && m.rule.children.iter().all(|b| b.presence == "allowed") {
                    continue;
                }
                let children = self.children(&path)?;
                rules.presence(m.rule, &path, &children, items);
                if full {
                    pending.extend(children)
                }
            } else if m.rule.format.is_some() {
                self.validate_bytes(rules, m.rule, &path, &self.file(&n)?, items)?;
            }
        }
        Ok(())
    }
    fn validate_bytes(
        &self,
        rules: &Rules,
        r: &Rule,
        p: &str,
        file: &FileData,
        items: &mut Findings,
    ) -> Result<()> {
        if r.format.is_none() {
            return Ok(());
        }
        if file.binary {
            items.push(finding(
                "format",
                p,
                &r.source,
                format!("Binary file. Expected {}", rules.summary(r)),
            ));
        } else if r.format.as_deref() != Some("markdown") || r.schema.is_some() {
            if file.size > READ_BUDGET as u64 {
                items.push(finding(
                    "size",
                    p,
                    &r.source,
                    "Structured text exceeds 32 MiB",
                ));
                return Ok(());
            }
            let text =
                String::from_utf8(file.read(&self.tree.blob_dir())?).map_err(|_| unavailable())?;
            rules.check_file(r, p, &text, items);
        }
        Ok(())
    }
    pub fn validate_instance(
        &self,
        rules: &Rules,
        root: &Rule,
        dest: &str,
        rendered: &Rendered,
        items: &mut Findings,
    ) -> Result<()> {
        let mut children: Map<&str, Vec<String>> = Map::new();
        for path in rendered.keys() {
            if path != dest {
                children.entry(parent(path)).or_default().push(path.clone())
            }
        }
        let mut pending = vec![(dest, root)];
        while let Some((p, r)) = pending.pop() {
            if rendered[p].is_none() != r.dir {
                wrong_kind(p, r, items);
                continue;
            }
            if let Some(f) = &rendered[p] {
                self.validate_bytes(rules, r, p, f, items)?;
                continue;
            }
            let entries = children.get(p).map(Vec::as_slice).unwrap_or_default();
            rules.presence(r, p, entries, items);
            for path in entries {
                match r.matches(name(path)) {
                    Ok(Some(b)) => {
                        if let Some(target) = b.resolve(rules) {
                            pending.push((path, target))
                        }
                    }
                    Ok(None) if r.additional => (),
                    Ok(None) => items.push(finding(
                        "unexpected",
                        path,
                        &r.source,
                        format!("Unexpected. {}", rules.accepted(r)),
                    )),
                    Err(e) => items.push(finding("ambiguous", path, &r.source, e)),
                }
            }
        }
        Ok(())
    }
    pub fn check_target(
        &self,
        rules: &Rules,
        path: &str,
        target: Target<'_>,
        items: &mut Findings,
    ) -> Result<()> {
        let allowed = |m: &Match<'_>| match target {
            Target::Message => m.addressable(),
            Target::Workflow(kind) => m.workflows().iter().any(|k| k == kind),
        };
        let matched = rules.locate(path).ok().flatten();
        if matched.as_ref().is_some_and(allowed) {
            return Ok(());
        }
        let mut f = match target {
            Target::Message => finding(
                "address",
                path,
                matched.map_or(ROOT, |m| m.rule.source.as_str()),
                "Cannot receive messages. Requires $addressable: true",
            ),
            Target::Workflow(kind) => {
                let mut f = finding(
                    "workflow",
                    path,
                    matched
                        .as_ref()
                        .map_or(ROOT, |m| m.workflow_rule().source.as_str()),
                    format!("Cannot start {kind} here. Requires $workflows: [{kind}]"),
                );
                f["actual"] = json!(kind);
                f["expected"] = json!(matched.map_or(&[][..], |m| m.workflows()));
                f
            }
        };
        let mut p = path;
        let mut recipient = None;
        while p != "/" {
            p = parent(p);
            if self.get(p)?.is_none_or(|n| n.meta["archived"] == true) {
                recipient = None;
                break;
            }
            if recipient.is_none() && rules.locate(p).ok().flatten().as_ref().is_some_and(allowed) {
                recipient = Some(p);
            }
        }
        if let Some(p) = recipient {
            let p = super::inspect::quote(p);
            f["suggestion"] = json!(match target {
                Target::Message => format!("Send to --to {p}"),
                Target::Workflow(kind) => format!("Allows {kind} at {p}"),
            });
        }
        items.push(f);
        Ok(())
    }
}
fn wrong_kind(path: &str, r: &Rule, items: &mut Findings) {
    items.push(finding(
        "kind",
        path,
        &r.source,
        if r.dir {
            "Expected a folder"
        } else {
            "Expected a file. Folder contents unchecked."
        },
    ))
}
