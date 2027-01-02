use super::*;
use rusqlite::OpenFlags;
use std::{collections::HashMap, time::Instant};

// Request handlers already run on Tokio's blocking pool. Pin a connection
// only for the duration of a job, with one independent lock per database.
#[derive(Default)]
struct Slot {
    db: Option<Connection>,
    last_use: Option<Instant>,
}
struct Reader {
    ting: String,
    db: Connection,
    last_use: Instant,
}

#[derive(Clone)]
pub struct Pool {
    pub(crate) dir: PathBuf,
    idle: Duration,
    actors: bool,
    readers: Arc<Mutex<Vec<Reader>>>,
    slots: Arc<Mutex<HashMap<String, Arc<Mutex<Slot>>>>>,
}
impl Pool {
    pub fn new(dir: PathBuf, idle: Duration) -> Self {
        Self {
            dir,
            idle,
            actors: false,
            readers: Default::default(),
            slots: Default::default(),
        }
    }
    pub fn actors(dir: PathBuf, idle: Duration) -> Self {
        Self {
            actors: true,
            ..Self::new(dir, idle)
        }
    }
    pub fn exists(&self, id: &str) -> Result<bool> {
        self.path(id)?.try_exists().map_err(|_| unavailable())
    }
    pub(crate) fn path(&self, id: &str) -> Result<PathBuf> {
        if !valid(id, if self.actors { "iam-" } else { "t-" }, 5) {
            return Err(missing());
        }
        Ok(self.dir.join(format!("{id}.sqlite")))
    }
    pub fn initialize(&self, id: &str, creator: Option<&str>) -> Result<()> {
        let db = Connection::open(self.path(id)?)?;
        let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version == 0 {
            db.execute_batch(include_str!("ting.sql"))?;
            db.execute_batch(include_str!("tree/schema.sql"))?;
            tree::initialize(&db, creator)?;
            db.execute("INSERT INTO identity(id) VALUES(?)", [id])?;
            db.execute_batch("COMMIT")?;
        }
        migrate(&db, id)
    }
    // Lock order during service is actor -> ting -> registry. No caller
    // holding the registry lock may enter either pool.
    pub fn run<T>(&self, id: &str, job: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        let path = self.path(id)?;
        let slot = self
            .slots
            .lock()
            .map_err(|_| unavailable())?
            .entry(id.to_owned())
            .or_default()
            .clone();
        let mut state = slot.lock().map_err(|_| unavailable())?;
        let result = (|| {
            if state.db.is_none() {
                state.db = Some(open(&path, id).map_err(|err| {
                    eprintln!("Cannot open {id}: {err:?}");
                    unavailable()
                })?);
            }
            job(state.db.as_mut().ok_or_else(unavailable)?)
        })();
        state.last_use = Some(Instant::now());
        result
    }

