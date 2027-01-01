use super::*;
use validate::Match;

#[derive(Default)]
struct Locations {
    bindings: Map<String, Vec<String>>,
    examples: Map<String, Vec<String>>,
}
impl Rules {
    fn locations(&self) -> Result<Locations> {
        let mut out = Locations::default();
        let mut pending = vec![(
            &self.types["root"],
            "/".to_owned(),
            Some("/".to_owned()),
            Set::from(["root"]),
        )];
        let mut count = 0;
        while let Some((r, path, example, ancestors)) = pending.pop() {
            for b in &r.children {
                count += 1;
                if count > ITEMS {
                    return Err(problem(BASE, "Too many type bindings to list"));
                }
                let Some(t) = b.resolve(self) else { continue };
                let dest = child(&path, &b.key);
                let sample = example.as_ref().and_then(|p| {
                    let s = if b.captures.is_empty() {
                        b.key.trim_end_matches('/')
                    } else {
                        b.example.as_deref()?
                    };
                    (r.matches(s).ok().flatten()?.key == b.key).then(|| child(p, s))
                });
                let mut stack = ancestors.clone();
                if let Some(name) = &b.reference {
                    let recursive = !stack.insert(name);
                    out.bindings
                        .entry(name.clone())
                        .or_default()
                        .push(if recursive {
                            format!("{dest}… (recursive)")
                        } else {
                            dest.clone()
                        });
                    if let Some(p) = &sample {
                        out.examples
                            .entry(name.clone())
                            .or_default()
                            .push(p.clone());
                    }
                    if recursive {
                        continue;
                    }
                }
                pending.push((t, dest, sample, stack));
            }
        }
        Ok(out)
    }
    fn describe(&self, m: Match<'_>) -> Value {
        let r = m.rule;
        let b = m.binding;
        let purpose = b
            .map(|v| v.rule.purpose.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(&r.purpose);
        let usage = b
            .map(|v| v.rule.usage.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(&r.usage);
        let mut out = json!({"kind":if r.dir{"folder"}else{"file"},"purpose":purpose,"usage":usage,"addressable":m.addressable(),"workflows":m.workflows(),
            "source":r.source,"format":r.format,"summary":self.summary(r),"additional":r.additional,"schema":r.schema.as_ref().map(|k|child(BASE,k))});
        if let Some(b) = b {
            let patterns: Map<_, _> = b.captures.iter().map(|k| (k, &self.patterns[k])).collect();
            out["patterns"] = json!(patterns);
            out["matched"] = json!(b.key);
            out["presence"] = json!(b.presence);
            out["declaration"] = json!(b.rule.source);
            out["type"] = json!(b.reference);
        }
        out
    }
    fn detail(&self, m: Match<'_>, schema: bool) -> Result {
        let r = m.rule;
        if schema {
            let (doc, _) = r
                .schema
                .as_ref()
                .and_then(|k| self.schemas.get(k))
                .ok_or_else(|| problem(&r.source, "No JSON Schema declared"))?;
            return Ok(json!({"structure":"schema","document":doc}));
        }
        let mut out = self.describe(m);
        out["structure"] = json!("detail");
        out["children"] = json!(
            r.children
                .iter()
                .filter_map(|b| Some(self.describe(Match {
                    rule: b.resolve(self)?,
                    binding: Some(b)
                })))
                .collect::<Vec<_>>()
        );
        Ok(out)
    }
}
fn summaries(templates: &Map<String, Template>, ty: &str) -> Vec<Value> {
    templates
        .iter()
        .filter_map(|(k, t)| {
            let (group, name) = k.split_once('/')?;
            (group == ty)
                .then(|| json!({"name":name,"description":t.description,"default":t.default}))
        })
        .collect()
}
pub(super) fn quote(s: &str) -> String {
    if s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b))
    {
        s.into()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}
impl Tree {
    fn creation_parents(
        &mut self,
        rules: &Rules,
        dest: &str,
        findings: &mut Findings,
    ) -> Result<Vec<Value>> {
        if self.get(dest)?.is_some() {
            return Err(problem(dest, "Destination already exists"));
        }
        let mut paths = vec![];
        let mut ancestor = parent(dest);
        let mut descendant = dest;
        while self.get(ancestor)?.is_none() {
            if let Ok(Some(parent_match)) = rules.locate(ancestor) {
                rules.presence(
                    parent_match.rule,
                    ancestor,
                    &[descendant.to_owned()],
                    findings,
                );
            }
            descendant = ancestor;
            paths.push(json!({"path":ancestor,"kind":"folder"}));
            ancestor = parent(ancestor);
        }
        if !self.node(ancestor)?.dir() {
            return Err(problem(ancestor, "Expected a parent folder"));
        }

        paths.reverse();
        Ok(paths)
    }

