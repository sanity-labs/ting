//! Native delivery has one transient schedule per lease. The only durable
//! position remains identity.delivered in the actor database.
use super::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

mod pack;
mod tasks;
pub(crate) use tasks::{origin_tasks, status};

const MINUTE: i64 = 60_000;

fn cooldown_ms() -> i64 {
    #[cfg(any(test, debug_assertions))]
    {
        if let Some(ms) = std::env::var("TING_TEST_BRIEF_COOLDOWN_MS")
            .ok()
            .and_then(|s| s.parse::<i64>().ok())
            .filter(|&v| v > 0)
        {
            return ms.min(MINUTE);
        }
    }
    MINUTE
}
type Epochs = BTreeMap<String, String>;

#[derive(Default, Serialize, Deserialize)]
struct Clock {
    inspected: i64,
    ready: Option<i64>,
    high: bool,
    cooldown: i64,
}
impl Clock {
    fn observe(&mut self, first: i64, through: i64, urgent: bool, at: i64) {
        let ready = self.ready.get_or_insert(first + MINUTE);
        if urgent && !self.high {
            self.high = true;
            *ready = (*ready).min(at);
        }
        self.inspected = through;
    }
    fn deadline(&self) -> Option<i64> {
        self.ready.map(|t| t.max(self.cooldown))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct BriefResume {
    pub v: u8,
    pub joined: Epochs,
    pub once: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub through: Option<i64>,
}

pub(crate) fn seed_from_resume(value: &Value) -> Result<String> {
    let resume: BriefResume =
        serde_json::from_value(value.clone()).map_err(|_| invalid("Invalid brief_resume"))?;
    if resume.v != 1 {
        return Err(invalid("Unsupported brief_resume version"));
    }
    for (ting_id, epoch) in &resume.joined {
        if !valid(ting_id, "t-", 5)
            || epoch.is_empty()
            || epoch.len() > 64
            || !epoch
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        {
            return Err(invalid("Invalid brief_resume join entry"));
        }
    }
    if resume.through.is_some_and(|n| n <= 0) {
        return Err(invalid("Expected a positive brief_resume through ordinal"));
    }
    let schedule = Schedule {
        clock: Clock::default(),
        joined: Some(resume.joined),
        offer: None,
        request: None,
        once: resume.once,
        reconcile_through: resume.through,
    };
    serde_json::to_string(&schedule).map_err(|_| unavailable())
}

#[derive(Default, Serialize, Deserialize)]
struct Schedule {
    clock: Clock,
    joined: Option<Epochs>,
    offer: Option<Value>,
    request: Option<String>,
    once: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reconcile_through: Option<i64>,
}

fn load(reg: &Connection, a: &str) -> Result<Option<Schedule>> {
    let json: Option<String> = reg
        .prepare_cached("SELECT brief FROM leases WHERE agent_id=?")?
        .query_row([a], |r| r.get(0))?;
    json.map(|s| serde_json::from_str(&s).map_err(|_| unavailable()))
        .transpose()
}
impl Schedule {
    fn save(&self, reg: &Connection, a: &str) -> Result<()> {
        let bound = self
            .offer
            .as_ref()
            .and_then(|v| v["through"].as_i64())
            .unwrap_or_default();
        let data = serde_json::to_string(self).map_err(|_| unavailable())?;
        reg.prepare_cached("UPDATE leases SET offered=?,brief=? WHERE agent_id=?")?
            .execute(params![bound, data, a])?;
        Ok(())
    }
    fn confirm(&mut self, through: i64, at: i64) -> Result<()> {
        if self.offer.as_ref().and_then(|v| v["through"].as_i64()) != Some(through) {
            return Err(conflict("Confirm the exact end of the offered brief"));
        }
        self.clock = Clock {
            cooldown: at + cooldown_ms(),
            inspected: through,
            ..Default::default()
        };
        self.offer = None;
        Ok(())
    }
}

// Called under the actor lock. Serialize lease replacement with the small
// cursor write so a superseded generation cannot confirm a stale offer.
pub(super) fn advance(
    app: &App,
    db: &Connection,
    req: &Call,
    a: &str,
    current: i64,
    through: i64,
) -> Result<i64> {
    let reg = app.db()?;
    let lease = check_lease(&reg, req, a)?;
    if through <= current {
        return Ok(current);
    }
    let advance = || -> Result<i64> {
        db.prepare_cached("UPDATE identity SET delivered=?")?
            .execute([through])?;
        Ok(through)
    };
    if !lease.native {
        // Keep the checked lease stable without serializing unrelated polls.
        let _ticket = app.feed_commits.begin(reg);
        if through > lease.offered
            || !db
                .prepare_cached("SELECT EXISTS(SELECT 1 FROM feed WHERE ordinal=?)")?
                .query_row([through], |r| r.get::<_, bool>(0))?
        {
            return Err(conflict("Ordinal has not been offered to this connector"));
        }
        return advance();
    }
    let mut schedule = load(&reg, a)?.ok_or_else(unavailable)?;
    schedule.confirm(through, now())?;
    advance()?;
    schedule.save(&reg, a)?;
    Ok(through)
}

struct Window<'a> {
    app: &'a App,
    db: &'a Connection,
    req: &'a Call,
    actor: &'a str,
    joined: Epochs,
    after: i64,
    through: i64,
}
impl Window<'_> {
    // Assignment matches were frozen at publication by the spool. For
    // workflow updates distinguish changes of responsibility from edits.
    fn urgent(&self, start: i64) -> Result<bool> {
        let mut q = self.db.prepare_cached(
            "SELECT ting,source_seq,envelope->>'type',
            EXISTS(SELECT 1 FROM json_each(envelope,'$.to') WHERE value=?2),
            EXISTS(SELECT 1 FROM json_each(subscription_ids) WHERE value GLOB 'wf-*'),urgent
            FROM feed WHERE ordinal>?1 AND envelope->>'type' IN
             ('message','workflow.started','workflow.updated','workflow.completed','workflow.cancelled') ORDER BY ordinal")?;
        let mut rows = q.query(params![start, self.actor])?;
        let mut check = BTreeMap::<String, Vec<i64>>::new();
        while let Some(row) = rows.next()? {
            let system = row.get::<_, bool>(4)?;
            let message = row.get::<_, String>(2)? == "message";
            if message && (row.get::<_, bool>(3)? || system) {
                return Ok(true);
            }
            if !message && !system {
                continue;
            }
            // A copy from another installation carries its frozen priority.
            if let Some(urgent) = row.get::<_, Option<bool>>(5)? {
                if urgent {
                    return Ok(true);
                }
                continue;
            }
            let ting_id: String = row.get(0)?;
            if self.joined.contains_key(&ting_id)
                && self.req.auth.policy.actions.allows("resource.read")
                && !self.app.links.is_linked(&ting_id)
            {
                let batch = check.entry(ting_id.clone()).or_default();
                batch.push(row.get(1)?);
                if batch.len() == 256 {
                    if self.check_priority(&ting_id, batch)? {
                        return Ok(true);
                    }
                    batch.clear();
                }
            }
        }
        for (ting_id, batch) in check {
            if !batch.is_empty() && self.check_priority(&ting_id, &batch)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
    fn check_priority(&self, ting_id: &str, seq: &[i64]) -> Result<bool> {
        const PRIORITY:&str="SELECT EXISTS(
                SELECT 1 FROM json_each(?1) j JOIN events e ON e.seq=j.value
                JOIN event_targets t ON t.seq=e.seq JOIN resources r ON r.id=t.resource
                WHERE e.type='message' AND r.meta->>'owner'=?2
                UNION ALL
                SELECT 1 FROM json_each(?1) j JOIN workflow_versions w ON w.seq=j.value
                WHERE w.terminal OR w.assignee IS NOT ?2 OR NOT EXISTS(
                  SELECT 1 FROM workflow_versions p WHERE p.assignee=?2 AND p.id=w.id AND p.next_seq=w.seq)
            )";
        self.app.workers.run(ting_id, |db| {
            Ok(db
                .prepare_cached(PRIORITY)?
                .query_row(params![json!(seq).to_string(), self.actor], |r| r.get(0))?)
        })
    }
}

/// Origin: which of these positions would raise a brief's priority for
/// `actor` (a message on a resource it owns, or a workflow change that is not
/// a continued own assignment). Same rule as the local check.
pub(crate) fn priority(db: &Connection, actor: &str, seq: &[i64]) -> Result<BTreeSet<i64>> {
    const PRIORITY: &str = "SELECT j.value FROM json_each(?1) j JOIN events e ON e.seq=j.value
            JOIN event_targets t ON t.seq=e.seq JOIN resources r ON r.id=t.resource
            WHERE e.type='message' AND r.meta->>'owner'=?2
        UNION
        SELECT j.value FROM json_each(?1) j JOIN workflow_versions w ON w.seq=j.value
            WHERE w.terminal OR w.assignee IS NOT ?2 OR NOT EXISTS(
              SELECT 1 FROM workflow_versions p WHERE p.assignee=?2 AND p.id=w.id AND p.next_seq=w.seq)";
    let mut q = db.prepare_cached(PRIORITY)?;
    let rows = q.query_map(params![json!(seq).to_string(), actor], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub(super) fn poll(
    app: &App,
    db: &Connection,
    req: &Call,
    a: &str,
    after: i64,
    deadline: &mut Option<i64>,
) -> Result {
    let once = req.param("once") == Some("true");
    let request = req.param("request");
    if let Some(key) = request {
        check_text(key, 128, "request")?;
    }
    let (mut s, joined) = {
        let reg = app.db()?;
        let bound = check_lease(&reg, req, a)?;
        let s = match load(&reg, a)? {
            Some(s) if s.once == once => s,
            None if bound.offered == 0 => Schedule {
                once,
                ..Default::default()
            },
            _ => return Err(conflict("Reconnect to change delivery mode")),
        };
        let access = req.access(&reg, Some(a))?;
        let mut q =
            reg.prepare_cached("SELECT ting_id,epoch FROM joined_tings WHERE agent_id=?")?;
        let mut joined = q
            .query_map([a], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Epochs>>()?;
        joined.retain(|ting_id, _| access.tings.allows(ting_id));
        (s, joined)
    };
    if let Some(offer) = s.offer.take()
        && (offer["through"].is_number() || (request.is_some() && request == s.request.as_deref()))
    {
        return Ok(offer);
    }
    if let Some(target) = s.reconcile_through.take()
        && target > after
    {
        let exists: bool = db
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM feed WHERE ordinal=?)")?
            .query_row([target], |r| r.get(0))?;
        if exists {
            let mut seen = s.joined.clone().unwrap_or_default();
            seen.retain(|ting_id, epoch| joined.get(ting_id) == Some(epoch));
            let window = Window {
                app,
                db,
                req,
                actor: a,
                joined,
                after,
                through: target,
            };
            let text = pack::render(&window, false, &[])?;
            let resume = BriefResume {
                v: 1,
                joined: seen,
                once,
                through: Some(target),
            };
            let v = json!({
                "id": id("msg_ting_", 24),
                "text": text,
                "through": target,
                "reoffered": true,
                "brief_resume": resume,
            });
            s.offer = Some(v);
            s.request = request.map(str::to_owned);
            let reg = app.db()?;
            check_lease(&reg, req, a)?;
            s.save(&reg, a)?;
            return Ok(s.offer.unwrap_or(Value::Null));
        }
    }
    let first = s.joined.is_none();
    let new: Vec<_> = joined
        .iter()
        .filter(|(u, e)| s.joined.as_ref().and_then(|j| j.get(*u)) != Some(*e))
        .map(|(u, _)| u.clone())
        .collect();
    let through: i64 = db.query_row("SELECT coalesce(max(ordinal),0) FROM feed", [], |r| {
        r.get(0)
    })?;
    let mut window = Window {
        app,
        db,
        req,
        actor: a,
        joined,
        after,
        through,
    };
    let pending = through > after;
    if !first && pending && through > s.clock.inspected {
        let routed = db.query_row(
            "SELECT routed_ms FROM feed WHERE ordinal>? ORDER BY ordinal LIMIT 1",
            [after],
            |r| r.get(0),
        )?;
        let urgent = !s.clock.high && window.urgent(s.clock.inspected.max(after))?;
        s.clock.observe(routed, through, urgent, now());
    }
    let due = pending && (first || s.clock.deadline().is_some_and(|t| t <= now()));
    if !due {
        *deadline = s.clock.deadline();
        window.through = after;
    }
    if due || (!once && (first || !new.is_empty())) {
        let text = pack::render(&window, first, &new)?;
        let resume = BriefResume {
            v: 1,
            joined: window.joined.clone(),
            once,
            through: due.then_some(through),
        };
        let mut v = json!({
            "id": id("msg_ting_", 24),
            "text": text,
            "brief_resume": resume,
        });
        if due {
            v["through"] = json!(through);
        }
        s.offer = Some(v);
        s.request = request.map(str::to_owned);
    }
    if !once || due {
        s.joined = Some(window.joined);
    }
    let reg = app.db()?;
    check_lease(&reg, req, a)?;
    s.save(&reg, a)?;
    Ok(s.offer.unwrap_or(Value::Null))
}

/// Render a brief over the actor's saved feed for a test.
#[cfg(test)]
pub(crate) fn render_for_test(
    app: &App,
    db: &Connection,
    req: &Call,
    actor: &str,
    first: bool,
    after: i64,
    through: i64,
) -> Result<String> {
    let joined = {
        let reg = app.db()?;
        let mut q = reg.prepare("SELECT ting_id,epoch FROM joined_tings WHERE agent_id=?")?;
        let rows = q.query_map([actor], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<rusqlite::Result<Epochs>>()?
    };
    let w = Window {
        app,
        db,
        req,
        actor,
        joined,
        after,
        through,
    };
    pack::render(&w, first, &[])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn overlapping_minutes() {
        for (ack, first, high, expected) in [
            (0, 10, Some(40), 60),
            (0, 10, None, 70),
            (0, 59, None, 119),
            (0, 150, Some(155), 155),
            (155, 160, Some(160), 215),
        ] {
            let mut s = Schedule {
                offer: Some(json!({"through":5})),
                ..Default::default()
            };
            assert!(s.confirm(4, 0).is_err());
            s.confirm(5, ack * 1000).unwrap();
            assert_eq!(s.clock.deadline(), None);
            for t in first..=expected {
                s.clock.observe(first * 1000, t, high == Some(t), t * 1000);
                assert_eq!(s.clock.deadline().unwrap() <= t * 1000, t == expected);
            }
            assert_eq!(s.clock.deadline(), Some(expected * 1000));
        }
    }

    #[test]
    fn brief_resume_validation_and_reoffer_confirm() {
        // Valid empty joined set is distinct from None (first connection).
        let empty = seed_from_resume(&json!({"v": 1, "joined": {}, "once": false})).unwrap();
        let sched: Schedule = serde_json::from_str(&empty).unwrap();
        assert_eq!(sched.joined, Some(Epochs::new()));
        assert!(!sched.once);
        assert_eq!(sched.reconcile_through, None);

        // Valid populated joined map with through bound.
        let valid_seed = seed_from_resume(&json!({
            "v": 1,
            "joined": {"t-abcde": "ep01"},
            "once": true,
            "through": 42
        }))
        .unwrap();
        let sched: Schedule = serde_json::from_str(&valid_seed).unwrap();
        assert_eq!(
            sched.joined.as_ref().and_then(|m| m.get("t-abcde")),
            Some(&"ep01".to_owned())
        );
        assert!(sched.once);
        assert_eq!(sched.reconcile_through, Some(42));

        // Reject unsupported version, unknown fields, bad ting ID/epoch, non-positive through.
        for bad in [
            json!({"v": 2, "joined": {}, "once": false}),
            json!({"v": 1, "joined": {}, "once": false, "extra": 1}),
            json!({"v": 1, "joined": {"bad": "ep1"}, "once": false}),
            json!({"v": 1, "joined": {"t-abcde": "BAD-EPOCH"}, "once": false}),
            json!({"v": 1, "joined": {"t-abcde": ""}, "once": false}),
            json!({"v": 1, "joined": {}, "once": false, "through": 0}),
            json!({"v": 1, "joined": {}, "once": false, "through": -5}),
        ] {
            assert!(seed_from_resume(&bad).is_err(), "expected error for {bad}");
        }

        // Round-trip >1,000 joined epochs without an asymmetric cap rejecting valid continuations.
        let mut many = Epochs::new();
        for i in 0..1205u32 {
            let mut n = i;
            let mut suffix = [b'a'; 5];
            for ch in suffix.iter_mut().rev() {
                let d = (n % 36) as u8;
                *ch = if d < 10 { b'0' + d } else { b'a' + (d - 10) };
                n /= 36;
            }
            let ting_id = format!("t-{}", std::str::from_utf8(&suffix).unwrap());
            many.insert(ting_id, format!("ep{i:04}"));
        }
        let large_resume = BriefResume {
            v: 1,
            joined: many.clone(),
            once: false,
            through: Some(99),
        };
        let large_val = serde_json::to_value(&large_resume).unwrap();
        let large_seed = seed_from_resume(&large_val).unwrap();
        let large_sched: Schedule = serde_json::from_str(&large_seed).unwrap();
        assert_eq!(large_sched.joined.as_ref().map(BTreeMap::len), Some(1205));
        assert_eq!(large_sched.reconcile_through, Some(99));

        // First acceptance of a re-offered range requires the exact bound and begins
        // ordinary cooldown (duplicate confirmations return early in advance() before confirm()).
        let mut s = Schedule {
            offer: Some(json!({"through": 42, "reoffered": true})),
            ..Default::default()
        };
        assert!(s.confirm(41, 10_000).is_err());
        assert!(s.confirm(43, 10_000).is_err());
        s.confirm(42, 10_000).unwrap();
        assert_eq!(s.clock.cooldown, 10_000 + MINUTE);
        assert_eq!(s.clock.inspected, 42);
        assert!(s.offer.is_none());
    }
}
