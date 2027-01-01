//! Local script reads. Reuse the shell's resource operations and the same
//! event stream as the API, on the caller's existing tree snapshot.
use super::*;
use bashkit::MontyObject as Obj;
use commit::Effect;
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Query {
    Message {
        target: String,
    },
    ResourceHistory {
        target: String,
    },
    Read {
        target: String,
        revision: Option<i64>,
    },
    Search(Box<Search>),
    Resources {
        pattern: String,
    },
    Stream {
        messages: bool,
        thread: Option<String>,
        to: Option<String>,
        sender: Option<String>,
        after: i64,
        through: Option<i64>,
        limit: usize,
        cursor: Option<String>,
    },
}

pub(super) fn run(tree: &mut Tree, input: &str) -> Result<Obj> {
    policy::require(tree.policy.actions.allows("resource.read"))?;
    if input.len() > FILE {
        return Err(invalid("Query exceeds 64 KiB"));
    }
    let query = serde_json::from_str(input).map_err(|_| invalid("Invalid Ting query"))?;
    let value = match query {
        Query::Read { target, revision } => {
            // A revision is an exact content revision, including for a
            // deleted resource addressed by its stable ID.
            let bytes = if let Some(rev) = revision {
                let local = tree.local(&target)?;
                let id = if valid(local, "res-", 8) {
                    local.into()
                } else {
                    let path = tree.resolve(&target)?;
                    tree.node(&path)?.id
                };
                let file = tree.version(&id, rev)?;
                if file.binary {
                    return Err(invalid("Expected a text file"));
                }
                tree.reserve_read(&id, file.size, ReadMode::Whole)?;
                file.read(&tree.blob_dir())?
            } else {
                let path = tree.resolve(&target)?;
                let n = tree.node(&path)?;
                tree.read_file(&n, &path)?
            };
            return Ok(Obj::string(
                std::str::from_utf8(&bytes).map_err(|_| invalid("Expected a text file"))?,
            ));
        }
        Query::ResourceHistory { target } => tree.action(Action::History {
            target: Some(target),
            revision: None,
            query: None,
        })?["items"]
            .take(),
        Query::Resources { pattern } => {
            let mut rows = tree.action(Action::Search(Box::new(Search {
                scope: Some(pattern),
                all: true,
                ..Default::default()
            })))?["items"]
                .take();
            rows.as_array_mut()
                .ok_or_else(unavailable)?
                .sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
            rows
        }
        Query::Search(query) => tree.action(Action::Search(query))?["items"].take(),
        Query::Message { target } => message(tree, &target)?.unwrap_or(Value::Null),
        Query::Stream {
            messages,
            thread,
            to,
            sender,
            after,
            through,
            limit,
            cursor,
        } => {
            let me = |s: String| if s == "me" { tree.actor.clone() } else { s };
            let thread = thread
                .as_deref()
                .map(|target| {
                    let row = message(tree, target)?.ok_or_else(missing)?;
                    row["thread_id"]
                        .as_str()
                        .map(str::to_owned)
                        .ok_or_else(unavailable)
                })
                .transpose()?;
            let mut input = json!({
                "type": if messages { "messages" } else { "events" },
                "ting":tree.ting, "after":after, "limit":limit, "bodies":true,
                "thread":thread, "to":to.map(me), "from":sender.map(me),
            });
            actors::query(&mut input, |s| actors::selector(&tree.app, s))?;
            let stream = query::parse(input)?;
            let mut filter = stream.stream().ok_or_else(unavailable)?.clone();
            page(tree, &mut filter, messages, after, through, cursor)?
        }
    };
    let len = value.to_string().len();
    if len > BUDGET {
        return Err(invalid(
            "Query exceeds 8 MiB. Narrow the scope or lower the page limit",
        ));
    }
    tree.reserve_read("Query", len as u64, ReadMode::Whole)?;
    Ok(runtime::object(&value))
}