    // A syntactically valid example may need siblings that only a project
    // template supplies. Try shallow bindings first, then real parent folders.
    fn preview_destination(&mut self, rules: &Rules, ty: &str) -> Result<Option<String>> {
        let mut samples = rules.locations()?.examples.remove(ty).unwrap_or_default();
        samples.sort_by_key(|p| p.matches('/').count());
        for sample in &samples {
            if self.preview_fits(rules, sample)? {
                return Ok(Some(sample.clone()));
            }
        }
        for sample in samples {
            let mut ancestor = parent(&sample);
            while ancestor != "/" {
                let dir = parent(ancestor);
                let Some(binding) = rules
                    .locate(ancestor)
                    .ok()
                    .flatten()
                    .and_then(|m| m.binding)
                else {
                    break;
                };
                if !binding.captures.is_empty() && self.get(dir)?.is_some_and(|n| n.dir()) {
                    for p in self.children(dir)? {
                        if virtual_path(&p)
                            || !rules
                                .locate(&p)
                                .ok()
                                .flatten()
                                .and_then(|m| m.binding)
                                .is_some_and(|b| std::ptr::eq(b, binding))
                        {
                            continue;
                        }
                        let dest = format!("{p}{}", &sample[ancestor.len()..]);
                        if self.preview_fits(rules, &dest)? {
                            return Ok(Some(dest));
                        }
                    }
                }
                ancestor = dir;
            }
        }
        Ok(None)
    }

