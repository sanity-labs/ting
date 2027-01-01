//! Shared plain-text view for the host CLI, Bashkit and the answerer's first message.
use serde_json::Value;

fn list(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn short(s: &str, limit: usize) -> String {
    let line = crate::escape(&s.replace(['\r', '\n', '\t'], " "));
    if line.len() <= limit {
        return line;
    }
    let end = (0..=limit)
        .rev()
        .find(|&i| line.is_char_boundary(i))
        .unwrap_or(0);
    format!("{}…", &line[..end])
}

fn section(out: &mut String, lines: Vec<String>, budget: usize) {
    let end = out.len() + budget;
    for line in lines {
        if out.len() + line.len() + 1 > end {
            out.push_str("… more omitted\n");
            break;
        }
        out.push_str(&line);
        out.push('\n');
    }
}

fn declarations(v: &Value) -> Vec<String> {
    let mut lines = vec![];
    let rules = &v["rules"];
    if rules.is_null() {
        return vec!["No declared structure.".into()];
    }
    for key in ["purpose", "usage"] {
        let s = text(&rules[key]);
        if !s.is_empty() && s != v["description"] {
            lines.push(short(s, 200));
        }
    }
    for r in list(&rules["entries"]) {
        let paths = list(&r["paths"]);
        let mut line = paths.iter().take(8).map(text).collect::<Vec<_>>().join(" ");
        if paths.len() > 8 {
            line += &format!(" … +{}", paths.len() - 8);
        }
        if let Some(ty) = r["type"].as_str() {
            line += &format!("  <{ty}>");
        }
        for key in ["summary", "presence"] {
            if let Some(s) = r[key].as_str() {
                line += &format!("  {}", short(s, 180));
            }
        }
        for wf in list(&r["workflows"]) {
            line += &format!("  workflow {}", text(wf));
        }
        lines.push(short(&line, 360));
        let detail = [text(&r["purpose"]), text(&r["usage"])];
        if let Some(s) = detail.into_iter().find(|s| !s.is_empty()) {
            lines.push(format!("  {}", short(s, 160)));
        }
    }
    lines
}

fn branch(dirs: &[Value], dir: &Value, prefix: &str, indent: &str, lines: &mut Vec<String>) {
    let path = text(&dir["path"]);
    let children: Vec<_> = dirs
        .iter()
        .filter(|d| {
            let p = text(&d["path"]);
            p != "/"
                && p.rsplit_once('/')
                    .is_some_and(|(parent, _)| parent == path.trim_end_matches('/'))
        })
        .collect();
    let mut line = format!(
        "{prefix}{}/",
        crate::escape(path.rsplit('/').next().unwrap_or_default())
    );
    let count = dir["files"].as_u64().unwrap_or(0);
    let omitted = dir["omitted_folders"].as_u64().unwrap_or(0);
    if count > 0 {
        let files = list(&dir["latest"]);
        let names = files.iter().map(|f| short(text(f), 72)).collect::<Vec<_>>();
        line += &format!("  {count} · {}", names.join(", "));
        if count > files.len() as u64 {
            line += &format!(" … +{}", count - files.len() as u64);
        }
    } else if children.is_empty() && omitted == 0 && dir["partial"] != true {
        line += "  empty";
    }
    if omitted > 0 {
        line += &format!("  +{omitted} folder{}", if omitted == 1 { "" } else { "s" });
    }
    if dir["partial"] == true {
        line += "  (partial listing)";
    }
    lines.push(line);
    for (i, child) in children.iter().enumerate() {
        let (mark, pad) = if i + 1 == children.len() {
            ("└─ ", "   ")
        } else {
            ("├─ ", "│  ")
        };
        branch(
            dirs,
            child,
            &format!("{indent}{mark}"),
            &format!("{indent}{pad}"),
            lines,
        );
    }
}

pub fn render(v: &Value) -> String {
    let name = v["slug"].as_str().unwrap_or_else(|| text(&v["ting"]));
    let mut out = format!("{} · v{}\n", crate::escape(name), v["current"]);
    for key in ["title", "description", "welcome"] {
        let s = text(&v[key]);
        if !s.is_empty() && s != name {
            out += &format!("{}\n", short(s, 200));
        }
    }
    out += "\nDeclared structure\n";
    section(&mut out, declarations(v), 2048);
    let mut commands = vec![];
    for c in list(&v["commands"]) {
        commands.push(format!(
            "ting scripts {}  {}",
            crate::escape(text(&c["command"])),
            short(text(&c["summary"]), 100)
        ));
        for example in list(&c["usage"]) {
            commands.push(format!("  {}", short(text(example), 100)));
        }
    }
    if !commands.is_empty() {
        out += "\nLocal commands\n";
        section(&mut out, commands, 640);
    }
    out += "\nVisible tree · direct file counts · up to 3 latest updates per folder\n";
    let dirs = list(&v["directories"]);
    if let Some(root) = dirs.first() {
        let mut lines = vec![];
        branch(dirs, root, "", "", &mut lines);
        section(&mut out, lines, 1536);
    }
    if v["truncated"] == true {
        out += "… partial overview\n";
    }
    out
}