// Return the same envelope for a still-private send and a published message.
// Until committed, a send has no journal position or publication timestamp.
fn staged(tree: &Tree, effect: &Effect) -> Result {
    let Effect::Send {
        mid,
        direct,
        paths,
        data,
        tldr,
        body,
        thread,
        reply,
        ..
    } = effect
    else {
        return Err(unavailable());
    };
    let reference = |id: &String| format!("{}.{id}", tree.ting);
    let resources = paths
        .iter()
        .map(|(id, path)| {
            json!({
                "id":id,"reference":format!("{}:{path}",tree.ting)
            })
        })
        .collect::<Vec<_>>();
    let mut row = json!({
        "id":mid, "type":"message", "ting":tree.ting, "reference":reference(mid),
        "to":direct,"resources":resources, "sender":tree.actor, "created_ms":null, "seq":null,
        "thread_id":thread,"reply_to":reply.as_ref().map(reference),
        "tldr":tldr,"body":body,"has_body":body.is_some()
    });
    if let Some(data) = data {
        let fields: serde_json::Map<String, Value> =
            serde_json::from_str(data).map_err(|_| unavailable())?;
        row.as_object_mut().ok_or_else(unavailable)?.extend(fields);
    }
    messages::attribute(&*tree.app.db()?, &mut row)?;
    Ok(row)
}

