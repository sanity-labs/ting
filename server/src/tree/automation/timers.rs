//! Timers feed the ordinary run queue. Each source is internal, like
//! reconciliation, and has no delivery targets. Never advance a clock without
//! either a receipt or an exact count of outstanding occurrences.
use super::*;
use cron::Cron;

pub(super) struct Schedule {
    pub handler: String,
    pub description: String,
    pub cron: String,
    pub tz: String,
    pub missed: String,
    pub because: String,
}

impl Schedule {
    pub fn validate(&self) -> Result<()> {
        check_text(&self.cron, 256, "cron")?;
        if !self.because.is_empty() {
            check_text(&self.because, 1024, "because")?;
        }
        if !matches!(self.missed.as_str(), "latest" | "each" | "skip") {
            return Err(invalid("Expected missed='latest', 'each' or 'skip'"));
        }
        Cron::parse(&self.cron, &self.tz)?.next(now())?;
        Ok(())
    }

    pub fn install(&self, db: &Connection, seq: i64) -> Result<()> {
        // Rebuilding an enabled definition must preserve its durable cursor.
        db.execute(
            "INSERT INTO schedules(definition,handler,description,cron,tz,missed,because)
            VALUES(?,?,?,?,?,?,?) ON CONFLICT(definition,handler) DO NOTHING",
            params![
                seq,
                self.handler,
                self.description,
                self.cron,
                self.tz,
                self.missed,
                self.because
            ],
        )?;
        Ok(())
    }

