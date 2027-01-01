//! The only public view of the provider catalogue. Never serialize the
//! host file, connection parameters, provider responses or credential names.
use super::*;

pub(crate) fn request(app: &App, req: &Call, ting: &str, actor: &str) -> Result {
    let check = || {
        let grant = access(&*app.db()?, req, ting, actor)?;
        policy::require(grant.actions.allows("resource.read"))?;
        if req.method == "POST" {
            policy::require(req.auth.parent.is_none())?;
        }
        Ok::<(), Error>(())
    };
    check()?;
    let response = if req.method == "POST" {
        let name = req
            .param("provider")
            .ok_or_else(|| invalid("Specify a provider to refresh"))?;
        app.models
            .provider(ting, name)
            .ok_or_else(missing)?
            .refresh(&app.models)
    } else {
        let db = app.workers.reader(ting)?;
        let config = roles(&db);
        app.workers.recycle(ting.to_owned(), db);
        inspect(&app.models, &req.params(), ting, config)
    };
    check()?;
    response
}

impl Tree {
    pub(in crate::tree) fn inspect_models(&mut self, params: &api::Params) -> Result {
        // Preview the role file in this execution. No provider is contacted.
        let config = (|| {
            let Some(node) = self.get(ROLES)? else {
                return Ok((None, Map::new()));
            };
            let file = self.file(&node)?;
            let source = file
                .inline()
                .ok_or_else(|| invalid("Expected a text model configuration"))?;
            let revision = if self.staged.contains_key(ROLES) {
                None
            } else {
                node.content_rev
            };
            Ok((revision, parse_roles(source)?))
        })();
        inspect(&self.app.models, params, &self.ting, config)
    }
}

fn inspect(
    cfg: &Catalogue,
    req: &api::Params,
    ting: &str,
    config: Result<(Option<i64>, Map<String, Role>)>,
) -> Result {
    let view = req.param("view").unwrap_or("models");
    let filter = req.param("provider");
    let requires: Vec<_> = req
        .param("supports")
        .map(|s| s.split(',').collect())
        .unwrap_or_default();
    if requires
        .iter()
        .any(|c| *c != "decision" && !CAPABILITIES.contains(c))
    {
        return Err(invalid(
            "Expected tools, decision, binary, choice, score, box or image",
        ));
    }
    if view == "roles" || view == "explain" {
        let (revision, roles) = config?;
        if view == "roles" {
            let values = roles
                .iter()
                .map(|(name, r)| json!({"name":name,"description":r.description,"routes":r.routes}))
                .collect();
            let mut page = req.page(&format!("roles:{revision:?}"), values)?;
            page["revision"] = json!(revision);
            return Ok(page);
        }
        let name = req
            .param("role")
            .ok_or_else(|| invalid("Expected a model role"))?;
        let role = roles
            .get(name)
            .ok_or_else(|| invalid("Unknown model role"))?;
        let mut selected = false;
        let routes = role
            .routes
            .iter()
            .map(|c| {
                let (status, reason) = match c.eligible(cfg, ting, &requires) {
                    Err(why) => ("unavailable", Some(why)),
                    Ok(_) if selected => ("fallback", None),
                    Ok(_) => {
                        selected = true;
                        ("selected", None)
                    }
                };
                json!({"provider":c.provider,"model":c.model,"status":status,"reason":reason})
            })
            .collect::<Vec<_>>();
        return Ok(
            json!({"role":name,"description":role.description,"revision":revision,"provisional":true,"routes":routes}),
        );
    }
    if !matches!(view, "models" | "show" | "providers") {
        return Err(invalid("Unknown catalogue view"));
    }
    let show = if view == "show" {
        Some(
            req.param("model")
                .filter(|_| filter.is_some())
                .ok_or_else(|| invalid("Expected provider and model ID"))?,
        )
    } else {
        None
    };
    if filter.is_some_and(|name| cfg.provider(ting, name).is_none()) {
        return Err(missing());
    }
    let mut items = vec![];
    let mut warnings = vec![];
    let mut scope = view.to_owned();
    for (name, p) in cfg
        .providers
        .iter()
        .filter(|(name, p)| p.visible(ting) && filter.is_none_or(|f| f == *name))
    {
        let listing = p.discovery.snapshot()?;
        let stale = listing.error.is_some() && listing.updated_ms.is_some();
        scope.push_str(&format!("/{name}:{:?}", listing.attempted_ms));
        if let Some(error) = listing.error {
            warnings.push(json!({"provider":name,"message":error,"stale":stale}));
        }
        if view == "providers" {
            items.push(json!({"provider":name,"family":p.config.family,"ready":p.ready(),"listing":p.supports_listing(),"declared":p.config.models.len(),"updated_ms":listing.updated_ms,"attempted_ms":listing.attempted_ms,"error":listing.error,"stale":stale}));
            continue;
        }
        let ids = p
            .config
            .models
            .keys()
            .chain(listing.models.keys())
            .collect::<Set<_>>();
        for id in ids {
            if show.is_some_and(|s| s != id) {
                continue;
            }
            let declared = p.config.models.get(id);
            let reported = listing.models.get(id);
            let caps = declared.map(|m| m.capabilities.clone()).unwrap_or_default();
            if !requires.iter().all(|want| {
                if declared.is_some() {
                    return supports(&caps, &[*want]);
                }
                reported.is_some_and(|r| match *want {
                    "tools" => r.tools == Some(true),
                    "image" => r.image == Some(true),
                    "decision" => r.decision == Some(true),
                    _ => false,
                })
            }) {
                continue;
            }
            let mut item = json!({
              "provider": name,"model":id,"family":p.config.family,
              "source": if declared.is_some() {"host"} else {"discovered"},
              "protocol":declared.map(|m|&m.protocol),"capabilities":caps,
              "context_length":declared.and_then(|m|m.context_length).or_else(||reported.and_then(|r|r.context_length)),
              "max_output_tokens":declared.and_then(|m|m.max_output_tokens).or_else(||reported.and_then(|r|r.max_output_tokens)),
              "availability":if declared.is_none() {"discovered"} else if p.ready() {"configured"} else {"credential missing"},
              "reported":reported,"updated_ms":listing.updated_ms,"stale":stale
            });
            if let Some(model) = declared.filter(|_| caps.contains("tools")) {
                item["compact_after_tokens"] = json!(model.compact_after_tokens());
                item["chat_timeout_seconds"] = json!(
                    model
                        .chat_timeout_seconds
                        .unwrap_or(DEFAULT_CHAT_TIMEOUT_SECONDS)
                );
            }
            if show.is_some() {
                let (_, roles) = config?;
                item["roles"] = json!(
                    roles
                        .iter()
                        .filter(|(_, r)| r
                            .routes
                            .iter()
                            .any(|c| c.provider == *name && c.model == *id))
                        .map(|(n, _)| n)
                        .collect::<Vec<_>>()
                );
                item["listing_error"] = json!(listing.error);
                return Ok(item);
            }
            items.push(item)
        }
    }
    if show.is_some() {
        return Err(missing());
    }
    let mut page = req.page(&scope, items)?;
    page["warnings"] = json!(warnings);
    Ok(page)
}
