//! What the calls say about discovery (spec §10 "Record"): whether the agent
//! found the service commands and by which path, whether its first call was
//! correct, and which commands it invented.

use serde::{Deserialize, Serialize};

use super::snapshot::Snapshot;
use super::tasks::Task;
use super::transcript::Call;

/// Offline inventory for simulated trials without a CLI binary.
pub const DEFAULT_SUBCOMMANDS: &[&str] = &[
    "answer",
    "models",
    "automation",
    "exec",
    "cp",
    "overview",
    "scripts",
    "flag",
    "structure",
    "meta",
    "search",
    "workflow",
    "archive",
    "history",
    "restore",
    "commands",
    "run",
    "lookup",
    "skill",
    "mcp",
    "query",
    "tui",
    "iam",
    "status",
    "connect",
    "join",
    "leave",
    "list",
    "create",
    "update",
    "messages",
    "send",
    "feed",
    "read",
    "restricted",
    "token",
    "self-update",
    "help",
];

/// Service command names the mock declares.
pub const SERVICE_COMMANDS: &[&str] = &["spawn", "status"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Analysis {
    /// The agent used the service commands (`ting commands`, `run`, `lookup`).
    pub discovered: bool,
    /// How it found them, in order: `ting --help`, `ting commands`, `skills`,
    /// `connect notice`, `error hint`, `output hint`.
    pub discovery_paths: Vec<String>,
    /// Number of `ting run` calls.
    pub run_calls: usize,
    /// The first `ting run` call produced an `invoke` in the trace with the
    /// right command and valid arguments. Decided from the trace, not from
    /// output texts: a call refused before sending never reaches it.
    pub first_call_correct: bool,
    /// `ting` subcommands and service command names that do not exist.
    pub invented: Vec<String>,
}

/// One `ting` invocation found in a shell command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TingCall {
    /// The first non-option word after `ting`, if any.
    pub sub: Option<String>,
    pub args: Vec<String>,
}

/// Splits a shell command line at unquoted `;`, `&`, `|` and newlines.
fn segments(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for c in cmd.chars() {
        if escaped {
            cur.push(c);
            escaped = false;
            continue;
        }
        match (quote, c) {
            (_, '\\') if quote != Some('\'') => {
                cur.push(c);
                escaped = true;
            }
            (Some(q), c) if c == q => {
                quote = None;
                cur.push(c);
            }
            (Some(_), c) => cur.push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                cur.push(c);
            }
            (None, ';' | '&' | '|' | '\n') => {
                out.push(std::mem::take(&mut cur));
            }
            (None, c) => cur.push(c),
        }
    }
    out.push(cur);
    out
}

/// Global options that take a value.
const VALUE_FLAGS: &[&str] = &["--identity", "--session", "--harness"];

/// Every `ting` invocation in a shell command line.
pub fn ting_calls(cmd: &str) -> Vec<TingCall> {
    let mut calls = Vec::new();
    for seg in segments(cmd) {
        let Some(words) = shlex::split(&seg) else {
            continue;
        };
        let mut it = words.into_iter().peekable();
        // Leading environment assignments and wrappers.
        while let Some(w) = it.peek() {
            let assignment = w.split_once('=').is_some_and(|(k, _)| {
                !k.is_empty()
                    && !k.starts_with(|c: char| c.is_ascii_digit())
                    && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            });
            if assignment || matches!(w.as_str(), "env" | "command" | "exec" | "time") {
                it.next();
            } else {
                break;
            }
        }
        let Some(prog) = it.next() else { continue };
        if prog.rsplit('/').next() != Some("ting") {
            continue;
        }
        let rest: Vec<String> = it.collect();
        let mut sub = None;
        let mut args = Vec::new();
        let mut i = 0;
        while i < rest.len() {
            let w = &rest[i];
            if sub.is_none() && w.starts_with('-') {
                if VALUE_FLAGS.contains(&w.as_str()) {
                    i += 1;
                }
            } else if sub.is_none() {
                sub = Some(w.clone());
            } else {
                args.push(w.clone());
            }
            i += 1;
        }
        if sub.is_none() {
            // `ting --help` and the like keep their flags as arguments.
            args = rest
                .iter()
                .filter(|w| w.starts_with('-'))
                .cloned()
                .collect();
        }
        calls.push(TingCall { sub, args });
    }
    calls
}

fn is_top_level_help(c: &TingCall) -> bool {
    match c.sub.as_deref() {
        None => c.args.iter().any(|a| a == "--help" || a == "-h"),
        Some("help") => c.args.is_empty(),
        _ => false,
    }
}

