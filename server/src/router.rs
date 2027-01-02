mod commits;
pub(crate) use commits::Commits;
pub(crate) mod brief;
mod linked;
pub(crate) mod source;
pub(crate) mod spool;
use super::*;
use api::Call;
pub(crate) use linked::linked_feed;

pub fn duration(input: &str) -> Result<i64> {
    ting_skills::resources::duration_ms(input).map_err(invalid)
}

fn actor<T>(
    app: &App,
    req: &Call,
    a: &str,
    job: impl FnOnce(&mut Connection) -> Result<T>,
) -> Result<T> {
    let result = app.routers.run(a, move |db| {
        auth::user(&*app.db()?, req)?;
        job(db)
    })?;
    let reg = app.db()?;
    auth::user(&reg, req)?;
    identity::live(&reg, a)?;
    Ok(result)
}

const COLS: &str = "ordinal,envelope,routed_ms";
fn delivery(r: &rusqlite::Row) -> Result {
    let mut v: Value = serde_json::from_str(&r.get::<_, String>(1)?).map_err(|_| unavailable())?;
    v["ordinal"] = json!(r.get::<_, i64>(0)?);
    v["routed_ms"] = json!(r.get::<_, i64>(2)?);
    Ok(v)
}
fn events(mut rows: rusqlite::Rows<'_>) -> Result<Vec<Value>> {
    let mut out = vec![];
    while let Some(r) = rows.next()? {
        out.push(delivery(r)?)
    }
    Ok(out)
}

pub fn has_delivery(app: &App, actor: &str, ting: &str) -> Result<bool> {
    if !app.routers.exists(actor)? {
        return Ok(false);
    }
    app.routers.run(actor, |db| {
        Ok(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM feed WHERE ting=?)",
            [ting],
            |r| r.get(0),
        )?)
    })
}

pub fn copy(app: &App, a: &str, ting: &str, id: &str) -> Result<Option<messages::Event>> {
    if !app.routers.exists(a)? {
        return Ok(None);
    }
    app.routers.run(a, |db| {
        let mut q = db.prepare_cached(
            "SELECT envelope,body_id FROM feed WHERE ting=? AND envelope->>'id'=?",
        )?;
        let mut rows = q.query(params![ting, id])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let value = serde_json::from_str(&row.get::<_, String>(0)?).map_err(|_| unavailable())?;
        Ok(Some(messages::Event {
            value,
            body_id: row.get(1)?,
        }))
    })
}

/// A saved copy by message reference, from the actor DB alone: no ting worker
/// and no origin call, so it answers with the source down, left or unlinked.
/// Not found means this IAM has no saved copy.
pub(crate) fn read_saved(app: &App, req: &Call, a: &str, ting: &str, mid: &str) -> Result {
    if !app.routers.exists(a)? {
        return Err(missing());
    }
    let mut v = actor(app, req, a, |db| {
        let mut q = db.prepare_cached(
            "SELECT envelope,body_id,body,reasons FROM feed WHERE ting=? AND envelope->>'id'=?",
        )?;
        let mut rows = q.query(params![ting, mid])?;
        let row = rows.next()?.ok_or_else(missing)?;
        let mut v: Value =
            serde_json::from_str(&row.get::<_, String>(0)?).map_err(|_| unavailable())?;
        let reference: Option<String> = row.get(1)?;
        let materialized = row.get::<_, Option<String>>(3)?.is_some();
        // A local reference needs its ledger; the local read resolves those.
        if reference.is_some() && !materialized {
            return Err(unavailable());
        }
        v["body"] = json!(row.get::<_, Option<String>>(2)?);
        Ok(v)
    })?;
    messages::recipients(req, a, std::slice::from_mut(&mut v));
    Ok(v)
}

fn ordinal(s: &str) -> Result<i64> {
    s.parse()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| invalid("Expected a positive feed ordinal"))
}
pub fn show(app: &App, req: &Call, a: &str, key: &str) -> Result {
    let ord = ordinal(key)?;
    if !app.routers.exists(a)? {
        return Err(missing());
    }
    let view = req.param("view");
    if !matches!(view, None | Some("subscriptions" | "reference")) {
        return Err(invalid("Unknown feed view"));
    }
    actor(app, req, a, |db| {
        show_saved(app, db, a, ord, view, &req.auth.policy.users, None)
    })
}

