//! The provider store (`provider.sqlite`): claims, jobs and the recovery rules.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::canon::canonicalize;
use crate::controller::Controller;
use crate::error::RpcError;
use crate::states;

/// Rows the claims table may hold before new claims are refused (error 1003).
pub const DEFAULT_CLAIMS_CAP: usize = 100_000;

pub const ROLES: [&str; 2] = ["worker", "reviewer"];

const SCHEMA: &str = "
CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE claims(
  ting TEXT NOT NULL, caller TEXT NOT NULL, key TEXT NOT NULL,
  command TEXT NOT NULL, args TEXT NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('claimed','done','failed')),
  result TEXT,
  PRIMARY KEY (ting, caller, key)
);
CREATE TABLE jobs(
  ting TEXT NOT NULL, caller TEXT NOT NULL, key TEXT NOT NULL,
  alias TEXT NOT NULL, brief TEXT NOT NULL, role TEXT NOT NULL,
  step TEXT NOT NULL,
  PRIMARY KEY (ting, caller, key)
);";

/// One `invoke` call, as ting sends it (spec §4, §8).
#[derive(Debug, Clone)]
pub struct Invoke {
    pub ting: String,
    pub caller: String,
    pub key: String,
    pub command: String,
    pub args: Value,
}

/// One `lookup` call.
#[derive(Debug, Clone)]
pub struct Lookup {
    pub ting: String,
    pub caller: String,
    pub key: String,
}

/// A job row, as the worker reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub ting: String,
    pub caller: String,
    pub key: String,
    pub alias: String,
    pub brief: String,
    pub role: String,
    /// The last committed step: `claimed`, `create`, `startup` or `submit`.
    pub step: String,
    /// The display name, from the claim's arguments.
    pub name: String,
}

#[derive(Debug, Clone)]
pub struct Provider {
    pub provider_path: PathBuf,
    pub controller_path: PathBuf,
    pub iam: String,
    pub claims_cap: usize,
}

/// The alias a job uses for its session: a hash of ting, caller and key.
pub fn job_alias(ting: &str, caller: &str, key: &str) -> String {
    let mut h = Sha256::new();
    for part in [ting, caller, key] {
        h.update((part.len() as u64).to_be_bytes());
        h.update(part.as_bytes());
    }
    let digest = h.finalize();
    let hex: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    format!("job-{hex}")
}

fn unavailable<E>(_: E) -> RpcError {
    RpcError::claims_unavailable()
}

impl Provider {
    pub fn new(dir: &Path, iam: &str) -> Self {
        Self {
            provider_path: dir.join("provider.sqlite"),
            controller_path: dir.join("controller.sqlite"),
            iam: iam.to_string(),
            claims_cap: DEFAULT_CLAIMS_CAP,
        }
    }

    /// `mock-provider init`: the only thing that creates `provider.sqlite`.
    /// It records the service IAM. Running it again for the same IAM is a
    /// no-op; a different IAM is refused.
    pub fn init(path: &Path, iam: &str) -> anyhow::Result<()> {
        if path.exists() {
            let conn = Connection::open(path)?;
            let recorded: Option<String> = conn
                .query_row("SELECT value FROM meta WHERE key = 'iam'", [], |r| r.get(0))
                .optional()
                .context("existing file is not a provider store")?;
            if recorded.as_deref() == Some(iam) {
                return Ok(());
            }
            bail!("{} already records another service IAM", path.display());
        }
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.execute_batch(SCHEMA)?;
        conn.execute("INSERT INTO meta(key, value) VALUES ('iam', ?1)", [iam])?;
        Ok(())
    }

