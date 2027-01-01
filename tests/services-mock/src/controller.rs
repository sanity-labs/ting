//! The simulated session controller, in `controller.sqlite`.
//!
//! It plays the part of the real controller: sessions with unique aliases,
//! a create that has no request ID, and a `submit` that is idempotent by
//! `(session, request_id)`.

use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, params};

use crate::clock::Clock;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub id: i64,
    pub alias: String,
    pub name: String,
    pub role: String,
    pub state: String,
}

#[derive(Debug)]
pub enum CreateError {
    /// The alias is already taken (`ALREADY_EXISTS`).
    AlreadyExists,
    Other(rusqlite::Error),
}

impl From<rusqlite::Error> for CreateError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Other(e)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum StartupError {
    /// The session did not reach `running` inside the budget.
    Timeout,
    /// The session is in the `failed` state.
    Failed,
}

pub struct Controller {
    conn: Connection,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS sessions(
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  alias TEXT NOT NULL UNIQUE,
  name TEXT NOT NULL,
  role TEXT NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('starting','running','failed'))
);
CREATE TABLE IF NOT EXISTS submitted(
  session INTEGER NOT NULL,
  request_id TEXT NOT NULL,
  brief TEXT NOT NULL,
  PRIMARY KEY (session, request_id)
);";

fn row_to_session(r: &rusqlite::Row<'_>) -> rusqlite::Result<Session> {
    Ok(Session {
        id: r.get(0)?,
        alias: r.get(1)?,
        name: r.get(2)?,
        role: r.get(3)?,
        state: r.get(4)?,
    })
}

const COLS: &str = "id, alias, name, role, state";

