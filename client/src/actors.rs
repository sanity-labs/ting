use super::*;
use ting_skills::actors::{Declaration, Options};

fn change(client: &Client, method: &str, path: &str, body: Value, raw: bool) -> Result<()> {
    let row = client.call_write(
        method,
        path,
        Some(&body.to_string()),
        None,
        retry::ReplayClass::ProvenPreSendOnly,
        "update actor",
        "Check with ting status.",
        retry::ResponseValidation::always(&retry::require_actor_snapshot),
    )?;
    if raw {
        println!("{row}")
    } else {
        println!(
            "{} · {} commands{}",
            attribution(&row),
            row["commands"].as_array().map_or(0, Vec::len),
            row["slug"]
                .as_str()
                .map(|s| format!(" · published as {s}"))
                .unwrap_or_default()
        );
    }
    Ok(())
}

pub fn services(
    client: &Client,
    action: Option<Publication>,
    ting: Option<String>,
    page: Page,
    raw: bool,
) -> Result<()> {
    if let Some(action) = action {
        let (method, slug) = match action {
            Publication::Publish { slug } => ("PUT", slug),
            Publication::Unpublish { slug } => ("DELETE", slug),
        };
        ensure!(
            ting_skills::actors::slug(&slug),
            "Expected an actor slug such as github"
        );
        return change(client, method, &format!("services/{slug}"), json!({}), raw);
    }
    let mut q = url::form_urlencoded::Serializer::new(String::new());
    if let Some(ting) = ting {
        q.append_pair("ting", checked_ting(&ting)?);
    }
    if let Some(limit) = page.limit {
        q.append_pair("limit", &limit.to_string());
    }
    if let Some(cursor) = page.cursor {
        q.append_pair("cursor", &cursor);
    }
    let out = client.call_read("GET", &format!("services?{}", q.finish()), Value::Null)?;
    if raw {
        println!("{out}");
        return Ok(());
    }
    let items = out["items"]
        .as_array()
        .context("Expected service directory")?;
    if items.is_empty() {
        println!("No published services.")
    }
    for row in items {
        println!(
            "{:18} {}  {}{}  {}",
            safe(&row["slug"]),
            safe(&row["id"]),
            safe(&row["name"]),
            if row["dismissed"] == true {
                " (dismissed)"
            } else {
                ""
            },
            safe(&row["description"])
        );
    }
    if let Some(next) = out["next"].as_str() {
        eprintln!("More with --cursor {next}")
    }
    Ok(())
}

pub fn commands(client: &Client, mut opt: Options, mut raw: bool) -> Result<()> {
    let actor = opt.actor.clone().context("Supply an actor ID or slug")?;
    if actor == "declare" {
        ensure!(
            opt.args.is_empty() && opt.ting.is_none() && opt.request_id.is_none(),
            "Use ting commands declare < commands.json"
        );
        let decl: Declaration = serde_json::from_reader(io::stdin().lock())
            .context("Expected a JSON object with a commands array")?;
        decl.validate().map_err(anyhow::Error::msg)?;
        return change(client, "PUT", "commands", json!(decl), raw);
    }
    let mut path = format!("actors/{}", part(&actor)?);
    if let Some(t) = &opt.ting {
        path += &format!("?ting={}", checked_ting(t)?);
    }
    let row = client.call_read("GET", &path, Value::Null)?;
    let Some(name) = opt.args.first().cloned() else {
        if raw {
            println!("{row}")
        } else {
            print!("{}", ting_skills::actors::describe(&row))
        }
        return Ok(());
    };
    let decl: Declaration = serde_json::from_value(json!({"commands":row["commands"]}))?;
    let command = decl.find(&name).map_err(anyhow::Error::msg)?;
    let call = command
        .parse(&mut opt, &mut raw)
        .map_err(anyhow::Error::msg)?;
    if opt.help {
        if raw {
            println!("{}", json!(command))
        } else {
            print!("{}", command.help(&actor, true))
        }
        return Ok(());
    }
    let ting = resources::select(client, opt.ting.as_deref())?;
    let body = json!({"to":[row["id"]],"tldr":format!("/{actor} {name}"),"command":call});
    let key = opt.request_id.unwrap_or_else(key);
    part(&key)?;
    let receipt = client.call_write(
        "POST",
        &format!("{}/messages", ting_path(&ting)?),
        Some(&body.to_string()),
        Some(&key),
        retry::ReplayClass::KeyedWrite,
        "send command",
        &format!("Check ting messages or retry with --request-id {key} and the same arguments."),
        retry::ResponseValidation::always(&retry::require_send_receipt),
    )?;
    if raw {
        println!("{receipt}")
    } else {
        display(&receipt)
    }
    Ok(())
}
