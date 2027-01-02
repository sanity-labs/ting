//! Delivery pages: indexed matching at a ting's origin, durable import at an
//! IAM's home. A local source keeps cheap references into its own ledger. A
//! page for another installation carries immutable copies of everything the
//! recipient may later read with the origin unreachable.
use super::*;
use serde::{Deserialize, Serialize};
#[path = "source_checks.rs"]
mod checks;

/// Upper bounds of one page, whoever asks.
pub(crate) const MAX_ROWS: usize = 128;
pub(crate) const MAX_SPAN: i64 = 4096;
pub(crate) const MAX_BYTES: usize = 4 << 20;

/// A DM-only grant keeps a separate checkpoint so a later resource grant can
/// recover resource events it skipped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Mode {
    Dm,
    Full,
}
impl Mode {
    pub(crate) fn of(policy: &policy::Policy) -> Self {
        if policy.actions.allows("resource.read") {
            Self::Full
        } else {
            Self::Dm
        }
    }
    pub(crate) fn checkpoint(self, ting: &str) -> String {
        match self {
            Self::Full => ting.to_owned(),
            Self::Dm => format!("{ting}:dm"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Budget {
    pub rows: usize,
    pub span: i64,
    /// Only enforced for materialized copies.
    pub bytes: usize,
}
impl Budget {
    pub(crate) const MAX: Self = Self {
        rows: MAX_ROWS,
        span: MAX_SPAN,
        bytes: MAX_BYTES,
    };
    /// What a home asks of another installation: well inside the transport's
    /// reply cap after framing. A single larger copy still travels alone.
    pub(crate) const REMOTE: Self = Self {
        rows: MAX_ROWS,
        span: MAX_SPAN,
        bytes: 3 << 20,
    };
    fn clamp(self) -> Self {
        Self {
            rows: self.rows.clamp(1, MAX_ROWS),
            span: self.span.clamp(1, MAX_SPAN),
            bytes: self.bytes.clamp(1, MAX_BYTES),
        }
    }
}

/// Everything but the ting: the exclusive checkpoint, the mode, the upper
/// bound fixed by the first page of a refresh and the page budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Window {
    pub after: i64,
    pub mode: Mode,
    pub high: Option<i64>,
    pub budget: Budget,
}

/// What a home asks an origin for. The recipient is never an argument: the
/// origin uses the member it admitted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Request {
    pub ting: String,
    #[serde(flatten)]
    pub window: Window,
}

/// `through` is the last source position fully examined. Every match in
/// `(after, through]` is in `copies`, in source order; `through` can advance
/// over an empty page and is `after` only when nothing is left below `high`.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct DeliveryPage {
    pub ting: String,
    pub mode: Mode,
    pub after: i64,
    pub high: i64,
    pub through: i64,
    pub copies: Vec<Copy>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Copy {
    pub seq: i64,
    pub envelope: Value,
    pub details: Details,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Details {
    /// Resolved on demand from the local ledger.
    Local {
        body_id: Option<String>,
        subscription_ids: String,
    },
    /// Frozen at the origin for this recipient: body text and historical
    /// explanations (`tree::explanation`). The owner rule stays in the envelope.
    Materialized {
        body: Option<String>,
        reasons: Value,
        subscription_ids: String,
        /// Brief priority frozen at the origin (owned target, handoff or
        /// completion), so a home never opens the source to rank a brief.
        #[serde(default)]
        urgent: bool,
    },
}

fn message(db: &Connection, ting: &str, seq: i64, id: &str) -> Result<messages::Event> {
    let mut event = messages::published_envelope(db, ting, id)?;
    let v = &mut event.value;
    v["seq"] = json!(seq);
    v["summary"] = v["tldr"].clone();
    v["kind"] = json!(if v["resources"].is_array() {
        "resource"
    } else {
        "dm"
    });
    Ok(event)
}
// Say why an owner received a message nobody addressed to them. The rule row
// keeps the target that qualified at publication.
fn owner_rule(db: &Connection, seq: i64, owner: &str, v: &mut Value) -> Result<()> {
    let rule: Option<String> = db
        .prepare_cached("SELECT rule FROM event_recipients WHERE event_seq=?1 AND actor_id=?2")?
        .query_row(params![seq, owner], |r| r.get(0))
        .optional()?
        .flatten();
    let path = rule
        .as_deref()
        .and_then(|r| r.strip_prefix("owner:"))
        .filter(|p| !p.is_empty());
    v["rule"] = json!("owner");
    v["because"] = json!(match path {
        Some(p) => format!("you own {p} (system rule)"),
        None => "you own the target (system rule)".to_owned(),
    });
    Ok(())
}

// Subscription intervals use the original path at publication. Keep the indexed
// ID and path lookups separate from glob matching. UNION deduplicates overlaps.
const ROUTE: &str = "
WITH interests AS (
    SELECT id,target,glob,filters,max(?2,start_seq) AS lo,min(?3+1,coalesce(end_seq,?3+1)) AS hi
    FROM subscriptions WHERE actor=?1 AND ?5 AND (end_seq IS NULL OR end_seq>?2) AND start_seq<?3
), eligible(seq,subscription,filters) AS (
    SELECT event_seq,CASE WHEN rule LIKE 'owner%' THEN 'own' END,'' FROM event_recipients
    WHERE actor_id=?1 AND event_seq>?2 AND event_seq<=?3
    UNION
    SELECT t.seq,w.workflow,'' FROM responsibilities w CROSS JOIN event_targets t
    WHERE ?5 AND w.actor=?1 AND w.first_seq<=?3 AND w.last_seq>?2 AND t.resource=w.resource
      AND t.seq BETWEEN max(?2+1,w.first_seq) AND min(?3,w.last_seq)
    UNION
    SELECT t.seq,i.id,i.filters FROM interests i CROSS JOIN event_targets t
    WHERE t.resource=i.target AND t.seq>i.lo AND t.seq<i.hi
    UNION
    SELECT t.seq,i.id,i.filters FROM interests i CROSS JOIN event_targets t
    WHERE NOT i.glob AND t.path=i.target AND t.seq>i.lo AND t.seq<i.hi
    UNION
    SELECT t.seq,i.id,i.filters FROM interests i CROSS JOIN event_targets t
    WHERE i.glob AND t.seq>i.lo AND t.seq<i.hi AND ting_match(i.target,t.path)
)
-- Drive primary key lookups from the short candidate list, even without ANALYZE.
SELECT seq,id,json_group_array(subscription) FILTER (WHERE subscription IS NOT NULL)
FROM eligible CROSS JOIN events USING(seq)
WHERE (?5 OR resource_id IS NULL) AND (filters='' OR ting_accepts(filters,type))
    AND (subscription IS NULL OR subscription='own' OR (actor_id!=?1 AND (subscription GLOB 'wf-*' OR created_ms>=?4)))
GROUP BY seq ORDER BY seq LIMIT 128";
// The local fast path keeps the original literal limit; smaller budgets stop early.
const _: () = assert!(MAX_ROWS == 128);

/// Origin: match one page for `recipient` in the open ledger `log`. Copies
/// hold local references. `cutoff` bounds indirect catch-up (seven days).
pub(crate) fn scan(
    log: &Connection,
    recipient: &str,
    ting: &str,
    w: Window,
    cutoff: i64,
) -> Result<DeliveryPage> {
    let budget = w.budget.clamp();
    let after = w.after;
    let high = match w.high {
        Some(n) => n,
        None => log
            .prepare_cached("SELECT coalesce(max(seq),0) FROM events")?
            .query_row([], |r| r.get::<_, i64>(0))?,
    };
    let mut page = DeliveryPage {
        ting: ting.to_owned(),
        mode: w.mode,
        after,
        high,
        through: after,
        copies: Vec::new(),
    };
    if high <= after {
        return Ok(page);
    }
    // Bound both the candidate range and the data copied out of the ting.
    let mut end = high.min(after.saturating_add(budget.span));
    let mut q = log.prepare_cached(ROUTE)?;
    let mut rows = q.query(params![recipient, after, end, cutoff, w.mode == Mode::Full])?;
    while let Some(row) = rows.next()? {
        let seq = row.get(0)?;
        let mut event = message(log, ting, seq, &row.get::<_, String>(1)?)?;
        let mut ids = row.get::<_, String>(2)?;
        if ids.contains("\"own\"") {
            // An owner copy that no subscription or assignment also matched is
            // attributed to the owner rule. Otherwise the other reason wins and
            // the copy is delivered once.
            let mut all: Vec<String> = serde_json::from_str(&ids).unwrap_or_default();
            all.retain(|id| id != "own");
            // Only a matching subscription outranks the owner rule; workflow
            // responsibility does not remove the explanation.
            if all.iter().all(|id| id.starts_with("wf-")) {
                owner_rule(log, seq, recipient, &mut event.value)?;
                all.push("own".into());
            }
            ids = json!(all).to_string();
        }
        page.copies.push(Copy {
            seq,
            envelope: event.value,
            details: Details::Local {
                body_id: event.body_id,
                subscription_ids: ids,
            },
        });
        // A full page must stop at its last match, never skip the next one.
        if page.copies.len() == budget.rows {
            end = seq;
            break;
        }
    }
    page.through = end;
    Ok(page)
}

// Count escaped JSON without allocating a second serialized body/reason list.
struct Count(usize);
impl std::io::Write for Count {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 += bytes.len();
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Origin entry for another installation. The caller has admitted the peer,
/// the link and `recipient` as a current member of the local `req.ting`, and
/// checked that `Mode::Full` is within the forwarded grant. `users` is the
/// forwarded user selector; recipients outside it are redacted before export.
/// Nothing here advances any origin state.
pub(crate) fn origin_scan(
    app: &App,
    recipient: &str,
    req: &Request,
    users: &policy::Selector,
) -> Result<DeliveryPage> {
    let cutoff = now() - sessions::WEEK;
    let budget = req.window.budget.clamp();
    let mut page = app.workers.run(&req.ting, |log| {
        let mut page = scan(log, recipient, &req.ting, req.window, cutoff)?;
        let mut bytes = Count(0);
        let rows = page.copies.len();
        for i in 0..rows {
            let copy = &mut page.copies[i];
            let Details::Local {
                body_id,
                subscription_ids,
            } = &mut copy.details
            else {
                continue;
            };
            let body = match messages::body(log, body_id.take())? {
                Value::String(s) => Some(s),
                _ => None,
            };
            let ids = std::mem::take(subscription_ids);
            // Avoid building thousands of reasons on a short multi-copy RPC
            // only to discover that it needed a one-copy window. Its retry
            // receives fresh admission, a longer deadline and its own budget.
            if budget.rows > 1
                && (body.as_ref().is_some_and(|b| b.len() > MAX_BYTES) || ids.len() > 64 << 10)
            {
                if i == 0 {
                    return Err(Error(413, "too_large", "Use a single-copy scan".into()));
                }
                page.through = page.copies[i - 1].seq;
                page.copies.truncate(i);
                break;
            }
            // The same nested JSON bound the home enforces before parsing.
            // Do not expand an unusable ID list into historical records.
            if ids.len() > MAX_BYTES || body.as_ref().is_some_and(|s| s.len() > 8 << 20) {
                return Err(Error(
                    413,
                    "too_large",
                    "Copy exceeds delivery limits".into(),
                ));
            }
            let reasons = if ids == "[]" {
                json!([])
            } else {
                tree::explanation(log, recipient, &req.ting, &ids)?
            };
            copy.details = Details::Materialized {
                body,
                reasons,
                subscription_ids: ids,
                urgent: false,
            };
            if budget.rows > 1 {
                serde_json::to_writer(&mut bytes, &*copy).map_err(|_| unavailable())?;
                if bytes.0 >= budget.bytes {
                    // At least one copy; never jump past an omitted match.
                    let keep = if i == 0 || bytes.0 == budget.bytes {
                        i + 1
                    } else {
                        i
                    };
                    if keep < rows {
                        page.through = page.copies[keep - 1].seq;
                        page.copies.truncate(keep);
                    }
                    break;
                }
            }
        }
        let ranked: Vec<i64> = page
            .copies
            .iter()
            .filter(|c| {
                c.envelope["type"]
                    .as_str()
                    .is_some_and(|t| t == "message" || t.starts_with("workflow."))
            })
            .map(|c| c.seq)
            .collect();
        if !ranked.is_empty() {
            let urgent = brief::priority(log, recipient, &ranked)?;
            for c in &mut page.copies {
                if let Details::Materialized { urgent: u, .. } = &mut c.details {
                    *u = urgent.contains(&c.seq);
                }
            }
        }
        Ok(page)
    })?;
    if !page.copies.is_empty() {
        // Attribution is frozen by the origin: the home may not know the sender.
        let reg = app.db()?;
        for copy in &mut page.copies {
            messages::attribute(&reg, &mut copy.envelope)?;
        }
    }
    for copy in &mut page.copies {
        messages::filter_recipients(users, recipient, std::slice::from_mut(&mut copy.envelope));
    }
    Ok(page)
}

pub(crate) fn checkpoint(db: &Connection, key: &str) -> Result<i64> {
    Ok(db
        .prepare_cached("SELECT seq FROM checkpoints WHERE ting=?")?
        .query_row([key], |r| r.get::<_, i64>(0))
        .optional()?
        .unwrap_or(0))
}

/// Home: append a local page's references. The caller advances the checkpoint
/// in the same actor transaction.
pub(crate) fn append(db: &Connection, copy: &Copy) -> Result<()> {
    let v = &copy.envelope;
    match &copy.details {
        // The original local statement: references only, no copied details.
        Details::Local {
            body_id,
            subscription_ids,
        } => db
            .prepare_cached(
                "INSERT INTO feed(ting,source_seq,envelope,routed_ms,body_id,subscription_ids)
        VALUES(?,?,?,?,?,?) ON CONFLICT(ting,source_seq) DO NOTHING",
            )?
            .execute(params![
                v["ting"].as_str(),
                copy.seq,
                v.to_string(),
                now(),
                body_id,
                subscription_ids
            ])?,
        Details::Materialized {
            body,
            reasons,
            subscription_ids,
            urgent,
        } => db
            .prepare_cached(
                "INSERT INTO feed(ting,source_seq,envelope,routed_ms,subscription_ids,body,reasons,urgent)
        VALUES(?,?,?,?,?,?,?,?) ON CONFLICT(ting,source_seq) DO NOTHING",
            )?
            .execute(params![
                v["ting"].as_str(),
                copy.seq,
                v.to_string(),
                now(),
                subscription_ids,
                body,
                reasons.to_string(),
                urgent
            ])?,
    };
    Ok(())
}

/// What a home captured before fetching a linked page; import requires all
/// of it unchanged.
#[derive(Clone, PartialEq)]
pub(crate) struct Expect {
    pub ting: String,
    pub link: String,
    pub epoch: String,
    pub generation: i64,
    pub lease: Option<String>,
    pub mode: Mode,
    pub users: policy::Selector,
}

fn bad_page(msg: &str) -> Error {
    Error(
        502,
        "bad_peer_page",
        format!("Rejected delivery page: {msg}"),
    )
}

/// Current authority to ingest a linked source, under the registry lock.
/// `None` means stop quietly: not joined, not granted, link disabled, lease gone.
pub(crate) fn expect(
    reg: &Connection,
    req: &Call,
    who: &str,
    ting: &str,
    trigger: spool::Trigger,
) -> Result<Option<Expect>> {
    let token = auth::user(reg, req)?;
    policy::require(sessions::resolve(reg, req, false)?.0 == who)?;
    let policy = req.access(reg, Some(who))?;
    if !policy.tings.allows(ting) {
        return Ok(None);
    }
    let membership = "SELECT l.link_id,j.epoch,m.generation FROM linked_tings l
         JOIN joined_tings j USING(ting_id) JOIN link_members m USING(ting_id,agent_id)
         JOIN tings t ON t.id=l.ting_id WHERE j.agent_id=? AND j.ting_id=?
         AND t.state='live' AND l.disabled_ms IS NULL AND m.desired AND m.confirmed";
    let member: Option<(String, String, i64)> = reg
        .prepare_cached(membership)?
        .query_row(params![who, ting], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .optional()?;
    let Some((link, epoch, generation)) = member else {
        return Ok(None);
    };
    // An ordinary feed listing may refresh under its own existing connector
    // without supplying a lease header. Pin that generation across the fetch
    // too: replacing it must invalidate even a page of the exact same mode.
    let lease = if trigger == spool::Trigger::Connector {
        let current = reg
            .prepare_cached(
                "SELECT generation FROM leases WHERE agent_id=? AND expires>?
            AND token_id=? AND credential IS ? AND (?5='' OR ?5=generation)",
            )?
            .query_row(
                params![who, now(), token, req.auth.fingerprint, req.lease],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        if current.is_none() {
            return Ok(None);
        }
        current
    } else {
        None
    };
    Ok(Some(Expect {
        ting: ting.into(),
        link,
        epoch,
        generation,
        lease,
        mode: Mode::of(&policy),
        users: policy.users.clone(),
    }))
}

/// Reject anything the home did not ask for before touching the feed.
pub(crate) fn validate(page: &DeliveryPage, ex: &Expect, after: i64) -> Result<()> {
    if page.ting != ex.ting || page.mode != ex.mode || page.after != after {
        return Err(bad_page("source, mode or checkpoint mismatch"));
    }
    if after < 0
        || page.high < 0
        || page.through < after
        || page.through > page.high.max(after)
        || (page.high > after && page.through == after)
    {
        return Err(bad_page("range"));
    }
    if page.through - after > MAX_SPAN || page.copies.len() > MAX_ROWS {
        return Err(bad_page("budget"));
    }
    let mut last = after;
    for c in &page.copies {
        let v = &c.envelope;
        if c.seq <= last || c.seq > page.through {
            return Err(bad_page("order"));
        }
        last = c.seq;
        if !checks::envelope(v, &ex.ting, c.seq, ex.mode) {
            return Err(bad_page("envelope"));
        }
        let Details::Materialized {
            body,
            reasons,
            subscription_ids,
            ..
        } = &c.details
        else {
            return Err(bad_page("unmaterialized copy"));
        };
        if !checks::reasons(&ex.ting, subscription_ids, reasons)
            || body.as_ref().is_some_and(|b| b.len() > 8 << 20)
            || (v["has_body"] == true) != body.is_some()
        {
            return Err(bad_page("details"));
        }
    }
    Ok(())
}

/// Home: import one linked page in the actor writer `db`. Appends copies,
/// deduplicated by `(ting, source_seq)`, and advances the checkpoint in one
/// transaction, committed only if the starting checkpoint, link, join epoch,
/// grant, lease and mode are still those captured before the fetch. Returns
/// the new checkpoint, or `None` when authority lapsed (nothing written).
pub(crate) fn import(
    app: &App,
    db: &mut Connection,
    req: &Call,
    who: &str,
    trigger: spool::Trigger,
    ex: &Expect,
    mut page: DeliveryPage,
) -> Result<Option<i64>> {
    let after = page.after;
    validate(&page, ex, after)?;
    let key = ex.mode.checkpoint(&ex.ting);
    let tx = db.transaction()?;
    if checkpoint(&tx, &key)? != after {
        return Err(conflict("Stale delivery page"));
    }
    if page.through == after {
        return Ok(Some(after));
    }
    for c in &mut page.copies {
        if let Some(v) = c.envelope.as_object_mut() {
            for k in ["body", "ordinal", "routed_ms", "subscriptions", "direct"] {
                v.remove(k);
            }
        }
        // Apply the home projection even if a signed origin failed to redact.
        messages::filter_recipients(&ex.users, who, std::slice::from_mut(&mut c.envelope));
        append(&tx, c)?;
    }
    tx.execute(
        "INSERT OR REPLACE INTO checkpoints VALUES(?,?)",
        params![key, page.through],
    )?;
    // Lock order actor -> registry. Hold the registry through the commit so a
    // leave, rejoin or link change cannot interleave with the recheck.
    let reg = app.db()?;
    if expect(&reg, req, who, &ex.ting, trigger)?.as_ref() != Some(ex) {
        return Ok(None);
    }
    tx.commit()?;
    drop(reg);
    Ok(Some(page.through))
}

/// Home: ingest a linked source through `fetch`, the peer adapter. No registry
/// lock, ting transaction or actor writer is held across `fetch`. A failed
/// fetch is an error, never an empty page, though earlier pages stay
/// imported. Returns how many copies the fetched pages carried.
pub(crate) fn ingest_linked(
    app: &App,
    req: &Call,
    who: &str,
    ting: &str,
    trigger: spool::Trigger,
    fetch: &mut dyn FnMut(&Request) -> Result<DeliveryPage>,
) -> Result<usize> {
    let mut high = None;
    let mut copies = 0;
    loop {
        let Some(ex) = expect(&*app.db()?, req, who, ting, trigger)? else {
            return Ok(copies);
        };
        let after = app
            .routers
            .run(who, |db| checkpoint(db, &ex.mode.checkpoint(ting)))?;
        let request = Request {
            ting: ting.to_owned(),
            window: Window {
                after,
                mode: ex.mode,
                high,
                budget: Budget::REMOTE,
            },
        };
        let page = fetch(&request)?;
        if page.after != after {
            return Err(bad_page("start changed"));
        }
        if high.is_some_and(|h| page.high != h) {
            return Err(bad_page("upper bound changed"));
        }
        high = Some(page.high);
        let done = page.through >= page.high;
        let n = page.copies.len();
        let Some(through) = app
            .routers
            .run(who, |db| import(app, db, req, who, trigger, &ex, page))?
        else {
            return Ok(copies);
        };
        copies += n;
        if n != 0 {
            // Publish each committed page, even if the next page loses its
            // receipt or the traversal runs out of time.
            app.waits.wake(who);
            app.live.ting(ting);
        }
        if done || through == after {
            return Ok(copies);
        }
    }
}

#[cfg(test)]
#[path = "source_tests.rs"]
mod tests;
