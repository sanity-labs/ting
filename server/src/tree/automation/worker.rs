use super::*;
use std::sync::OnceLock;

const DEPTH: i64 = 12;
const FANOUT: i64 = 128;
const RATE: i64 = 600;
const WINDOW: i64 = 60_000;
const ATTEMPTS: i64 = 3;
const PER_TING: i64 = 2;

// One short-lived dispatch loop per dirty ting. No task, poll or SQL work
// on commits in tings that have never installed a definition.
#[derive(Default, Clone)]
pub(crate) struct Scheduler(Arc<Mutex<Map<String, State>>>, Arc<OnceLock<i64>>);
#[derive(Default)]
struct State {
    scheduled: bool,
    dirty: bool,
    alarm: Option<(i64, tokio::task::AbortHandle)>,
}
impl Scheduler {
    pub(crate) fn start(&self, app: &App, tings: Vec<String>) -> Result<()> {
        self.1.get_or_init(now);
        for ting in tings {
            let active = app.workers.run(&ting, |db| {
                let tx = db.transaction()?;
                let before=head(&tx)?;
                rebuild(&tx)?;
                approval::invalidate(&tx,None)?;
                if head(&tx)?>before { index_events(&tx,before)?; }
                tx.execute("UPDATE runs SET status='pending' WHERE status='running'", [])?;
                tx.execute("UPDATE runs SET status='waiting' WHERE status='calling'",[])?;
                inspect::prune(&tx)?;
                let active = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM definitions) OR EXISTS(SELECT 1 FROM runs WHERE status='pending')",
                    [], |r| r.get::<_, bool>(0),
                )?;
                tx.commit()?;
                if active {actor::project(&*app.db()?,db,&ting)?;}
                Ok(active)
            })?;
            if active {
                self.arm(&ting);
                self.wake(app, &ting)
            }
        }
        Ok(())
    }
    // Only tings with an active deadline have a sleeper. A new schedule
    // replaces the old alarm. The minute cap notices wall clock adjustments
    // without polling the database or holding a connection.
    fn alarm(&self, app: &App, ting: &str, next: Option<i64>) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let mut states = self.0.lock().unwrap();
        let Some(state) = states.get_mut(ting) else {
            return;
        };
        if let Some((at, task)) = &state.alarm
            && Some(*at) == next
            && !task.is_finished()
        {
            return;
        }
        if let Some((_, task)) = state.alarm.take() {
            task.abort();
        }
        if let Some(at) = next {
            let (app, ting) = (app.clone(), ting.to_owned());
            let task = handle.spawn(async move {
                while let Ok(delay) = u64::try_from(at - now()) {
                    if delay == 0 {
                        break;
                    }
                    tokio::select! {
                        _=app.shutdown.wait()=>return,
                        _=tokio::time::sleep(Duration::from_millis(delay.min(60_000)))=>{}
                    }
                }
                app.automations.wake(&app, &ting);
            });
            state.alarm = Some((at, task.abort_handle()));
        }
    }
    pub(in crate::tree) fn arm(&self, ting: &str) {
        self.0.lock().unwrap().entry(ting.into()).or_default();
    }
    pub(in crate::tree) fn wake(&self, app: &App, ting: &str) {
        let mut states = self.0.lock().unwrap();
        let Some(state) = states.get_mut(ting) else {
            return;
        };
        if state.scheduled {
            state.dirty = true;
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        state.scheduled = true;
        let (app, ting) = (app.clone(), ting.to_owned());
        handle.spawn(dispatch_loop(app, ting));
    }
}

