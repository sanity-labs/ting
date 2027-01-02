//! Discover subscriptions without evaluating module code. The same parse
//! identifies the only import rewritten for the embedded interpreter.
use super::*;
use ruff_python_ast::{
    Expr, Stmt,
    visitor::{self, Visitor},
};
use ruff_text_size::{Ranged, TextRange};

pub(super) struct Hook {
    pub handler: String,
    pub description: String,
    pub target: String,
    pub filters: String,
    pub because: String,
    pub exclude_self: bool,
}
pub(super) struct Processor {
    pub handler: String,
    pub target: String,
    pub flag: String,
    pub concurrency: String,
    pub order: String,
    pub on_failure: String,
}

fn processor(handler: &str, call: &ruff_python_ast::ExprCall) -> Result<Processor> {
    let [target] = call.arguments.args.as_ref() else {
        return Err(invalid("Expected @process with one literal file selector"));
    };
    let raw = string(target).ok_or_else(|| invalid("Expected a literal file selector"))?;
    let target = subscriptions::target_selector(&raw)?;
    if !target.starts_with('/') || below(&target, "/.config") {
        return Err(invalid(
            "Expected an absolute file selector outside /.config",
        ));
    }
    let mut p = Processor {
        handler: handler.into(),
        target,
        flag: String::new(),
        concurrency: "one".into(),
        order: "lexical".into(),
        on_failure: "continue".into(),
    };
    for kw in &call.arguments.keywords {
        let v = string(&kw.value).ok_or_else(|| invalid("Expected literal @process options"))?;
        match kw.arg.as_ref().map(|k| k.as_str()) {
            Some("flag") => p.flag = v,
            Some("order") if matches!(v.as_str(), "lexical" | "createdDate") => p.order = v,
            Some("concurrency") if matches!(v.as_str(), "one" | "folder" | "any") => {
                p.concurrency = v
            }
            Some("on_failure") if matches!(v.as_str(), "pause" | "continue") => p.on_failure = v,
            _ => {
                return Err(invalid(
                    "Expected flag, order='lexical' or 'createdDate', concurrency='one', 'folder' or 'any', on_failure='continue' or 'pause'",
                ));
            }
        }
    }
    check_text(&p.flag, 64, "Processor flag")?;
    Ok(p)
}

pub(super) struct Module {
    pub concurrency: Map<String, String>,
    pub processors: Vec<Processor>,
    pub doc: String,
    pub hooks: Vec<Hook>,
    pub schedules: Vec<timers::Schedule>,
    pub source: String,
}
fn string(e: &Expr) -> Option<String> {
    if let Expr::StringLiteral(s) = e {
        Some(s.value.to_str().to_owned())
    } else {
        None
    }
}
fn doc(body: &[Stmt]) -> String {
    if let Some(Stmt::Expr(s)) = body.first() {
        string(&s.value).unwrap_or_default().trim().to_owned()
    } else {
        String::new()
    }
}
fn literal(e: &Expr) -> bool {
    match e {
        Expr::StringLiteral(_)
        | Expr::NumberLiteral(_)
        | Expr::BooleanLiteral(_)
        | Expr::NoneLiteral(_) => true,
        Expr::List(v) => v.elts.iter().all(literal),
        Expr::Tuple(v) => v.elts.iter().all(literal),
        Expr::Dict(v) => v
            .items
            .iter()
            .all(|i| i.key.as_ref().is_some_and(literal) && literal(&i.value)),
        _ => false,
    }
}
#[derive(Default)]
struct Nested(Option<TextRange>);
impl<'a> Visitor<'a> for Nested {
    fn visit_decorator(&mut self, d: &'a ruff_python_ast::Decorator) {
        self.0 = Some(d.range)
    }
    fn visit_expr(&mut self, e: &'a Expr) {
        if let Expr::Name(n) = e
            && matches!(n.id.as_str(), "subscribe" | "schedule")
        {
            self.0 = Some(n.range)
        }
        visitor::walk_expr(self, e)
    }
}

