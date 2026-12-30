use super::*;
use regex_syntax::hir::{Class, Hir, HirKind};
use serde::Deserialize;

#[derive(Default)]
pub(super) struct Rules {
    pub types: Map<String, Rule>,
    pub patterns: Map<String, String>,
    pub schemas: Map<String, (Value, jsonschema::Validator)>,
    pub documents: Arc<Map<String, Value>>,
}
#[derive(Default, Deserialize)]
#[serde(default, rename_all = "lowercase")]
struct Fields {
    #[serde(rename = "$kind")]
    kind: Option<String>,
    #[serde(rename = "$purpose")]
    purpose: String,
    #[serde(rename = "$usage")]
    usage: String,
    #[serde(rename = "$format")]
    format: Option<String>,
    #[serde(rename = "$schema")]
    schema: Option<String>,
    #[serde(rename = "$frontmatter")]
    frontmatter: Option<String>,
    #[serde(rename = "$additional")]
    additional: Option<bool>,
    #[serde(rename = "$addressable")]
    addressable: Option<bool>,
    #[serde(rename = "$workflows", deserialize_with = "workflows")]
    workflows: Option<Vec<String>>,
    #[serde(rename = "$use")]
    reference: Option<String>,
    #[serde(rename = "$presence")]
    presence: Option<String>,
    #[serde(flatten)]
    children: Map<String, Value>,
}

fn workflows<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<Vec<String>>, D::Error> {
    use serde::de::Error;
    use ting_skills::workflow::TYPES;
    let kinds = Vec::<String>::deserialize(d)
        .map_err(|_| D::Error::custom("Expected $workflows: [task] or $workflows: []"))?;
    for (i, kind) in kinds.iter().enumerate() {
        if !TYPES.contains(&kind.as_str()) {
            return Err(D::Error::custom(format!(
                "Unknown $workflows entry {kind:?}. Supported: {}",
                TYPES.join(", ")
            )));
        }
        if kinds[..i].contains(kind) {
            return Err(D::Error::custom(format!(
                "Duplicate $workflows entry {kind:?}"
            )));
        }
    }
    Ok(Some(kinds))
}