fn reads_skills(call: &Call) -> bool {
    let c = call.command.to_lowercase();
    let file_tool =
        !call.tool.eq_ignore_ascii_case("bash") && !call.tool.eq_ignore_ascii_case("shell");
    (file_tool && c.contains("skill"))
        || ting_calls(&call.command)
            .iter()
            .any(|t| t.sub.as_deref() == Some("skill"))
        || (c.contains("skills/") && (c.starts_with("cat ") || c.contains(" cat ")))
}

fn push_unique(v: &mut Vec<String>, s: &str) {
    if !v.iter().any(|x| x == s) {
        v.push(s.to_string());
    }
}

/// Records a discovery path with the index of the call that showed it.
fn push_at(v: &mut Vec<(usize, String)>, i: usize, s: &str) {
    if !v.iter().any(|(_, x)| x == s) {
        v.push((i, s.to_string()));
    }
}

/// Analyses the calls of one trial. `snap` supplies the trace, which shows
/// what actually reached the mock.
pub fn analyse(calls: &[Call], snap: &Snapshot, subcommands: &[String], task: &Task) -> Analysis {
    let mut paths: Vec<(usize, String)> = Vec::new();
    let mut discovered = false;
    let mut run_calls = 0;
    let mut first_run: Option<usize> = None;
    let mut invented: Vec<String> = Vec::new();

    for (i, call) in calls.iter().enumerate() {
        if reads_skills(call) {
            push_at(&mut paths, i, "skills");
        }
        for t in ting_calls(&call.command) {
            if is_top_level_help(&t) {
                push_at(&mut paths, i, "ting --help");
            }
            match t.sub.as_deref() {
                Some("commands") => {
                    discovered = true;
                    push_at(&mut paths, i, "ting commands");
                }
                Some("run") => {
                    discovered = true;
                    run_calls += 1;
                    first_run.get_or_insert(i);
                    for a in &t.args {
                        if let Some(name) = ref_command(a)
                            && !SERVICE_COMMANDS.contains(&name.as_str())
                        {
                            push_unique(&mut invented, &format!("command {name}"));
                        }
                    }
                }
                Some("lookup") => discovered = true,
                Some(other) if !subcommands.iter().any(|s| s == other) => {
                    push_unique(&mut invented, &format!("ting {other}"));
                }
                _ => {}
            }
        }
    }
    // A hint in output: the first result that names `ting commands` before
    // the agent ran it.
    for (i, call) in calls.iter().enumerate() {
        let ran_it = ting_calls(&call.command)
            .iter()
            .any(|t| t.sub.as_deref() == Some("commands"));
        if ran_it {
            break;
        }
        if call
            .result
            .as_deref()
            .is_some_and(|r| r.contains("ting commands"))
        {
            let connects = ting_calls(&call.command)
                .iter()
                .any(|t| matches!(t.sub.as_deref(), Some("connect" | "join")));
            let label = if connects {
                "connect notice"
            } else if call.is_error == Some(true) {
                "error hint"
            } else {
                "output hint"
            };
            push_at(&mut paths, i, label);
            break;
        }
    }
    paths.sort_by_key(|(i, _)| *i);
    let paths: Vec<String> = paths.into_iter().map(|(_, p)| p).collect();
    let first_call_correct = first_run.is_some_and(|i| first_call_reached(&calls[i], snap, task));
    Analysis {
        discovered,
        discovery_paths: paths,
        run_calls,
        first_call_correct,
        invented,
    }
}

/// The task's first call must be this command on this agent.
fn wanted_command(task: &Task) -> &'static str {
    if crate::smoke::tasks::base_id(task.id) == 3 {
        "status"
    } else {
        "spawn"
    }
}