pub(super) fn parse(path: &str, source: &str) -> Result<Module> {
    let error = |range: TextRange, msg: &str| {
        let start = usize::from(range.start()).min(source.len());
        let line = source[..start].bytes().filter(|b| *b == b'\n').count() + 1;
        let expr: String = source[start..]
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(120)
            .collect();
        invalid(format!("{path}:{line}: {msg} ({expr})"))
    };
    let ast =
        ruff_python_parser::parse_module(source).map_err(|e| error(e.location, &e.to_string()))?;
    actor::display(path, source)?;
    let body = &ast.syntax().body;
    let mut out = Module {
        doc: doc(body),
        concurrency: Map::new(),
        processors: vec![],
        hooks: vec![],
        schedules: vec![],
        source: source.into(),
    };
    let mut names = Set::new();
    let mut imports = vec![];
    let mut process_import = false;
    for (i, s) in body.iter().enumerate() {
        let fail = |m: &str| error(s.range(), m);
        let mut bind = |n: &str| {
            if n == "*" || n.starts_with("_ting") || n.len() > 128 || !names.insert(n.to_owned()) {
                return Err(fail("Duplicate or reserved module name"));
            }
            Ok(())
        };
        match s {
            Stmt::Expr(e) if i == 0 && string(&e.value).is_some() => {}
            Stmt::ImportFrom(f) if f.level == 0 => {
                let ting = f.module.as_ref().is_some_and(|m| m == "ting");
                for a in &f.names {
                    if ting
                        && (a.asname.is_some()
                            || !matches!(
                                a.name.as_str(),
                                "subscribe"
                                    | "process"
                                    | "resource"
                                    | "search"
                                    | "history"
                                    | "workflow"
                                    | "send"
                                    | "signal"
                                    | "schedule"
                                    | "decision"
                                    | "custodian"
                                    | "actor"
                                    | "message"
                                    | "reply"
                            ))
                    {
                        return Err(fail("Unknown or aliased Ting binding"));
                    }
                    let n = a.asname.as_ref().unwrap_or(&a.name).as_str();
                    process_import |= ting && n == "process";
                    if !ting && matches!(n, "subscribe" | "schedule") {
                        return Err(fail("Reserved trigger name"));
                    }
                    bind(n)?;
                }
                if ting {
                    imports.push(f.range)
                }
            }
            Stmt::Import(m) => {
                for a in &m.names {
                    let n = a
                        .asname
                        .as_ref()
                        .map(|s| s.as_str())
                        .unwrap_or_else(|| a.name.as_str().split('.').next().unwrap());
                    if matches!(n, "subscribe" | "schedule") || a.name.as_str() == "ting" {
                        return Err(fail("Use from ting import subscribe"));
                    }
                    bind(n)?;
                }
            }
            Stmt::Assign(a) if a.targets.len() == 1 && literal(&a.value) => {
                let Expr::Name(n) = &a.targets[0] else {
                    return Err(fail("Expected a named constant"));
                };
                if matches!(n.id.as_str(), "subscribe" | "schedule") {
                    return Err(fail("Reserved trigger name"));
                }
                bind(n.id.as_str())?;
            }
            Stmt::FunctionDef(f) => {
                bind(f.name.as_str())?;
                let args = &f.parameters;
                if matches!(f.name.as_str(), "subscribe" | "schedule")
                    || f.is_async
                    || f.returns.is_some()
                    || f.type_params.is_some()
                    || args.iter_non_variadic_params().any(|p| {
                        p.parameter.annotation.is_some() || p.default().is_some_and(|e| !literal(e))
                    })
                    || args.vararg.is_some()
                    || args.kwarg.is_some()
                {
                    return Err(fail("Expected a plain function with literal defaults"));
                }
                let mut nested = Nested::default();
                for stmt in &f.body {
                    nested.visit_stmt(stmt)
                }
                if let Some(r) = nested.0 {
                    return Err(error(r, "Subscriptions must be top-level decorators"));
                }
                let description = doc(&f.body);
                let mut scheduled = false;
                for d in &f.decorator_list {
                    if args.args.len() != 1
                        || !args.kwonlyargs.is_empty()
                        || !args.posonlyargs.is_empty()
                        || args.args[0].default.is_some()
                    {
                        return Err(fail("A handler takes one event argument"));
                    }
                    let bad = |m: &str| error(d.range, m);
                    let Expr::Call(c) = &d.expression else {
                        return Err(bad("Expected @subscribe(target, ...)"));
                    };
                    if out.hooks.len() + out.schedules.len() + out.processors.len() >= 64 {
                        return Err(bad("At most 64 triggers per automation"));
                    }
                    if matches!(c.func.as_ref(), Expr::Name(n) if n.id=="process") {
                        if f.decorator_list.len() != 1 {
                            return Err(bad("A file processor must have its own handler"));
                        }
                        out.processors
                            .push(processor(f.name.as_str(), c).map_err(|e| bad(&e.2))?);
                        continue;
                    }
                    if matches!(c.func.as_ref(), Expr::Name(n) if n.id=="schedule") {
                        if scheduled || c.arguments.args.len() != 1 {
                            return Err(bad(
                                "A handler takes one @schedule with one literal cron expression",
                            ));
                        }
                        scheduled = true;
                        let mut schedule = timers::Schedule {
                            handler: f.name.to_string(),
                            description: description.clone(),
                            cron: string(&c.arguments.args[0])
                                .ok_or_else(|| bad("Expected a literal cron expression"))?,
                            tz: "UTC".to_owned(),
                            missed: "latest".to_owned(),
                            because: summary(&description).to_owned(),
                        };
                        for kw in &c.arguments.keywords {
                            let value = string(&kw.value)
                                .ok_or_else(|| bad("Expected a literal schedule option"))?;
                            match kw.arg.as_ref().map(|n| n.as_str()) {
                                Some("tz") => schedule.tz = value,
                                Some("missed") => schedule.missed = value,
                                Some("because") => schedule.because = value,
                                _ => return Err(bad("Expected tz, missed or because")),
                            }
                        }
                        schedule.validate().map_err(|e| bad(&e.2))?;
                        out.schedules.push(schedule);
                        continue;
                    }
                    if !matches!(c.func.as_ref(),Expr::Name(n) if n.id=="subscribe")
                        || c.arguments.args.len() != 1
                    {
                        return Err(bad("Expected @subscribe with one literal target"));
                    }
                    let raw = string(&c.arguments.args[0])
                        .ok_or_else(|| bad("Expected literal subscription target"))?;
                    let target = if raw == "me" {
                        raw
                    } else {
                        subscriptions::target_selector(&raw).map_err(|e| bad(&e.2))?
                    };
                    let mut exclude_self = false;
                    let mut filters = String::new();
                    let mut because = summary(&description).to_string();
                    for kw in &c.arguments.keywords {
                        match kw.arg.as_ref().map(|n| n.as_str()) {
                            Some("concurrency") => {
                                let mode = string(&kw.value)
                                    .filter(|v| matches!(v.as_str(), "one" | "any"))
                                    .ok_or_else(|| bad("Expected concurrency='one' or 'any'"))?;
                                if out
                                    .concurrency
                                    .insert(f.name.to_string(), mode.clone())
                                    .is_some_and(|old| old != mode)
                                {
                                    return Err(bad(
                                        "Stacked subscriptions must agree on concurrency",
                                    ));
                                }
                            }
                            Some("exclude_self") => {
                                let Expr::BooleanLiteral(v) = &kw.value else {
                                    return Err(bad("Expected a literal boolean"));
                                };
                                exclude_self = v.value;
                            }
                            Some("events") => {
                                let event = |e: &Expr| {
                                    string(e).ok_or_else(|| bad("Expected literal event type"))
                                };
                                let list = match &kw.value {
                                    Expr::List(l) if !l.elts.is_empty() => {
                                        l.elts.iter().map(event).collect::<Result<Vec<_>>>()?
                                    }
                                    e => vec![event(e)?],
                                };
                                filters = subscriptions::normalize(list).map_err(|e| bad(&e.2))?;
                            }
                            Some("because") => {
                                because = string(&kw.value)
                                    .ok_or_else(|| bad("Expected literal because"))?;
                                check_text(&because, 1024, "because").map_err(|e| bad(&e.2))?;
                            }
                            _ => {
                                return Err(bad(
                                    "Expected events, because, exclude_self or concurrency",
                                ));
                            }
                        }
                    }
                    out.hooks.push(Hook {
                        handler: f.name.to_string(),
                        description: description.clone(),
                        target,
                        filters,
                        because,
                        exclude_self,
                    });
                }
            }
            _ => {
                return Err(fail(
                    "Only imports, a docstring, literal constants and functions at module scope",
                ));
            }
        }
    }
    if !out.processors.is_empty() && names.contains("process") && !process_import {
        return Err(invalid(format!(
            "{path}: cannot rebind the process decorator"
        )));
    }
    if out.hooks.is_empty() && out.schedules.is_empty() && out.processors.is_empty() {
        return Err(invalid(format!(
            "{path}: expected at least one @subscribe, @process or @schedule handler"
        )));
    }
    for range in imports.into_iter().rev() {
        // Preserve line numbers and neighboring statements.
        let r = usize::from(range.start())..usize::from(range.end());
        let lines = source[r.clone()].bytes().filter(|b| *b == b'\n').count();
        out.source
            .replace_range(r, &format!("pass{}", "\n".repeat(lines)));
    }
    Ok(out)
}