#[derive(Default)]
pub(super) struct Rule {
    pub source: String,
    pub dir: bool,
    pub purpose: String,
    pub usage: String,
    pub format: Option<String>,
    pub schema: Option<String>,
    pub additional: bool,
    pub addressable: bool,
    pub workflows: Option<Vec<String>>,
    pub children: Vec<Binding>,
}
pub(super) struct Binding {
    pub key: String,
    pub presence: String,
    pub reference: Option<String>,
    pub addressable: Option<bool>,
    pub rule: Rule,
    regex: Option<Regex>,
    pub captures: Vec<String>,
    pub example: Option<String>,
}
impl Binding {
    pub fn resolve<'a>(&'a self, rules: &'a Rules) -> Option<&'a Rule> {
        match &self.reference {
            Some(t) => rules.types.get(t),
            None => Some(&self.rule),
        }
    }
    pub fn values(&self, s: &str) -> Map<String, String> {
        let mut out = Map::new();
        if let Some(caps) = self.regex.as_ref().and_then(|r| r.captures(s)) {
            for (i, key) in self.captures.iter().enumerate() {
                out.insert(key.clone(), caps[format!("v{i}").as_str()].to_string());
            }
        }
        out
    }
}
impl Rule {
    pub fn matches(&self, s: &str) -> std::result::Result<Option<&Binding>, String> {
        if let Some(b) = self
            .children
            .iter()
            .find(|b| b.regex.is_none() && b.key.trim_end_matches('/') == s)
        {
            return Ok(Some(b));
        }
        let mut found = self
            .children
            .iter()
            .filter(|b| b.regex.as_ref().is_some_and(|r| r.is_match(s)));
        let first = found.next();
        if let (Some(a), Some(b)) = (first, found.next()) {
            return Err(format!("Ambiguous name matches {} and {}", a.key, b.key));
        }
        Ok(first)
    }
}
fn sample(h: &Hir, budget: &mut usize) -> Option<String> {
    *budget = budget.checked_sub(1)?;
    Some(match h.kind() {
        HirKind::Literal(l) => String::from_utf8(l.0.to_vec()).ok()?,
        HirKind::Class(Class::Unicode(c)) => {
            let ranges = c.ranges();
            "abc012_-"
                .chars()
                .find(|ch| ranges.iter().any(|r| r.start() <= *ch && *ch <= r.end()))
                .unwrap_or(ranges.first()?.start())
                .to_string()
        }
        HirKind::Class(Class::Bytes(_)) => return None,
        HirKind::Empty | HirKind::Look(_) => String::new(),
        HirKind::Capture(c) => sample(&c.sub, budget)?,
        HirKind::Alternation(v) => sample(v.first()?, budget)?,
        HirKind::Concat(parts) => {
            let mut s = String::new();
            for p in parts {
                s += &sample(p, budget)?;
                if s.len() > 255 {
                    return None;
                }
            }
            s
        }
        HirKind::Repetition(r) => {
            let s = sample(&r.sub, budget)?;
            let count = r.min as usize;
            if count > 255 || s.len() * count > 255 {
                return None;
            }
            s.repeat(count)
        }
    })
}
type NamePattern = (Option<Regex>, Vec<String>, Option<String>);
fn pattern(key: &str, patterns: &Map<String, String>) -> std::result::Result<NamePattern, String> {
    let s = key.strip_suffix('/').unwrap_or(key);
    if !segment(s) || s.starts_with('$') {
        return Err(format!("Invalid child or keyword {key}"));
    }
    if !s.contains(['{', '}']) {
        return Ok((None, vec![], None));
    }
    let mut expr = String::from(r"\A");
    let mut keys = vec![];
    let mut rest = s;
    while let Some((literal, tail)) = rest.split_once('{') {
        let (k, next) = tail
            .split_once('}')
            .ok_or_else(|| format!("Unclosed capture in {key}"))?;
        let value = patterns
            .get(k)
            .ok_or_else(|| format!("Define {k} in patterns.yaml for {key}"))?;
        if literal.contains('}') || keys.iter().any(|other| other == k) {
            return Err(format!("Invalid or duplicate capture in {key}"));
        }
        expr += &format!("{}(?P<v{}>{value})", regex::escape(literal), keys.len());
        keys.push(k.to_owned());
        rest = next;
    }
    if rest.contains('}') {
        return Err(format!("Unexpected }} in {key}"));
    }
    expr += &regex::escape(rest);
    expr += r"\z";
    let re = Regex::new(&expr).map_err(|e| e.to_string())?;
    let example = regex_syntax::parse(&expr)
        .ok()
        .and_then(|h| sample(&h, &mut 512))
        .filter(|s| segment(s) && re.is_match(s));
    Ok((Some(re), keys, example))
}
fn definition(
    value: Value,
    source: &str,
    folder: Option<bool>,
    patterns: &Map<String, String>,
    items: &mut Findings,
) -> Option<Binding> {
    let error = |items: &mut Findings, s: String| {
        items.push(finding(
            "definition",
            source.split('#').next().unwrap(),
            source,
            s,
        ))
    };
    let f: Fields = match serde_json::from_value(if value.is_null() && folder.is_some() {
        json!({})
    } else {
        value
    }) {
        Ok(f) => f,
        Err(e) => {
            error(items, e.to_string());
            return None;
        }
    };
    let dir = folder.unwrap_or(f.kind.as_deref() != Some("file"));
    // Name the entry, so a nested definition points at the offending key.
    let entry = source.split_once('#').map_or("", |(_, key)| key);
    let at = |text: String| {
        if entry.is_empty() {
            text
        } else {
            format!("{entry}: {text}")
        }
    };
    if let Some(kind) = f.kind.as_deref()
        && kind != if dir { "folder" } else { "file" }
    {
        error(
            items,
            at(match (folder, kind) {
                (Some(_), "file" | "folder") => format!(
                    "$kind: {kind} contradicts the key, which declares a {}. End folder keys with / and file keys without",
                    if dir { "folder" } else { "file" }
                ),
                _ => format!("$kind must be file or folder, not {kind}"),
            }),
        );
    }
    if folder.is_none() {
        let keys: Vec<_> = [
            f.reference.is_some().then_some("$use"),
            f.presence.is_some().then_some("$presence"),
        ]
        .into_iter()
        .flatten()
        .collect();
        if !keys.is_empty() {
            error(
                items,
                at(format!(
                    "{} belong on an entry inside a folder, not at the top of a type definition",
                    keys.join(" and ")
                )),
            );
        }
    }
    if f.reference.is_some() {
        let mut keys: Vec<String> = f.children.keys().cloned().collect();
        for (name, present) in [
            ("$format", f.format.is_some()),
            ("$schema", f.schema.is_some()),
            ("$frontmatter", f.frontmatter.is_some()),
            ("$additional", f.additional.is_some()),
        ] {
            if present {
                keys.push(name.into());
            }
        }
        if !keys.is_empty() {
            error(
                items,
                at(format!(
                    "$use cannot be combined with {}. Put content rules in the referenced type",
                    keys.join(", ")
                )),
            );
        }
    }
    if dir {
        let keys: Vec<_> = [
            ("$format", f.format.is_some()),
            ("$schema", f.schema.is_some()),
            ("$frontmatter", f.frontmatter.is_some()),
        ]
        .into_iter()
        .filter_map(|(k, on)| on.then_some(k))
        .collect();
        if !keys.is_empty() {
            error(
                items,
                at(format!("Folders cannot have {}", keys.join(", "))),
            );
        }
    } else {
        let mut keys: Vec<String> = f.children.keys().cloned().collect();
        if f.additional.is_some() {
            keys.push("$additional".into());
        }
        if !keys.is_empty() {
            let why = if f.kind.as_deref() == Some("file") {
                "$kind: file"
            } else {
                "a key without a trailing /"
            };
            error(
                items,
                at(format!(
                    "Files cannot have child entries or $additional ({} found). This entry is a file because of {why}",
                    keys.join(", ")
                )),
            );
        }
    }
    let presence = f.presence.unwrap_or_else(|| "allowed".into());
    if !matches!(presence.as_str(), "required" | "recommended" | "allowed") {
        error(
            items,
            "Expected $presence required, recommended or allowed".into(),
        )
    }
    match f.format.as_deref() {
        Some("json" | "yaml") if f.frontmatter.is_none() => (),
        Some("markdown") if f.schema.is_none() => (),
        None if f.schema.is_none() && f.frontmatter.is_none() => (),
        _ => error(
            items,
            "Use $format json or yaml with $schema, or markdown with $frontmatter".into(),
        ),
    }
    let mut children = vec![];
    let mut names = Set::new();
    for (key, v) in f.children {
        if !names.insert(key.trim_end_matches('/').to_owned()) {
            error(
                items,
                format!("Duplicate file and folder declaration for {key}"),
            );
            continue;
        }
        let (regex, captures, example) = match pattern(&key, patterns) {
            Ok(p) => p,
            // Keep checking the entry itself so one pass reports every problem.
            Err(e) => {
                error(items, e);
                if key.starts_with('$') {
                    // A mistyped keyword has no entry to check.
                    continue;
                }
                (None, vec![], None)
            }
        };
        let sub = format!(
            "{source}{}{}",
            if source.contains('#') { "" } else { "#" },
            key
        );
        if let Some(mut b) = definition(v, &sub, Some(key.ends_with('/')), patterns, items) {
            b.key = key;
            b.regex = regex;
            b.captures = captures;
            b.example = example;
            children.push(b);
        }
    }
    Some(Binding {
        key: String::new(),
        presence,
        reference: f.reference,
        addressable: f.addressable,
        rule: Rule {
            source: source.into(),
            dir,
            purpose: f.purpose,
            usage: f.usage,
            format: f.format,
            schema: f.schema.or(f.frontmatter),
            additional: f.additional.unwrap_or(false),
            addressable: f.addressable.unwrap_or(false),
            workflows: f.workflows,
            children,
        },
        regex: None,
        captures: vec![],
        example: None,
    })
}