pub(crate) fn show_saved(
    app: &App,
    db: &Connection,
    a: &str,
    ord: i64,
    view: Option<&str>,
    users: &policy::Selector,
    scope: Option<(&str, &Connection)>,
) -> Result {
    let mut q = db.prepare_cached(&format!(
            "SELECT {COLS},ting,body_id,subscription_ids,body,reasons FROM feed WHERE ordinal=?1 AND (?2 IS NULL OR ting=?2)"
        ))?;
    let mut rows = q.query(params![ord, scope.map(|s| s.0)])?;
    let row = rows.next()?.ok_or_else(missing)?;
    let mut v = delivery(row)?;
    let ting: String = row.get(3)?;
    if view == Some("reference") {
        // `send --reply ORDINAL` uses this value to select a mutation
        // destination. Only the home-owned source column can name that ting.
        if app.links.is_linked(&ting) {
            let mid = v["id"]
                .as_str()
                .filter(|s| valid(s, "msg-", 12) || valid(s, "evt-", 12))
                .ok_or_else(unavailable)?;
            return Ok(json!({"reference":format!("{ting}.{mid}")}));
        }
        return Ok(json!({"reference":v["reference"]}));
    }
    let ids: String = row.get(5)?;
    let owner_rule = (v["rule"] == "owner").then(|| v["because"].clone());
    let direct = v["to"]
        .as_array()
        .is_some_and(|to| to.iter().any(|id| id == a));
    let body: Option<String> = if view == Some("subscriptions") {
        v = json!({});
        None
    } else {
        messages::filter_recipients(users, a, std::slice::from_mut(&mut v));
        v["body"] = Value::Null;
        row.get(4)?
    };
    v["direct"] = json!(direct);
    v["subscriptions"] = json!([]);
    // A copy from another installation carries its own details.
    if let Some(reasons) = row.get::<_, Option<String>>(7)? {
        v["subscriptions"] = serde_json::from_str(&reasons).map_err(|_| unavailable())?;
        if let (Some(because), Some(list)) = (&owner_rule, v["subscriptions"].as_array_mut()) {
            list.push(json!({"id":"system","rule":"owner","because":because}));
        }
        if view != Some("subscriptions") {
            v["body"] = json!(row.get::<_, Option<String>>(6)?);
        }
        return Ok(v);
    }
    if ids != "[]" || body.is_some() {
        let details = |source: &Connection| -> Result<()> {
            if ids != "[]" {
                v["subscriptions"] = tree::explanation(source, a, &ting, &ids)?;
            }
            if let Some(because) = &owner_rule {
                v["subscriptions"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"id":"system","rule":"owner","because":because}));
            }
            if body.is_some() {
                v["body"] = messages::body(source, body)?;
            }
            Ok(())
        };
        if let Some((_, source)) = scope {
            details(source)?
        } else {
            app.workers.run(&ting, |db| details(db))?
        }
    }
    Ok(v)
}
pub fn feed(app: &App, req: &Call, a: &str) -> Result {
    feed_page(app, &req.params(), a, &req.auth.policy.users, Some(req))
}

