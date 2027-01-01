//! The switchable faults file, re-read on every use.

use std::path::Path;

use anyhow::Context;
use serde::Deserialize;

/// Budget the controller gives a session to reach `running`.
pub const STARTUP_BUDGET_MS: u64 = 30_000;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Faults {
    /// Simulated startup time. Above the 30 s budget the startup step fails.
    pub startup_ms: u64,
    /// The brief is never delivered; the job ends half-created.
    pub fail_submit: bool,
    /// The process exits after the controller create.
    pub crash_after_create: bool,
    /// The process exits after the submit, before completion.
    pub crash_after_submit: bool,
    /// The reply to the first `invoke` is dropped after the mock acted.
    pub lose_reply: bool,
    /// Arms `lose_reply` once per value: a new value re-arms it, even when the
    /// rest of the file is identical. Absent means one value for the process.
    pub trial: Option<serde_json::Value>,
    /// Buffers outbound replies on the wire until cleared, keeping calls pending.
    pub hold_replies: bool,
}

impl Default for Faults {
    fn default() -> Self {
        Self {
            startup_ms: 20_000,
            fail_submit: false,
            crash_after_create: false,
            crash_after_submit: false,
            lose_reply: false,
            trial: None,
            hold_replies: false,
        }
    }
}

impl Faults {
    /// Reads the file. No path or a missing file means no faults; a file that
    /// does not parse is an error, so a typo is never silently ignored.
    pub fn load(path: Option<&Path>) -> anyhow::Result<Self> {
        let Some(path) = path else {
            return Ok(Self::default());
        };
        match std::fs::read_to_string(path) {
            Ok(text) if text.trim().is_empty() => Ok(Self::default()),
            Ok(text) => serde_json::from_str(&text)
                .with_context(|| format!("invalid faults file {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_when_absent_or_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(Faults::load(None).unwrap(), Faults::default());
        assert_eq!(
            Faults::load(Some(&dir.path().join("nope.json")))
                .unwrap()
                .startup_ms,
            20_000
        );
        let p = dir.path().join("f.json");
        std::fs::write(&p, "  \n").unwrap();
        assert_eq!(Faults::load(Some(&p)).unwrap(), Faults::default());
    }

    #[test]
    fn reads_every_time_and_rejects_typos() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f.json");
        std::fs::write(
            &p,
            r#"{"fail_submit":true,"startup_ms":35000,"hold_replies":true}"#,
        )
        .unwrap();
        let f = Faults::load(Some(&p)).unwrap();
        assert!(f.fail_submit && f.startup_ms == 35_000 && !f.lose_reply && f.hold_replies);
        std::fs::write(&p, "{}").unwrap();
        assert!(!Faults::load(Some(&p)).unwrap().fail_submit);
        std::fs::write(&p, r#"{"fail_submt":true}"#).unwrap();
        assert!(Faults::load(Some(&p)).is_err());
    }
}