    pub fn list(db: &Connection, definition: i64) -> Result<Vec<Self>> {
        Ok(db.prepare("SELECT handler,description,cron,tz,missed,because FROM schedules WHERE definition=? ORDER BY handler")?
            .query_map([definition],|r|Ok(Self{
                handler:r.get(0)?, description:r.get(1)?, cron:r.get(2)?, tz:r.get(3)?, missed:r.get(4)?, because:r.get(5)?
            }))?.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

pub(super) fn switch(db: &Connection, old: i64, seq: i64, on: bool, at: i64) -> Result<()> {
    for s in Schedule::list(db, old)? {
        s.install(db, seq)?;
        if on {
            let next = Cron::parse(&s.cron, &s.tz)?.next(at)?;
            db.execute(
                "UPDATE schedules SET next_ms=? WHERE definition=? AND handler=?",
                params![next, seq, s.handler],
            )?;
        }
    }
    Ok(())
}

pub(super) fn describe(db: &Connection, name: &str) -> Result<Vec<Value>> {
    let mut rows=db.prepare("SELECT s.handler,s.description,s.cron,s.tz,s.missed,s.because,s.next_ms,s.previous_ms,s.pending_count
        FROM schedules s JOIN definitions d ON d.seq=s.definition WHERE d.name=? AND d.end_seq IS NULL ORDER BY s.handler")?;
    let mut entries = rows.query([name])?;
    let mut out = vec![];
    while let Some(r) = entries.next()? {
        let cron: String = r.get(2)?;
        let tz: String = r.get(3)?;
        let spec = Cron::parse(&cron, &tz)?;
        let due: Option<i64> = r.get(6)?;
        let next = match due {
            Some(d) => d,
            None => spec.next(now())?,
        };
        out.push(json!({
            "handler":r.get::<_,String>(0)?, "description":r.get::<_,String>(1)?,
            "cron":cron,"tz":tz,"missed":r.get::<_,String>(4)?,"because":r.get::<_,String>(5)?,
            "next_at":cron::utc(next)?,"next_local":spec.local(next)?,"next_ms":due,
            "previous_at":r.get::<_,Option<i64>>(7)?.map(cron::utc).transpose()?,
            "pending_count":r.get::<_,i64>(8)?
        }));
    }
    Ok(out)
}

// One execution lane per automation, shared by every event and schedule.
// Keep due times on the clock until the lane drains. Otherwise a stale
// occurrence would already be pending when we evaluate its missed policy.
// Use the same predicate for the alarm so a blocked clock never spins.
// A stacked schedule shares the concurrency policy of its handler.
const AVAILABLE: &str = "
    FROM schedules s JOIN definitions d ON d.seq=s.definition
    LEFT JOIN handlers h ON h.definition=s.definition AND h.handler=s.handler
    WHERE s.next_ms IS NOT NULL AND d.end_seq IS NULL AND d.enabled
      AND NOT EXISTS (
          SELECT 1 FROM runs a LEFT JOIN handlers b ON b.definition=a.definition AND b.handler=a.handler
          WHERE a.resource=d.resource AND a.status IN ('pending','running','waiting','ready','calling')
            AND (h.concurrency IS NULL AND b.concurrency IS NULL OR h.concurrency='one' AND a.handler=s.handler)
      )";

pub(super) fn next(db: &Connection) -> Result<Option<i64>> {
    let sql = format!("SELECT s.next_ms {AVAILABLE} ORDER BY s.next_ms LIMIT 1");
    Ok(db
        .prepare_cached(&sql)?
        .query_row([], |r| r.get(0))
        .optional()?)
}

// Process one schedule in bounded work. A catch-up spanning many minutes
// yields the writer repeatedly instead of starving interactive requests.
pub(super) fn advance(db: &Connection, epoch: i64, at: i64, startup: i64) -> Result<()> {
    // Look up the run that occupied this lane at the due instant. A skipped
    // receipt has no start time. Its recording time cannot make a later
    // occurrence late (e.g. crossing a minute during restart).
    let sql = format!(
        "SELECT s.definition,s.handler,s.cron,s.tz,s.missed,s.next_ms,s.previous_ms,
          s.pending_count,s.pending_first,d.resource,d.revision,
          (SELECT at FROM engine WHERE seq=?1),
          (SELECT a.ended FROM runs a LEFT JOIN handlers b ON b.definition=a.definition AND b.handler=a.handler
           WHERE a.resource=d.resource AND a.started<s.next_ms
           AND (h.concurrency IS NULL AND b.concurrency IS NULL OR h.concurrency='one' AND a.handler=s.handler)
           ORDER BY a.started DESC LIMIT 1),d.name
        {AVAILABLE}
          AND s.next_ms<=?2 AND (SELECT running FROM engine WHERE seq=?1)
        ORDER BY s.next_ms LIMIT 1"
    );
    let row = db
        .prepare_cached(&sql)?
        .query_row(params![epoch, at], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, Option<i64>>(6)?,
                r.get::<_, i64>(7)?,
                r.get::<_, Option<i64>>(8)?,
                r.get::<_, String>(9)?,
                r.get::<_, i64>(10)?,
                r.get::<_, i64>(11)?,
                r.get::<_, Option<i64>>(12)?,
                r.get::<_, String>(13)?,
            ))
        })
        .optional()?;
    let Some((
        def,
        handler,
        expression,
        tz,
        policy,
        mut due,
        previous,
        mut count,
        start,
        resource,
        revision,
        started,
        ended,
        name,
    )) = row
    else {
        return Ok(());
    };
    let spec = Cron::parse(&expression, &tz)?;
    let first = start.unwrap_or(due);
    // A stopped engine skips the whole interval. For 'skip', an occurrence
    // missed during downtime or while busy is late even within the same minute.
    let paused = first <= started;
    let late_before = startup.max(at - 59_999).max(ended.unwrap_or(0));
    let skip = paused || (policy == "skip" && first < late_before);
    let through = if paused {
        started.min(at)
    } else if skip {
        (late_before - 1).min(at)
    } else if policy == "each" {
        due
    } else {
        at
    };
    for _ in 0..256 {
        let next = spec.next(due)?;
        count += 1;
        if next > through {
            let event = id("evt-", 12);
            db.execute("INSERT INTO events(id,type,actor_id,created_ms) VALUES(?,'automation.schedule','system',?)",params![event,at])?;
            let source = db.last_insert_rowid();
            let run = id("run-", 16);
            let missed = if skip { count } else { count - 1 };
            let reason = if paused {
                Some(format!("Engine stopped, skipped {count} occurrence(s)"))
            } else if skip {
                Some(format!("Missed schedule, skipped {count} occurrence(s)"))
            } else {
                None
            };
            db.execute("INSERT INTO occurrences(source,definition,handler,scheduled_ms,previous_ms,first_ms,missed_count)
                VALUES(?,?,?,?,?,?,?)",params![source,def,handler,due,previous,first,missed])?;
            db.execute("INSERT INTO runs(id,source,definition,resource,revision,handler,epoch,root,depth,status,outcome,ended)
                VALUES(?1,?2,?3,?4,?5,?6,?7,?2,1,?8,?9,?10)",params![run,source,def,resource,revision,handler,epoch,
                    if skip {"skipped"} else {"pending"},reason,skip.then_some(at)])?;
            db.execute("UPDATE schedules SET next_ms=?,previous_ms=?,last_run=?,pending_first=NULL,pending_count=0
                WHERE definition=? AND handler=?",params![next,due,run,def,handler])?;
            if missed > 0 {
                let notice =
                    reason.unwrap_or_else(|| format!("Combined {missed} earlier occurrence(s)"));
                inspect::log(db, &run, "schedule", &notice)?;
                // Attribute the diagnostic to the definition's recorded path.
                // An archived ancestor blocks execution at job.check(), but
                // must not roll back a receipt and stall every other timer.
                super::event(
                    db,
                    "automation.missed",
                    "system",
                    &resource,
                    &child(DIR, &format!("{name}.py")),
                    &notice,
                )?;
            }
            return Ok(());
        }
        due = next;
    }
    db.execute("UPDATE schedules SET next_ms=?,pending_first=?,pending_count=? WHERE definition=? AND handler=?",
        params![due,first,count,def,handler])?;
    Ok(())
}

pub(super) fn enrich(db: &Connection, source: i64, event: &mut Value) -> Result<()> {
    type Occurrence = (
        String,
        String,
        String,
        i64,
        Option<i64>,
        i64,
        i64,
        Option<i64>,
    );
    let (cron,tz,missed,at,previous,first,count,started):Occurrence=
        db.query_row("SELECT s.cron,s.tz,s.missed,o.scheduled_ms,o.previous_ms,o.first_ms,o.missed_count,r.started
            FROM occurrences o JOIN schedules s USING(definition,handler)
            JOIN runs r ON r.source=o.source AND r.definition=o.definition AND r.handler=o.handler
            WHERE o.source=?",[source],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?,r.get(7)?)))?;
    event["scheduled_at"] = json!(cron::utc(at)?);
    event["scheduled_local"] = json!(Cron::parse(&cron, &tz)?.local(at)?);
    event["scheduled_ms"] = json!(at);
    event["previous_at"] = json!(previous.map(cron::utc).transpose()?);
    event["started_at"] = json!(started.map(cron::utc).transpose()?);
    event["first_at"] = json!(cron::utc(first)?);
    event["missed_count"] = json!(count);
    event["cron"] = json!(cron);
    event["tz"] = json!(tz);
    event["missed"] = json!(missed);
    Ok(())
}