// Only the host command can refresh the connector. A shell sees saved copies.
pub(crate) fn feed_page(
    app: &App,
    req: &api::Params,
    a: &str,
    users: &policy::Selector,
    refresh: Option<&Call>,
) -> Result {
    let ting = req.param("ting");
    let live = match refresh {
        Some(call) => {
            let (local, linked) = ingest_tings(app, call, a, false)?;
            if !linked.is_empty() {
                linked::foreground(app, call, a, &linked, spool::Trigger::Connector, false)?;
            }
            local
        }
        None => {
            policy::require(ting.is_some())?;
            vec![]
        }
    };
    let from = req.param("from");
    let to = req.param("to").map(|s| if s == "me" { a } else { s });
    if let Some(id) = to {
        if !valid(id, "iam-", 5) {
            return Err(invalid("Expected me or an IAM"));
        }
        policy::require(id == a || users.allows(id))?;
    }
    let thread = req.param("thread");
    let search = req.param("search");
    let since = req.param("since").map(duration).transpose()?;
    let limit = req.limit()?;
    let after = parse_after(req.param("after"))?;
    let mut before = req
        .param("before")
        .map(ordinal)
        .transpose()?
        .unwrap_or(i64::MAX);
    let filters = json!([a, ting, from, to, thread, search, since, after, before]);
    let tag = |n: i64| hex(&hash(&json!([filters, n]).to_string())[..12]);
    if let Some(cursor) = req.param("cursor") {
        let (n, sig) = cursor
            .split_once('.')
            .ok_or_else(|| invalid("Invalid cursor"))?;
        before = ordinal(n)?;
        if sig != tag(before) {
            return Err(invalid("Stale or mismatched feed cursor"));
        }
    }
    if live.is_empty() && !app.routers.exists(a)? {
        return Ok(json!({"items":[],"next":null}));
    }
    let load = |db: &Connection| {
        let sql = format!(
            "SELECT {COLS} FROM feed WHERE ordinal>?1 AND ordinal<?2
            AND (?3 IS NULL OR ting=?3)
            AND (?4 IS NULL OR envelope->>'sender'=?4)
            AND (?5 IS NULL OR envelope->>'thread_id'=?5)
            AND (?6 IS NULL OR instr(lower(envelope->>'summary'),lower(?6))>0)
            AND (?7 IS NULL OR envelope->>'created_ms'>=?7)
            AND (?9 IS NULL OR EXISTS(SELECT 1 FROM json_each(envelope,'$.to') WHERE value=?9))
            ORDER BY ordinal DESC LIMIT ?8"
        );
        let mut q = db.prepare_cached(&sql)?;
        events(q.query(params![
            after,
            before,
            ting,
            from,
            thread,
            search,
            since.map(|ms| now() - ms),
            limit + 1,
            to
        ])?)
    };
    let mut rows = if let Some(call) = refresh {
        actor(app, call, a, |db| {
            for n in live {
                spool::route(app, db, a, &n, call, spool::Trigger::Connector)?;
            }
            load(db)
        })?
    } else {
        app.routers.run(a, |db| load(db))?
    };
    let next = if rows.len() > limit {
        rows.truncate(limit);
        let n = rows[limit - 1]["ordinal"]
            .as_i64()
            .ok_or_else(unavailable)?;
        Some(format!("{n}.{}", tag(n)))
    } else {
        None
    };
    messages::filter_recipients(users, a, &mut rows);
    Ok(json!({"items":rows,"next":next}))
}

fn after(req: &Call) -> Result<i64> {
    parse_after(req.param("after"))
}
fn parse_after(value: Option<&str>) -> Result<i64> {
    value
        .unwrap_or("0")
        .parse()
        .ok()
        .filter(|n| *n >= 0)
        .ok_or_else(|| invalid("Expected a non-negative feed ordinal"))
}

// Ting selection limits new ingestion. Saved copies belong to the actor,
// including copies from tings since left or archived.
// Returns local and linked sources; linked ones are imported through their
// origin, never opened here.
fn ingest_tings(
    app: &App,
    req: &Call,
    a: &str,
    manual: bool,
) -> Result<(Vec<String>, Vec<String>)> {
    let reg = app.db()?;
    let filter = req.param("ting");
    if let Some(ting) = filter {
        sessions::target(&reg, ting, false)?;
    }
    if !manual && !sessions::connected(&reg, a)? {
        return Ok(Default::default());
    }
    let policy = req.access(&reg, Some(a))?;
    let mut tings = sessions::joined(&reg, a)?;
    tings.retain(|ting| filter.is_none_or(|s| s == ting) && policy.tings.allows(ting));
    Ok(linked::split(app, tings))
}