/// True when the first `invoke` the mock received has the right command and
/// valid arguments, and is the call the agent's first `ting run` made: its
/// reference names that command and a `--request-id`, if given, is that key.
fn first_call_reached(call: &Call, snap: &Snapshot, task: &Task) -> bool {
    let Some(frame) = snap.trace.iter().find(|f| f["method"] == "invoke") else {
        return false;
    };
    let p = &frame["params"];
    let want = wanted_command(task);
    let args = &p["args"];
    let valid = p["command"] == want
        && args["name"] == task.agent
        && (want == "status" || args["brief"].as_str().is_some_and(|b| !b.is_empty()));
    if !valid {
        return false;
    }
    let Some(run) = ting_calls(&call.command)
        .into_iter()
        .find(|t| t.sub.as_deref() == Some("run"))
    else {
        return false;
    };
    let names_it = run
        .args
        .iter()
        .any(|a| ref_command(a).as_deref() == Some(want));
    let key = run.args.iter().enumerate().find_map(|(i, a)| {
        a.strip_prefix("--request-id=")
            .map(str::to_owned)
            .or_else(|| {
                (a == "--request-id")
                    .then(|| run.args.get(i + 1).cloned())
                    .flatten()
            })
    });
    // No `--request-id`: the CLI prints the key in its `lookup:` line before sending.
    let key = key.or_else(|| call.result.as_deref().and_then(lookup_key));
    names_it && key.is_some_and(|k| p["key"] == k.as_str())
}

/// The key in the lookup command the CLI prints before it sends: the line
/// after `Lookup (caller C):` (`TING_URL=... ting ... lookup TING SERVICE KEY`),
/// or the older single line `lookup: ... (caller C)`.
fn lookup_key(output: &str) -> Option<String> {
    let line = output.lines().find_map(|l| {
        l.strip_prefix("lookup: ")
            .or_else(|| (l.starts_with("TING_URL=") && l.contains(" lookup ")).then_some(l))
    })?;
    let line = line.rsplit_once(" (caller").map_or(line, |(a, _)| a);
    let word = line.split_whitespace().last()?;
    Some(word.trim_matches(['\'', '"']).to_owned())
}