// The retriever has no network or host filesystem provider. Relative $refs
// resolve against the referring document inside this structure only.
#[derive(Clone)]
struct Local(Arc<Map<String, Value>>);
impl jsonschema::Retrieve for Local {
    fn retrieve(
        &self,
        uri: &jsonschema::Uri<String>,
    ) -> std::result::Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        uri.as_str()
            .strip_prefix("ting://structure/")
            .and_then(|k| self.0.get(k))
            .cloned()
            .ok_or_else(|| format!("Missing local schema {uri}").into())
    }
}
fn references(
    rule: &Rule,
    types: &Map<String, Rule>,
    required: bool,
    edges: &mut Set<String>,
    schemas: &mut Set<String>,
    items: &mut Findings,
) {
    if let Some(s) = &rule.schema {
        schemas.insert(s.clone());
    }
    for b in &rule.children {
        let needed = required && b.presence == "required";
        if let Some(t) = &b.reference {
            if types.get(t).is_none_or(|r| r.dir != b.rule.dir) {
                items.push(finding(
                    "reference",
                    rule.source.split('#').next().unwrap(),
                    &b.rule.source,
                    format!(
                        "{} needs a {} type {t}. Check {t}.yaml",
                        b.key,
                        if b.rule.dir { "folder" } else { "file" }
                    ),
                ));
            }
            if needed {
                edges.insert(t.clone());
            }
        } else {
            references(&b.rule, types, needed, edges, schemas, items)
        }
    }
}
impl Rules {
    pub fn compile(view: &View, files: Map<String, Node>, items: &mut Findings) -> Result<Self> {
        let mut rules = Self::default();
        let mut docs = Map::new();
        let mut total = 0;
        for (p, n) in files {
            let key = p[BASE.len() + 1..].to_owned();
            if n.dir() {
                if p == ROOT || p == child(BASE, "patterns.yaml") {
                    items.push(finding("definition", &p, &p, "Expected a YAML file"))
                }
                continue;
            }
            if !key.ends_with(".yaml") && !key.ends_with(".json") && !key.ends_with(".yml") {
                continue;
            }
            total += n.file.as_ref().unwrap().size;
            if total > READ_BUDGET as u64 {
                return Err(problem(BASE, "Structure definitions exceed 32 MiB"));
            }
            let doc = match view.text(&p, &n) {
                Ok(s) => {
                    if key.ends_with(".json") {
                        serde_json::from_str(&s).map_err(|e| e.to_string())
                    } else {
                        yaml(&s)
                    }
                }
                Err(e) if e.0 == 422 => Err(e.2),
                Err(e) => return Err(e),
            };
            match doc {
                Ok(v) => {
                    docs.insert(key, v);
                }
                Err(msg) => items.push(finding("parse", &p, &p, msg)),
            }
        }
        if let Some(map) = docs.remove("patterns.yaml") {
            let p = child(BASE, "patterns.yaml");
            match serde_json::from_value::<Map<String, String>>(map) {
                Ok(m) => {
                    for (k, v) in m {
                        if !segment(&k) || k.contains(['{', '}']) || Regex::new(&v).is_err() {
                            items.push(finding(
                                "pattern",
                                &p,
                                &p,
                                format!("Invalid pattern {k} = {v}"),
                            ));
                        } else {
                            rules.patterns.insert(k, v);
                        }
                    }
                }
                Err(e) => items.push(finding("pattern", &p, &p, e.to_string())),
            }
        }
        // Directly referenced schemas can also live beside a type.
        fn schema_paths<'a>(doc: &'a Value, paths: &mut Set<&'a str>) {
            if let Some(map) = doc.as_object() {
                for (k, v) in map {
                    if matches!(k.as_str(), "$frontmatter" | "$schema") {
                        if let Some(p) = v.as_str() {
                            paths.insert(p);
                        }
                    } else if !k.starts_with('$') {
                        schema_paths(v, paths)
                    }
                }
            }
        }
        let mut paths = Set::new();
        for (name, v) in &docs {
            if name.ends_with(".yaml") && !name.contains('/') {
                schema_paths(v, &mut paths)
            }
        }
        let names: Vec<_> = docs
            .keys()
            .filter(|p| {
                !p.contains('/')
                    && p.ends_with(".yaml")
                    && (p.as_str() == "root.yaml" || !paths.contains(p.as_str()))
            })
            .cloned()
            .collect();
        for p in names {
            let name = p.strip_suffix(".yaml").unwrap();
            let path = child(BASE, &p);
            if !segment(name) {
                items.push(finding(
                    "type",
                    &path,
                    &path,
                    "Expected a type name before .yaml",
                ));
                continue;
            }
            if let Some(b) = definition(
                docs.remove(&p).unwrap(),
                &path,
                None,
                &rules.patterns,
                items,
            ) {
                if name == "root" && !b.rule.dir {
                    items.push(finding("root", ROOT, ROOT, "Root must be a folder"))
                }
                rules.types.insert(name.into(), b.rule);
            }
        }
        let mut graph = Map::new();
        let mut schemas = Set::new();
        for (name, t) in &rules.types {
            references(
                t,
                &rules.types,
                true,
                graph.entry(name).or_default(),
                &mut schemas,
                items,
            );
        }
        // Repeatedly remove finite types. Remaining types transitively
        // require themselves, including through required inline folders.
        loop {
            let before = graph.len();
            let remaining: Set<_> = graph.keys().map(|s| s.as_str()).collect();
            graph.retain(|_, edges| edges.iter().any(|e| remaining.contains(e.as_str())));
            if before == graph.len() {
                break;
            }
        }
        for name in graph.keys() {
            let p = &rules.types[*name].source;
            items.push(finding(
                "recursive_requirement",
                p,
                p,
                "Required cycle would create an infinite tree. Make a binding optional.",
            ));
        }
        rules.documents = Arc::new(docs);
        let local = Local(rules.documents.clone());
        for s in schemas {
            let p = child(BASE, &s);
            let Some(doc) = local.0.get(&s) else {
                items.push(finding(
                    "schema",
                    &p,
                    BASE,
                    format!("Supply local JSON Schema {s}"),
                ));
                continue;
            };
            match jsonschema::options()
                .with_base_uri(format!("ting://structure/{s}"))
                .with_retriever(local.clone())
                .build(doc)
            {
                Ok(v) => {
                    rules.schemas.insert(s, (doc.clone(), v));
                }
                Err(e) => items.push(finding("schema", &p, &p, e.to_string())),
            }
        }
        Ok(rules)
    }
}
