//! Home ingestion of linked sources. Lazy: only an active connector poll,
//! manual poll, feed listing or live feed view asks, and at most once per
//! recheck interval per actor and ting. Never holds the registry, a ting or
//! the actor writer across the network; a slow or failed origin never holds
//! up local delivery.
use super::*;
use std::time::Instant;

/// How long a fetched linked source counts as current for polls and views.
pub(crate) const RECHECK_MS: i64 = 5_000;
/// Stop starting pages after this interval. An in-flight page, including a
/// single-copy retry on an authenticated 413, has its own transport deadline.
const FOREGROUND: Duration = Duration::from_secs(3);
/// Stop starting pages after 30 s in a background traversal. A final in-flight
/// RPC has its own finite deadline; a later poll can resume from the checkpoint.
const BACKGROUND: Duration = Duration::from_secs(30);

/// Does this actor follow any enabled linked source? No SQL on an
/// installation without links.
pub(crate) fn linked_feed(app: &App, reg: &Connection, actor: &str) -> Result<bool> {
    if !app.links.any() {
        return Ok(false);
    }
    Ok(reg
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM joined_tings j JOIN linked_tings l USING(ting_id)
            WHERE j.agent_id=? AND l.disabled_ms IS NULL)",
        )?
        .query_row([actor], |r| r.get(0))?)
}

/// Split joined sources into local and linked ones.
pub(super) fn split(app: &App, tings: Vec<String>) -> (Vec<String>, Vec<String>) {
    if !app.links.any() {
        return (tings, vec![]);
    }
    tings.into_iter().partition(|t| !app.links.is_linked(t))
}

/// Claim one refresh of `ting` for `actor` in the in-memory `scanned` table.
/// Concurrent or repeated triggers within the interval get nothing unless
/// forced; a rejoin (new epoch) is always due.
pub(super) fn claim(app: &App, actor: &str, ting: &str, force: bool) -> Result<bool> {
    let now = now();
    let changed = app.db()?.prepare_cached(
        "INSERT INTO scanned SELECT agent_id,ting_id,epoch,?3 FROM joined_tings WHERE agent_id=?1 AND ting_id=?2
        ON CONFLICT(agent_id,ting_id) DO UPDATE SET epoch=excluded.epoch,revision=excluded.revision
        WHERE ?4 OR scanned.epoch!=excluded.epoch OR scanned.revision<=excluded.revision-?5",
    )?
    .execute(params![actor, ting, now, force, RECHECK_MS])?;
    Ok(changed == 1)
}

/// Least recently claimed first, so a slow source (claimed last time, then
/// cut off by the time bound) cannot starve the others.
pub(super) fn fair(app: &App, who: &str, tings: &[String]) -> Vec<String> {
    let mut order: Vec<(i64, String)> = tings.iter().map(|t| (0, t.clone())).collect();
    if tings.len() > 1
        && let Ok(reg) = app.db()
        && let Ok(mut q) =
            reg.prepare_cached("SELECT revision FROM scanned WHERE agent_id=? AND ting_id=?")
    {
        for (rev, ting) in &mut order {
            *rev = q
                .query_row(params![who, ting.as_str()], |r| r.get(0))
                .optional()
                .ok()
                .flatten()
                .unwrap_or(0);
        }
    }
    order.sort();
    order.into_iter().map(|(_, t)| t).collect()
}

/// The peer fetch for one page, through the shared authenticated call.
pub(crate) fn fetch(
    app: &App,
    req: &Call,
    ting: &str,
    request: &source::Request,
) -> Result<source::DeliveryPage> {
    let op = json!({"kind":"scan","request":request});
    let page = match federation::call(app, req, ting, op) {
        Err(e) if e.0 == 413 => {
            // A new admission on both installations, never a URL, sequence or
            // token supplied by the peer. Retry the SAME exclusive checkpoint.
            let mut one = request.clone();
            one.window.budget.rows = 1;
            let reply = federation::call(
                app,
                req,
                ting,
                json!({"kind":"scan","request":one,"large":true}),
            )?;
            if !reply["copies"].as_array().is_some_and(|c| c.len() <= 1) {
                return Err(Error(502, "bad_peer_page", "Not a single-copy scan".into()));
            }
            reply
        }
        other => other?,
    };
    serde_json::from_value(page)
        .map_err(|_| Error(502, "bad_peer_page", "Rejected delivery page".into()))
}

fn ingest(
    app: &App,
    req: &Call,
    who: &str,
    ting: &str,
    trigger: spool::Trigger,
    stop: Instant,
) -> Result<()> {
    let mut deferred = false;
    let mut fetch = |r: &source::Request| {
        if Instant::now() >= stop || app.shutdown.requested() {
            deferred = true;
            return Err(unavailable());
        }
        fetch(app, req, ting, r)
    };
    match source::ingest_linked(app, req, who, ting, trigger, &mut fetch) {
        Ok(_) => {}
        Err(_) if deferred => {}
        // A combined feed continues with reachable sources. The claim
        // spaces out retries; a later request catches up from the checkpoint.
        Err(e) => {
            eprintln!("Linked feed {ting} for {who}: {} {}", e.0, e.1);
            return Err(e);
        }
    }
    Ok(())
}

/// Refresh within this request, bounded in time. Used where the caller asked
/// for fresh results: a manual poll (forced) or a feed listing.
pub(super) fn foreground(
    app: &App,
    req: &Call,
    who: &str,
    tings: &[String],
    trigger: spool::Trigger,
    force: bool,
) -> Result<()> {
    let targeted = req.param("ting").is_some() && trigger == spool::Trigger::ManualPoll;
    let stop = Instant::now() + FOREGROUND;
    for ting in fair(app, who, tings) {
        if Instant::now() >= stop || app.shutdown.requested() {
            break;
        }
        if claim(app, who, &ting, force)? {
            let result = ingest(app, req, who, &ting, trigger, stop);
            if targeted {
                result?;
            }
        }
    }
    Ok(())
}

/// Advance a lazy traversal by ONE attempted source. Dropping the rest
/// (deadline, shutdown) cannot make any unvisited source look fresh.
pub(super) fn next_attempt(
    app: &App,
    who: &str,
    sources: &mut impl Iterator<Item = String>,
) -> Option<String> {
    sources.find(|ting| claim(app, who, ting, false).unwrap_or(false))
}

/// Refresh without delaying the caller: a connector poll or a live window.
/// Imported copies wake the actor's waits and live views.
pub(super) fn background(
    app: &App,
    req: &Call,
    who: &str,
    tings: Vec<String>,
    trigger: spool::Trigger,
) {
    let Some(slot) = app.links.wire.refresh(who) else {
        return;
    };
    let mut sources = fair(app, who, &tings).into_iter();
    // Claim just the first attempt before scheduling. If everything is
    // fresh no job is spawned. Unvisited sources keep their earlier rank.
    let Some(first) = next_attempt(app, who, &mut sources) else {
        return;
    };
    let (app, req, who) = (app.clone(), req.clone(), who.to_owned());
    let job = move || {
        let _slot = slot;
        let stop = Instant::now() + BACKGROUND;
        let _ = ingest(&app, &req, &who, &first, trigger, stop);
        while Instant::now() < stop && !app.shutdown.requested() {
            let Some(ting) = next_attempt(&app, &who, &mut sources) else {
                break;
            };
            let _ = ingest(&app, &req, &who, &ting, trigger, stop);
        }
    };
    match tokio::runtime::Handle::try_current() {
        Ok(rt) => drop(rt.spawn_blocking(job)),
        Err(_) => job(),
    }
}
