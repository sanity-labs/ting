//! Execute on this Tree. Calling the HTTP front door would open a second
//! snapshot, lose staged edits and (for feeds) potentially ingest new events.
use super::*;
use api::Params;
use ting_skills::command::{Feed, FeedAction, Page};

fn page_params(page: &Page, ting: &str) -> Map<String, String> {
    let mut q = Map::from([("ting".into(), ting.into())]);
    if let Some(c) = &page.cursor {
        q.insert("cursor".into(), c.clone());
    }
    if let Some(n) = page.limit {
        q.insert("limit".into(), n.to_string());
    }
    q
}

impl Tree {
    pub(super) fn command(
        &mut self,
        args: Inside,
        stdin: Option<&str>,
    ) -> Result<(String, String)> {
        let json = args.json;
        let mut empty = "";
        let mut footer = "";
        let mut forward = false;
        let mut model = None;
        let mut raw = json;
        let mut value = match args.command {
            Command::Shared(Shared::Skill { topic, lookup, .. }) => {
                return Ok((
                    ting_skills::Audience::Shell.render(topic, &lookup, json),
                    String::new(),
                ));
            }
            Command::Shared(Shared::Resource(mut op)) => {
                if let Action::Workflow {
                    query: ting_skills::workflow::Workflow::Create { content, .. },
                } = &mut op
                {
                    *content = stdin.unwrap_or_default().to_owned();
                }
                let format = op.format(json);
                let value = self.action(op)?;
                return self.format_result(value, format);
            }
            Command::Shared(Shared::Commands(mut opt)) => {
                let actor = opt
                    .actor
                    .clone()
                    .ok_or_else(|| invalid("Supply an actor ID or slug"))?;
                if actor == "declare" {
                    return Err(invalid("Declare commands on the host CLI"));
                }
                let actor = self.actor_name(&*self.app.db()?, &actor)?;
                let mut row = actors::profile(
                    &*self.app.db()?,
                    &actor,
                    &self.policy,
                    Some(&self.actor),
                    Some(&self.ting),
                )?;
                if self.visiting()
                    && let Some(m) = row.as_object_mut()
                {
                    m.remove("identity");
                }
                let mut raw = json;
                let Some(name) = opt.args.first().cloned() else {
                    return Ok((
                        if raw {
                            format!("{row}\n")
                        } else {
                            ting_skills::actors::describe(&row)
                        },
                        String::new(),
                    ));
                };
                let decl: ting_skills::actors::Declaration =
                    serde_json::from_value(json!({"commands":row["commands"]}))
                        .map_err(|_| unavailable())?;
                let command = decl.find(&name).map_err(invalid)?;
                let call = command.parse(&mut opt, &mut raw).map_err(invalid)?;
                if opt.ting.is_some() || opt.request_id.is_some() {
                    return Err(invalid("Supply --in and --request-id on ting exec"));
                }
                if opt.help {
                    let text = if raw {
                        format!("{}\n", json!(command))
                    } else {
                        command.help(&actor, false)
                    };
                    return Ok((text, String::new()));
                }
                let receipt = self.post_message(messages::SendInput {
                    to: Some(vec![row["id"].as_str().ok_or_else(unavailable)?.into()]),
                    tldr: format!("/{actor} {name}"),
                    body: None,
                    reply_to: None,
                    command: Some(call),
                    result: None,
                })?;
                return self.format_result(receipt, Format::Json);
            }
            Command::Shared(Shared::Send {
                to,
                reply,
                tldr,
                body,
                result,
                ..
            }) => {
                let body = body.or_else(|| stdin.filter(|s| !s.is_empty()).map(str::to_owned));
                let result = result
                    .map(|s| {
                        serde_json::from_str(&s).map_err(|_| invalid("Expected JSON result object"))
                    })
                    .transpose()?;
                let receipt = self.post_message(messages::SendInput {
                    to: Some(to),
                    tldr,
                    body,
                    reply_to: reply,
                    command: None,
                    result,
                })?;
                return self.format_result(receipt, Format::Json);
            }
            Command::Shared(Shared::Query { query }) => {
                raw = true;
                let text = if query == "-" {
                    stdin.unwrap_or_default()
                } else {
                    &query
                };
                if text.len() > FILE {
                    return Err(invalid("Query exceeds 64 KiB"));
                }
                self.shell_query(
                    serde_json::from_str(text)
                        .map_err(|e| invalid(format!("Invalid JSON query: {e}")))?,
                )?
            }
            Command::Shared(Shared::Read { reference }) => {
                if !reference.contains('.')
                    && !valid(&reference, "msg-", 12)
                    && !valid(&reference, "evt-", 12)
                {
                    self.check_ting(&reference)?;
                    catalog::metadata(&*self.app.db()?, &self.ting)?
                } else {
                    self.read_event(&reference)?
                }
            }
            Command::Shared(Shared::Messages {
                reference: Some(reference),
                ..
            }) => self.read_event(&reference)?,
            Command::Shared(Shared::Messages {
                from,
                to,
                thread,
                search,
                since,
                until,
                before,
                after,
                limit,
                bodies,
                ..
            }) => {
                forward = after.is_some();
                empty = "No messages match.\n";
                self.shell_query(json!({
                    "type":"messages", "from":from, "to":to, "thread":thread,
                    "search":search, "since":since, "until":until,
                    "before":before, "after":after, "limit":limit, "bodies":bodies
                }))?
            }
            Command::Shared(Shared::Status) => {
                let reg = self.app.db()?;
                let ting = catalog::metadata(&reg, &self.ting)?;
                let name: String = reg.query_row(
                    "SELECT display_name FROM agents WHERE agent_id=?",
                    [&self.actor],
                    |r| r.get(0),
                )?;
                if !json {
                    return Ok((
                        format!(
                            "Actor        {}\nTing         {}  {}\nRead only    {}\n",
                            ting_skills::actor(&self.actor, Some(&name)),
                            self.ting,
                            ting_skills::escape(ting["title"].as_str().unwrap_or_default()),
                            self.readonly
                        ),
                        String::new(),
                    ));
                }
                json!({"actor_id":self.actor,"name":name,"ting":self.ting,"joined":[ting],"read_only":self.readonly})
            }
            Command::Shared(Shared::Models(opts)) => {
                policy::require(!self.visiting())?;
                let q = opts.params().map_err(invalid)?;
                model = Some(opts.action);
                self.inspect_models(&Params {
                    path: &format!("tings/{}/models", self.ting),
                    query: &q,
                })?
            }
            Command::List { page, kind } => {
                let filter = kind.actor_filter();
                if filter == "active" {
                    footer = "Showing active actors. --all shows the rest.\n";
                }
                let mut q = page_params(&page, &self.ting);
                q.insert("filter".into(), filter.into());
                empty = "No actors match. --all includes inactive ones.\n";
                self.actors(&q)?
            }
            Command::Feed(Feed {
                action: Some(FeedAction::Change(op)),
                ..
            }) => {
                let receipt = self.change(op)?;
                return self.format_result(receipt, Format::Json);
            }
            Command::Feed(Feed {
                action: Some(FeedAction::Extra(())),
                ..
            }) => return Err(invalid("Unknown feed command")),
            Command::Feed(Feed {
                action: Some(FeedAction::Subscriptions { matching, page, .. }),
                ..
            }) => {
                // This view is scoped to the admitted IAM and this one ting;
                // model tools do not get private subscription reasons.
                policy::require(self.personal_feed || self.visiting())?;
                let mut q = page_params(&page, &self.ting);
                if let Some(s) = matching {
                    q.insert("matching".into(), s);
                }
                self.shell_subscriptions(&Params {
                    path: "feed/subscriptions",
                    query: &q,
                })?
            }
            Command::Feed(Feed {
                action:
                    Some(FeedAction::Show {
                        ordinal,
                        subscriptions,
                    }),
                ..
            }) => {
                policy::require(self.personal_feed)?;
                if !self.app.routers.exists(&self.actor)? {
                    return Err(missing());
                }
                self.app.routers.run(&self.actor, |db| {
                    router::show_saved(
                        &self.app,
                        db,
                        &self.actor,
                        ordinal,
                        subscriptions.then_some("subscriptions"),
                        &self.policy.users,
                        Some((&self.ting, &self.db)),
                    )
                })?
            }
            Command::Feed(feed @ Feed { action: None, .. }) => {
                policy::require(self.personal_feed)?;
                let mut q = page_params(&feed.page, &self.ting);
                q.extend(feed.filters().map(|(key, value)| (key.to_owned(), value)));
                for k in ["from", "to"] {
                    if let Some(s) = q.get_mut(k) {
                        self.actor_selector(s)?
                    }
                }
                empty = "No deliveries yet. See skill connect.\n";
                router::feed_page(
                    &self.app,
                    &Params {
                        path: "feed",
                        query: &q,
                    },
                    &self.actor,
                    &self.policy.users,
                    None,
                )?
            }
        };
        let bytes = value.to_string();
        if bytes.len() > BUDGET {
            return Err(invalid("Result exceeds 8 MiB. Narrow the query"));
        }
        self.charge_read("Command result", bytes.len() as u64, ReadMode::Whole)?;
        if raw {
            return Ok((bytes + "\n", String::new()));
        }
        if let Some(view) = model {
            return ting_skills::models::render(view.as_ref(), &value).map_err(invalid);
        }
        if !self.visiting() {
            messages::with_names(&self.app, &mut value)?;
        }
        ting_skills::intelligible(&mut value);
        if let Some(items) = value["items"].as_array() {
            let mut out = String::new();
            for item in items {
                out += &ting_skills::display::row(item, self.at)
                    .unwrap_or_else(|| format!("{item}\n"));
            }
            let mut err = if items.is_empty() {
                empty.to_owned()
            } else {
                String::new()
            };
            if let Some(next) = value["next"].as_str() {
                err += &format!("More with --cursor {next}\n");
            }
            if value["more"] == true {
                if forward {
                    err += &format!("More with --after {}\n", value["through"]);
                } else {
                    err += &format!("More with --before {}\n", value["items"][0]["seq"]);
                }
            }
            err += footer;
            return Ok((out, err));
        }
        let out = ting_skills::display::row(&value, self.at);
        Ok((out.unwrap_or_else(|| format!("{value}\n")), String::new()))
    }

