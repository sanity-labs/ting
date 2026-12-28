use super::*;
use rusqlite::OpenFlags;
use std::{collections::HashMap, sync::mpsc, thread};

type Job = Box<dyn FnOnce(&mut Connection) + Send>;
type Queue = mpsc::SyncSender<Job>;

#[derive(Clone)]
pub struct Pool {
    dir: PathBuf,
    idle: Duration,
    actors: bool,
    queues: Arc<Mutex<HashMap<String, Queue>>>,
}
impl Pool {
    pub fn new(dir: PathBuf, idle: Duration) -> Self {
        Self {
            dir,
            idle,
            actors: false,
            queues: Default::default(),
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
    fn path(&self, uu: &str) -> Result<PathBuf> {
        if !valid(uu, if self.actors { "iam-" } else { "uu" }, 5) {
            return Err(missing());
        }
        Ok(self.dir.join(format!("{uu}.sqlite")))
    }
    pub fn initialize(&self, uu: &str) -> Result<()> {
        let db = Connection::open(self.path(uu)?)?;
        let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version == 0 {
            db.execute_batch(include_str!("nuum.sql"))?;
            db.execute("INSERT INTO identity VALUES(?)", [uu])?;
            db.execute_batch("COMMIT")?;
        }
        verify(&db, uu)
    }
    // Submission and the final empty-queue check use the same guard.
    // Otherwise a job can be accepted just as an idle worker exits.
    pub fn run<T: Send + 'static>(
        &self,
        uu: &str,
        job: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let (tx, rx) = mpsc::sync_channel(1);
        {
            let mut qs = self.queues.lock().map_err(|_| unavailable())?;
            if !qs.contains_key(uu) {
                let path = self.path(uu)?;
                let pool = self.clone();
                let name = uu.to_owned();
                let (send, recv) = mpsc::sync_channel::<Job>(64);
                thread::Builder::new()
                    .name(name.clone())
                    .spawn(move || {
                        let mut db = None;
                        loop {
                            let job = match recv.recv_timeout(pool.idle) {
                                Ok(job) => job,
                                Err(_) => {
                                    let Ok(mut queues) = pool.queues.lock() else {
                                        return;
                                    };
                                    match recv.try_recv() {
                                        Ok(job) => job,
                                        Err(_) => {
                                            drop(db);
                                            queues.remove(&name);
                                            return;
                                        }
                                    }
                                }
                            };
                            if db.is_none() {
                                match open(&path, &name) {
                                    Ok(conn) => db = Some(conn),
                                    Err(e) => {
                                        eprintln!("Cannot open {name}: {e:?}");
                                        continue;
                                    }
                                }
                            }
                            if let Some(conn) = db.as_mut() {
                                job(conn)
                            }
                        }
                    })
                    .map_err(|_| unavailable())?;
                qs.insert(uu.into(), send);
            }
            qs[uu]
                .try_send(Box::new(move |db| {
                    let _ = tx.send(job(db));
                }))
                .map_err(|_| unavailable())?;
        }
        rx.recv().map_err(|_| unavailable())?
    }
}
fn verify(db: &Connection, uu: &str) -> Result<()> {
    let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if !matches!(version, 1..=3)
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
    }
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
        } else if version != 1
            || db.query_row("SELECT id FROM identity", [], |r| r.get::<_, String>(0))? != uu
        {
            return Err(unavailable());
        }
        return Ok(db);
    }
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    verify(&db, uu)?;
    db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA journal_mode=WAL;")?;
    Ok(db)
}
