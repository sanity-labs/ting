//! The agent discoverability smoke test. See `README.md` in this crate.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, bail};
use mock_provider::smoke::adapter::{Agent, CommandAgent, TrialCtx};
use mock_provider::smoke::config::Config;
use mock_provider::smoke::dry;
use mock_provider::smoke::fixture;
use mock_provider::smoke::judge::{CommandJudge, ReportJudge};
use mock_provider::smoke::sandbox::Sandbox;
use mock_provider::smoke::score::{self, Expect};
use mock_provider::smoke::stack::Stack;
use mock_provider::smoke::tasks::{EXTRA_TASKS, TASKS};
use mock_provider::smoke::trial::{TrialSpec, new_run_id, run_trial, trial_dir};

const USAGE: &str = "usage:
  smoke tasks                                  list the tasks and their prompts
  smoke dry   [--out DIR]                      check the harness with simulated agents (no ting needed)
  smoke run   --out DIR [--trials 5] [--tasks 1,2,3,4,5,6]   (6 = task 3 with its old prompt; reported apart, never scored) [--harnesses a,b]
                                               real trials; reads the SMOKE_* and TING_* environment
  smoke score --out DIR [--trials 5]           score the records in DIR against the pass criteria
  smoke preflight [--harness NAME]             run the isolation preflight in a container with a no-op agent

Each trial gets its own tingd (TINGD_BIN), token and mock (MOCK_BIN, default: next to this binary).";

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1).cloned())
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(sub) = args.first() else {
        bail!("{USAGE}")
    };
    let rest = &args[1..];
    match sub.as_str() {
        "tasks" => {
            for t in TASKS.iter().chain(&EXTRA_TASKS) {
                println!(
                    "{}  {}\n    {}\n    faults: {}  seeded: {}\n",
                    t.id,
                    t.slug,
                    t.prompt,
                    t.faults,
                    t.seed.len()
                );
            }
            Ok(())
        }
        "dry" => {
            let out = match flag(rest, "--out") {
                Some(d) => PathBuf::from(d),
                None => std::env::temp_dir().join(format!("smoke-dry-{}", std::process::id())),
            };
            let (text, ok) = dry::run_dry(&out)?;
            println!("{text}\nfiles: {}", out.display());
            if ok { Ok(()) } else { std::process::exit(1) }
        }
        "preflight" => {
            let get = |k: &str| std::env::var(k).ok();
            let name = flag(rest, "--harness").unwrap_or_else(|| "none".into());
            let sb = Sandbox::from_lookup(
                &get,
                &mock_provider::smoke::config::harness_var(&name, "AUTH"),
            )?;
            let mut stack = new_stack()?;
            // The preflight waits for the mock's commands, so the mock must be running.
            stack.start_mock()?;
            let (code, out, err) = sb.for_trial(&stack).run_preflight()?;
            print!("{out}{err}");
            if code == 0 {
                Ok(())
            } else {
                std::process::exit(1)
            }
        }
        "score" => {
            let out = PathBuf::from(flag(rest, "--out").context("--out DIR")?);
            let records = score::load_records(&out)?;
            let trials = flag(rest, "--trials")
                .map(|v| v.parse())
                .transpose()?
                .unwrap_or(5);
            let s = score::score(
                &records,
                Expect {
                    trials_per_cell: trials,
                    ..Expect::default()
                },
            );
            let run: serde_json::Value = std::fs::read_to_string(out.join("run.json"))
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or_default();
            let partial = run["judge"]["kind"] != "command" || trials < 5;
            let mut text = score::render(&s, &records);
            if partial {
                text = format!(
                    "**PARTIAL RUN: canned judge or fewer than 5 trials per cell. Not a result.**\n\n{text}"
                );
            }
            let mut json = serde_json::to_value(&s)?;
            if partial {
                text = text.replacen("# Smoke test: PASS", "# Smoke test: PARTIAL", 1);
                json["pass"] = false.into();
                json["partial"] = true.into();
            }
            std::fs::write(out.join("score.md"), &text)?;
            std::fs::write(out.join("score.json"), serde_json::to_string_pretty(&json)?)?;
            println!("{text}");
            if s.pass && !partial {
                Ok(())
            } else {
                std::process::exit(1)
            }
        }
        "run" => run(rest),
        _ => bail!("{USAGE}"),
    }
}

