use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Trigger {
    Connector,
    ManualPoll,
}

// Home ingestion of a local source: the origin scan runs in the ting worker,
// the copies keep local references and the checkpoint advances with them.
pub(crate) fn route(
    app: &App,
    db: &mut Connection,
    who: &str,
    ting: &str,
    req: &Call,
    trigger: Trigger,
) -> Result<()> {
    let reg = app.db()?;
    let policy = req.access(&reg, Some(who))?;
    if !policy.tings.allows(ting) {
        return Ok(());
    }
    let Some(start) = binding(&reg, req, who, ting, trigger)? else {
        return Ok(());
    };
    drop(reg);
    // A DM-only lease must not advance the resource checkpoint.
    let mode = source::Mode::of(&policy);
    let key = mode.checkpoint(ting);
    let mut after = source::checkpoint(db, &key)?;
    let mut high = None;
    let cutoff = now() - sessions::WEEK;
    loop {
        let window = source::Window {
            after,
            mode,
            high,
            budget: source::Budget::MAX,
        };
        // Release the ting before writing the feed.
        let mut page = app
            .workers
            .run(ting, |log| source::scan(log, who, ting, window, cutoff))?;
        high = Some(page.high);
        if page.through == after {
            return Ok(());
        }
        if !page.copies.is_empty() {
            let reg = app.db()?;
            for copy in &mut page.copies {
                messages::attribute(&reg, &mut copy.envelope)?
            }
        }
        let tx = db.transaction()?;
        for copy in &page.copies {
            source::append(&tx, copy)?;
        }
        tx.execute(
            "INSERT OR REPLACE INTO checkpoints VALUES(?,?)",
            params![key, page.through],
        )?;
        // A leave/rejoin has a new epoch, even if the visible set of tings
        // did not change. Never finish a scan against a replacement lease.
        // No registry guard spans the ting read or the feed inserts.
        let reg = app.db()?;
        auth::user(&reg, req)?;
        if binding(&reg, req, who, ting, trigger)?.as_ref() != Some(&start) {
            return Ok(());
        }
        let ticket = app.feed_commits.begin(reg);
        tx.commit()?;
        drop(ticket);
        after = page.through;
        if Some(after) == high {
            return Ok(());
        }
    }
}

#[derive(PartialEq, Eq)]
struct Binding {
    epoch: String,
    lease: Option<String>,
}

fn binding(
    reg: &Connection,
    req: &Call,
    who: &str,
    ting: &str,
    trigger: Trigger,
) -> Result<Option<Binding>> {
    // The IAM, selector, policy and keys were checked on ingress. Closure
    // removes the join; dynamic `subscribed` access requires this same row.
    if trigger == Trigger::ManualPoll {
        return Ok(reg
            .prepare_cached("SELECT epoch FROM joined_tings WHERE agent_id=? AND ting_id=?")?
            .query_row(params![who, ting], |r| {
                Ok(Binding {
                    epoch: r.get(0)?,
                    lease: None,
                })
            })
            .optional()?);
    }
    Ok(reg
        .prepare_cached(
            "SELECT epoch,generation FROM joined_tings JOIN leases USING(agent_id)
         WHERE agent_id=? AND ting_id=? AND expires>? AND credential IS ?
         AND (?5='' OR generation=?5)",
        )?
        .query_row(
            params![who, ting, now(), req.auth.fingerprint, req.lease],
            |r| {
                Ok(Binding {
                    epoch: r.get(0)?,
                    lease: r.get(1)?,
                })
            },
        )
        .optional()?)
}