fn forward(db: &Connection, after: i64, ting: Option<&str>, limit: usize) -> Result<Vec<Value>> {
    let sql = format!(
        "SELECT {COLS} FROM feed WHERE ordinal>?1 AND (?2 IS NULL OR ting=?2)
        ORDER BY ordinal LIMIT ?3"
    );
    let mut q = db.prepare_cached(&sql)?;
    events(q.query(params![after, ting, limit])?)
}
fn page(req: &Call, a: &str, mut rows: Vec<Value>) -> Result {
    let Some(last) = rows.last() else {
        return Ok(Value::Null);
    };
    let next = last["ordinal"].as_i64().ok_or_else(unavailable)?;
    messages::recipients(req, a, &mut rows);
    Ok(json!({"events":rows,"next":next}))
}
pub fn manual_poll(app: &App, req: &Call, a: &str) -> Result {
    let after = after(req)?;
    let limit = req.limit()?;
    let (tings, linked) = ingest_tings(app, req, a, true)?;
    let refreshed = if linked.is_empty() {
        Ok(())
    } else {
        linked::foreground(app, req, a, &linked, spool::Trigger::ManualPoll, true)
    };
    if tings.is_empty() && !app.routers.exists(a)? {
        refreshed?;
        return Ok(Value::Null);
    }
    let rows = actor(app, req, a, |db| {
        for ting in tings {
            spool::route(app, db, a, &ting, req, spool::Trigger::ManualPoll)?;
        }
        forward(db, after, req.param("ting"), limit)
    })?;
    // Never suppress a saved page. But an explicit poll of one linked
    // source must not report a failed refresh as an empty source.
    if rows.is_empty() {
        refreshed?;
    }
    page(req, a, rows)
}

// A live feed is a manual consumer. Never touch the connector's offered/delivered cursor.
pub(crate) fn window(
    app: &App,
    req: &Call,
    a: &str,
    s: &query::Stream,
    after: Option<i64>,
) -> Result<query::Page> {
    let mut call = req.clone();
    call.query.clear();
    if let Some(u) = &s.ting {
        call.query.insert("ting".into(), u.clone());
    }
    let (tings, linked) = ingest_tings(app, &call, a, true)?;
    if !linked.is_empty() {
        linked::background(app, &call, a, linked, spool::Trigger::ManualPoll);
    }
    actor(app, &call, a, |db| {
        for u in tings {
            spool::route(app, db, a, &u, &call, spool::Trigger::ManualPoll)?;
        }
        saved_window(db, a, &call.auth.policy.users, s, after, false)
    })
}
pub(crate) fn saved_window(
    db: &Connection,
    a: &str,
    users: &policy::Selector,
    s: &query::Stream,
    after: Option<i64>,
    scoped: bool,
) -> Result<query::Page> {
    let head = if scoped {
        let ting = s.ting.as_deref().ok_or_else(missing)?;
        db.query_row(
            "SELECT coalesce(max(ordinal),0) FROM feed WHERE ting=?",
            [ting],
            |r| r.get(0),
        )?
    } else {
        db.query_row("SELECT coalesce(max(ordinal),0) FROM feed", [], |r| {
            r.get(0)
        })?
    };
    let mut rows = if let Some(n) = after {
        forward(db, n, s.ting.as_deref(), s.limit + 1)?
    } else {
        let mut stmt=db.prepare_cached(&format!("SELECT {COLS} FROM feed WHERE ordinal<?1 AND (?2 IS NULL OR ting=?2) ORDER BY ordinal DESC LIMIT ?3"))?;
        events(stmt.query(params![s.before.unwrap_or(i64::MAX), s.ting, s.limit + 1])?)?
    };
    let more = rows.len() > s.limit;
    rows.truncate(s.limit);
    messages::filter_recipients(users, a, &mut rows);
    query::Page::stream(rows, more, after, head, "ordinal")
}

fn check_lease(reg: &Connection, req: &Call, a: &str) -> Result<sessions::Lease> {
    let tid = auth::user(reg, req)?;
    identity::live(reg, a)?;
    sessions::lease(reg, a, &tid, req)
}

