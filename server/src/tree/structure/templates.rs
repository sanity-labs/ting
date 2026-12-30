use super::*;
use serde::{Deserialize, Serialize};
use validate::Rendered;

#[derive(Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields, default)]
pub(super) struct Template {
    pub default: bool,
    pub description: String,
    pub parameters: Map<String, Parameter>,
    #[serde(skip)]
    pub source: String,
    #[serde(skip)]
    pub files: Map<String, Node>,
}
#[derive(Deserialize, Serialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Parameter {
    pub description: String,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
    #[serde(rename = "enum", skip_serializing_if = "Option::is_none")]
    choices: Option<Vec<Value>>,
    required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    example: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    default: Option<Value>,
}
fn display(v: &Value) -> String {
    v.as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| v.to_string())
}
impl Parameter {
    fn accepts(&self, v: &Value) -> bool {
        let valid = match self.kind.as_deref() {
            Some("string") => v.is_string(),
            Some("integer") => v.is_i64() || v.is_u64(),
            Some("number") => v.is_number(),
            Some("boolean") => v.is_boolean(),
            None => self.choices.is_some() && (v.is_string() || v.is_number() || v.is_boolean()),
            _ => false,
        };
        valid && self.choices.as_ref().is_none_or(|list| list.contains(v))
    }
    fn expected(&self) -> String {
        if let Some(choices) = &self.choices {
            return choices.iter().map(display).collect::<Vec<_>>().join(" | ");
        }
        self.kind
            .clone()
            .unwrap_or_else(|| "string, integer, number, boolean or enum".into())
    }
    fn parse(&self, raw: &str) -> Value {
        if self.kind.as_deref() == Some("string")
            || self
                .choices
                .as_ref()
                .is_some_and(|c| c.contains(&json!(raw)))
        {
            json!(raw)
        } else {
            serde_json::from_str(raw).unwrap_or_else(|_| json!(raw))
        }
    }
}
fn interpolate(
    s: &str,
    values: &Map<String, String>,
    limit: usize,
) -> std::result::Result<String, String> {
    let mut result = String::new();
    let mut rest = s;
    while let Some((before, tail)) = rest.split_once("{{") {
        let (key, after) = tail.split_once("}}").ok_or("Unclosed {{parameter}}")?;
        let value = values
            .get(key.trim())
            .ok_or_else(|| format!("Undeclared placeholder {{{{{key}}}}}"))?;
        if result.len() + before.len() + value.len() > limit {
            return Err("Rendered name or content exceeds its size limit".into());
        }
        result += before;
        result += value;
        rest = after;
    }
    if result.len() + rest.len() > limit {
        return Err("Rendered name or content exceeds its size limit".into());
    }
    result += rest;
    Ok(result)
}
impl Template {
    pub fn values(
        &self,
        args: &[String],
        sample: bool,
        items: &mut Findings,
    ) -> (Map<String, String>, Vec<String>) {
        let mut provided = Map::new();
        let mut examples = vec![];
        let mut values = Map::new();
        for kv in args {
            let Some((key, value)) = kv.split_once('=') else {
                items.push(finding(
                    "parameter",
                    &format!("--{kv}"),
                    &self.source,
                    "Supply a value",
                ));
                continue;
            };
            if !self.parameters.contains_key(key) || provided.insert(key, value).is_some() {
                items.push(finding(
                    "parameter",
                    &format!("--{key}"),
                    &self.source,
                    "Unknown or repeated template parameter",
                ));
            }
        }
        for (key, p) in &self.parameters {
            let flag = format!("--{key}");
            let expected = p.expected();
            let value = if let Some(raw) = provided.get(key.as_str()) {
                Some(p.parse(raw))
            } else if !p.required {
                p.default.clone()
            } else if sample {
                examples.push(key.clone());
                p.example.clone()
            } else {
                None
            };
            if let Some(v) = value
                && p.accepts(&v)
            {
                values.insert(key.clone(), display(&v));
            } else {
                let mut f = finding(
                    "parameter",
                    &flag,
                    &self.source,
                    format!("Supply {flag} <{expected}>"),
                );
                f["argument"] = json!(flag);
                f["expected"] = json!(expected);
                items.push(f)
            }
        }
        (values, examples)
    }
    pub fn render(
        &self,
        view: &View,
        dest: &str,
        values: &Map<String, String>,
        items: &mut Findings,
    ) -> Result<Rendered> {
        let mut result = Rendered::new();
        let mut left = BUDGET;
        for (rel, n) in &self.files {
            let source = child(parent(&self.source), rel);
            let render = || -> std::result::Result<String, String> {
                let mut path = dest.to_owned();
                for segment_name in rel.split('/').skip(1) {
                    let s = interpolate(segment_name, values, 255)?;
                    if !segment(&s) {
                        return Err(format!("Invalid rendered path segment {s:?}"));
                    }
                    path = child(&path, &s);
                }
                if clean(&path).is_err() {
                    return Err("Invalid or too deep rendered path".into());
                }
                if result.contains_key(&path) {
                    return Err(format!("Rendered name collides at {path}"));
                }
                Ok(path)
            };
            let path = match render() {
                Ok(p) => p,
                Err(e) => {
                    items.push(finding("interpolation", &source, &self.source, e));
                    continue;
                }
            };
            let file = if let Some(f) = &n.file {
                if f.binary {
                    Some(f.clone())
                } else {
                    let raw = match view.text(&source, n) {
                        Ok(s) => s,
                        Err(e) if e.0 == 422 => {
                            items.push(finding("template", &source, &self.source, e.2));
                            continue;
                        }
                        Err(e) => return Err(e),
                    };
                    let s = match interpolate(&raw, values, left) {
                        Ok(s) => s,
                        Err(e) => {
                            items.push(finding("interpolation", &source, &self.source, e));
                            continue;
                        }
                    };
                    left -= s.len();
                    Some(FileData::new(s.as_bytes()))
                }
            } else {
                None
            };
            result.insert(path, file);
        }
        Ok(result)
    }
}

