//! The agent discoverability smoke test. See `README.md` in this crate.

use std::path::PathBuf;

use anyhow::{Context, bail};
use mock_provider::smoke::adapter::CommandAgent;
use mock_provider::smoke::config::Config;
use mock_provider::smoke::judge::{CommandJudge, ReportJudge, StubJudge};
use mock_provider::smoke::score::{self, Expect};
use mock_provider::smoke::tasks::{TASKS, task};
use mock_provider::smoke::trial::{TrialSpec, new_run_id, run_trial, trial_dir};
use mock_provider::smoke::{dry, fixture};

const USAGE: &str = "usage:
  smoke tasks                                  list the tasks and their prompts
  smoke dry   [--out DIR]                      check the harness with simulated agents (no ting needed)
  smoke run   --out DIR [--trials 5] [--tasks 1,2,3,4,5] [--harnesses a,b]
                                               real trials; reads the SMOKE_* and TING_* environment
  smoke score --out DIR [--trials 5]           score the records in DIR against the pass criteria
  smoke reset --task N                         reset the fixture of one task (SMOKE_STATE_DIR, SMOKE_IAM)";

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
            for t in &TASKS {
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
        "reset" => {
            let id: u8 = flag(rest, "--task").context("--task N")?.parse()?;
            let t = task(id).context("no such task")?;
            let state = std::env::var("SMOKE_STATE_DIR").context("SMOKE_STATE_DIR")?;
            let iam = std::env::var("SMOKE_IAM").context("SMOKE_IAM")?;
            fixture::reset(&PathBuf::from(state), t, &iam)?;
            println!("task {id} fixture restored");
            Ok(())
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
            let text = score::render(&s, &records);
            std::fs::write(out.join("score.md"), &text)?;
            std::fs::write(out.join("score.json"), serde_json::to_string_pretty(&s)?)?;
            println!("{text}");
            if s.pass {
                Ok(())
            } else {
                std::process::exit(1)
            }
        }
        "run" => run(rest),
        _ => bail!("{USAGE}"),
    }
}

fn run(rest: &[String]) -> anyhow::Result<()> {
    let get = |k: &str| std::env::var(k).ok();
    Config::require_ting_env(&get)?;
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
        None if std::env::var("SMOKE_JUDGE").as_deref() == Ok("stub") => Box::new(StubJudge),
        None => bail!(
            "set SMOKE_JUDGE_CMD and SMOKE_JUDGE_MODEL for the report judge (SMOKE_JUDGE=stub only for a plumbing check, never for a passing run)"
        ),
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
        }))?,
    )?;
    for h in &cfg.harnesses {
        if only_harnesses
            .as_ref()
            .is_some_and(|o| !o.contains(&h.name))
        {
            continue;
        }
        let agent = CommandAgent { harness: h.clone() };
        for t in &TASKS {
            if only_tasks.as_ref().is_some_and(|o| !o.contains(&t.id)) {
                continue;
            }
            for n in 1..=trials {
                let spec = TrialSpec {
                    run_id: &run_id,
                    harness: &h.name,
                    task: t,
                    n,
                    out_dir: trial_dir(&out, &h.name, t.id, n),
                    state_dir: &cfg.state_dir,
                    iam: &cfg.iam,
                    max_calls: cfg.max_calls,
                    max_seconds: cfg.max_seconds,
                    subcommands: &cfg.subcommands,
                    idle_timeout: cfg.idle_timeout,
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