fn message(tree: &Tree, target: &str) -> Result<Option<Value>> {
    let id = if let Some((ting, id)) = target.split_once('.') {
        tree.check_ting(ting)?;
        id
    } else {
        target
    };
    if !valid(id, "msg-", 12) {
        return Err(invalid("Expected a message ID or reference"));
    }
    if let Some(effect) = tree
        .actions
        .iter()
        .find(|e| matches!(e, Effect::Send{mid,..} if mid==id))
    {
        return staged(tree, effect).map(Some);
    }
    let Some((seq, sender)) = tree
        .db
        .prepare_cached("SELECT seq,actor_id FROM events WHERE id=? AND type='message'")?
        .query_row([id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
        .optional()?
    else {
        return Ok(None);
    };
    if !tree.visible(&sender) {
        return Ok(None);
    }
    let event = messages::envelope(&tree.db, &tree.ting, id)?;
    let mut row = event.value;
    row["seq"] = json!(seq);
    row["body"] = messages::body(&tree.db, event.body_id)?;
    messages::filter_recipients(
        &tree.policy.users,
        &tree.actor,
        std::slice::from_mut(&mut row),
    );
    messages::attribute(&*tree.app.db()?, &mut row)?;
    Ok(Some(row))
}

#[derive(Serialize, Deserialize)]
struct Cursor {
    through: i64,
    after: i64,
    staged: usize,
    stamp: String,
}

fn page(
    tree: &Tree,
    filter: &mut query::Stream,
    messages_only: bool,
    after: i64,
    through: Option<i64>,
    cursor: Option<String>,
) -> Result {
    let latest = head(&tree.db)?;
    // Explicit journal intervals are committed evidence only. An open
    // message query additionally sees sends in this step, in staging order.
    let sends = tree
        .actions
        .iter()
        .filter_map(|effect| match effect {
            Effect::Send { mid, .. } if through.is_none() && messages_only => Some((mid, effect)),
            _ => None,
        })
        .collect::<Vec<_>>();
    let stamp = hex(&hash(
        &json!([
            tree.ting,
            tree.actor,
            messages_only,
            filter.thread,
            filter.from,
            filter.to,
            after,
            through,
            filter.limit,
            sends.iter().map(|(mid, _)| mid).collect::<Vec<_>>()
        ])
        .to_string(),
    ));
    let mut c = if let Some(token) = cursor {
        let c: Cursor =
            serde_json::from_str(&token).map_err(|_| invalid("Invalid journal cursor"))?;
        if c.stamp != stamp
            || c.staged > sends.len()
            || c.after < after
            || through.is_some_and(|v| v != c.through)
        {
            return Err(invalid("Stale or mismatched journal cursor"));
        }
        c
    } else {
        Cursor {
            through: through.unwrap_or(latest),
            after,
            staged: 0,
            stamp,
        }
    };
    if c.after > c.through || c.through > latest {
        return Err(invalid(
            "Expected 0 <= after <= through <= current event sequence",
        ));
    }
    filter.before = c.through.checked_add(1);
    let page = tree.ledger(filter, Some(c.after), c.through, messages_only)?;
    let mut rows = page.items;
    c.after = page.through.ok_or_else(unavailable)?;
    if !page.more && !sends.is_empty() {
        let to = filter.to.as_deref().map(|s| tree.local(s)).transpose()?;
        let pattern = to
            .filter(|s| s.starts_with('/'))
            .map(ops::pattern)
            .transpose()?;
        let mut bytes: usize = rows.iter().map(|v| v.to_string().len()).sum();
        for (_, effect) in &sends[c.staged..] {
            let Effect::Send {
                direct,
                paths,
                thread,
                ..
            } = effect
            else {
                unreachable!()
            };
            if filter.from.as_ref().is_none_or(|id| id == &tree.actor)
                && filter.thread.as_ref().is_none_or(|id| id == thread)
                && to.is_none_or(|t| {
                    direct.contains(t)
                        || paths.contains_key(t)
                        || pattern
                            .as_ref()
                            .is_some_and(|p| paths.values().any(|s| p.is_match(s)))
                })
            {
                if rows.len() == filter.limit {
                    break;
                }
                let row = staged(tree, effect)?;
                bytes += row.to_string().len();
                if !rows.is_empty() && bytes > BUDGET {
                    break;
                }
                rows.push(row);
            }
            c.staged += 1;
        }
    }
    let more = page.more || c.staged < sends.len();
    Ok(json!({"items":rows,"through":c.through,
        "cursor":more.then(|| json!(c).to_string())}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::tests::{A, TING_ID, commit, setup};

    #[test]
    fn local_queries_match_in_script_and_handler() {
        let (_dir, app, mut req) = setup();
        let open = || Tree::open(&app, &req, TING_ID, A, false).unwrap();
        let mut t = open();
        t.put("/note", b"first").unwrap();
        let root = t
            .post(
                vec!["/note".into()],
                "one".into(),
                Some("body".into()),
                None,
            )
            .unwrap();
        commit(&mut t, &req).unwrap();
        let mut t = open();
        t.put("/note", b"second").unwrap();
        let reply = t
            .post(
                vec![],
                "two".into(),
                None,
                Some(root["reference"].as_str().unwrap().into()),
            )
            .unwrap();
        commit(&mut t, &req).unwrap();
        let script = format!(
            r#"
r = resource("/note")
assert resource.read(r.id) == "second"
versions = resource.history(r.id, limit=1)
assert not versions.complete
assert versions.items[0].revision == r.content_revision
old = versions.next()
assert old.complete
assert resource.read("/note", revision=old.items[0].revision) == "first"
assert resource.list("/n*").items[0].id == r.id
assert search("second", scope="/note").items[0].id == r.id
hit = search(scope="/note", sort="created", created_since="1d").items[0]
assert hit.created_ms == r.created_ms == old.items[0].created_ms
assert hit.updated_ms == r.updated_ms == versions.items[0].created_ms
root = message.get("{}")
assert root.tldr == "one"
assert root.body == "body"
thread = message.thread("{}", limit=1)
assert not thread.complete
assert thread.items[0].id == root.id
last = thread.next()
assert last.complete
assert last.items[0].reply_to == root.reference
assert last.through == thread.through
assert message.list(to=r.id, sender="me", after=root.seq).items[0].tldr == "two"
assert len(message.list(through=root.seq).items) == 1
events = history(limit=1)
seqs = []
while True:
    seqs.extend([e.seq for e in events.items])
    if events.complete:
        break
    events = events.next()
assert seqs == sorted(set(seqs))
assert root.seq in seqs
assert events.through == seqs[-1]
print("ok")
"#,
            root["reference"].as_str().unwrap(),
            reply["id"].as_str().unwrap()
        );
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = rt.enter();
        let imports = "from ting import resource, message, search, history";
        let mut t = open();
        let module = parse::parse(
            "test.py",
            &format!("{imports}\n@subscribe('/note')\ndef run(e): pass"),
        )
        .unwrap();
        t.put(
            "/tmp/handler.py",
            format!("{}\n{script}", module.source).as_bytes(),
        )
        .unwrap();
        let fs = vfs::Fs(Arc::new(Mutex::new(t)));
        let (out, pending) = monty::handler(&fs, "run", Obj::none(), now(), None).unwrap();
        assert!(pending.is_none());
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        assert_eq!(out.stdout.to_string(), "ok\n");
        let t = open();
        req.body = json!({"script": format!("monty <<'PY'\n{imports}\n{script}\nPY")});
        let out = shell::run(t, &req).unwrap();
        assert_eq!(out["exit_code"], 0, "{out}");
        assert_eq!(out["stdout"], "ok\n");
    }

    #[test]
    fn expired_text_and_intervening_messages() {
        let (_dir, app, req) = setup();
        let open = || Tree::open(&app, &req, TING_ID, A, false).unwrap();
        let mut t = open();
        t.put("/note", b"old").unwrap();
        t.post(vec!["/note".into()], "one".into(), None, None)
            .unwrap();
        commit(&mut t, &req).unwrap();
        let mut t = open();
        let n = t.node("/note").unwrap();
        t.put("/note", b"new").unwrap();
        t.post(vec!["/note".into()], "two".into(), None, None)
            .unwrap();
        commit(&mut t, &req).unwrap();
        app.workers
            .run(TING_ID, |db| {
                db.execute(
                    "UPDATE versions SET expires=0 WHERE id=? AND revision=?",
                    params![n.id, n.content_rev],
                )?;
                Ok(())
            })
            .unwrap();
        let mut t = open();
        let old = json!({"op":"read","target":n.id,"revision":n.content_rev});
        let Err(error) = run(&mut t, &old.to_string()) else {
            panic!("expired revision read")
        };
        assert!(error.2.contains("expired"));
        let mut filter: query::Stream = serde_json::from_value(json!({"limit":1})).unwrap();
        let first = page(&t, &mut filter, true, 0, None, None).unwrap();
        let cursor = first["cursor"].as_str().unwrap().to_string();
        t.post(vec!["/note".into()], "three".into(), None, None)
            .unwrap();
        commit(&mut t, &req).unwrap();
        let next = page(&open(), &mut filter, true, 0, None, Some(cursor)).unwrap();
        assert_eq!(next["items"][0]["tldr"], "two");
        assert_eq!(next["through"], first["through"]);
        assert!(next["cursor"].is_null());
    }

    #[test]
    fn permissions_staged_sends_and_fixed_intervals() {
        let (_dir, app, req) = setup();
        let mut t = Tree::open(&app, &req, TING_ID, A, false).unwrap();
        t.put("/note", b"first").unwrap();
        let sent = t
            .post(vec!["/note".into()], "one".into(), None, None)
            .unwrap();
        commit(&mut t, &req).unwrap();
        let mut t = Tree::open(&app, &req, TING_ID, A, false).unwrap();
        let query = r#"{"op":"message","target":"x"}"#;
        t.policy.actions = policy::Selector::default();
        assert!(matches!(run(&mut t, query), Err(Error(403, ..))));
        t.policy.actions = policy::Selector::All;
        t.policy.users = policy::Selector::default();
        t.actor = "iam-zzzzz".into();
        assert!(message(&t, sent["id"].as_str().unwrap()).unwrap().is_none());
        t.actor = A.into();
        t.policy.users = policy::Selector::All;
        let staged = t
            .post(vec!["/note".into()], "two".into(), None, None)
            .unwrap();
        let row = message(&t, staged["id"].as_str().unwrap())
            .unwrap()
            .unwrap();
        assert!(row["seq"].is_null());
        assert_eq!(row["tldr"], "two");
        let mut filter: query::Stream =
            serde_json::from_value(json!({"limit":1,"to":"/note"})).unwrap();
        let first = page(&t, &mut filter, true, 0, None, None).unwrap();
        let token = Some(first["cursor"].as_str().unwrap().to_string());
        let next = page(&t, &mut filter, true, 0, None, token.clone()).unwrap();
        assert_eq!(next["items"][0]["id"], staged["id"]);
        assert!(next["cursor"].is_null());
        let fixed = page(&t, &mut filter, true, 0, first["through"].as_i64(), None).unwrap();
        assert!(fixed["cursor"].is_null());
        t.post(vec!["/note".into()], "three".into(), None, None)
            .unwrap();
        assert!(page(&t, &mut filter, true, 0, None, token).is_err());
    }
}
