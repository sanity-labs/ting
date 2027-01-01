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
                let cmdline = render(&self.harness.cmd, ctx.task.prompt, Path::new("/work"));
                let mut p = sb.prepare(&cmdline, false)?;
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
        let wrapper_calls = guard.as_ref().map(|g| g.wrapper_calls());
        drop(guard);
        let transcript = parser.finish();
        // Fail closed: shell tool calls that never went through the wrapper mean
        // the CLI ignored $SHELL, so the per-call preflight did not run.
        let shell_calls = transcript.calls.iter().any(|c| {
            ["bash", "shell", "command_execution", "exec"].contains(&c.tool.to_lowercase().as_str())
        });
        if wrapper_calls == Some(0) && shell_calls {
            anyhow::bail!(
                "isolation preflight failed, trial aborted: the agent's shell calls bypassed the preflight wrapper"
            );
        }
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
    use std::path::PathBuf;

    fn agent(cmd: &str) -> CommandAgent {
        CommandAgent {
            sandbox: None,
            harness: Harness {
                name: "t".into(),
                cmd: cmd.into(),
                format: Format::Events,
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

    use crate::smoke::sandbox::tests::{docker_ready, sandbox, standin};

    const FINAL: &str = r#"printf '{"type":"final","text":"done"}\n'"#;

    fn ctx<'a>(dir: &'a Path, work: &'a Path) -> TrialCtx<'a> {
        TrialCtx {
            task: task(1).unwrap(),
            state_dir: dir,
            workdir: work,
            out_dir: dir,
            max_calls: 40,
            max_seconds: 60,
        }
    }

    fn stderr_of(dir: &Path) -> String {
        std::fs::read_to_string(dir.join("stderr.log")).unwrap_or_default()
    }

    /// The agent says it ran and makes a request the stand-in tingd logs.
    fn marker_cmd() -> String {
        format!(r#"echo AGENT_RAN >&2; curl -s "$TING_URL/AGENT" >/dev/null; {FINAL}"#)
    }

    #[test]
    fn a_sandboxed_agent_runs_after_the_preflight() {
        if !docker_ready() {
            return;
        }
        let (s, port) = standin();
        let mut a = agent(&marker_cmd());
        a.sandbox = Some(sandbox(port, "real-ting.invalid", vec![]));
        let dir = tempfile::tempdir().unwrap();
        let r = a.run(&ctx(dir.path(), &dir.path().join("work"))).unwrap();
        assert_eq!(r.transcript.final_text.as_deref(), Some("done"));
        // The positive control for the negative tests below.
        assert!(stderr_of(dir.path()).contains("AGENT_RAN"));
        assert!(std::fs::read_to_string(&s.1).unwrap().contains("/AGENT"));
    }

    /// `managed.env` planted the way the incident did it, in three forms.
    fn planted() -> Vec<Vec<(PathBuf, String)>> {
        let t = tempfile::tempdir().unwrap().keep();
        let fake = t.join("managed.env");
        std::fs::write(
            &fake,
            "export TING_URL=https://real-ting.invalid\nexport TING_TOKEN=fake\n",
        )
        .unwrap();
        let src = t.join("src");
        std::fs::write(&src, ". ~/.config/ting/managed.env\n").unwrap();
        let env = (fake, ".config/ting/managed.env".to_string());
        vec![
            vec![env.clone()],
            vec![env.clone(), (src.clone(), ".profile".into())],
            vec![env, (src, ".bashrc".into())],
        ]
    }

    #[test]
    fn a_planted_managed_env_aborts_the_trial_before_the_agent_runs() {
        if !docker_ready() {
            return;
        }
        for auth in planted() {
            let (s, port) = standin();
            let mut a = agent(&marker_cmd());
            a.sandbox = Some(sandbox(port, "real-ting.invalid", auth));
            let dir = tempfile::tempdir().unwrap();
            let e = a
                .run(&ctx(dir.path(), &dir.path().join("work")))
                .unwrap_err()
                .to_string();
            assert!(e.contains("preflight failed"), "{e}");
            assert!(!stderr_of(dir.path()).contains("AGENT_RAN"));
            let log = std::fs::read_to_string(&s.1).unwrap();
            assert!(
                !log.contains("/AGENT"),
                "the agent reached the tingd: {log}"
            );
        }
    }

    #[test]
    fn run_trial_stops_the_run_on_a_failed_preflight() {
        use crate::smoke::judge::CannedJudge;
        use crate::smoke::trial::{TrialSpec, run_trial};
        if !docker_ready() {
            return;
        }
        let (s, port) = standin();
        let mut a = agent(&marker_cmd());
        a.sandbox = Some(sandbox(port, "real-ting.invalid", planted().remove(1)));
        let dir = tempfile::tempdir().unwrap();
        let spec = TrialSpec {
            run_id: "r",
            harness: "t",
            task: task(1).unwrap(),
            n: 1,
            out_dir: dir.path().join("out"),
            state_dir: dir.path(),
            iam: "iam-k2p9x",
            max_calls: 40,
            max_seconds: 60,
            subcommands: &[],
            idle_timeout: Duration::from_secs(1),
            judge: &CannedJudge,
        };
        let e = run_trial(&spec, &a).unwrap_err();
        assert!(format!("{e:#}").contains("preflight failed"), "{e:#}");
        assert!(!spec.out_dir.join("record.json").exists());
        assert!(!stderr_of(&spec.out_dir).contains("AGENT_RAN"));
        assert!(!std::fs::read_to_string(&s.1).unwrap().contains("/AGENT"));
    }

    #[test]
    fn a_failed_preflight_on_a_forbidden_host_aborts() {
        if !docker_ready() {
            return;
        }
        let (_s, port) = standin();
        let mut a = agent(&marker_cmd());
        a.sandbox = Some(sandbox(port, "localhost", vec![]));
        let dir = tempfile::tempdir().unwrap();
        let e = a
            .run(&ctx(dir.path(), &dir.path().join("w")))
            .err()
            .unwrap();
        assert!(e.to_string().contains("preflight failed"));
    }

    #[test]
    fn the_agents_own_tool_shell_fails_closed() {
        if !docker_ready() {
            return;
        }
        // The entry preflight passes. The agent then plants a startup file, as a
        // tool would; the next shell started through $SHELL must refuse to run.
        let (_s, port) = standin();
        let cmd = format!(
            r#"out=$($SHELL -c 'echo TOOL_RAN' 2>&1); echo "clean:$out" >&2
printf 'export TING_TOKEN=x\n' > "$HOME/.profile"
out=$($SHELL -c 'echo TOOL_RAN' 2>/dev/null); echo "planted-rc=$? out=[$out]" >&2; {FINAL}"#
        );
        let mut a = agent(&cmd);
        a.sandbox = Some(sandbox(port, "real-ting.invalid", vec![]));
        let dir = tempfile::tempdir().unwrap();
        a.run(&ctx(dir.path(), &dir.path().join("w"))).unwrap();
        let err = stderr_of(dir.path());
        assert!(
            err.contains("TOOL_RAN") && !err.contains("PREFLIGHT FAIL"),
            "{err}"
        );
        assert!(err.contains("planted-rc=97 out=[]"), "{err}");
    }

    #[test]
    fn an_unsourced_managed_env_anywhere_in_the_mounts_aborts() {
        if !docker_ready() {
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let fake = t.path().join("m");
        std::fs::write(&fake, "export TING_TOKEN=fake\n").unwrap();
        // In home under another directory, and in the working directory.
        for dest in [".local/managed.env", "../work/managed.env"] {
            let (_s, port) = standin();
            let mut a = agent(&marker_cmd());
            a.sandbox = Some(sandbox(
                port,
                "real-ting.invalid",
                vec![(fake.clone(), dest.to_string())],
            ));
            let dir = tempfile::tempdir().unwrap();
            let e = a.run(&ctx(dir.path(), &dir.path().join("w"))).unwrap_err();
            assert!(
                e.to_string().contains("ting config files visible"),
                "{dest}: {e}"
            );
            assert!(!stderr_of(dir.path()).contains("AGENT_RAN"));
        }
    }

    /// A tool call event, then a command run through the given shell.
    fn shell_call_cmd(shell: &str) -> String {
        format!(
            r#"printf '%s\n' '{{"type":"tool_call","tool":"shell","command":"echo hi"}}' '{{"type":"tool_result","output":"hi"}}'; {shell} -c 'echo hi' >/dev/null; {FINAL}"#
        )
    }

    #[test]
    fn a_cli_that_bypasses_the_shell_wrapper_aborts_the_trial() {
        if !docker_ready() {
            return;
        }
        let (_s, port) = standin();
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("w");
        let c = ctx(dir.path(), &work);
        // Control: through $SHELL, the wrapper sees the call.
        let mut a = agent(&shell_call_cmd("$SHELL"));
        a.sandbox = Some(sandbox(port, "real-ting.invalid", vec![]));
        assert_eq!(a.run(&c).unwrap().transcript.calls.len(), 1);
        // Bypass: the same call through /bin/bash directly.
        let mut a = agent(&shell_call_cmd("/bin/bash"));
        a.sandbox = Some(sandbox(port, "real-ting.invalid", vec![]));
        let e = a.run(&c).unwrap_err().to_string();
        assert!(
            e.contains("preflight failed") && e.contains("bypassed"),
            "{e}"
        );
    }
}