// Never hold a SQLite writer, registry guard or HTTP permit across a VM run.
async fn dispatch_loop(app: App, ting: String) {
    static SLOTS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    let slots = SLOTS.get_or_init(|| {
        let threads = std::thread::available_parallelism()
            .map_or(4, |n| n.get().saturating_sub(2).clamp(2, 8));
        Arc::new(Semaphore::new(threads))
    });
    loop {
        let permit = slots.clone().acquire_owned().await.unwrap();
        // Claim nothing new while draining; startup recovery re-arms pending runs.
        let Some(guard) = app.shutdown.guard() else {
            break;
        };
        let (a, t) = (app.clone(), ting.clone());
        match tokio::task::spawn_blocking(move || claim(&a, &t)).await {
            Ok(Ok(Step::Run(job))) => {
                tokio::spawn(run_job(app.clone(), ting.clone(), *job, permit, guard));
            }
            Ok(Ok(Step::Operation(job))) => {
                drop(permit);
                tokio::spawn(calls::run(app.clone(), ting.clone(), *job, guard));
            }
            Ok(Ok(Step::More)) => continue,
            Ok(Ok(Step::Idle)) => {
                // Recheck while holding the same lock as wake so a notification
                // between the last claim and retirement cannot be lost.
                let mut states = app.automations.0.lock().unwrap();
                let state = states.get_mut(&ting).unwrap();
                if !std::mem::take(&mut state.dirty) {
                    state.scheduled = false;
                    break;
                }
            }
            err => {
                drop(permit);
                eprintln!("Automation scheduling failed in {ting}: {err:?}");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}
async fn run_job(
    app: App,
    ting: String,
    job: Job,
    permit: tokio::sync::OwnedSemaphorePermit,
    _guard: crate::shutdown::Guard,
) {
    let (worker, key) = (app.clone(), ting.clone());
    let id = job.id.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        runtime::execute(&worker, &key, &job)
    })
    .await;
    if !matches!(result, Ok(Ok(()))) {
        eprintln!("Automation worker {id} interrupted: {result:?}");
        let (a, t) = (app.clone(), ting.clone());
        let _ = tokio::task::spawn_blocking(move || {
            a.workers.run(&t, |db| {
                db.execute(
                    "UPDATE runs SET status='pending' WHERE id=? AND status='running'",
                    [id],
                )?;
                Ok(())
            })
        })
        .await;
    }
    app.automations.wake(&app, &ting);
}

#[derive(Debug)]
pub(super) enum Step {
    Run(Box<Job>),
    Operation(Box<Job>),
    More,
    Idle,
}
#[derive(Debug)]
pub(in crate::tree) struct Job {
    pub(super) id: String,
    pub(super) source: i64,
    pub(super) definition: i64,
    pub(super) name: String,
    pub(super) handler: String,
    pub(super) group: String,
    pub(super) resource: String,
    pub(super) grants: Value,
    actor: String,
    attempt: i64,
    epoch: i64,
    root: i64,
    depth: i64,
    pub(super) test: bool,
}

pub(super) fn claim(app: &App, ting: &str) -> Result<Step> {
    app.workers.run(ting, |db| {
        // Archival takes this same writer. A previously armed alarm must
        // retire without advancing the journal or scheduling another run.
        if !app
            .db()?
            .prepare_cached("SELECT 1 FROM tings WHERE id=? AND state='live'")?
            .exists([ting])?
        {
            app.automations.alarm(app, ting, None);
            return Ok(Step::Idle);
        }
        let tx = db.transaction()?;
        let before = head(&tx)?;
        let (epoch, running) = engine(&tx)?;
        let cursor: i64 =
            tx.query_row("SELECT cursor FROM automation_progress", [], |r| r.get(0))?;
        // Bound work per turn when many handlers share a selector.
        let count: i64 = tx.query_row(
            "SELECT count(*) FROM definitions d JOIN hooks h ON d.seq=h.definition
            WHERE d.enabled AND (d.end_seq IS NULL OR d.end_seq>?)",
            [cursor],
            |r| r.get(0),
        )?;
        let processor_count = processors::count(&tx)?;
        let processors = processor_count > 0;
        let end = if count == 0 && !processors {
            before
        } else {
            before.min(cursor + (512 / (count + processor_count)).clamp(1, 32))
        };
        if end > cursor && count > 0 {
            tx.execute(
                include_str!("queue.sql"),
                params![cursor, end, epoch, now()],
            )?;
        }
        if end > cursor && processors {
            processors::refresh(&tx, cursor, end)?;
        }
        if end > cursor {
            tx.execute("UPDATE automation_progress SET cursor=?", [end])?;
        }
        if running {
            timers::advance(
                &tx,
                epoch,
                now(),
                app.automations.1.get().copied().unwrap_or(0),
            )?;
        }
        let at = now();
        let mut step = if running {
            dispatch(&tx, at)?
        } else {
            Step::Idle
        };
        let mut resume_files = None;
        if running
            && processors
            && end == before
            && matches!(step, Step::Idle)
            && engine(&tx)?.1
            && tx.query_row(
                "SELECT count(*) FROM runs WHERE status='running'",
                [],
                |r| r.get::<_, i64>(0),
            )? < PER_TING
            && tx.query_row(
                "SELECT count(*) FROM runs WHERE status='calling'",
                [],
                |r| r.get::<_, usize>(0),
            )? < calls::OPERATION_SLOTS
        {
            resume_files = file_wakeup(&tx, at)?;
            if resume_files.is_none() && processors::offer(&tx, epoch, at, &mut resume_files)? {
                // Claim the selected revision while the same writer is held.
                step = dispatch(&tx, at)?;
                if matches!(step, Step::Idle) {
                    // An archived ancestor can invalidate a discovered candidate.
                    step = Step::More;
                }
            }
        }
        let idle = matches!(step, Step::Idle);
        let alarm = if idle && running {
            // A due retry that could not claim a slot wakes on worker completion.
            let retry: Option<i64> = tx.query_row(
                "SELECT min(retry_at) FROM inference_retries WHERE retry_at>?",
                [at],
                |r| r.get(0),
            )?;
            timers::next(&tx)?
                .into_iter()
                .chain(retry)
                .chain(resume_files)
                .min()
        } else {
            None
        };
        let changed = head(&tx)? > before;
        let wake = if changed {
            index_events(&tx, before)?
        } else {
            vec![]
        };
        tx.commit()?;
        if idle {
            app.automations.alarm(app, ting, alarm);
        }
        if changed {
            publish(app, ting, wake)?;
        }
        Ok(
            if idle && (end < before || alarm.is_some_and(|at| at <= now())) {
                Step::More
            } else {
                step
            },
        )
    })
}
// Leave room for one full causal fan-out. If other events consumed that
// reserve, sleep until enough attempts have expired to admit the next file.
fn file_wakeup(db: &Connection, at: i64) -> Result<Option<i64>> {
    Ok(db
        .prepare_cached(
            "SELECT at + ?1 + 1 FROM attempts WHERE at>=?2 ORDER BY at DESC LIMIT 1 OFFSET ?3",
        )?
        .query_row(params![WINDOW, at - WINDOW, RATE - FANOUT - 1], |r| {
            r.get(0)
        })
        .optional()?)
}

#[cfg(test)]
#[test]
fn file_admission_observes_the_rolling_budget() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("CREATE TABLE attempts(at INTEGER)")
        .unwrap();
    let at = 2 * WINDOW;
    db.execute(
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<?)
                INSERT INTO attempts SELECT ? FROM n",
        params![RATE - FANOUT - 1, at],
    )
    .unwrap();
    assert_eq!(file_wakeup(&db, at).unwrap(), None);
    db.execute(
        "INSERT INTO attempts VALUES(?),(?)",
        params![at - 10, at - 20],
    )
    .unwrap();
    assert_eq!(file_wakeup(&db, at).unwrap(), Some(at - 10 + WINDOW + 1));
    assert_eq!(file_wakeup(&db, at - 10 + WINDOW + 1).unwrap(), None);
}