    // Cache handles, never snapshots. Readers need no writer lock.
    pub fn reader(&self, ting: &str) -> Result<Connection> {
        {
            let mut idle = self.readers.lock().map_err(|_| unavailable())?;
            if let Some(i) = idle.iter().rposition(|r| r.ting == ting) {
                return Ok(idle.swap_remove(i).db);
            }
        }
        let db = Connection::open_with_flags(self.path(ting)?, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        verify(&db, ting)?;
        db.execute_batch("PRAGMA temp_store=MEMORY")?;
        Ok(db)
    }

    pub fn recycle(&self, ting: String, db: Connection) {
        if db.is_autocommit()
            && let Ok(mut idle) = self.readers.lock()
            && idle.len() < 32
        {
            idle.push(Reader {
                ting,
                db,
                last_use: Instant::now(),
            });
        }
    }

    pub fn retire(&self) {
        if let Ok(mut idle) = self.readers.lock() {
            idle.retain(|r| r.last_use.elapsed() < self.idle);
        }
        let Ok(mut slots) = self.slots.lock() else {
            return;
        };
        // Only the map owns an unpinned slot. Removing it under the map
        // lock prevents a concurrent acquisition racing retirement.
        let mut old = Vec::new();
        slots.retain(|_, slot| {
            if Arc::strong_count(slot) == 1
                && slot
                    .try_lock()
                    .is_ok_and(|s| s.last_use.is_some_and(|t| t.elapsed() >= self.idle))
            {
                old.push(slot.clone());
                return false;
            }
            true
        });
        drop(slots);
        drop(old);
    }
}
fn migrate(db: &Connection, id: &str) -> Result<()> {
    let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version == 11 {
        if db.query_row("SELECT id FROM identity", [], |r| r.get::<_, String>(0))? != id {
            return Err(unavailable());
        }
        db.execute_batch(include_str!("tree/automation/schema.sql"))?;
    }
    let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version == 12 {
        db.execute_batch(include_str!("tree/recipient_rule.sql"))?;
    }
    if db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? == 13 {
        if db.query_row("SELECT id FROM identity", [], |r| r.get::<_, String>(0))? != id {
            return Err(unavailable());
        }
        db.execute_batch(include_str!("tree/automation/layers.sql"))?;
    }
    if db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? == 14 {
        if db.query_row("SELECT id FROM identity", [], |r| r.get::<_, String>(0))? != id {
            return Err(unavailable());
        }
        db.execute_batch(include_str!("tree/automation/calls.sql"))?;
    }
    if db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? == 15 {
        if db.query_row("SELECT id FROM identity", [], |r| r.get::<_, String>(0))? != id {
            return Err(unavailable());
        }
        db.execute_batch(include_str!("tree/created.sql"))?;
    }
    if db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? == 16 {
        if db.query_row("SELECT id FROM identity", [], |r| r.get::<_, String>(0))? != id {
            return Err(unavailable());
        }
        db.execute_batch(
            "BEGIN;
            CREATE TABLE IF NOT EXISTS message_data(
              seq INTEGER PRIMARY KEY REFERENCES events(seq), data TEXT NOT NULL
            ) STRICT;
            PRAGMA user_version=17;
            COMMIT;",
        )?;
    }
    if db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? == 17 {
        if db.query_row("SELECT id FROM identity", [], |r| r.get::<_, String>(0))? != id {
            return Err(unavailable());
        }
        db.execute_batch(include_str!("tree/automation/processors.sql"))?;
    }
    if db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? == 18 {
        if db.query_row("SELECT id FROM identity", [], |r| r.get::<_, String>(0))? != id {
            return Err(unavailable());
        }
        db.execute_batch("PRAGMA foreign_keys=OFF")?;
        let result = (|| -> Result<()> {
            let tx =
                rusqlite::Transaction::new_unchecked(db, rusqlite::TransactionBehavior::Immediate)?;
            tx.execute_batch(include_str!("tree/automation/timers.sql"))?;
            tx.execute_batch(include_str!("tree/automation/collections.sql"))?;
            if tx.prepare("PRAGMA foreign_key_check")?.exists([])? {
                return Err(unavailable());
            }
            tx.pragma_update(None, "user_version", 19)?;
            tx.commit()?;
            Ok(())
        })();
        db.execute_batch("PRAGMA foreign_keys=ON")?;
        result?;
    }
    verify(db, id)?;
    db.execute_batch(include_str!("tree/automation/timers.sql"))?;
    db.execute_batch(include_str!("tree/automation/retries.sql"))?;
    db.execute_batch(
        "CREATE INDEX IF NOT EXISTS old_path_history ON changes(old_path,commit_seq) WHERE old_path IS NOT NULL;",
    )?;
    Ok(())
}
fn verify(db: &Connection, id: &str) -> Result<()> {
    let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version != 19
        || db.query_row("SELECT id FROM identity", [], |r| r.get::<_, String>(0))? != id
    {
        return Err(unavailable());
    }
    tree::register(db)?;
    Ok(())
}
fn open(path: &PathBuf, id: &str) -> Result<Connection> {
    if id.starts_with("iam-") {
        let db = Connection::open(path)?;
        let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version == 0 {
            db.execute_batch(include_str!("actor.sql"))?;
            db.execute("INSERT INTO identity(id) VALUES(?)", [id])?;
            db.execute_batch("COMMIT")?;
        } else if version != 4
            || db.query_row("SELECT id FROM identity", [], |r| r.get::<_, String>(0))? != id
        {
            return Err(unavailable());
        } else if db
            .prepare("SELECT body,reasons,urgent FROM feed LIMIT 0")
            .is_err()
        {
            // The v4 reader and writer name every column. This additive,
            // nullable extension is backwards compatible for local feeds.
            // Only registry v17 allows foreign copies and fences old daemons.
            db.execute_batch(
                "BEGIN IMMEDIATE;
                 ALTER TABLE feed ADD COLUMN body TEXT;
                 ALTER TABLE feed ADD COLUMN reasons TEXT;
                 ALTER TABLE feed ADD COLUMN urgent INTEGER;
                 COMMIT;",
            )?;
        }
        tree::register(&db)?;
        return Ok(db);
    }
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    migrate(&db, id)?;
    db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA journal_mode=WAL;")?;
    Ok(db)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrate_adds_old_path_history_index_to_existing_ting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t-test.db");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(include_str!("ting.sql")).unwrap();
        db.execute_batch(include_str!("tree/schema.sql")).unwrap();
        db.execute("INSERT INTO identity(id) VALUES(?)", ["t-test"])
            .unwrap();
        db.execute_batch("COMMIT").unwrap();
        db.execute("DROP INDEX old_path_history", []).unwrap();
        drop(db);

        let reopened = open(&path, "t-test").unwrap();
        let exists: i64 = reopened
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='index' AND name='old_path_history'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(exists, 1);
    }
}