impl Controller {
    /// Opens (creating if needed) the controller store.
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        let conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(10))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self { conn })
    }

    /// Creates a session in `starting`. There is no request ID.
    pub fn create(&self, alias: &str, name: &str, role: &str) -> Result<Session, CreateError> {
        let n = self.conn.execute(
            "INSERT INTO sessions(alias, name, role, state) VALUES (?1, ?2, ?3, 'starting')
             ON CONFLICT(alias) DO NOTHING",
            params![alias, name, role],
        )?;
        if n == 0 {
            return Err(CreateError::AlreadyExists);
        }
        Ok(self.by_alias(alias)?.expect("just inserted"))
    }

    pub fn by_alias(&self, alias: &str) -> rusqlite::Result<Option<Session>> {
        self.conn
            .query_row(
                &format!("SELECT {COLS} FROM sessions WHERE alias = ?1"),
                [alias],
                row_to_session,
            )
            .optional()
    }

    /// Sessions with this display name, oldest first.
    pub fn by_name(&self, name: &str) -> rusqlite::Result<Vec<Session>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {COLS} FROM sessions WHERE name = ?1 ORDER BY id"
        ))?;
        stmt.query_map([name], row_to_session)?.collect()
    }

    pub fn set_state(&self, id: i64, state: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE sessions SET state = ?2 WHERE id = ?1",
            params![id, state],
        )?;
        Ok(())
    }

    /// Waits for the session to reach `running`. The simulated startup takes
    /// `startup_ms`; above `budget_ms` the wait ends at the budget and the
    /// session is marked `failed`.
    pub fn await_running(
        &self,
        id: i64,
        startup_ms: u64,
        budget_ms: u64,
        clock: &dyn Clock,
    ) -> Result<(), StartupError> {
        let state: String = self
            .conn
            .query_row("SELECT state FROM sessions WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .map_err(|_| StartupError::Failed)?;
        match state.as_str() {
            "running" => return Ok(()),
            "failed" => return Err(StartupError::Failed),
            _ => {}
        }
        clock.sleep(Duration::from_millis(startup_ms.min(budget_ms)));
        if startup_ms <= budget_ms {
            self.set_state(id, "running")
                .map_err(|_| StartupError::Failed)?;
            Ok(())
        } else {
            let _ = self.set_state(id, "failed");
            Err(StartupError::Timeout)
        }
    }

    /// Delivers a brief. One atomic conditional insert on the unique key
    /// `(session, request_id)`, so repeating it never delivers twice.
    /// Returns `true` when this call delivered it.
    pub fn submit(&self, session: i64, request_id: &str, brief: &str) -> rusqlite::Result<bool> {
        let n = self.conn.execute(
            "INSERT INTO submitted(session, request_id, brief) VALUES (?1, ?2, ?3)
             ON CONFLICT(session, request_id) DO NOTHING",
            params![session, request_id, brief],
        )?;
        Ok(n == 1)
    }

    /// The brief recorded as delivered for `(session, request_id)`.
    pub fn submitted(&self, session: i64, request_id: &str) -> rusqlite::Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT brief FROM submitted WHERE session = ?1 AND request_id = ?2",
                params![session, request_id],
                |r| r.get(0),
            )
            .optional()
    }

    pub fn submitted_count(&self, session: i64) -> rusqlite::Result<i64> {
        self.conn.query_row(
            "SELECT COUNT(*) FROM submitted WHERE session = ?1",
            [session],
            |r| r.get(0),
        )
    }

    pub fn session_count(&self) -> rusqlite::Result<i64> {
        self.conn
            .query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))
    }

    /// Test fixture: a session in a chosen state, for example a seeded
    /// `running` agent. The alias is `seed-<name>`.
    pub fn seed(&self, name: &str, role: &str, state: &str) -> rusqlite::Result<Session> {
        let mut alias = format!("seed-{name}");
        let mut n = 1;
        while self.by_alias(&alias)?.is_some() {
            n += 1;
            alias = format!("seed-{name}-{n}");
        }
        self.conn.execute(
            "INSERT INTO sessions(alias, name, role, state) VALUES (?1, ?2, ?3, ?4)",
            params![alias, name, role, state],
        )?;
        Ok(self.by_alias(&alias)?.expect("just inserted"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::RecordingClock;

    fn open() -> (tempfile::TempDir, Controller) {
        let dir = tempfile::tempdir().unwrap();
        let c = Controller::open(&dir.path().join("controller.sqlite")).unwrap();
        (dir, c)
    }

    #[test]
    fn duplicate_alias_is_already_exists() {
        let (_d, c) = open();
        let s = c.create("a1", "nova", "worker").unwrap();
        assert_eq!(s.state, "starting");
        assert!(matches!(
            c.create("a1", "nova", "worker"),
            Err(CreateError::AlreadyExists)
        ));
        assert!(matches!(
            c.create("a1", "other", "reviewer"),
            Err(CreateError::AlreadyExists)
        ));
        assert_eq!(c.session_count().unwrap(), 1);
        // Same display name under another alias is a different session.
        c.create("a2", "nova", "worker").unwrap();
        assert_eq!(c.by_name("nova").unwrap().len(), 2);
    }

    #[test]
    fn submit_is_idempotent_per_session_and_request_id() {
        let (_d, c) = open();
        let a = c.create("a1", "nova", "worker").unwrap();
        let b = c.create("a2", "iris", "worker").unwrap();
        assert!(c.submit(a.id, "K", "brief one").unwrap());
        assert!(!c.submit(a.id, "K", "brief one again").unwrap());
        // Two sessions may use the same request ID; neither loses its brief.
        assert!(c.submit(b.id, "K", "brief two").unwrap());
        assert_eq!(
            c.submitted(a.id, "K").unwrap().as_deref(),
            Some("brief one")
        );
        assert_eq!(
            c.submitted(b.id, "K").unwrap().as_deref(),
            Some("brief two")
        );
        assert_eq!(c.submitted_count(a.id).unwrap(), 1);
        assert_eq!(c.submitted(a.id, "other").unwrap(), None);
    }

    #[test]
    fn startup_within_and_over_budget() {
        let (_d, c) = open();
        let clock = RecordingClock::default();
        let ok = c.create("a1", "nova", "worker").unwrap();
        c.await_running(ok.id, 20_000, 30_000, &clock).unwrap();
        assert_eq!(c.by_alias("a1").unwrap().unwrap().state, "running");
        // Already running: no wait.
        c.await_running(ok.id, 20_000, 30_000, &clock).unwrap();
        let slow = c.create("a2", "iris", "worker").unwrap();
        assert_eq!(
            c.await_running(slow.id, 35_000, 30_000, &clock),
            Err(StartupError::Timeout)
        );
        assert_eq!(c.by_alias("a2").unwrap().unwrap().state, "failed");
        assert_eq!(
            c.await_running(slow.id, 1, 30_000, &clock),
            Err(StartupError::Failed)
        );
        assert_eq!(
            *clock.0.lock().unwrap(),
            vec![Duration::from_millis(20_000), Duration::from_millis(30_000)]
        );
    }
}