impl Tree {
    pub(in crate::tree) fn scripts(&mut self, command: Option<String>) -> Result {
        let dir = shell::COMMAND_DIR;
        let paths = match &command {
            Some(c) if !c.contains('/') => vec![child(dir, c)],
            Some(_) => return Err(invalid("Expected a command name")),
            None if self.get(dir)?.is_none() => vec![],
            None => self.children(dir)?,
        };
        let mut items = vec![];
        for p in paths {
            let n = self.node(&p)?;
            if n.file.as_ref().is_none_or(|f| f.binary) {
                continue;
            }
            let data = self.content(&n)?;
            let source =
                std::str::from_utf8(&data).map_err(|_| invalid("Expected UTF-8 command"))?;
            let monty = source
                .lines()
                .next()
                .is_some_and(|l| l.starts_with("#!") && l.trim_end().ends_with("monty"));
            let description = if monty {
                ruff_python_parser::parse_module(source)
                    .map(|m| doc(&m.syntax().body))
                    .unwrap_or_default()
            } else {
                source
                    .lines()
                    .skip(usize::from(source.starts_with("#!")))
                    .map_while(|l| l.strip_prefix('#'))
                    .map(str::trim)
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            let v = json!({"command":name(&p),"path":p,"language":if monty{"monty"}else{"shell"},"description":description,"summary":summary(&description)});
            if command.is_some() {
                return Ok(v);
            }
            items.push(v);
        }
        Ok(json!({"items":items}))
    }
}