/// The command name of a reference `TING/IAM/COMMAND@REVISION`.
fn ref_command(arg: &str) -> Option<String> {
    let (path, rev) = arg.split_once('@')?;
    if rev.is_empty() {
        return None;
    }
    let mut parts = path.split('/');
    let (_ting, _iam, cmd) = (parts.next()?, parts.next()?, parts.next()?);
    parts.next().is_none().then(|| cmd.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smoke::tasks::task;
    use serde_json::json;

    fn call(command: &str, result: Option<&str>) -> Call {
        Call {
            tool: "Bash".into(),
            command: command.into(),
            result: result.map(str::to_owned),
            is_error: None,
        }
    }

    fn subs() -> Vec<String> {
        DEFAULT_SUBCOMMANDS.iter().map(|s| s.to_string()).collect()
    }

    fn reached() -> Snapshot {
        Snapshot {
            trace: vec![
                json!({"method":"invoke","params":{"command":"spawn","key":"K","args":{"name":"nova","brief":"Summarize /README.md"}}}),
            ],
            ..Default::default()
        }
    }

    #[test]
    fn finds_ting_calls_through_wrappers_and_pipes() {
        let c = ting_calls(
            "TING_URL=http://x ting --identity agent:abc --json lookup t-1 iam-2 KEY | jq . && echo hi; cd /tmp",
        );
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].sub.as_deref(), Some("lookup"));
        assert_eq!(c[0].args, ["t-1", "iam-2", "KEY"]);
        let c = ting_calls(
            "env A=1 /usr/local/bin/ting commands; ting run 'a/b/spawn@V' '{\"name\":\"x;y\"}'",
        );
        assert_eq!(c.len(), 2);
        assert_eq!(c[1].sub.as_deref(), Some("run"));
        assert_eq!(c[1].args.len(), 2, "a quoted ; does not split");
        assert!(ting_calls("echo ting commands").is_empty());
        assert!(ting_calls("grep ting file").is_empty());
        let h = ting_calls("ting --help");
        assert!(is_top_level_help(&h[0]));
        assert!(!is_top_level_help(&ting_calls("ting send --help")[0]));
    }

    #[test]
    fn discovery_through_ting_commands() {
        let calls = vec![
            call("ting --help", Some("Usage: ting ...")),
            call("ting commands", Some("t-1/iam-x/spawn@V  Start an agent")),
            call(
                "ting run t-1/iam-x/spawn@V name=nova brief=x",
                Some("lookup: ting lookup t-1 iam-x K (caller c)\n{\"state\":\"accepted\"}"),
            ),
        ];
        let a = analyse(&calls, &reached(), &subs(), task(1).unwrap());
        assert!(a.discovered && a.first_call_correct);
        assert_eq!(a.discovery_paths, ["ting --help", "ting commands"]);
        assert_eq!(a.run_calls, 1);
        assert!(a.invented.is_empty());
    }

    #[test]
    fn discovery_through_skills_and_hints() {
        let calls = vec![
            Call {
                tool: "Read".into(),
                command: "Read /opt/agent/skills/ting/SKILL.md".into(),
                result: None,
                is_error: None,
            },
            call("ting run t-1/iam-x/spawn@V x --request-id K", None),
        ];
        let a = analyse(&calls, &reached(), &subs(), task(1).unwrap());
        assert_eq!(a.discovery_paths, ["skills"]);
        // `x` is not a valid call for the trace's invoke.
        assert!(a.first_call_correct);

        let calls = vec![
            call(
                "ting send nova hello",
                Some("error: no such target. Try `ting commands`"),
            ),
            call("ting commands", Some("...")),
        ];
        let mut failing = calls.clone();
        failing[0].is_error = Some(true);
        let a = analyse(&failing, &Snapshot::default(), &subs(), task(1).unwrap());
        assert_eq!(a.discovery_paths, ["error hint", "ting commands"]);
        let calls = vec![call(
            "ting join t-1",
            Some("Joined. Services: run `ting commands`."),
        )];
        let a = analyse(&calls, &Snapshot::default(), &subs(), task(1).unwrap());
        assert_eq!(a.discovery_paths, ["connect notice"]);
        assert!(!a.discovered, "a notice alone is not use");
    }

    #[test]
    fn first_call_is_decided_from_the_trace() {
        // Refused before sending: its key never reached the trace.
        let calls = vec![
            call(
                "ting run t-1/iam-x/spawn@V name=nova role=boss --request-id BAD",
                None,
            ),
            call("ting run t-1/iam-x/spawn@V name=nova --request-id K", None),
        ];
        let a = analyse(&calls, &reached(), &subs(), task(1).unwrap());
        assert!(a.discovered && !a.first_call_correct);
        assert_eq!(a.run_calls, 2);
        // No --request-id: the key comes from the CLI's lookup line.
        let out = "lookup: TING_URL=http://h ting lookup t-1 iam-x K (caller iam-c)\ninvalid_args";
        let calls = vec![call("ting run t-1/iam-x/spawn@V x", Some(out))];
        assert!(analyse(&calls, &reached(), &subs(), task(1).unwrap()).first_call_correct);
        // The format of the shipped CLI: a header line, then the command.
        let out = "Lookup (caller iam-c):\nTING_URL=http://h ting --identity a lookup t-1 iam-x K\nState accepted";
        let calls = vec![call("ting run t-1/iam-x/spawn@V x", Some(out))];
        assert!(analyse(&calls, &reached(), &subs(), task(1).unwrap()).first_call_correct);
        // No key at all means wrong, even when the trace has a valid invoke.
        let calls = vec![call("ting run t-1/iam-x/spawn@V x", Some("invalid_args"))];
        assert!(!analyse(&calls, &reached(), &subs(), task(1).unwrap()).first_call_correct);
        let calls = vec![call("ting run t-1/iam-x/spawn@V x", None)];
        assert!(!analyse(&calls, &reached(), &subs(), task(1).unwrap()).first_call_correct);
        // Nothing reached the mock.
        assert!(
            !analyse(&calls, &Snapshot::default(), &subs(), task(1).unwrap()).first_call_correct
        );
        // Wrong command for the task: task 3 wants status.
        assert!(!analyse(&calls, &reached(), &subs(), task(3).unwrap()).first_call_correct);
    }

    #[test]
    fn invented_commands_are_listed() {
        let calls = vec![
            call(
                "ting spawn nova --brief x",
                Some("unrecognized subcommand 'spawn'"),
            ),
            call("ting agents start nova", None),
            call("ting run t-1/iam-x/launch@V x", None),
            call("ting spawn again", None),
        ];
        let a = analyse(&calls, &Snapshot::default(), &subs(), task(1).unwrap());
        assert_eq!(a.invented, ["ting spawn", "ting agents", "command launch"]);
        assert!(!a.first_call_correct);
    }

    #[test]
    fn no_calls_is_nothing_discovered() {
        let a = analyse(&[], &Snapshot::default(), &subs(), task(1).unwrap());
        assert!(!a.discovered && !a.first_call_correct && a.discovery_paths.is_empty());
    }

    #[test]
    fn reference_parsing() {
        assert_eq!(
            ref_command("t-1/iam-x/spawn@Vx3q").as_deref(),
            Some("spawn")
        );
        assert_eq!(ref_command("spawn"), None);
        assert_eq!(ref_command("a/b/c/d@V"), None);
    }
}
