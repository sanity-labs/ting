//! Enumerate all eligible destinations before a handler can send any data.
//! A dynamic Python invocation must still match this reviewed set at runtime.
use super::*;
use ruff_python_ast::{
    Expr,
    visitor::{self, Visitor},
};

#[derive(Default)]
struct Dependencies {
    roles: Set<String>,
    prompts: Set<String>,
    error: Option<&'static str>,
}
fn alternatives(expr: &Expr, values: &mut Set<String>) -> bool {
    match expr {
        Expr::StringLiteral(s) => {
            values.insert(s.value.to_str().into());
            true
        }
        Expr::If(v) => alternatives(&v.body, values) && alternatives(&v.orelse, values),
        _ => false,
    }
}
impl<'a> Visitor<'a> for Dependencies {
    fn visit_expr(&mut self, e: &'a Expr) {
        if let Expr::Call(c) = e
            && let Expr::Name(n) = c.func.as_ref()
            && matches!(n.id.as_str(), "decision" | "custodian")
        {
            let kw = |key: &str| {
                c.arguments
                    .keywords
                    .iter()
                    .find(|k| k.arg.as_ref().is_some_and(|v| v.as_str() == key))
            };
            if n.id == "decision" && kw("role").is_none() {
                self.roles.insert(decide::DEFAULT_ROLE.into());
            } else if !kw("role").is_some_and(|k| alternatives(&k.value, &mut self.roles)) {
                self.error = Some("Model role must be a literal or a choice of literals");
            }
            if n.id == "custodian"
                && !kw("prompt").is_some_and(|k| alternatives(&k.value, &mut self.prompts))
            {
                self.error =
                    Some("Custodian prompt must be a literal path or a choice of literal paths");
            }
        }
        visitor::walk_expr(self, e);
    }
}

pub(super) fn path(raw: &str) -> Result<String> {
    if raw.starts_with('/') {
        clean(raw)
    } else {
        clean(&child(DIR, raw))
    }
}

fn prompt(db: &Connection, path: &str) -> Result<Value> {
    let n = Tree::lookup(db, path)?.ok_or_else(|| invalid(format!("Missing prompt {path}")))?;
    if n.dir()
        || n.meta["archived"] == true
        || Tree::file_at(db, &n)?
            .inline()
            .is_none_or(|s| s.trim().is_empty())
    {
        return Err(invalid(format!(
            "Expected active text prompt up to 64 KiB at {path}"
        )));
    }
    Ok(json!({"resource":n.id,"revision":n.content_rev}))
}
pub(super) fn review_id(db: &Connection, name: &str, deps: &Value) -> Result<String> {
    let (resource, revision): (String, i64) = db.query_row(
        "SELECT resource,revision FROM definitions WHERE name=? AND end_seq IS NULL",
        [name],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(hex(&hash(
        &json!([name, resource, revision, deps]).to_string(),
    )))
}

pub(super) fn collect(app: &App, db: &Connection, ting: &str, name: &str) -> Result {
    let path_str = child(DIR, &format!("{name}.py"));
    let n = Tree::lookup(db, &path_str)?.ok_or_else(missing)?;
    let file = Tree::file_at(db, &n)?;
    let ast = ruff_python_parser::parse_module(file.inline().ok_or_else(unavailable)?)
        .map_err(|_| invalid("Invalid automation"))?;
    let mut deps = Dependencies::default();
    for stmt in &ast.syntax().body {
        deps.visit_stmt(stmt);
    }
    if let Some(err) = deps.error {
        return Err(invalid(err));
    }
    if deps.roles.is_empty() {
        return Ok(Value::Null);
    }
    if deps.roles.len() > 64 || deps.prompts.len() > 64 {
        return Err(invalid(
            "Too many automation dependencies (maximum 64 roles and 64 prompts)",
        ));
    }
    let mut approval = json!({"prompts":{},"roles":{}});
    for role in &deps.roles {
        approval["roles"][role] = json!(models::fingerprint(app, db, ting, role)?);
    }
    for raw in deps.prompts {
        let p = path(&raw)?;
        approval["prompts"][&p] = prompt(db, &p)?;
    }
    Ok(approval)
}
pub(super) fn check(app: &App, db: &Connection, ting: &str, approval: &Value) -> Result<()> {
    if let Some(roles) = approval["roles"].as_object() {
        for (role, digest) in roles {
            if models::fingerprint(app, db, ting, role)?.as_str()
                != digest.as_str().unwrap_or_default()
            {
                return Err(conflict("Approved model route changed"));
            }
        }
    }
    if let Some(prompts) = approval["prompts"].as_object() {
        for (path, expected) in prompts {
            if prompt(db, path)? != *expected {
                return Err(conflict("Approved prompt changed"));
            }
        }
    }
    Ok(())
}

// Only inspect definitions with an approval, and only for edits which can
// affect them. Changes unrelated to model use leave them untouched.
pub(in crate::tree) fn invalidate(
    app: &App,
    db: &Connection,
    ting: &str,
    changed: Option<&Map<String, Option<Node>>>,
) -> Result<()> {
    let defs = db.prepare_cached("SELECT name,json_extract(grants,'$.approval') FROM definitions WHERE enabled AND end_seq IS NULL AND json_extract(grants,'$.approval') IS NOT NULL")?
        .query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
    for (name, raw) in defs {
        let binding: Value = serde_json::from_str(&raw).map_err(|_| unavailable())?;
        if changed.is_some_and(|c| {
            !c.contains_key("/.config/models.toml")
                && !binding["prompts"]
                    .as_object()
                    .is_some_and(|m| m.keys().any(|p| c.contains_key(p)))
        }) {
            continue;
        }
        if check(app, db, ting, &binding).is_err() {
            control::switch(
                db,
                "system",
                &name,
                None,
                Some("Prompt or model role changed. Review and re-enable.".into()),
                None,
            )?;
        }
    }
    Ok(())
}
