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
#[derive(Clone)]
pub struct Pool {
    dir: PathBuf,
    idle: Duration,
    actors: bool,
    slots: Arc<Mutex<HashMap<String, Arc<Mutex<Slot>>>>>,
}
impl Pool {
    pub fn new(dir: PathBuf, idle: Duration) -> Self {
        Self {
            dir,
            idle,
            actors: false,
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
    pub(crate) fn path(&self, uu: &str) -> Result<PathBuf> {
        if !valid(uu, if self.actors { "iam-" } else { "uu" }, 5) {
            return Err(missing());
        }
        Ok(self.dir.join(format!("{uu}.sqlite")))
    }
    pub fn initialize(&self, uu: &str, creator: Option<&str>) -> Result<()> {
        let db = Connection::open(self.path(uu)?)?;
        let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version == 0 {
            db.execute_batch(include_str!("nuum.sql"))?;
            db.execute_batch(include_str!("tree/schema.sql"))?;
            tree::initialize(&db, creator)?;
            db.execute("INSERT INTO identity VALUES(?)", [uu])?;
            db.execute_batch("COMMIT")?;
        }
        verify(&db, uu)
    }
    // Lock order during service is actor -> space -> registry. No caller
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

    pub fn retire(&self) {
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
fn verify(db: &Connection, uu: &str) -> Result<()> {
    let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if !matches!(version, 1..=4)
        || db.query_row("SELECT id FROM identity", [], |r| r.get::<_, String>(0))? != uu
    {
        return Err(unavailable());
    }
    if version == 1 {
        // All deliveries before channels were explicitly addressed.
        db.execute_batch("BEGIN;
            ALTER TABLE messages ADD COLUMN channel_id TEXT;
            ALTER TABLE recipients ADD COLUMN direct INTEGER NOT NULL DEFAULT 1 CHECK(direct IN (0,1));
            PRAGMA user_version=2;
            COMMIT;")?;
    }
    if version < 3 {
        db.execute_batch(include_str!("nuum.sql"))?;
        db.execute_batch(include_str!("upgrade_space.sql"))?;
    } else if version == 3 {
        db.execute_batch(
            "BEGIN;
            ALTER TABLE event_bodies RENAME TO old_bodies;
            CREATE TABLE event_bodies(
                event_seq INTEGER PRIMARY KEY REFERENCES events(seq), body TEXT NOT NULL,
                body_id TEXT UNIQUE NOT NULL DEFAULT (lower(hex(randomblob(32))))
            ) STRICT;
            INSERT INTO event_bodies(event_seq,body) SELECT event_seq,body FROM old_bodies;
            DROP TABLE old_bodies;
            PRAGMA user_version=4;
            COMMIT;",
        )?;
    }
    db.execute_batch(
        "CREATE INDEX IF NOT EXISTS by_recipient ON event_recipients(actor_id,event_seq);
        CREATE INDEX IF NOT EXISTS channel_posts ON events(channel_id,seq) WHERE type='message';",
    )?;
    db.execute_batch(include_str!("tree/schema.sql"))?;
    tree::register(db)?;
    Ok(())
}
fn open(path: &PathBuf, uu: &str) -> Result<Connection> {
    if uu.starts_with("iam-") {
        let db = Connection::open(path)?;
        let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version == 0 {
            db.execute_batch(include_str!("actor.sql"))?;
            db.execute("INSERT INTO identity VALUES(?)", [uu])?;
            db.execute_batch("COMMIT")?;
        } else if !matches!(version, 1 | 2)
            || db.query_row("SELECT id FROM identity", [], |r| r.get::<_, String>(0))? != uu
        {
            return Err(unavailable());
        }
        if version == 1 {
            db.execute_batch(
                "BEGIN;
            ALTER TABLE inbox ADD COLUMN body_id TEXT;
            CREATE INDEX inbox_reference ON inbox(space,envelope->>'id');
            PRAGMA user_version=2;
            COMMIT;",
            )?;
        }
        return Ok(db);
    }
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    verify(&db, uu)?;
    db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA journal_mode=WAL;")?;
    Ok(db)
}