fn dispatch(db: &Connection, at: i64) -> Result<Step> {
    let (epoch, _) = engine(db)?;
    let running: i64 = db.query_row(
        "SELECT count(*) FROM runs WHERE status='running'",
        [],
        |r| r.get(0),
    )?;
    if running >= PER_TING {
        return Ok(Step::Idle);
    }
    let job = db
        .query_row(
            "SELECT r.id,r.source,r.definition,d.name,r.handler,r.resource,d.grants,d.actor,
                r.attempt,r.epoch,r.root,r.depth,r.status,r.group_key
         FROM runs r JOIN definitions d ON d.seq=r.definition
         LEFT JOIN handlers h ON h.definition=r.definition AND h.handler=r.handler
         WHERE r.status IN ('pending','waiting','ready')
           AND (r.status='ready' OR d.end_seq IS NOT NULL OR
              (r.status='pending' AND h.concurrency='one') OR
              (SELECT count(*) FROM runs WHERE status='calling')<?2)
           AND (r.status<>'waiting' OR d.end_seq IS NOT NULL OR NOT EXISTS(
             SELECT 1 FROM inference_retries c WHERE c.run=r.id AND c.retry_at>?1))
           AND (h.concurrency='any' OR NOT EXISTS(
             SELECT 1 FROM runs a
             WHERE a.status IN ('running','waiting','ready','calling') AND a.resource=r.resource AND a.id<>r.id
               AND a.handler=r.handler AND (h.concurrency='one' OR a.group_key=r.group_key)))
         ORDER BY r.source,r.rowid LIMIT 1",
            params![at,calls::OPERATION_SLOTS],
            |r| {
                Ok((Job {
                    id: r.get(0)?,
                    source: r.get(1)?,
                    definition: r.get(2)?,
                    name: r.get(3)?,
                    handler: r.get(4)?,
                    resource: r.get(5)?,
                    grants: serde_json::from_str(&r.get::<_, String>(6)?).unwrap_or_default(),
                    actor: r.get(7)?,
                    attempt: r.get::<_, i64>(8)? + 1,
                    epoch: r.get(9)?,
                    root: r.get(10)?,
                    depth: r.get(11)?,
                    group: r.get(13)?,
                    test: false,
                }, r.get::<_,String>(12)?))
            },
        )
        .optional()?;
    let Some((mut job, status)) = job else {
        return Ok(Step::Idle);
    };
    if status == "waiting" {
        job.attempt -= 1;
    } else if status == "ready" {
        job.attempt = 1;
    }
    if epoch != job.epoch || !job.current(db)? || job.attempt > ATTEMPTS {
        let why = if job.attempt > ATTEMPTS {
            "Retry limit reached"
        } else {
            "Engine or authorized revision changed"
        };
        db.execute(
            "UPDATE runs SET status=CASE WHEN id IN (SELECT run FROM continuations) THEN 'interrupted' ELSE 'skipped' END,outcome=?,ended=? WHERE id=?",
            params![why, now(), job.id],
        )?;
        inspect::log(db, &job.id, "finish", why)?;
        return Ok(Step::More);
    }
    if status == "waiting" {
        db.execute("UPDATE runs SET status='calling' WHERE id=?", [&job.id])?;
        return Ok(Step::Operation(Box::new(job)));
    }
    let at = now();
    db.execute("DELETE FROM attempts WHERE at<?", [at - WINDOW])?;
    let rate: i64 = db.query_row("SELECT count(*)+1 FROM attempts", [], |r| r.get(0))?;
    let width: i64 = db.query_row(
        "SELECT count(*)+1 FROM runs WHERE root=? AND attempt>0 AND id!=?",
        params![job.root, job.id],
        |r| r.get(0),
    )?;
    for (limit, value, max) in [
        ("causal depth", job.depth, DEPTH),
        ("fan-out", width, FANOUT),
        ("execution rate", rate, RATE),
    ] {
        if value > max {
            let root: String =
                db.query_row("SELECT id FROM events WHERE seq=?", [job.root], |r| {
                    r.get(0)
                })?;
            let reason = format!(
                "{limit} limit exceeded ({value}/{max}) in {}.{} under {root}",
                job.name, job.handler
            );
            let roots = strings(
                db,
                "SELECT DISTINCT e.id FROM attempts a JOIN runs r ON a.run=r.id JOIN events e ON e.seq=r.root LIMIT 5",
                [],
            )?;
            let incident = json!({
                "limit": limit,
                "observed": value,
                "maximum": max,
                "run": job.id,
                "root": root,
                "window_ms": WINDOW,
                "recent_roots": roots
            });
            control::transition(db, "system", false, Some(reason), Some(incident))?;
            return Ok(Step::Idle);
        }
    }
    db.execute("INSERT INTO attempts VALUES(?,?)", params![job.id, at])?;
    if status == "ready" {
        db.execute(
            "UPDATE runs SET status='running',attempt=1 WHERE id=?",
            [&job.id],
        )?;
        inspect::log(db, &job.id, "resume", "Resuming from checkpoint")?;
        return Ok(Step::Run(Box::new(job)));
    }
    db.execute(
        "UPDATE runs SET status='running',attempt=?,started=? WHERE id=?",
        params![job.attempt, at, job.id],
    )?;
    let trigger: String = db.query_row(
        "SELECT type||' '||id FROM events WHERE seq=?",
        [job.source],
        |r| r.get(0),
    )?;
    inspect::log(db, &job.id, "start", &trigger)?;
    Ok(Step::Run(Box::new(job)))
}

