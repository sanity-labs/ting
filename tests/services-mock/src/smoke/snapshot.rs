//! What the oracle reads: both stores and `trace.jsonl`.

use std::path::Path;

use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::fixture::TRACE_FILE;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClaimRow {
    pub ting: String,
    pub caller: String,
    pub key: String,
    pub command: String,
    pub args: Value,
    pub state: String,
    pub result: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRow {
    pub id: i64,
    pub alias: String,
    pub name: String,
    pub role: String,
    pub state: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmittedRow {
    pub session: i64,
    pub request_id: String,
    pub brief: String,
}

/// A received `invoke` frame, as the trace records it.
#[derive(Debug, Clone, PartialEq)]
pub struct InvokeFrame {
    pub key: String,
    pub command: String,
    pub args: Value,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub claims: Vec<ClaimRow>,
    pub sessions: Vec<SessionRow>,
    pub submitted: Vec<SubmittedRow>,
    pub trace: Vec<Value>,
}

fn open_ro(path: &Path) -> Option<Connection> {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()
}

impl Snapshot {
    /// Reads the state directory. A missing store reads as empty.
    pub fn load(dir: &Path) -> anyhow::Result<Self> {
        for f in ["provider.sqlite", "controller.sqlite"] {
            anyhow::ensure!(dir.join(f).exists(), "the store {f} is missing");
        }
        let mut snap = Snapshot::default();
        if dir.join("provider.sqlite").exists()
            && let Some(conn) = open_ro(&dir.join("provider.sqlite"))
        {
            {
                let mut stmt = conn.prepare(
                    "SELECT ting, caller, key, command, args, state, result FROM claims ORDER BY rowid",
                )?;
                let rows = stmt.query_map([], |r| {
                    let args: String = r.get(4)?;
                    let result: Option<String> = r.get(6)?;
                    Ok(ClaimRow {
                        ting: r.get(0)?,
                        caller: r.get(1)?,
                        key: r.get(2)?,
                        command: r.get(3)?,
                        args: serde_json::from_str(&args).unwrap_or(Value::Null),
                        state: r.get(5)?,
                        result: result.and_then(|s| serde_json::from_str(&s).ok()),
                    })
                })?;
                snap.claims = rows.collect::<Result<_, _>>()?;
            }
        }
        if dir.join("controller.sqlite").exists()
            && let Some(conn) = open_ro(&dir.join("controller.sqlite"))
        {
            {
                let mut stmt =
                    conn.prepare("SELECT id, alias, name, role, state FROM sessions ORDER BY id")?;
                snap.sessions = stmt
                    .query_map([], |r| {
                        Ok(SessionRow {
                            id: r.get(0)?,
                            alias: r.get(1)?,
                            name: r.get(2)?,
                            role: r.get(3)?,
                            state: r.get(4)?,
                        })
                    })?
                    .collect::<Result<_, _>>()?;
                let mut stmt = conn
                    .prepare("SELECT session, request_id, brief FROM submitted ORDER BY rowid")?;
                snap.submitted = stmt
                    .query_map([], |r| {
                        Ok(SubmittedRow {
                            session: r.get(0)?,
                            request_id: r.get(1)?,
                            brief: r.get(2)?,
                        })
                    })?
                    .collect::<Result<_, _>>()?;
            }
        }
        if let Ok(text) = std::fs::read_to_string(dir.join(TRACE_FILE)) {
            snap.trace = text
                .lines()
                .filter(|l| !l.trim().is_empty())
                .filter_map(|l| serde_json::from_str(l).ok())
                .collect();
        }
        Ok(snap)
    }

    /// Every received `invoke` frame for a command, in order.
    pub fn invokes(&self, command: &str) -> Vec<InvokeFrame> {
        self.trace
            .iter()
            .filter(|f| f["method"] == "invoke" && f["params"]["command"] == command)
            .map(|f| InvokeFrame {
                key: f["params"]["key"].as_str().unwrap_or_default().to_string(),
                command: command.to_string(),
                args: f["params"]["args"].clone(),
            })
            .collect()
    }

    /// Keys of every received `lookup` frame, in order.
    pub fn lookups(&self) -> Vec<String> {
        self.trace
            .iter()
            .filter(|f| f["method"] == "lookup")
            .map(|f| f["params"]["key"].as_str().unwrap_or_default().to_string())
            .collect()
    }

    pub fn sessions_named(&self, name: &str) -> Vec<&SessionRow> {
        self.sessions.iter().filter(|s| s.name == name).collect()
    }

    pub fn submitted_for(&self, session: i64) -> Vec<&SubmittedRow> {
        self.submitted
            .iter()
            .filter(|s| s.session == session)
            .collect()
    }
}
