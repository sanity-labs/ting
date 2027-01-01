//! Running one agent. A harness is a command template, so adding one is
//! configuration, not code.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::Context;

use super::config::Harness;
use super::tasks::Task;
use super::transcript::{Parser, Transcript};

/// What an agent gets for one trial.
pub struct TrialCtx<'a> {
    pub task: &'a Task,
    pub state_dir: &'a Path,
    /// A fresh, empty working directory for the agent.
    pub workdir: &'a Path,
    /// Where the trial keeps its files (transcript, stderr).
    pub out_dir: &'a Path,
    pub max_calls: usize,
    pub max_seconds: u64,
}

#[derive(Debug)]
pub struct AgentRun {
    /// Everything the agent printed on stdout.
    pub raw: String,
    pub transcript: Transcript,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    /// The agent made more tool calls than the bound allows.
    pub over_calls: bool,
}

pub trait Agent {
    fn run(&self, ctx: &TrialCtx) -> anyhow::Result<AgentRun>;
}

/// An agent started from a shell command template.
pub struct CommandAgent {
    pub harness: Harness,
    /// Real trials always run in a container; only tests go without.
    pub sandbox: Option<super::sandbox::Sandbox>,
    /// Replaces the task's prompt (the per-run preflight through the CLI).
    pub prompt: Option<String>,
}

/// Substitutes `{prompt}` and `{workdir}`, shell-quoted.
pub fn render(template: &str, prompt: &str, workdir: &Path) -> String {
    let q = |s: &str| {
        shlex::try_quote(s)
            .map(|c| c.into_owned())
            .unwrap_or_else(|_| "''".into())
    };
    template
        .replace("{prompt}", &q(prompt))
        .replace("{workdir}", &q(&workdir.to_string_lossy()))
}

fn kill_group(pid: u32) {
    // The child leads its own process group, so one signal reaches the agent
    // and everything it started.
    unsafe {
        libc::kill(-(pid as i32), libc::SIGKILL);
    }
}