impl Job {
    pub(super) fn iam(&self) -> String {
        self.grants["iam"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| format!("automation-{}", self.resource))
    }
    fn current(&self, db: &Connection) -> Result<bool> {
        Ok(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM definitions d JOIN resources r ON r.id=d.resource
            WHERE d.seq=? AND d.end_seq IS NULL AND d.enabled AND r.revision=d.revision)",
            [self.definition],
            |r| r.get(0),
        )?)
    }
    pub(in crate::tree) fn check(&self, db: &Connection) -> Result<()> {
        if engine(db)? != (self.epoch, true)
            || !self.current(db)?
            || Tree::live(db, &self.resource).is_err()
        {
            return Err(Error(
                409,
                "stale_run",
                "Engine stopped or authorized revision changed".into(),
            ));
        }
        Ok(())
    }
    pub(in crate::tree) fn protect_prompts(
        &self,
        staged: &Map<String, Option<Node>>,
    ) -> Result<()> {
        if let Some(prompts) = self.grants["approval"]["prompts"].as_object() {
            policy::require(!prompts.keys().any(|p| staged.contains_key(p)))?;
        }
        Ok(())
    }
    pub(in crate::tree) fn authorize(&self, reg: &Connection, ting: &str) -> Result<()> {
        sessions::target(reg, ting, true)?;
        if let Some(iam) = self.grants["iam"].as_str() {
            policy::require(reg.prepare_cached("SELECT 1 FROM automation_keys k JOIN joined_tings j USING(agent_id,ting_id) WHERE k.ting_id=? AND k.resource=? AND k.agent_id=?")?.exists(params![ting,self.resource,iam])?)?;
        }
        policy::require(reg.query_row("SELECT EXISTS(SELECT 1 FROM tokens WHERE id=? AND revoked_ms IS NULL AND generation=(SELECT generation FROM scope))
            AND EXISTS(SELECT 1 FROM joined_tings WHERE ting_id=? AND agent_id=? AND epoch=?)",params![self.grants["token"].as_str(),ting,self.actor,self.grants["membership"].as_str()],|r|r.get(0))?)
    }
    fn health(&self, db: &Connection, failed: bool) -> Result<()> {
        if db.execute(
            "UPDATE definitions SET failed=?1 WHERE seq=?2 AND end_seq IS NULL AND failed!=?1",
            params![failed, self.definition],
        )? != 0
        {
            let (kind, summary) = if failed {
                ("automation.failed", "Handler failed")
            } else {
                ("automation.recovered", "Handler recovered")
            };
            event(
                db,
                kind,
                "system",
                &self.resource,
                &child(DIR, &format!("{}.py", self.name)),
                summary,
            )?;
        }
        Ok(())
    }
    fn link(&self, db: &Connection, before: i64) -> Result<()> {
        db.execute(
            "INSERT INTO causes SELECT seq,? FROM events WHERE seq>?",
            params![self.id, before],
        )?;
        Ok(())
    }
    pub(in crate::tree) fn complete(
        &self,
        db: &Connection,
        before: i64,
        base: i64,
        out: &Value,
        boundary: Option<&calls::Boundary>,
    ) -> Result<()> {
        let ids = strings(
            db,
            "SELECT id FROM events WHERE seq>? ORDER BY seq",
            [before],
        )?;
        let outcome = if ids.is_empty() {
            "No effects".into()
        } else {
            format!("Committed {} event(s)", ids.len())
        };
        let mut data = out.clone();
        data["committed"] = json!(ids);
        if let Some(boundary) = boundary {
            self.link(db, before)?;
            return boundary.save(db, self, &data);
        }
        if !db
            .prepare_cached(
                "SELECT 1 FROM processor_work WHERE definition=? AND failed IS NOT NULL",
            )?
            .exists([self.definition])?
        {
            self.health(db, false)?;
        }
        self.link(db, before)?;
        self.record(db, "succeeded", &outcome, base, &data)
    }
    fn record(
        &self,
        db: &Connection,
        status: &str,
        reason: &str,
        base: i64,
        data: &Value,
    ) -> Result<()> {
        let at = now();
        let reason = &reason[..reason.floor_char_boundary(1024.min(reason.len()))];
        if db.execute("UPDATE runs SET status=?,ended=?,outcome=?,snapshot=? WHERE id=? AND status IN ('running','calling') AND attempt=?",
            params![status,at,reason,base,self.id,self.attempt])?!=1{return Err(conflict("Run already finished"))}
        if status != "pending" {
            db.execute("DELETE FROM continuations WHERE run=?", [&self.id])?;
        }
        inspect::details(db, &self.id, data)?;
        inspect::log(db, &self.id, "finish", reason)?;
        inspect::prune(db)
    }
    pub(super) fn failure(
        &self,
        app: &App,
        ting: &str,
        error: Error,
        base: i64,
        mut data: Value,
    ) -> Result<()> {
        app.workers.run(ting, |db| {
            let tx = db.transaction()?;
            let before = head(&tx)?;
            let stale = self.check(&tx).is_err() || error.1 == "stale_run";
            let status = if stale
                && tx
                    .prepare_cached("SELECT 1 FROM continuations WHERE run=?")?
                    .exists([&self.id])?
            {
                "interrupted"
            } else if stale {
                "skipped"
            } else if error.0 == 409 && self.attempt < ATTEMPTS {
                "pending"
            } else {
                "failed"
            };
            if status == "failed" {
                processors::failed(&tx, self)?;
                self.health(&tx, true)?;
            }
            self.link(&tx, before)?;
            data["error"] = json!(error.2);
            self.record(
                &tx,
                status,
                if stale {
                    "Engine stopped or authorized revision changed"
                } else if status == "pending" {
                    "Conflict, retry scheduled"
                } else {
                    "Execution failed"
                },
                base,
                &data,
            )?;
            let wake = index_events(&tx, before)?;
            tx.commit()?;
            publish(app, ting, wake)
        })
    }
}

pub(super) fn replay(db: &Connection, from: i64, to: i64, apply: bool) -> Result {
    if from < 1 || to < from || to - from >= 8192 {
        return Err(invalid("Select 1–8192 events by sequence"));
    }
    let (epoch, on) = engine(db)?;
    if !on && apply {
        return Err(conflict("Start the engine before replay"));
    }
    let cursor: i64 = db.query_row("SELECT cursor FROM automation_progress", [], |r| r.get(0))?;
    if to > cursor {
        return Err(conflict("Range exceeds the automation checkpoint"));
    }
    let count: i64 = db.query_row(
        "SELECT count(*) FROM runs r JOIN definitions d ON d.seq=r.definition
        WHERE r.source BETWEEN ? AND ? AND status='skipped' AND NOT EXISTS (SELECT 1 FROM processor_inputs WHERE run=r.id) AND NOT EXISTS (SELECT 1 FROM operation_history WHERE run=r.id) AND d.enabled AND d.end_seq IS NULL",
        params![from, to],
        |r| r.get(0),
    )?;
    if apply {
        db.execute("UPDATE runs SET epoch=?,status='pending',ended=NULL,outcome=NULL
            WHERE source BETWEEN ? AND ? AND status='skipped' AND NOT EXISTS (SELECT 1 FROM processor_inputs WHERE run=runs.id) AND NOT EXISTS (SELECT 1 FROM operation_history WHERE run=runs.id) AND definition IN(SELECT seq FROM definitions WHERE enabled AND end_seq IS NULL)",params![epoch,from,to])?;
    }
    Ok(json!({"from":from,"to":to,"eligible":count,"submitted":if apply{count}else{0}}))
}

pub(super) struct Plan {
    failed: Vec<String>,
    group: Option<String>,
    head: i64,
    targets: Vec<(String, String, i64, String, i64, String)>,
}
// Matching broad selectors may visit a large tree. Only publish the plan
// under the writer if its snapshot is still current.
pub(super) fn plan(db: &Connection, name: Option<&str>, group: Option<&str>) -> Result<Plan> {
    let targets = db
        .prepare(
            "SELECT DISTINCT r.path,r.id,d.seq,d.resource,d.revision,h.handler
         FROM definitions d JOIN hooks h ON d.seq=h.definition JOIN policies p USING(definition,handler) CROSS JOIN resources r
         WHERE d.end_seq IS NULL AND enabled AND (?1 IS NULL OR d.name=?1)
            AND ?2 IS NULL AND p.group_by!='thread' AND ting_hook(h.target,r.id,r.path) LIMIT 513",
        )?
        .query_map(params![name,group], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if targets.len() > 512 {
        return Err(invalid(
            "Reconciliation exceeds 512 evaluations. Narrow the selection",
        ));
    }
    let failed = strings(
        db,
        "SELECT DISTINCT w.failed FROM processor_work w JOIN definitions d ON d.seq=w.definition
      WHERE w.failed IS NOT NULL AND (?1 IS NULL OR d.name=?1) AND (?2 IS NULL OR w.group_key=?2)",
        params![name, group],
    )?;
    Ok(Plan {
        group: group.map(str::to_owned),
        failed,
        head: head(db)?,
        targets,
    })
}

pub(super) fn reconcile(db: &Connection, actor: &str, plan: Plan, apply: bool) -> Result {
    if head(db)? != plan.head {
        return Err(conflict("Ting changed during reconciliation. Retry"));
    }
    let targets = plan.targets;
    let (epoch, on) = engine(db)?;
    if !on && apply {
        return Err(conflict("Start the engine before reconciliation"));
    }
    let count = targets.len() + plan.failed.len();
    let ranges = inspect::status(db)?["pauses"].clone();
    if apply {
        for run in plan.failed {
            // A previously failed batch may now span several groups.
            db.execute(
                "DELETE FROM holds WHERE run=?1 AND (?2 IS NULL OR item IN (
                SELECT file FROM processor_work WHERE failed=?1 AND group_key=?2))",
                params![run, plan.group],
            )?;
            db.execute("UPDATE processor_work SET retry_of=failed,failed=NULL,flush=1
                WHERE failed=?1 AND NOT EXISTS(SELECT 1 FROM holds WHERE run=?1 AND item=processor_work.file)",[run])?;
        }
        for (path, rid, d, resource, revision, handler) in targets {
            db.execute("INSERT INTO events(id,type,actor_id,created_ms) VALUES(?,'automation.reconcile',?,?)",params![id("evt-",12),actor,now()])?;
            let seq = db.last_insert_rowid();
            db.execute(
                "INSERT INTO reconcile_targets VALUES(?,?,?)",
                params![seq, rid, path],
            )?;
            db.execute("INSERT INTO runs(id,source,definition,resource,revision,handler,epoch,root,depth,status,group_key)
                SELECT ?1,?2,?3,?4,?5,?6,?7,?2,1,'pending',CASE group_by WHEN 'resource' THEN ?8 WHEN 'folder' THEN ?9
                WHEN 'sender' THEN ?10 ELSE 'all' END FROM policies WHERE definition=?3 AND handler=?6",params![id("run-",16),seq,d,resource,revision,handler,epoch,rid,parent(&path),actor])?;
        }
    }
    Ok(json!({"eligible":count,"submitted":if apply{count}else{0},"pauses":ranges}))
}

// Run one handler on a past event. The default is a dry run in a fresh
// snapshot. --apply records a run like any other and commits its effects.
pub(super) fn test(
    app: &App,
    ting: &str,
    name: &str,
    event: &str,
    handler: Option<&str>,
    group: Option<&str>,
    apply: bool,
) -> Result {
    let job = app.workers.run(ting, |db| {
        let seq: Option<i64> = match event.parse::<i64>() {
            Ok(n) => db.query_row("SELECT seq FROM events WHERE seq=?", [n], |r| r.get(0)),
            Err(_) => db.query_row("SELECT seq FROM events WHERE id=?", [event], |r| r.get(0)),
        }
        .optional()?;
        let seq = seq.ok_or_else(|| invalid("Unknown event. Pass a ledger sequence or an event ID"))?;
        if db.prepare_cached("SELECT 1 FROM occurrences WHERE source=?")?.exists([seq])? {
            return Err(invalid("Scheduled occurrences are internal. Use --at to preview a schedule"));
        }
        let (epoch, running) = engine(db)?;
        if apply && !running {
            return Err(conflict("Start the engine before applying a test"));
        }
        let found: Option<(i64, String, i64, String, String)> = db
            .query_row(
                "SELECT seq,resource,revision,grants,actor FROM definitions
                 WHERE name=? AND end_seq IS NULL AND enabled",
                [name],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;
        let Some((definition, resource, revision, grants, actor)) = found else {
            return Err(invalid(format!(
                "No enabled automation named {name}. Run ting automation enable {name} first"
            )));
        };
        let handlers = strings(
            db,
            "SELECT DISTINCT handler FROM hooks WHERE definition=? ORDER BY handler",
            [definition],
        )?;
        if handlers.is_empty() {
            return Err(invalid(format!("{name} has no event subscriptions. Use --at to preview a schedule")));
        }
        let handler = match handler {
            Some(h) if handlers.iter().any(|x| x == h) => h.to_owned(),
            Some(h) => {
                return Err(invalid(format!(
                    "{name} has no handler {h}. Handlers: {}",
                    handlers.join(", ")
                )));
            }
            None if handlers.len() == 1 => handlers[0].clone(),
            None => {
                return Err(invalid(format!(
                    "Choose a handler with --handler: {}",
                    handlers.join(", ")
                )));
            }
        };
        let keys=strings(db,"SELECT DISTINCT CASE p.group_by
             WHEN 'resource' THEN t.resource WHEN 'folder' THEN ting_parent(t.path)
             WHEN 'sender' THEN e.actor_id WHEN 'thread' THEN e.thread_id ELSE 'all' END
             FROM policies p JOIN events e ON e.seq=?3
             LEFT JOIN event_targets t ON t.seq=e.seq
             WHERE p.definition=?1 AND p.handler=?2
             AND (p.group_by!='thread' OR e.type='message')
             AND (p.group_by NOT IN ('resource','folder') OR (t.resource IS NOT NULL AND EXISTS(
              SELECT 1 FROM hooks h WHERE h.definition=?1 AND h.handler=?2 AND ting_hook(h.target,t.resource,t.path)
              AND ting_accepts(h.filters,e.type))))",params![definition,handler,seq])?;
        let key=match (group,keys.as_slice()) {
            (Some(key),_) if keys.iter().any(|k|k==key)=>key.into(),
            (None,[one])=>one.clone(),
            (_,[])=>return Err(invalid("This event cannot supply the handler's group key")),
            _=>return Err(invalid(format!("Choose --group from {}",keys.join(", ")))),
        };
        let job = Job {
            group:key,
            id: if apply { id("run-", 16) } else { id("test-", 16) },
            source: seq,
            definition,
            name: name.into(),
            handler,
            resource,
            grants: serde_json::from_str(&grants).unwrap_or_default(),
            actor,
            attempt: 1,
            epoch,
            root: seq,
            depth: 1,
            test: true,
        };
        if !job.current(db)? {
            return Err(conflict(&format!(
                "{name} was edited after it was enabled. Run ting automation enable {name} first"
            )));
        }
        if apply {
            if let Some(old) = db
                .query_row(
                    "SELECT id FROM runs WHERE source=? AND resource=? AND revision=? AND handler=? AND group_key=?",
                    params![seq, job.resource, revision, job.handler,job.group],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
            {
                return Err(conflict(&format!(
                    "Revision {revision} already handled this event (run {old}). Edit the handler and enable the new revision, or drop --apply for a dry run"
                )));
            }
            if db.query_row(
                "SELECT EXISTS(SELECT 1 FROM runs a
                  LEFT JOIN handlers h ON h.definition=?2 AND h.handler=?3

                  WHERE a.resource=?1 AND a.status IN ('pending','running','waiting','ready','calling')
                  AND h.concurrency!='any' AND a.handler=?3 AND (h.concurrency='one' OR a.group_key=?4))",
                params![job.resource,job.definition,job.handler,job.group],
                |r| r.get::<_, bool>(0),
            )? {
                return Err(conflict("Another run of this automation is in progress. Retry"));
            }
            db.execute(
                "INSERT INTO runs(id,source,definition,resource,revision,handler,epoch,root,depth,status,attempt,started,group_key)
                 VALUES(?,?,?,?,?,?,?,?,1,'running',1,?,?)",
                params![job.id, seq, definition, job.resource, revision, job.handler, epoch, seq, now(),job.group],
            )?;
            inspect::log(db, &job.id, "start", &format!("test {event}"))?;
        }
        Ok(job)
    })?;
    if apply {
        runtime::execute(app, ting, &job)?;
        let (status, outcome): (String, Option<String>) = app.workers.run(ting, |db| {
            Ok(db.query_row(
                "SELECT status,outcome FROM runs WHERE id=?",
                [&job.id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })?;
        return Ok(
            json!({"name":name,"handler":job.handler,"event":event,"run":job.id,
            "trigger":"test","status":status,"outcome":outcome,"committed":status=="succeeded"}),
        );
    }
    let mut data = json!({});
    let mut base = 0;
    let outcome = runtime::handler(app, ting, &job, true, &mut data, &mut base);
    let mut v = json!({"name":name,"handler":job.handler,"event":event,"seq":job.source,
        "committed":false,"stdout":data["stdout"],"stderr":data["stderr"],
        "operation":data["operation"],"effects":data["effects"],"warnings":data["warnings"]});
    if let Err(e) = outcome {
        v["error"] = json!(e.2);
    }
    Ok(v)
}

// An enabled preview uses the existing approval and IAM. For disabled
// code, simulate effects under the caller's authority without minting a
// new identity or a scheduler receipt. Keep any IAM bound to the file.
pub(super) fn test_at(
    app: &App,
    req: &Call,
    ting: &str,
    actor: &str,
    name: &str,
    at: &str,
    handler: Option<&str>,
) -> Result {
    let instant = chrono::DateTime::parse_from_rfc3339(at)
        .map_err(|_| invalid("Expected RFC3339 --at with time zone"))?;
    if instant.timestamp().rem_euclid(60) != 0 || instant.timestamp_subsec_nanos() != 0 {
        return Err(invalid("Use an exact minute for --at"));
    }
    let at = instant.timestamp_millis();
    let (job, s, revision) = app.workers.run(ting, |db| {
        let (definition, resource, revision, enabled): (i64, String, i64, bool) = db.query_row(
            "SELECT seq,resource,revision,enabled FROM definitions WHERE end_seq IS NULL AND name=?",
            [name],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        ).optional()?.ok_or_else(|| invalid(format!("No automation named {name}")))?;
        let (actor, grants) = if enabled {
            let (by, raw): (String, String) = db.query_row(
                "SELECT actor,grants FROM definitions WHERE seq=?",
                [definition], |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            (by, serde_json::from_str(&raw).map_err(|_| unavailable())?)
        } else {
            let iam: Option<String> = db.query_row(
                "SELECT agent_id FROM automation_actors WHERE resource=?",
                [&resource], |r| r.get(0),
            ).optional()?;
            let reg = app.db()?;
            let token = auth::user(&reg, req)?;
            let membership: String = reg.query_row(
                "SELECT epoch FROM joined_tings WHERE agent_id=? AND ting_id=?",
                params![actor, ting], |r| r.get(0),
            )?;
            (actor.to_owned(), json!({"iam":iam,"token":token,"membership":membership,
                "actions":["resource.read","resource.write","message.send"]}))
        };
        let mut schedules = timers::Schedule::list(db, definition)?
            .into_iter()
            .filter(|s| handler.is_none_or(|h| h == s.handler));
        let s = schedules
            .next()
            .ok_or_else(|| invalid("No matching scheduled handler"))?;
        if schedules.next().is_some() {
            return Err(invalid("Choose a scheduled handler with --handler"));
        }
        let job = Job {
            id: id("test-", 16),
            source: 0,
            definition,
            name: name.into(),
            group:"all".into(),handler: s.handler.clone(),
            resource,
            grants,
            actor,
            attempt: 1,
            epoch: engine(db)?.0,
            root: 0,
            depth: 1,
            test: true,
        };
        Ok((job, s, revision))
    })?;
    let spec = cron::Cron::parse(&s.cron, &s.tz)?;
    let matched = spec.next(at - 1)? == at;
    let utc = cron::utc(at)?;
    let local = spec.local(at)?;
    let mut data = json!({"at_ms":at,"revision":revision,"input":{
        "type":"automation.schedule","group":"all","id":"preview","seq":0,"ting":ting,"reference":format!("{ting}.preview"),
        "actor":"system","sender":"system","created_ms":at,"body":null,"tldr":null,"has_body":false,
        "thread_id":null,"reply_to":null,"to":[],"targets":[],"matches":[],
        "scheduled_at":utc,"scheduled_local":local,"scheduled_ms":at,"previous_at":null,"started_at":utc,
        "first_at":utc,"missed_count":0,"cron":s.cron,"tz":s.tz,"missed":s.missed
    }});
    let mut warnings = vec![];
    if !matched {
        warnings.push("This time does not match the declared schedule.");
    }
    if job.grants["iam"].is_null() {
        warnings.push("No automation IAM yet. actor.get() returns None before first enable.");
    }
    if !warnings.is_empty() {
        data["warnings"] = json!(warnings);
    }
    let outcome = runtime::handler(app, ting, &job, true, &mut data, &mut 0);
    let mut v = json!({"name":name,"revision":revision,"handler":s.handler,"identity":job.grants["iam"],
        "at":utc,"local":local,"cron":s.cron,"tz":s.tz,"matches":matched,
        "committed":false,"operation":data["operation"],"stdout":data["stdout"],"stderr":data["stderr"],"effects":data["effects"],"warnings":data["warnings"]});
    if let Err(e) = outcome {
        v["error"] = json!(e.2)
    }
    Ok(v)
}