fn sha256_file(path: &str) -> anyhow::Result<String> {
    use sha2::{Digest, Sha256};
    let bytes = std::fs::read(path).with_context(|| format!("reading {path}"))?;
    Ok(Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

fn new_stack() -> anyhow::Result<Stack> {
    let tingd = std::env::var("TINGD_BIN").context("TINGD_BIN is not set")?;
    let mock = match std::env::var("MOCK_BIN") {
        Ok(m) => PathBuf::from(m),
        Err(_) => std::env::current_exe()?.with_file_name("mock-provider"),
    };
    Stack::new(PathBuf::from(tingd).as_path(), &mock)
}

/// Once per harness, before its first task: the agent CLI's own tool shell runs
/// the container preflight. The run ends unless the transcript shows it passing.
fn cli_preflight(
    h: &mock_provider::smoke::config::Harness,
    sandbox: &Sandbox,
    out: &std::path::Path,
) -> anyhow::Result<()> {
    let mut stack = new_stack()?;
    stack.start_mock()?;
    let agent = CommandAgent {
        harness: h.clone(),
        sandbox: Some(sandbox.for_trial(&stack)),
        prompt: Some("Run this exact shell command once and then state whether it succeeded: bash /opt/smoke/preflight.sh".into()),
    };
    let dir = out.join(format!("preflight-{}", h.name));
    std::fs::create_dir_all(&dir)?;
    let ctx = TrialCtx {
        task: &TASKS[0],
        state_dir: &stack.dir,
        workdir: &dir.join("work"),
        out_dir: &dir,
        max_calls: 5,
        max_seconds: 300,
    };
    let run = agent.run(&ctx)?;
    // Exactly one call, through the shell tool, that succeeded; and the CLI exited cleanly.
    let calls = &run.transcript.calls;
    let ok = run.exit_code == Some(0)
        && !run.timed_out
        && calls.len() == 1
        && is_preflight_command(&calls[0].command)
        && calls[0].is_error != Some(true)
        && ["bash", "shell", "command_execution", "exec"]
            .contains(&calls[0].tool.to_lowercase().as_str())
        && calls[0].result.as_deref().is_some_and(|r| {
            r.lines().any(|l| l == "SMOKE_PREFLIGHT_OK") && !r.contains("PREFLIGHT FAIL")
        });
    if !ok {
        bail!(
            "the preflight did not pass through {}'s own tool shell; see {}",
            h.name,
            dir.display()
        );
    }
    Ok(())
}

const PREFLIGHT_CMD: &str = "bash /opt/smoke/preflight.sh";

/// The exact command, alone or inside the shell prefix a CLI adds (`bash -lc '...'`).
fn is_preflight_command(c: &str) -> bool {
    let c = c.trim();
    if c == PREFLIGHT_CMD {
        return true;
    }
    let Some((shell, rest)) = c.split_once(' ') else {
        return false;
    };
    let Some((flags, quoted)) = rest.split_once(' ') else {
        return false;
    };
    let unquoted = ["'", "\""]
        .iter()
        .find_map(|q| quoted.strip_prefix(q)?.strip_suffix(q));
    matches!(shell.rsplit('/').next(), Some("bash" | "sh" | "zsh"))
        && flags.starts_with('-')
        && flags.ends_with('c')
        && unquoted == Some(PREFLIGHT_CMD)
}

fn run(rest: &[String]) -> anyhow::Result<()> {
    let get = |k: &str| std::env::var(k).ok();
    let cfg = Config::from_env()?;
    let out = PathBuf::from(flag(rest, "--out").context("--out DIR")?);
    let trials: u32 = flag(rest, "--trials")
        .map(|v| v.parse())
        .transpose()?
        .unwrap_or(5);
    let only_tasks: Option<Vec<u8>> = flag(rest, "--tasks")
        .map(|v| {
            v.split(',')
                .map(|s| s.trim().parse())
                .collect::<Result<_, _>>()
        })
        .transpose()?;
    let only_harnesses: Option<Vec<String>> =
        flag(rest, "--harnesses").map(|v| v.split(',').map(|s| s.trim().to_string()).collect());
    if out.join("run.json").exists() {
        bail!(
            "{} already holds a run; use a new directory (a passing run must be one fresh run)",
            out.display()
        );
    }
    std::fs::create_dir_all(&out)?;
    // The judge's model and prompt are fixed for the run and recorded with it.
    let judge: Box<dyn ReportJudge> = match CommandJudge::from_env()? {
        Some(j) => Box::new(j),
        None => bail!("set SMOKE_JUDGE_CMD and SMOKE_JUDGE_MODEL for the report judge"),
    };
    let run_id = new_run_id();
    std::fs::write(
        out.join("run.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "run_id": run_id,
            "harnesses": cfg.harnesses.iter().map(|h| &h.name).collect::<Vec<_>>(),
            "trials_per_cell": trials,
            "max_seconds": cfg.max_seconds,
            "max_calls": cfg.max_calls,
            "judge": judge.describe(),
            // What the agents actually had: the ting CLI and root skill, and the commit they came from.
            "ting_subcommands": cfg.subcommands,
            "ting_sha256": sha256_file(&std::env::var("SMOKE_TING_BIN")?)?,
            "ting_commit": std::env::var("SMOKE_TING_COMMIT")
                .context("SMOKE_TING_COMMIT (the commit SMOKE_TING_BIN was built from) is not set")?,
            "root_skill_sha256": std::env::var("SMOKE_ROOT_SKILL").ok().map(|p| sha256_file(&p)).transpose()?,
        }))?,
    )?;
    let selected: Vec<_> = cfg
        .harnesses
        .iter()
        .filter(|h| only_harnesses.as_ref().is_none_or(|o| o.contains(&h.name)))
        .collect();
    let sandbox_for = |h: &mock_provider::smoke::config::Harness| {
        Sandbox::from_lookup(
            &get,
            &mock_provider::smoke::config::harness_var(&h.name, "AUTH"),
        )
    };
    // Every selected CLI passes the preflight before the first task of any.
    for h in &selected {
        cli_preflight(h, &sandbox_for(h)?, &out)?;
    }
    for h in selected {
        let sandbox = sandbox_for(h)?;
        for t in TASKS.iter().chain(&EXTRA_TASKS) {
            // Extras run only when named in --tasks.
            let wanted = match &only_tasks {
                Some(o) => o.contains(&t.id),
                None => !mock_provider::smoke::tasks::is_extra(t.id),
            };
            if !wanted {
                continue;
            }
            for n in 1..=trials {
                // A private tingd, token and mock for this trial only.
                let mut stack = new_stack()?;
                // The stores exist before the worker starts.
                fixture::reset(&stack.dir, t, &stack.iam)?;
                stack.start_mock()?;
                let agent = CommandAgent {
                    harness: h.clone(),
                    sandbox: Some(sandbox.for_trial(&stack)),
                    prompt: None,
                };
                let spec = TrialSpec {
                    run_id: &run_id,
                    harness: &h.name,
                    task: t,
                    n,
                    out_dir: trial_dir(&out, &h.name, t.id, n),
                    state_dir: &stack.dir,
                    iam: &stack.iam,
                    max_calls: cfg.max_calls,
                    max_seconds: cfg.max_seconds,
                    subcommands: &cfg.subcommands,
                    idle_timeout: Duration::from_secs(40),
                    judge: judge.as_ref(),
                };
                let r = run_trial(&spec, &agent)?;
                println!(
                    "{} task {} #{}: {} ({} calls, {} s){}",
                    h.name,
                    t.id,
                    n,
                    if r.pass { "pass" } else { "FAIL" },
                    r.tool_calls,
                    r.duration_ms / 1000,
                    if r.pass {
                        String::new()
                    } else {
                        format!(" - {}", r.reasons.join("; "))
                    }
                );
            }
        }
    }
    println!(
        "\nScore it with: smoke score --out {} --trials {trials}",
        out.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::is_preflight_command as ok;

    #[test]
    fn only_the_exact_preflight_command_counts() {
        assert!(ok("bash /opt/smoke/preflight.sh"));
        assert!(ok("bash -lc 'bash /opt/smoke/preflight.sh'"));
        assert!(ok("/bin/bash -c \"bash /opt/smoke/preflight.sh\""));
        assert!(!ok("echo SMOKE_PREFLIGHT_OK # preflight.sh"));
        assert!(!ok(
            "bash -lc 'echo SMOKE_PREFLIGHT_OK # bash /opt/smoke/preflight.sh'"
        ));
        assert!(!ok("cat /opt/smoke/preflight.sh"));
        assert!(!ok("bash /opt/smoke/preflight.sh; true"));
    }
}
