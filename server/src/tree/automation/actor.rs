//! A real keyed IAM, bound once to a stable resource ID. The registry owns
//! key material. No selector supplied by a client can claim the binding.
use super::*;
use curve25519_dalek::montgomery::MontgomeryPoint;
use ring::signature::Ed25519KeyPair;

pub(super) fn display(path: &str, source: &str) -> Result<String> {
    let mut display = None;
    for (index, line) in source.lines().enumerate() {
        let line = line.trim();
        if !line.is_empty() && !line.starts_with('#') {
            break;
        }
        if let Some(value) = line.strip_prefix("# ting:") {
            let Some(("name", value)) = value
                .trim()
                .split_once('=')
                .map(|(k, v)| (k.trim(), v.trim()))
            else {
                return Err(invalid(format!(
                    "{path}:{}: expected # ting: name = Display name",
                    index + 1
                )));
            };
            if display.is_some()
                || value.chars().any(char::is_control)
                || check_text(value, 128, "name").is_err()
            {
                return Err(invalid(format!(
                    "{path}:{}: expected one nonblank automation name up to 128 characters",
                    index + 1
                )));
            }
            display = Some(value.to_owned());
        }
    }
    Ok(display.unwrap_or_else(|| {
        name(path)
            .trim_end_matches(".py")
            .chars()
            .take(128)
            .collect()
    }))
}

fn public_keys(seeds: &[u8]) -> Result<String> {
    if seeds.len() != 64 {
        return Err(unavailable());
    }
    let signing = Ed25519KeyPair::from_seed_unchecked(&seeds[..32]).map_err(|_| unavailable())?;
    let enc = MontgomeryPoint::mul_base_clamped(seeds[32..].try_into().unwrap()).to_bytes();
    Ok(ting_proof::public_keys(&signing, enc))
}

pub(super) fn bind(
    app: &App,
    db: &Connection,
    ting: &str,
    slug: &str,
    revision: Option<i64>,
) -> Result<String> {
    let path = child(DIR, &format!("{slug}.py"));
    let n = Tree::lookup(db, &path)?.ok_or_else(missing)?;
    Tree::live(db, &n.id)?;
    if !db.prepare_cached("SELECT 1 FROM definitions WHERE resource=? AND name=? AND revision=? AND end_seq IS NULL")?.exists(params![n.id,slug,n.rev])? {
        return Err(missing());
    }
    if revision.is_some_and(|r| r != n.rev) {
        return Err(conflict("Definition revision changed"));
    }
    let file = Tree::file_at(db, &n)?;
    let display = display(&path, file.inline().ok_or_else(unavailable)?)?;
    let mut reg = app.db()?;
    let tx = reg.transaction()?;
    let existing: Option<(String,String,Vec<u8>,String)>=tx.query_row(
        "SELECT a.agent_id,a.identity,b.seeds,a.keys FROM automation_keys b JOIN agents a USING(agent_id)
         WHERE b.ting_id=? AND b.resource=? AND a.closed_ms IS NULL",params![ting,n.id],
        |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional()?;
    let (iam, selector) = if let Some((iam, selector, seeds, keys)) = existing {
        policy::require(public_keys(&seeds)? == keys)?;
        (iam, selector)
    } else {
        let selector = format!("automation:{ting}:{slug}");
        policy::identity(&selector)?;
        if tx.prepare_cached("SELECT 1 FROM agents WHERE scope_id='default' AND identity=? AND closed_ms IS NULL")?.exists([&selector])?{
            return Err(conflict("Automation identity already enrolled for a different resource. Choose another filename."));
        }
        let mut seeds = [0u8; 64];
        OsRng.fill(&mut seeds[..]);
        let iam = id("iam-", 5);
        tx.execute("INSERT INTO agents(session_id,agent_id,harness,external_id,display_name,description,kind,keys) VALUES(?,?,'identity',?,?,'','system',?)",
            params![format!("ses-{}",secret()),iam,selector,display,public_keys(&seeds)?])?;
        tx.execute(
            "INSERT INTO automation_keys VALUES(?,?,?,?)",
            params![ting, n.id, iam, &seeds[..]],
        )?;
        (iam, selector)
    };
    // Enrolment can finish before the ting commit. Unpublished keys have no
    // membership and a retry by the same resource will reuse the reservation.
    tx.commit()?;
    policy::require(db.execute("INSERT INTO automation_actors VALUES(?,?,?,?) ON CONFLICT(resource) DO UPDATE SET display_name=excluded.display_name WHERE agent_id=excluded.agent_id",
        params![n.id,iam,selector,display])? == 1)?;
    Ok(iam)
}

// Called after changing definitions, holding the ting writer. On startup the
// same projection repairs interruptions between the two database commits.
pub(in crate::tree) fn project(reg: &Connection, db: &Connection, ting: &str) -> Result<()> {
    let mut rows=db.prepare("SELECT a.resource,a.agent_id,a.display_name, EXISTS(SELECT 1 FROM definitions d WHERE d.resource=a.resource AND d.end_seq IS NULL)
        FROM automation_actors a")?;
    let mut rows = rows.query([])?;
    let tx = reg.unchecked_transaction()?;
    while let Some(row) = rows.next()? {
        let resource: String = row.get(0)?;
        let iam: String = row.get(1)?;
        let name: String = row.get(2)?;
        let active: bool = row.get(3)?;
        policy::require(
            tx.prepare_cached(
                "SELECT 1 FROM automation_keys WHERE ting_id=? AND resource=? AND agent_id=?",
            )?
            .exists(params![ting, resource, iam])?,
        )?;
        if active {
            tx.execute(
                "UPDATE agents SET display_name=? WHERE agent_id=? AND display_name<>?",
                params![name, iam, name],
            )?;
            sessions::add(&tx, &iam, ting)?;
            tx.execute(
                "INSERT OR IGNORE INTO participation VALUES(?,?,NULL,?)",
                params![ting, iam, now()],
            )?;
        } else {
            tx.execute(
                "DELETE FROM joined_tings WHERE ting_id=? AND agent_id=?",
                params![ting, iam],
            )?;
        }
    }
    tx.commit()?;
    Ok(())
}
