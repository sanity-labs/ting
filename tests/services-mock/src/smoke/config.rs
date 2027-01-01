//! Run configuration, read from the environment.
//!
//! | Variable | Meaning |
//! |---|---|
//! | `SMOKE_HARNESSES` | comma-separated harness names, for example `a,b` |
//! | `SMOKE_HARNESS_<NAME>_CMD` | shell command template for a harness; `{prompt}` and `{workdir}` are substituted, shell-quoted |
//! | `SMOKE_HARNESS_<NAME>_IDENTITY` | the identity the ting CLI uses inside the agent, with `{session}` (for example `claude:{session}`); `{session}` in the command is the same id |
//! | `SMOKE_HARNESS_<NAME>_FORMAT` | `events` (default) or `stream-json` |
//! | `SMOKE_MAX_SECONDS`, `SMOKE_MAX_CALLS` | per-trial bounds; default 600 and 40 |
//! | `SMOKE_TING_SUBCOMMANDS` | comma-separated `ting` subcommands that exist (default from `SMOKE_TING_BIN --help`) |

use anyhow::{Context, bail};

use super::analysis::DEFAULT_SUBCOMMANDS;
use super::transcript::Format;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Harness {
    pub name: String,
    pub cmd: String,
    pub format: Format,
    /// The identity the CLI derives inside the agent, with `{session}` for the id the
    /// harness gives the agent, e.g. `claude:{session}`. The trial joins it before the start.
    pub identity: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub harnesses: Vec<Harness>,
    pub max_seconds: u64,
    pub max_calls: usize,
    pub subcommands: Vec<String>,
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

// Read the same CLI the harness mounts so new commands count as real.
fn subcommands(get: &dyn Fn(&str) -> Option<String>) -> anyhow::Result<Vec<String>> {
    if let Some(names) = get("SMOKE_TING_SUBCOMMANDS") {
        let names: Vec<_> = names
            .split(',')
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        if names.is_empty() {
            bail!("SMOKE_TING_SUBCOMMANDS is empty");
        }
        return Ok(names);
    }
    let Some(bin) = get("SMOKE_TING_BIN") else {
        return Ok(DEFAULT_SUBCOMMANDS.iter().map(|s| s.to_string()).collect());
    };
    let output = std::process::Command::new(bin)
        .env_clear()
        .arg("--help")
        .output()
        .context("running SMOKE_TING_BIN --help")?;
    if !output.status.success() {
        bail!("SMOKE_TING_BIN --help failed with {}", output.status);
    }
    let help = std::str::from_utf8(&output.stdout)?;
    let names: Vec<_> = help
        .lines()
        .skip_while(|line| line.trim() != "Commands:")
        .skip(1)
        .take_while(|line| line.starts_with("  "))
        .filter_map(|line| line.strip_prefix("  "))
        .filter(|line| !line.starts_with(char::is_whitespace))
        .filter_map(|line| line.split_whitespace().next().map(str::to_owned))
        .collect();
    if !["commands", "run", "lookup"]
        .iter()
        .all(|cmd| names.iter().any(|s| s == cmd))
    {
        bail!(
            "Cannot identify service commands in SMOKE_TING_BIN --help. Set SMOKE_TING_SUBCOMMANDS explicitly."
        );
    }
    Ok(names)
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
                identity: get(&harness_var(name, "IDENTITY")).filter(|v| !v.is_empty()),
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
            harnesses,
            max_seconds: num("SMOKE_MAX_SECONDS", 600)?,
            max_calls: num("SMOKE_MAX_CALLS", 40)? as usize,
            subcommands: subcommands(get)?,
        })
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
    }

    #[test]
    fn reports_what_is_missing() {
        let get = env(&[("SMOKE_HARNESSES", "a")]);
        let e = Config::from_lookup(&get).unwrap_err().to_string();
        assert!(e.contains("SMOKE_HARNESS_A_CMD"), "{e}");
        let get = env(&[("SMOKE_HARNESSES", "a")]);
        assert!(Config::from_lookup(&get).is_err());
        let get = env(&[
            ("SMOKE_HARNESSES", "a"),
            ("SMOKE_HARNESS_A_CMD", "x"),
            ("SMOKE_HARNESS_A_FORMAT", "xml"),
        ]);
        assert!(Config::from_lookup(&get).is_err());
    }
}
