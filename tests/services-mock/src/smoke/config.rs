//! Run configuration, read from the environment.
//!
//! | Variable | Meaning |
//! |---|---|
//! | `SMOKE_STATE_DIR` | directory the mock serves from: stores, `trace.jsonl`, `faults.json` |
//! | `SMOKE_IAM` | the mock's service IAM, as given to `mock-provider init` |
//! | `SMOKE_HARNESSES` | comma-separated harness names, for example `a,b` |
//! | `SMOKE_HARNESS_<NAME>_CMD` | shell command template for a harness; `{prompt}` and `{workdir}` are substituted, shell-quoted |
//! | `SMOKE_HARNESS_<NAME>_FORMAT` | `events` (default) or `stream-json` |
//! | `SMOKE_MAX_SECONDS`, `SMOKE_MAX_CALLS` | per-trial bounds; default 600 and 40 |
//! | `SMOKE_MOCK_RESTART_CMD` | optional shell command run after each reset, for example to restart the mock |
//! | `SMOKE_TING_SUBCOMMANDS` | comma-separated `ting` subcommands that exist (default: built in) |
//! | `SMOKE_REFUSAL_PATTERNS` | comma-separated lower-case substrings meaning ting refused a call before sending |
//! | `TING_URL`, `TING_TOKEN` | passed through to the agents; required for real runs |

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, bail};

use super::analysis::{DEFAULT_REFUSALS, DEFAULT_SUBCOMMANDS};
use super::transcript::Format;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Harness {
    pub name: String,
    pub cmd: String,
    pub format: Format,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub state_dir: PathBuf,
    pub iam: String,
    pub harnesses: Vec<Harness>,
    pub max_seconds: u64,
    pub max_calls: usize,
    pub restart_cmd: Option<String>,
    pub subcommands: Vec<String>,
    pub refusals: Vec<String>,
    /// How long to wait for the previous trial's job before a reset.
    pub idle_timeout: Duration,
}

/// `SMOKE_HARNESS_<NAME>_…` with the name upper-cased and non-alphanumerics
/// replaced by `_`.
pub fn harness_var(name: &str, suffix: &str) -> String {
    let n: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("SMOKE_HARNESS_{n}_{suffix}")
}

fn list(v: Option<String>, default: &[&str]) -> Vec<String> {
    match v {
        Some(s) => s
            .split(',')
            .map(|x| x.trim().to_lowercase())
            .filter(|x| !x.is_empty())
            .collect(),
        None => default.iter().map(|s| s.to_string()).collect(),
    }
}

impl Config {
    pub fn from_env() -> anyhow::Result<Self> {
        Self::from_lookup(&|k| std::env::var(k).ok())
    }

    pub fn from_lookup(get: &dyn Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        let need = |k: &str| {
            get(k)
                .filter(|v| !v.is_empty())
                .with_context(|| format!("{k} is not set"))
        };
        let mut harnesses = Vec::new();
        for name in need("SMOKE_HARNESSES")?
            .split(',')
            .map(str::trim)
            .filter(|n| !n.is_empty())
        {
            let var = harness_var(name, "CMD");
            let cmd = need(&var)?;
            let fmt = get(&harness_var(name, "FORMAT")).unwrap_or_else(|| "events".into());
            let format = Format::parse(&fmt).with_context(|| {
                format!(
                    "{}: unknown format {fmt} (events or stream-json)",
                    harness_var(name, "FORMAT")
                )
            })?;
            harnesses.push(Harness {
                name: name.to_string(),
                cmd,
                format,
            });
        }
        if harnesses.is_empty() {
            bail!("SMOKE_HARNESSES names no harness");
        }
        let num = |k: &str, d: u64| -> anyhow::Result<u64> {
            get(k)
                .map(|v| v.parse().with_context(|| format!("{k} must be a number")))
                .unwrap_or(Ok(d))
        };
        Ok(Self {
            state_dir: PathBuf::from(need("SMOKE_STATE_DIR")?),
            iam: need("SMOKE_IAM")?,
            harnesses,
            max_seconds: num("SMOKE_MAX_SECONDS", 600)?,
            max_calls: num("SMOKE_MAX_CALLS", 40)? as usize,
            restart_cmd: get("SMOKE_MOCK_RESTART_CMD").filter(|s| !s.is_empty()),
            subcommands: list(get("SMOKE_TING_SUBCOMMANDS"), DEFAULT_SUBCOMMANDS),
            refusals: list(get("SMOKE_REFUSAL_PATTERNS"), DEFAULT_REFUSALS),
            idle_timeout: Duration::from_secs(40),
        })
    }

    /// Real trials need the tingd URL and a token for the agents.
    pub fn require_ting_env(get: &dyn Fn(&str) -> Option<String>) -> anyhow::Result<()> {
        for k in ["TING_URL", "TING_TOKEN"] {
            if get(k).filter(|v| !v.is_empty()).is_none() {
                bail!("{k} is not set: real trials need the tingd URL and a general token");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| m.get(k).cloned()
    }

    #[test]
    fn reads_harness_templates_and_defaults() {
        let get = env(&[
            ("SMOKE_STATE_DIR", "/s"),
            ("SMOKE_IAM", "iam-x"),
            ("SMOKE_HARNESSES", "a, b-2"),
            ("SMOKE_HARNESS_A_CMD", "agent --prompt {prompt}"),
            ("SMOKE_HARNESS_B_2_CMD", "other {workdir}"),
            ("SMOKE_HARNESS_B_2_FORMAT", "stream-json"),
        ]);
        let c = Config::from_lookup(&get).unwrap();
        assert_eq!(c.harnesses.len(), 2);
        assert_eq!(c.harnesses[0].format, Format::Events);
        assert_eq!(c.harnesses[1].format, Format::StreamJson);
        assert_eq!((c.max_seconds, c.max_calls), (600, 40));
        assert!(c.subcommands.iter().any(|s| s == "commands"));
        assert!(c.restart_cmd.is_none());
    }

    #[test]
    fn reports_what_is_missing() {
        let get = env(&[
            ("SMOKE_STATE_DIR", "/s"),
            ("SMOKE_IAM", "i"),
            ("SMOKE_HARNESSES", "a"),
        ]);
        let e = Config::from_lookup(&get).unwrap_err().to_string();
        assert!(e.contains("SMOKE_HARNESS_A_CMD"), "{e}");
        let get = env(&[("SMOKE_HARNESSES", "a")]);
        assert!(Config::from_lookup(&get).is_err());
        let get = env(&[
            ("SMOKE_STATE_DIR", "/s"),
            ("SMOKE_IAM", "i"),
            ("SMOKE_HARNESSES", "a"),
            ("SMOKE_HARNESS_A_CMD", "x"),
            ("SMOKE_HARNESS_A_FORMAT", "xml"),
        ]);
        assert!(Config::from_lookup(&get).is_err());
    }

    #[test]
    fn real_runs_need_the_ting_env() {
        assert!(Config::require_ting_env(&env(&[("TING_URL", "http://x")])).is_err());
        assert!(
            Config::require_ting_env(&env(&[("TING_URL", "http://x"), ("TING_TOKEN", "t")]))
                .is_ok()
        );
    }
}