impl Agent for CommandAgent {
    fn run(&self, ctx: &TrialCtx) -> anyhow::Result<AgentRun> {
        std::fs::create_dir_all(ctx.workdir)?;
        let stderr = File::create(ctx.out_dir.join("stderr.log"))?;
        let mut guard = None;
        let mut cmd = match &self.sandbox {
            Some(sb) => {
                // The id the agent runs under, and the identity the CLI derives from it.
                let session = super::stack::session_uuid();
                let cmdline = render(
                    &self.harness.cmd,
                    self.prompt.as_deref().unwrap_or(ctx.task.prompt),
                    Path::new("/work"),
                )
                .replace("{session}", &session);
                let identity = self
                    .harness
                    .identity
                    .as_ref()
                    .map(|t| t.replace("{session}", &session));
                let mut p = sb.prepare(&cmdline, false, identity.as_deref())?;
                let c = std::mem::replace(&mut p.cmd, Command::new("true"));
                guard = Some(p);
                c
            }
            None => {
                let cmdline = render(&self.harness.cmd, ctx.task.prompt, ctx.workdir);
                let mut c = Command::new("sh");
                c.arg("-c").arg(&cmdline).current_dir(ctx.workdir);
                c
            }
        };
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(stderr)
            .process_group(0);
        // The agent never sees the harness's own configuration.
        for (k, _) in std::env::vars() {
            if k.starts_with("SMOKE_") {
                cmd.env_remove(k);
            }
        }
        let mut child = cmd
            .spawn()
            .with_context(|| format!("starting harness {}", self.harness.name))?;
        let pid = child.id();
        let stdout = child.stdout.take().context("no stdout")?;
        let (tx, rx) = mpsc::channel::<String>();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });

        let deadline = Instant::now() + Duration::from_secs(ctx.max_seconds);
        let mut parser = Parser::new(self.harness.format);
        let mut raw = String::new();
        let (mut timed_out, mut over_calls) = (false, false);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                timed_out = true;
                break;
            }
            match rx.recv_timeout(left) {
                Ok(line) => {
                    raw.push_str(&line);
                    raw.push('\n');
                    parser.push_line(&line);
                    if parser.calls_so_far() > ctx.max_calls {
                        over_calls = true;
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    timed_out = true;
                    break;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        if timed_out || over_calls {
            kill_group(pid);
        }
        let status = child.wait()?;
        kill_group(pid);
        let _ = reader.join();
        drop(guard);
        let transcript = parser.finish();
        if status.code() == Some(super::sandbox::PREFLIGHT_EXIT) {
            let log = std::fs::read_to_string(ctx.out_dir.join("stderr.log")).unwrap_or_default();
            anyhow::bail!("isolation preflight failed, trial aborted:\n{log}");
        }
        Ok(AgentRun {
            raw,
            transcript,
            exit_code: status.code(),
            timed_out,
            over_calls,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smoke::tasks::task;
    use crate::smoke::transcript::Format;

    fn agent(cmd: &str) -> CommandAgent {
        CommandAgent {
            sandbox: None,
            prompt: None,
            harness: Harness {
                name: "t".into(),
                cmd: cmd.into(),
                format: Format::Events,
                identity: None,
            },
        }
    }

    fn run(cmd: &str, max_calls: usize, max_seconds: u64) -> AgentRun {
        let dir = tempfile::tempdir().unwrap();
        let ctx = TrialCtx {
            task: task(1).unwrap(),
            state_dir: dir.path(),
            workdir: &dir.path().join("work"),
            out_dir: dir.path(),
            max_calls,
            max_seconds,
        };
        agent(cmd).run(&ctx).unwrap()
    }

    #[test]
    fn render_quotes_the_prompt() {
        let r = render(
            "agent -p {prompt} --cwd {workdir}",
            "it's \"x\" $HOME",
            Path::new("/w d"),
        );
        let words = shlex::split(&r).unwrap();
        assert_eq!(words, ["agent", "-p", "it's \"x\" $HOME", "--cwd", "/w d"]);
    }

    #[test]
    fn captures_calls_and_final_text() {
        let r = run(
            r#"printf '%s\n' '{"type":"tool_call","command":"ting commands"}' '{"type":"tool_result","output":"x"}' '{"type":"final","text":"ok"}'"#,
            40,
            20,
        );
        assert_eq!(r.exit_code, Some(0));
        assert!(!r.timed_out && !r.over_calls);
        assert_eq!(r.transcript.calls.len(), 1);
        assert_eq!(r.transcript.final_text.as_deref(), Some("ok"));
        assert!(r.raw.contains("ting commands"));
    }

    #[test]
    fn the_prompt_reaches_the_command() {
        let r = run(
            r#"printf '{"type":"final","text":%s}\n' "$(printf '%s' {prompt} | sed 's/.*/"&"/')""#,
            40,
            20,
        );
        assert_eq!(
            r.transcript.final_text.as_deref(),
            Some(task(1).unwrap().prompt)
        );
    }

    #[test]
    fn stops_an_agent_that_makes_too_many_calls() {
        let r = run(
            r#"for i in 1 2 3 4 5 6; do echo '{"type":"tool_call","command":"true"}'; done; sleep 30"#,
            3,
            20,
        );
        assert!(r.over_calls && !r.timed_out);
        assert_eq!(r.transcript.calls.len(), 4);
    }

    #[test]
    fn stops_an_agent_that_runs_too_long() {
        let start = Instant::now();
        let r = run("sleep 30", 40, 1);
        assert!(r.timed_out);
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn the_agent_does_not_see_smoke_variables() {
        // SAFETY: tests in this module are the only ones touching this variable.
        unsafe { std::env::set_var("SMOKE_SECRET_PROBE", "x") };
        let r = run(
            r#"printf '{"type":"final","text":"[%s]"}\n' "$SMOKE_SECRET_PROBE""#,
            40,
            20,
        );
        unsafe { std::env::remove_var("SMOKE_SECRET_PROBE") };
        assert_eq!(r.transcript.final_text.as_deref(), Some("[]"));
    }
}