impl View<'_> {
    pub fn templates(
        &self,
        rules: &Rules,
        items: &mut Findings,
        changed_only: bool,
    ) -> Result<Map<String, Template>> {
        let mut groups = Map::<String, Map<String, Node>>::new();
        if self.get(TEMPLATES)?.is_some_and(|n| !n.dir()) {
            items.push(finding(
                "template",
                TEMPLATES,
                TEMPLATES,
                "Expected templates/<type>/<name>/",
            ))
        }
        for (p, n) in self.files(TEMPLATES, false)? {
            let mut parts = p[TEMPLATES.len() + 1..].splitn(3, '/');
            let ty = parts.next().unwrap();
            let name = parts.next();
            let rel = parts.next();
            if name.is_none() || rel.is_none() {
                if !n.dir() {
                    items.push(finding(
                        "template",
                        &p,
                        TEMPLATES,
                        "Expected templates/<type>/<name>/",
                    ))
                }
                if name.is_some() {
                    groups.entry(p).or_default();
                }
                continue;
            }
            let base = format!("{TEMPLATES}/{ty}/{}", name.unwrap());
            groups
                .entry(base)
                .or_default()
                .insert(rel.unwrap().to_owned(), n);
        }
        let mut defaults = Map::new();
        let mut templates = Map::new();
        for (base, mut files) in groups {
            let full = &base[TEMPLATES.len() + 1..];
            let (ty, _) = full.split_once('/').unwrap();
            let source = child(&base, "template.yaml");
            let Some(rule) = rules.types.get(ty) else {
                items.push(finding(
                    "template",
                    &base,
                    &source,
                    format!("Define {ty}.yaml first"),
                ));
                continue;
            };
            let Some(meta) = files.remove("template.yaml").filter(|n| !n.dir()) else {
                items.push(finding(
                    "template",
                    &source,
                    &source,
                    "Missing template.yaml",
                ));
                continue;
            };
            let text = match self.text(&source, &meta) {
                Ok(s) => s,
                Err(e) if e.0 == 422 => {
                    items.push(finding("template", &source, &source, e.2));
                    continue;
                }
                Err(e) => return Err(e),
            };
            let mut template: Template = match yaml(&text)
                .and_then(|v| serde_json::from_value(v).map_err(|e| e.to_string()))
            {
                Ok(t) => t,
                Err(e) => {
                    items.push(finding("template", &source, &source, e));
                    continue;
                }
            };
            if template.default
                && let Some(other) = defaults.insert(ty.to_string(), full.to_string())
            {
                items.push(finding(
                    "default",
                    &source,
                    &source,
                    format!("{other} is already default. Mark only one template per type."),
                ))
            }
            let valid = if rule.dir {
                files.get("content").is_some_and(Node::dir)
                    && files
                        .keys()
                        .all(|p| p == "content" || p.starts_with("content/"))
            } else {
                files.len() == 1
                    && files.iter().all(|(p, n)| {
                        !n.dir()
                            && !p.contains('/')
                            && (p == "content" || p.starts_with("content."))
                    })
            };
            if !valid {
                items.push(finding(
                    "template",
                    &base,
                    &source,
                    if rule.dir {
                        "Supply template.yaml and content/"
                    } else {
                        "Supply template.yaml and one content file such as content.md"
                    },
                ));
                continue;
            }
            template.files = files;
            template.source = source.clone();
            if !changed_only || self.tree.staged.keys().any(|p| below(p, &base)) {
                let start = items.len();
                for (key, p) in &template.parameters {
                    if key.is_empty()
                        || !key
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
                        || p.kind.as_deref().is_some_and(|k| {
                            !matches!(k, "string" | "integer" | "number" | "boolean")
                        })
                        || p.kind.is_none() && p.choices.is_none()
                        || p.choices
                            .as_ref()
                            .is_some_and(|c| c.is_empty() || c.iter().any(|v| !p.accepts(v)))
                        || p.required && p.example.is_none()
                        || !p.required && p.default.is_none()
                        || p.example
                            .iter()
                            .chain(p.default.iter())
                            .any(|v| !p.accepts(v))
                    {
                        items.push(finding(
                            "parameter",
                            &source,
                            &source,
                            format!(
                                "Parameter {key} needs a valid {} ({})",
                                if p.required { "example" } else { "default" },
                                p.expected()
                            ),
                        ));
                    }
                }
                if items.len() == start {
                    let (values, _) = template.values(&[], true, items);
                    let dest = child(&base, template.files.first_key_value().unwrap().0);
                    let sample = template.render(self, &dest, &values, items)?;
                    if items.len() == start {
                        self.validate_instance(rules, rule, &dest, &sample, items)?;
                    }
                    for f in &mut items[start..] {
                        f["template"] = json!(full)
                    }
                }
            }
            templates.insert(full.to_owned(), template);
        }
        Ok(templates)
    }
}