    fn preview_fits(&mut self, rules: &Rules, dest: &str) -> Result<bool> {
        if clean(dest).is_err() || virtual_path(dest) || below(dest, BASE) {
            return Ok(false);
        }
        let mut findings = vec![];
        match self.creation_parents(rules, dest, &mut findings) {
            Ok(_) => Ok(!blocking(&findings)),
            Err(e) if e.1 == "structure" => Ok(false),
            Err(e) => Err(e),
        }
    }
    pub(in crate::tree) fn structure(
        &mut self,
        query: Option<Query>,
        target: Option<String>,
        schema: bool,
    ) -> Result {
        if (query.is_some() && (target.is_some() || schema)) || (target.is_none() && schema) {
            return Err(invalid("Choose a path or a structure query"));
        }
        self.scopes.insert(BASE.into());
        let mut items = vec![];
        let view = View {
            tree: self,
            db: &self.db,
        };
        let Some(rules) = view.rules(&mut items)? else {
            if matches!(query, Some(Query::Create { .. })) {
                return Err(problem(ROOT, "No structure defined"));
            }
            return Ok(json!({"structure":"absent","defined":false}));
        };
        let validate_all = matches!(query, Some(Query::Validate { .. }))
            || self.staged.keys().any(|p| below(p, BASE));
        let templates = view.templates(&rules, &mut items, !validate_all)?;
        if matches!(query, Some(Query::Validate {})) {
            if rules.types.contains_key("root") {
                view.validate(&rules, true, &mut items)?
            }
            self.scopes.insert("/".into());
            if blocking(&items) {
                return Err(rejection(items));
            }
            return Ok(json!({"structure":"validate","valid":true,"findings":items}));
        }
        if blocking(&items) {
            return Err(rejection(items));
        }
        if let Some(target) = target {
            let path = self.resolve(&target)?;
            let node = self.get(&path)?;
            let m = rules.locate(&path).map_err(|f| rejection(vec![f]))?;
            let mut out = if let Some(m) = m {
                rules.detail(m, schema)?
            } else if schema {
                return Err(problem(&path, "No JSON Schema declared"));
            } else {
                json!({"structure":"detail","additional":true,"addressable":false,"workflows":[],"kind":if node.as_ref().is_some_and(Node::dir){"folder"}else{"resource"}})
            };
            if !schema {
                out["path"] = json!(path);
                out["exists"] = json!(node.is_some());
                if let Some(m) = rules.locate(&path).ok().flatten()
                    && let Some(b) = m.binding
                {
                    out["values"] = json!(b.values(name(&path)));
                }
                if let Some(n) = node {
                    out["id"] = json!(n.id)
                }
                if let Some(ty) = out["type"].as_str() {
                    out["templates"] = json!(summaries(&templates, ty))
                }
            }
            return Ok(out);
        }
        let lookup = |name: &str| {
            rules.types.get(name).ok_or_else(|| {
                problem(
                    BASE,
                    format!("Unknown type {name}. List types with ting structure"),
                )
            })
        };
        match query {
            Some(Query::Create {
                name,
                template,
                target,
                parameters,
                dry_run,
            }) => {
                let ty = lookup(&name)?;
                let dest = clean(self.local(&target)?)?;
                if virtual_path(&dest) || below(&dest, BASE) || dest == "/" {
                    return Err(problem(&dest, "Choose a user resource path"));
                }
                let m = rules.locate(&dest).map_err(|f| rejection(vec![f]))?;
                if m.and_then(|v| v.binding).and_then(|b| b.reference.as_ref()) != Some(&name) {
                    return Err(problem(
                        &dest,
                        format!(
                            "Does not accept {name}. Inspect with ting structure {}",
                            quote(&dest)
                        ),
                    ));
                }
                let available = summaries(&templates, &name);
                let template = template.or_else(|| {
                    available
                        .iter()
                        .find(|v| v["default"] == true)
                        .and_then(|v| v["name"].as_str().map(str::to_owned))
                });
                let Some((full, t)) = template
                    .as_ref()
                    .and_then(|k| templates.get_key_value(&format!("{name}/{k}")))
                else {
                    let choices = available
                        .iter()
                        .filter_map(|v| v["name"].as_str())
                        .collect::<Vec<_>>()
                        .join(" | ");
                    return Err(problem(
                        &dest,
                        if choices.is_empty() {
                            format!(
                                "No templates for {name}. Create by hand. See ting structure type {name}"
                            )
                        } else {
                            format!("Choose --template {choices}")
                        },
                    ));
                };
                let mut findings = vec![];
                let (values, examples) = t.values(&parameters, dry_run, &mut findings);
                if blocking(&findings) {
                    return Err(rejection(findings));
                }
                let rendered = t.render(&view, &dest, &values, &mut findings)?;
                if !blocking(&findings) {
                    view.validate_instance(&rules, ty, &dest, &rendered, &mut findings)?
                }
                if blocking(&findings) {
                    return Err(rejection(findings));
                }
                let mut paths = self.creation_parents(&rules, &dest, &mut findings)?;
                if blocking(&findings) {
                    return Err(rejection(findings));
                }
                for (p, file) in &rendered {
                    let mut info = json!({"path":p,"kind":if file.is_some(){"file"}else{"folder"}});
                    if let Some(f) = file {
                        info["size"] = json!(f.size);
                        if f.binary {
                            info["binary"] = json!(true)
                        } else if dry_run {
                            info["content"] = json!(
                                std::str::from_utf8(f.data.as_deref().unwrap())
                                    .map_err(|_| unavailable())?
                            )
                        }
                    }
                    paths.push(info)
                }
                if !dry_run {
                    self.mkdir(parent(&dest), true)?;
                    for (p, file) in rendered {
                        if let Some(f) = file {
                            self.install_file(&p, f)?
                        } else {
                            self.mkdir(&p, false)?
                        }
                    }
                }
                Ok(
                    json!({"structure":"create","path":dest,"template":full,"dry_run":dry_run,"examples":examples,"values":values,"paths":paths,"findings":findings}),
                )
            }
            Some(Query::Type { name, schema }) => {
                let mut out = rules.detail(
                    Match {
                        rule: lookup(&name)?,
                        binding: None,
                    },
                    schema,
                )?;
                if !schema {
                    out["type"] = json!(name);
                    out["bindings"] = json!(
                        rules
                            .locations()?
                            .bindings
                            .remove(&name)
                            .unwrap_or_default()
                    );
                    out["templates"] = json!(summaries(&templates, &name));
                }
                Ok(out)
            }
            Some(Query::Template { name }) => {
                let t = templates.get(&name).ok_or_else(|| {
                    problem(
                        TEMPLATES,
                        format!("Unknown template {name}. See ting structure templates"),
                    )
                })?;
                let (ty, short) = name.split_once('/').unwrap();
                let mut out = json!(t);
                out["structure"] = json!("template");
                out["name"] = json!(short);
                out["type"] = json!(ty);
                out["source"] = json!(t.source);
                out["paths"] = json!(
                    t.files
                        .iter()
                        .filter_map(|(p, n)| {
                            if p == "content" && n.dir() {
                                return None;
                            }
                            Some(format!(
                                "{}{}",
                                p.strip_prefix("content/").unwrap_or(p),
                                if n.dir() { "/" } else { "" }
                            ))
                        })
                        .collect::<Vec<_>>()
                );
                if let Some(dest) = self.preview_destination(&rules, ty)? {
                    out["preview"] = json!(format!(
                        "ting structure create {} {} --template {} --dry-run",
                        quote(ty),
                        quote(&dest),
                        quote(short)
                    ));
                }
                Ok(out)
            }
            None | Some(Query::Templates { .. }) => {
                let filter = matches!(query, Some(Query::Templates { .. }));
                let select = if let Some(Query::Templates { name }) = query {
                    name
                } else {
                    None
                };
                if let Some(ty) = &select {
                    lookup(ty)?;
                }
                let mut loc = rules.locations()?;
                let mut types = vec![];
                let mut unbound = vec![];
                for (name, t) in &rules.types {
                    if name == "root" || select.as_ref().is_some_and(|s| s != name) {
                        continue;
                    }
                    let list = summaries(&templates, name);
                    if filter && list.is_empty() && select.is_none() {
                        continue;
                    }
                    let bindings = loc.bindings.remove(name).unwrap_or_default();
                    let v = json!({"name":name,"kind":if t.dir{"folder"}else{"file"},"purpose":t.purpose,"usage":t.usage,"bindings":bindings,"templates":list});
                    if bindings.is_empty() {
                        unbound.push(v)
                    } else {
                        types.push(v)
                    }
                }
                Ok(
                    json!({"structure":"catalog","types":types,"unbound":unbound,"templates_only":filter}),
                )
            }
            Some(Query::Validate {}) => unreachable!(),
        }
    }
}

impl Tree {
    /// Walk the rule graph once. Group references before expanding them, so
    /// repeated projects share one description and recursive types terminate.
    pub(in crate::tree) fn overview_rules(&mut self, truncated: &mut bool) -> Result {
        self.scopes.insert(BASE.into());
        let mut findings = vec![];
        let Some(rules) = (View {
            tree: self,
            db: &self.db,
        })
        .rules(&mut findings)?
        else {
            return Ok(Value::Null);
        };
        if blocking(&findings) {
            return Err(rejection(findings));
        }
        let mut rows: Vec<Value> = vec![];
        let mut groups = Map::new();
        let mut expanded = Set::new();
        let root = &rules.types["root"];
        let mut queue = std::collections::VecDeque::from([("/".to_owned(), root)]);
        let mut remaining = 256;
        while let Some((prefix, rule)) = queue.pop_front() {
            for b in &rule.children {
                if remaining == 0 {
                    *truncated = true;
                    break;
                }
                remaining -= 1;
                let Some(target) = b.resolve(&rules) else {
                    continue;
                };
                let path = format!("{prefix}{}", b.key);
                if let Some(ty) = b.reference.as_deref() {
                    // A binding can override the type. Only share identical descriptions.
                    let key = (
                        ty,
                        &b.presence,
                        &b.rule.purpose,
                        &b.rule.usage,
                        &b.rule.workflows,
                        b.addressable,
                    );
                    let index = *groups.entry(key).or_insert(rows.len());
                    if let Some(row) = rows.get_mut(index) {
                        row["paths"].as_array_mut().unwrap().push(json!(path));
                        continue;
                    }
                    if expanded.insert(ty) && !target.children.is_empty() {
                        queue.push_back((format!("<{ty}>/"), target));
                    }
                } else if !target.children.is_empty() {
                    queue.push_back((path.clone(), target));
                }
                let d = rules.describe(Match {
                    rule: target,
                    binding: Some(b),
                });
                rows.push(json!({
                    "paths":[path], "type":b.reference, "presence":b.presence,
                    "summary":d["summary"], "purpose":d["purpose"], "usage":d["usage"],
                    "workflows":d["workflows"], "addressable":d["addressable"]
                }));
            }
        }
        Ok(json!({"purpose":root.purpose,"usage":root.usage,"entries":rows}))
    }
}