pub fn poll(app: &App, req: &Call, a: &str, deadline: &mut Option<i64>) -> Result {
    let native = match req.param("view") {
        None => false,
        Some("brief") => true,
        _ => return Err(invalid("Unknown delivery view")),
    };
    // Cache only which source revisions this lease has scanned. Rejoining
    // changes the epoch. A new publication invalidates the cached revision.
    let mut targets = {
        let reg = app.db()?;
        let lease = check_lease(&reg, req, a)?;
        if !native && lease.native {
            return Err(conflict("Reconnect to change delivery mode"));
        }
        let policy = req.access(&reg, Some(a))?;
        let mut q = reg.prepare_cached(
            "SELECT j.ting_id,j.epoch,coalesce(v.revision,0) FROM joined_tings j
             LEFT JOIN scanned s USING(agent_id,ting_id,epoch)
             LEFT JOIN activity v USING(ting_id)
             WHERE j.agent_id=? AND s.revision IS NOT coalesce(v.revision,0)
             ORDER BY j.ting_id",
        )?;
        let mut targets = q
            .query_map([a], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        targets.retain(|(ting, ..)| policy.tings.allows(ting));
        targets
    };
    // Linked sources refresh beside this poll and wake it when copies land.
    // A waiting connector rechecks them on a bounded interval.
    let mut linked = vec![];
    if app.links.any() {
        targets.retain(|(ting, ..)| {
            let remote = app.links.is_linked(ting);
            if remote {
                linked.push(ting.clone());
            }
            !remote
        });
    }
    let remote = !linked.is_empty();
    if remote {
        linked::background(app, req, a, linked, spool::Trigger::Connector);
    }
    if remote {
        let t = now() + linked::RECHECK_MS;
        *deadline = Some(t);
    }
    if !native && req.method == "GET" && targets.is_empty() && !app.routers.exists(a)? {
        return Ok(Value::Null);
    }
    let recheck = *deadline;
    let result = app.routers.run(a, |db| {
        // Persist a completed handoff before waiting for new work. Long
        // poll wakeups may repeat the same confirmation, which is harmless.
        let cursor = cursor(app, db, req, a)?;
        for (ting, _, _) in &targets {
            spool::route(app, db, a, ting, req, spool::Trigger::Connector)?;
        }
        let rows = (!native)
            .then(|| forward(db, cursor, None, 4))
            .transpose()?;
        let reg = app.db()?;
        check_lease(&reg, req, a)?;
        for (ting, epoch, revision) in targets {
            reg.prepare_cached("INSERT OR REPLACE INTO scanned VALUES(?,?,?,?)")?
                .execute(params![a, ting, epoch, revision])?;
        }
        let Some(rows) = rows else {
            drop(reg);
            return brief::poll(app, db, req, a, cursor, deadline);
        };
        if let Some(last) = rows.last()
            && reg
                .prepare_cached("UPDATE leases SET offered=? WHERE agent_id=? AND brief IS NULL")?
                .execute(params![last["ordinal"].as_i64(), a])?
                == 0
        {
            return Err(conflict("Reconnect to change delivery mode"));
        }
        drop(reg);
        page(req, a, rows)
    });
    if let (Some(t), true) = (recheck, remote) {
        *deadline = Some(deadline.map_or(t, |d| d.min(t)));
    }
    result
}

fn cursor(app: &App, db: &Connection, req: &Call, a: &str) -> Result<i64> {
    let current: i64 = db
        .prepare_cached("SELECT delivered FROM identity")?
        .query_row([], |r| r.get(0))?;
    if req.method == "GET" {
        return Ok(current);
    }
    let through = req.body["through"]
        .as_i64()
        .filter(|n| *n > 0)
        .ok_or_else(|| invalid("Expected a positive through ordinal"))?;
    brief::advance(app, db, req, a, current, through)
}

pub fn delivered(app: &App, req: &Call, a: &str) -> Result {
    app.routers
        .run(a, |db| Ok(json!({"delivered":cursor(app,db,req,a)?})))
}