    fn format_result(&self, mut value: Value, format: Format) -> Result<(String, String)> {
        if !matches!(format, Format::Json | Format::Paths) {
            if !self.visiting() {
                messages::with_names(&self.app, &mut value)?;
            }
            ting_skills::intelligible(&mut value);
        }
        Ok(format.render(&value))
    }

    fn actors(&self, q: &Map<String, String>) -> Result {
        sessions::actor_page(
            &*self.app.db()?,
            &Params {
                path: "actors",
                query: q,
            },
            Some(&self.ting),
            Some(&self.actor),
            &self.policy,
        )
    }

    fn read_event(&self, reference: &str) -> Result {
        let mid = if let Some((ting, id)) = reference.split_once('.') {
            self.check_ting(ting)?;
            id
        } else {
            reference
        };
        if !valid(mid, "msg-", 12) && !valid(mid, "evt-", 12) {
            return Err(invalid(
                "Expected an event reference. For ordinals use ting feed show",
            ));
        }
        let copy = if self.personal_feed {
            router::copy(&self.app, &self.actor, &self.ting, mid)?
        } else {
            None
        };
        let mut event = match copy {
            Some(mut copy) => {
                if self.policy.actions.allows("resource.read")
                    && copy.value["sender"]
                        .as_str()
                        .is_some_and(|a| self.visible(a))
                {
                    messages::attach_flags(&self.db, &mut copy.value)?;
                }
                copy
            }
            None => {
                let mut event = messages::envelope(&self.db, &self.ting, mid)?;
                let sender = event.value["sender"].as_str().ok_or_else(unavailable)?;
                if !self.visible(sender)
                    || (event.value["type"] != "message" && sender != self.actor)
                {
                    return Err(missing());
                }
                messages::attribute(&*self.app.db()?, &mut event.value)?;
                event
            }
        };
        event.value["body"] = messages::body(&self.db, event.body_id)?;
        messages::filter_recipients(
            &self.policy.users,
            &self.actor,
            std::slice::from_mut(&mut event.value),
        );
        Ok(event.value)
    }