    /// Opens the store for one call. A missing file, a file that is not a
    /// provider store or one recording a different IAM is "unavailable".
    /// The file is never created here.
    pub fn open(&self) -> Result<Connection, RpcError> {
        let conn = Connection::open_with_flags(
            &self.provider_path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(unavailable)?;
        conn.busy_timeout(Duration::from_secs(10))
            .map_err(unavailable)?;
        let recorded: Option<String> = conn
            .query_row("SELECT value FROM meta WHERE key = 'iam'", [], |r| r.get(0))
            .optional()
            .map_err(unavailable)?;
        if recorded.as_deref() != Some(self.iam.as_str()) {
            return Err(RpcError::claims_unavailable());
        }
        Ok(conn)
    }

    /// The file the single worker holds an exclusive `flock` on.
    pub fn worker_lock_path(&self) -> PathBuf {
        let mut p = self.provider_path.clone().into_os_string();
        p.push(".worker");
        PathBuf::from(p)
    }

    /// Recovery rules for an `invoke`, in the order of spec §9, in one
    /// transaction.
    pub fn invoke(&self, req: &Invoke) -> Result<Value, RpcError> {
        let parsed = ParsedArgs::parse(&req.command, &req.args)?;
        let canonical = canonicalize(&req.args);
        let mut conn = self.open()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(unavailable)?;

        // 1. Read the scoped claim.
        let claim = read_claim(&tx, &req.ting, &req.caller, &req.key).map_err(unavailable)?;
        if let Some(claim) = claim {
            // 2. Different command or arguments: key_reused.
            if claim.command != req.command || claim.args != canonical {
                return Err(RpcError::key_reused());
            }
            // 3. A recorded done/failed result is returned unchanged.
            if let Some(result) = claim.terminal_result() {
                return Ok(result);
            }
            // 4. A job means started; no job means stranded, never scheduling work.
            return Ok(
                if job_exists(&tx, &req.ting, &req.caller, &req.key).map_err(unavailable)? {
                    states::started(&req.command)
                } else {
                    states::stranded(&req.command)
                },
            );
        }

        // 5. No claim: capacity first (only a new claim checks it).
        let count: i64 = tx
            .query_row("SELECT COUNT(*) FROM claims", [], |r| r.get(0))
            .map_err(unavailable)?;
        if count as usize >= self.claims_cap {
            return Err(RpcError::claims_full());
        }
        match parsed {
            ParsedArgs::Spawn { name, brief, role } => {
                tx.execute(
                    "INSERT INTO claims(ting, caller, key, command, args, state, result)
                     VALUES (?1, ?2, ?3, ?4, ?5, 'claimed', NULL)",
                    params![req.ting, req.caller, req.key, req.command, canonical],
                )
                .map_err(unavailable)?;
                tx.execute(
                    "INSERT INTO jobs(ting, caller, key, alias, brief, role, step)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'claimed')",
                    params![
                        req.ting,
                        req.caller,
                        req.key,
                        job_alias(&req.ting, &req.caller, &req.key),
                        brief,
                        role
                    ],
                )
                .map_err(unavailable)?;
                tx.commit().map_err(unavailable)?;
                Ok(states::accepted(
                    "spawn",
                    &format!("Starting {name} ({role})."),
                ))
            }
            ParsedArgs::Status { name } => {
                // Acts in this transaction: reads the controller, stores the result.
                let text = self.status_text(&name)?;
                let result = states::done("status", &text);
                tx.execute(
                    "INSERT INTO claims(ting, caller, key, command, args, state, result)
                     VALUES (?1, ?2, ?3, ?4, ?5, 'done', ?6)",
                    params![
                        req.ting,
                        req.caller,
                        req.key,
                        req.command,
                        canonical,
                        result.to_string()
                    ],
                )
                .map_err(unavailable)?;
                tx.commit().map_err(unavailable)?;
                Ok(result)
            }
        }
    }

    /// Recovery rules for a `lookup`: steps 1, 3 and 4; a miss is `none`.
    pub fn lookup(&self, req: &Lookup) -> Result<Value, RpcError> {
        let mut conn = self.open()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(unavailable)?;
        let Some(claim) = read_claim(&tx, &req.ting, &req.caller, &req.key).map_err(unavailable)?
        else {
            return Ok(states::none());
        };
        if let Some(result) = claim.terminal_result() {
            return Ok(result);
        }
        Ok(
            if job_exists(&tx, &req.ting, &req.caller, &req.key).map_err(unavailable)? {
                states::started(&claim.command)
            } else {
                states::stranded(&claim.command)
            },
        )
    }

    fn status_text(&self, name: &str) -> Result<String, RpcError> {
        let controller = Controller::open(&self.controller_path).map_err(unavailable)?;
        let sessions = controller.by_name(name).map_err(unavailable)?;
        if sessions.is_empty() {
            return Err(RpcError::no_such_agent(name));
        }
        // Several sessions may share a display name: name every match, newest
        // first, at most 10, plus a count. Never pick one silently.
        let word = |s: &str| match s {
            "running" => "running",
            "starting" => "starting",
            _ => "failed",
        };
        if let [only] = sessions.as_slice() {
            return Ok(match word(&only.state) {
                "running" => format!("{name} is running."),
                "starting" => format!("{name} is starting."),
                _ => format!("{name} has failed."),
            });
        }
        let n = sessions.len();
        let listed: Vec<&str> = sessions
            .iter()
            .rev()
            .take(10)
            .map(|s| word(&s.state))
            .collect();
        let more = if n > listed.len() {
            format!(" (newest {} shown)", listed.len())
        } else {
            String::new()
        };
        Ok(format!(
            "{n} agents named {name}: {}{more}",
            listed.join(", ")
        ))
    }

    /// Oldest job, for the worker.
    pub fn next_job(&self) -> anyhow::Result<Option<Job>> {
        let conn = self.open().map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(conn
            .query_row(
                "SELECT j.ting, j.caller, j.key, j.alias, j.brief, j.role, j.step, c.args
                 FROM jobs j JOIN claims c USING (ting, caller, key)
                 ORDER BY j.rowid LIMIT 1",
                [],
                |r| {
                    let args: String = r.get(7)?;
                    let name = serde_json::from_str::<Value>(&args)
                        .ok()
                        .and_then(|v| v.get("name").and_then(Value::as_str).map(str::to_owned))
                        .unwrap_or_default();
                    Ok(Job {
                        ting: r.get(0)?,
                        caller: r.get(1)?,
                        key: r.get(2)?,
                        alias: r.get(3)?,
                        brief: r.get(4)?,
                        role: r.get(5)?,
                        step: r.get(6)?,
                        name,
                    })
                },
            )
            .optional()?)
    }

    /// Commits a step: the job's last committed step advances.
    pub fn commit_step(&self, job: &Job, step: &str) -> anyhow::Result<()> {
        let conn = self.open().map_err(|e| anyhow::anyhow!("{e}"))?;
        conn.execute(
            "UPDATE jobs SET step = ?4 WHERE ting = ?1 AND caller = ?2 AND key = ?3",
            params![job.ting, job.caller, job.key, step],
        )?;
        Ok(())
    }

    /// Completion: writes the terminal result to the claim and removes the
    /// job, all in one transaction. A claim that already has a terminal
    /// result is left alone, so an outcome is recorded once.
    pub fn complete(&self, job: &Job, result: &Value) -> anyhow::Result<()> {
        let mut conn = self.open().map_err(|e| anyhow::anyhow!("{e}"))?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let state = result["state"].as_str().context("result has no state")?;
        tx.execute(
            "UPDATE claims SET state = ?4, result = ?5
             WHERE ting = ?1 AND caller = ?2 AND key = ?3 AND result IS NULL",
            params![job.ting, job.caller, job.key, state, result.to_string()],
        )?;
        tx.execute(
            "DELETE FROM jobs WHERE ting = ?1 AND caller = ?2 AND key = ?3",
            params![job.ting, job.caller, job.key],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Test fixture: a claim with no job and no outcome, to exercise `stranded`.
    pub fn insert_stranded_claim(
        &self,
        ting: &str,
        caller: &str,
        key: &str,
        command: &str,
        args: &Value,
    ) -> anyhow::Result<()> {
        let conn = self.open().map_err(|e| anyhow::anyhow!("{e}"))?;
        conn.execute(
            "INSERT INTO claims(ting, caller, key, command, args, state, result)
             VALUES (?1, ?2, ?3, ?4, ?5, 'claimed', NULL)",
            params![ting, caller, key, command, canonicalize(args)],
        )?;
        Ok(())
    }
}

struct Claim {
    command: String,
    args: String,
    result: Option<String>,
}

impl Claim {
    /// The stored result when it is `done` or `failed`, exactly as stored.
    fn terminal_result(&self) -> Option<Value> {
        let v: Value = serde_json::from_str(self.result.as_deref()?).ok()?;
        matches!(v["state"].as_str(), Some("done" | "failed")).then_some(v)
    }
}

fn read_claim(
    conn: &Connection,
    ting: &str,
    caller: &str,
    key: &str,
) -> rusqlite::Result<Option<Claim>> {
    conn.query_row(
        "SELECT command, args, result FROM claims WHERE ting = ?1 AND caller = ?2 AND key = ?3",
        params![ting, caller, key],
        |r| {
            Ok(Claim {
                command: r.get(0)?,
                args: r.get(1)?,
                result: r.get(2)?,
            })
        },
    )
    .optional()
}

fn job_exists(conn: &Connection, ting: &str, caller: &str, key: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM jobs WHERE ting = ?1 AND caller = ?2 AND key = ?3)",
        params![ting, caller, key],
        |r| r.get(0),
    )
}

/// Arguments checked against the declared commands. Ting has already
/// validated them; this guards the mock against a caller that did not.
enum ParsedArgs {
    Spawn {
        name: String,
        brief: String,
        role: String,
    },
    Status {
        name: String,
    },
}

impl ParsedArgs {
    fn parse(command: &str, args: &Value) -> Result<Self, RpcError> {
        let obj = args
            .as_object()
            .ok_or_else(|| RpcError::invalid_params("args must be an object"))?;
        let text = |field: &str| -> Result<String, RpcError> {
            obj.get(field)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| RpcError::invalid_params(format!("`{field}` must be text")))
        };
        let allowed: &[&str] = match command {
            "spawn" => &["name", "brief", "role"],
            "status" => &["name"],
            other => {
                return Err(RpcError::invalid_params(format!(
                    "unknown command `{other}`"
                )));
            }
        };
        if let Some(extra) = obj.keys().find(|k| !allowed.contains(&k.as_str())) {
            return Err(RpcError::invalid_params(format!(
                "unknown argument `{extra}`"
            )));
        }
        let name = text("name")?;
        if command == "status" {
            return Ok(Self::Status { name });
        }
        let brief = text("brief")?;
        let role = match obj.get("role") {
            None => "worker".to_string(),
            Some(_) => text("role")?,
        };
        if !ROLES.contains(&role.as_str()) {
            return Err(RpcError::invalid_params(
                "`role` must be worker or reviewer",
            ));
        }
        Ok(Self::Spawn { name, brief, role })
    }
}
