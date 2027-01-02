//! Order local actor commits against authority changes, not against every
//! unrelated registry read or every other actor's disk writes.
use super::*;
use std::sync::{MutexGuard, RwLock, RwLockReadGuard};

#[derive(Clone)]
pub(crate) struct Commits(Arc<RwLock<()>>);

impl Commits {
    pub(crate) fn install(db: &Connection) -> rusqlite::Result<Self> {
        let gate = Self(Arc::default());
        let wait = gate.clone();
        db.create_scalar_function(
            "ting_drain_feed_commits",
            0,
            rusqlite::functions::FunctionFlags::SQLITE_UTF8,
            move |_| {
                // The registry is already exclusive; no new actor commit can
                // enter until the registry change completes. Drain the old ones.
                drop(wait.0.write().unwrap_or_else(|e| e.into_inner()));
                Ok(0)
            },
        )?;
        // TEMP: scoped to the one registry connection, never persisted. Cover
        // INSERT OR REPLACE too (it need not fire a DELETE trigger). A change
        // to offered/brief is not a lease replacement. Closure, dismissal and
        // archive also remove leases or joins in their registry transaction.
        for (name, change) in [
            ("leave", "DELETE ON joined_tings"),
            ("rejoin", "UPDATE ON joined_tings"),
            ("join", "INSERT ON joined_tings"),
            ("connect", "INSERT ON leases"),
            ("disconnect", "DELETE ON leases"),
            (
                "replace",
                "UPDATE OF agent_id,token_id,generation,expires,credential ON leases",
            ),
            ("revoke", "UPDATE ON tokens"),
            ("forget", "DELETE ON tokens"),
            ("rotate", "UPDATE ON scope"),
        ] {
            db.execute_batch(&format!(
                "CREATE TEMP TRIGGER feed_{name} BEFORE {change}
                 BEGIN SELECT ting_drain_feed_commits(); END;"
            ))?;
        }
        Ok(gate)
    }

    /// After the final check, hand off the registry lock to a shared ticket.
    /// Hold it only for the actor write. Never enter the registry or another
    /// worker with a ticket: an invalidation can be waiting for it there.
    pub(super) fn begin(&self, registry: MutexGuard<'_, Connection>) -> RwLockReadGuard<'_, ()> {
        let ticket = self.0.read().unwrap_or_else(|e| e.into_inner());
        drop(registry);
        ticket
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    #[test]
    fn independent_commits_share_the_gate_but_authority_changes_drain_it() {
        let mut db = Connection::open_in_memory().unwrap();
        init_registry(&mut db).unwrap();
        db.execute_batch(
            "INSERT INTO tings(id,title,description,state) VALUES ('t-12345','T','','live');
             INSERT INTO agents(session_id,agent_id,harness,external_id,display_name,description)
                 VALUES ('s','iam-abcde','manual','x','A','');
             INSERT INTO tokens VALUES ('tok',x'00','example',0,0,NULL);
             INSERT INTO joined_tings VALUES ('iam-abcde','t-12345','first');
             INSERT INTO leases VALUES ('iam-abcde','tok','g','i',999,'stdout',0,NULL,NULL);",
        )
        .unwrap();
        let gate = Commits::install(&db).unwrap();
        let registry = Mutex::new(db);
        let first = gate.begin(registry.lock().unwrap());
        let second = gate.begin(registry.try_lock().unwrap());
        assert!(gate.0.try_write().is_err());
        drop(first);
        assert!(gate.0.try_write().is_err());
        drop(second);
        assert!(gate.0.try_write().is_ok());

        // Observe the real triggers without blocking a test thread on a lock.
        let db = registry.into_inner().unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let calls = count.clone();
        db.create_scalar_function(
            "ting_drain_feed_commits",
            0,
            rusqlite::functions::FunctionFlags::SQLITE_UTF8,
            move |_| {
                calls.fetch_add(1, Relaxed);
                Ok(0)
            },
        )
        .unwrap();
        db.execute_batch("UPDATE leases SET offered=5, brief=NULL; SELECT * FROM joined_tings;")
            .unwrap();
        assert_eq!(count.load(Relaxed), 0);
        for sql in [
            "UPDATE leases SET generation='other'",
            "INSERT OR REPLACE INTO leases VALUES ('iam-abcde','tok','h','i',999,'stdout',0,NULL,NULL)",
            "DELETE FROM leases",
            "UPDATE joined_tings SET epoch='next'",
            "DELETE FROM joined_tings",
            "UPDATE tokens SET revoked_ms=1",
            "UPDATE scope SET generation=generation+1",
        ] {
            db.execute(sql, []).unwrap();
            assert!(count.swap(0, Relaxed) > 0, "{sql}");
        }
    }
}