    fn shell_query(&mut self, mut input: Value) -> Result {
        let object = input
            .as_object_mut()
            .ok_or_else(|| invalid("Expected a query object"))?;
        if let Some(ting) = object.get("ting") {
            self.check_ting(ting.as_str().ok_or_else(|| invalid("Expected a ting ID"))?)?;
        }
        if input["type"] == "tings" {
            return Err(invalid("Only this ting is available inside exec"));
        }
        input["ting"] = json!(self.ting);
        actors::query(&mut input, |s| self.actor_selector(s))?;
        let query = query::parse(input)?;
        let after = query.stream().and_then(|s| s.after);
        let page = match &query {
            query::Query::Actors { .. } => {
                query::Page::from_list(self.actors(&query.registry_params()?)?)?
            }
            query::Query::Feed(s) => {
                policy::require(self.personal_feed)?;
                if !self.app.routers.exists(&self.actor)? {
                    query::Page::stream(vec![], false, after, 0, "ordinal")?
                } else {
                    self.app.routers.run(&self.actor, |db| {
                        router::saved_window(db, &self.actor, &self.policy.users, s, after, true)
                    })?
                }
            }
            _ => {
                let head = Self::event_head(&self.db)?;
                self.view(&query, after, head)?
            }
        };
        Ok(page.value())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::tests::{A, TING_ID, commit, setup};

    #[test]
    fn empty_query_and_subscription_results_are_commit_dependencies() {
        let (_dir, app, req) = setup();
        let open = || Tree::open(&app, &req, TING_ID, A, false).unwrap();
        let mut listing = open();
        let mut subscriptions = open();
        subscriptions.personal_feed = true;
        listing
            .shell_query(json!({"type":"resources","path":"/*"}))
            .unwrap();
        let args = Inside::try_parse_from(["ting", "feed", "subscriptions"]).unwrap();
        subscriptions.command(args, None).unwrap();

        let mut other = open();
        other.put("/new", b"concurrent").unwrap();
        other
            .change(Subscription::Subscribe {
                target: "/new".into(),
                events: vec![],
                because: None,
            })
            .unwrap();
        commit(&mut other, &req).unwrap();
        for stale in [&mut listing, &mut subscriptions] {
            stale.put("/report", b"stale").unwrap();
            assert_eq!(commit(stale, &req).unwrap_err().0, 409);
        }
        assert!(open().get("/report").unwrap().is_none());
    }

    #[test]
    fn matching_by_id_depends_on_the_resource_location() {
        let (_dir, app, req) = setup();
        let open = || Tree::open(&app, &req, TING_ID, A, false).unwrap();
        let mut initial = open();
        initial.put("/draft", b"text").unwrap();
        initial
            .change(Subscription::Subscribe {
                target: "/published".into(),
                events: vec![],
                because: None,
            })
            .unwrap();
        commit(&mut initial, &req).unwrap();

        let mut other = open();
        let node = other.node("/draft").unwrap();
        let mut reader = open();
        reader.personal_feed = true;
        let args = Inside::try_parse_from([
            "ting",
            "--json",
            "feed",
            "subscriptions",
            "--matching",
            &node.id,
        ])
        .unwrap();
        let (out, _) = reader.command(args, None).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&out).unwrap()["items"],
            json!([])
        );
        other.stage("/draft", None).unwrap();
        other.stage("/published", Some(node)).unwrap();
        commit(&mut other, &req).unwrap();
        reader.put("/report", b"no matches").unwrap();
        assert_eq!(commit(&mut reader, &req).unwrap_err().0, 409);
    }

    #[test]
    fn committed_windows_guard_writes_but_read_only_snapshots_can_finish() {
        let (_dir, app, req) = setup();
        let open = || Tree::open(&app, &req, TING_ID, A, false).unwrap();
        let mut history = open();
        history.shell_query(json!({"type":"history"})).unwrap();
        let mut readers = [
            json!({"type":"messages"}),
            json!({"type":"events"}),
            json!({"type":"resource","path":"/","include":["messages"]}),
            json!({"type":"resources","path":"/*","include":["messages"]}),
        ]
        .map(|query| {
            let mut tree = open();
            tree.shell_query(query).unwrap();
            tree
        });
        let mut read_only = open();
        read_only.shell_query(json!({"type":"messages"})).unwrap();

        let mut other = open();
        other
            .post(vec!["/".into()], "reply".into(), None, None)
            .unwrap();
        commit(&mut other, &req).unwrap();
        assert!(commit(&mut read_only, &req).is_ok());
        for reader in &mut readers {
            reader
                .post(vec!["/".into()], "nudge".into(), None, None)
                .unwrap();
            assert_eq!(commit(reader, &req).unwrap_err().0, 409);
        }
        let mut writer = open();
        writer.put("/new", b"text").unwrap();
        commit(&mut writer, &req).unwrap();
        history.put("/report", b"no changes").unwrap();
        assert_eq!(commit(&mut history, &req).unwrap_err().0, 409);
    }

    #[test]
    fn model_tools_have_no_personal_feed() {
        let (_dir, app, req) = setup();
        let mut tree = Tree::open(&app, &req, TING_ID, A, true).unwrap();
        for argv in [
            vec!["ting", "feed"],
            vec!["ting", "feed", "show", "1"],
            vec!["ting", "feed", "subscriptions"],
            vec!["ting", "query", r#"{"type":"feed"}"#],
        ] {
            let args = Inside::try_parse_from(argv).unwrap();
            assert_eq!(tree.command(args, None).unwrap_err().0, 403);
        }
    }
}
