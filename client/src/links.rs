//! Share a ting with another installation: invitations and link management.
//! Invitations are bearer secrets. They travel only in the request body, never
//! in a URL, a diagnostic or a retry, and are printed once by `ting invite`.
use super::*;
use std::io::BufRead;

const MAX_INVITE: usize = 4096;

pub enum Action {
    Invite {
        ting: String,
    },
    Link {
        url: String,
        invite: String,
        slug: Option<String>,
    },
    List {
        ting: String,
    },
    Revoke {
        id: String,
    },
    Unlink {
        ting: String,
    },
}

/// Only the home daemon reaches the origin, so check shape and keep the URL free
/// of anything secret-like. Errors never repeat the input.
pub fn check_url(url: &str) -> Result<()> {
    if url.starts_with("ssh://") {
        ensure!(
            crate::ssh_target::Target::parse(url).is_some(),
            "Expected ssh://[user@]host[:port] without a password, path, query or fragment"
        );
        return Ok(());
    }
    let ok = url::Url::parse(url).is_ok_and(|u| {
        matches!(u.scheme(), "http" | "https")
            && u.host_str().is_some()
            && u.username().is_empty()
            && u.password().is_none()
            && u.query().is_none()
            && u.fragment().is_none()
    });
    ensure!(
        ok,
        "Expected an http(s) URL without credentials, query or fragment, or ssh://[user@]host[:port]"
    );
    Ok(())
}

/// `-` reads one line from stdin, so the secret stays out of argv and history.
pub fn invitation(arg: &str, mut stdin: impl BufRead) -> Result<String> {
    let mut secret = arg.to_owned();
    if arg == "-" {
        secret.clear();
        stdin
            .by_ref()
            .take(MAX_INVITE as u64 + 2)
            .read_line(&mut secret)
            .context("Cannot read the invitation from stdin")?;
    }
    let secret = secret.trim().to_owned();
    ensure!(
        !secret.is_empty()
            && secret.len() <= MAX_INVITE
            && secret.bytes().all(|b| b.is_ascii_graphic()),
        "Expected one invitation from ting invite. Pipe it with --invite -"
    );
    Ok(secret)
}

/// Drop the secret from any error text before it can reach a terminal or log.
fn scrub(e: anyhow::Error, secret: &str) -> anyhow::Error {
    let shown = format!("{e:#}");
    if shown.contains(secret) {
        anyhow::anyhow!("{}", shown.replace(secret, "[invitation]"))
    } else {
        e
    }
}

fn nonempty(v: &Value, key: &str) -> bool {
    v[key].as_str().is_some_and(|s| !s.trim().is_empty())
}
fn reject_error(v: &Value, what: &str) -> std::result::Result<(), String> {
    if v["error"].as_str().is_some_and(|s| !s.trim().is_empty()) {
        Err(format!("Unexpected error payload in 2xx {what} response"))
    } else {
        Ok(())
    }
}
fn check_invitation(v: &Value) -> std::result::Result<(), String> {
    reject_error(v, "invitation")?;
    if nonempty(v, "invite") && v["expires_ms"].is_number() {
        Ok(())
    } else {
        Err("Invalid invitation response".into())
    }
}
fn check_entry(v: &Value) -> std::result::Result<(), String> {
    reject_error(v, "link")?;
    if nonempty(v, "id") {
        Ok(())
    } else {
        Err("Invalid link response".into())
    }
}
fn check_revoked(v: &Value) -> std::result::Result<(), String> {
    reject_error(v, "revoke")?;
    if nonempty(v, "id") && v["revoked_ms"].is_number() {
        Ok(())
    } else {
        Err("Invalid revoke response".into())
    }
}

fn expires(v: &Value) -> String {
    let now = keys::now_ms();
    match v["expires_ms"].as_i64() {
        Some(t) if t > now => {
            let s = (t - now) / 1000;
            match s {
                0..=119 => format!("in {s}s"),
                120..=7199 => format!("in {}m", s / 60),
                7200..=172799 => format!("in {}h", s / 3600),
                _ => format!("in {}d", s / 86400),
            }
        }
        Some(_) => "already".into(),
        None => "soon".into(),
    }
}

fn row(v: &Value) -> String {
    let peer = match &v["peer"] {
        Value::String(s) => ting_skills::escape(s),
        Value::Null => String::new(),
        other => ting_skills::escape(&other.to_string()),
    };
    let state = if v["revoked_ms"].is_number() {
        "revoked"
    } else {
        "active"
    };
    format!("{}  {state}  {peer}", safe(&v["id"]))
}

pub fn run(client: &Client, action: Action, json: bool) -> Result<()> {
    let write = |method: &str,
                 path: &str,
                 body: Option<&str>,
                 op: &str,
                 hint: &str,
                 check: &dyn Fn(&Value) -> std::result::Result<(), String>| {
        client.call_write(
            method,
            path,
            body,
            None,
            retry::ReplayClass::ProvenPreSendOnly,
            op,
            hint,
            retry::ResponseValidation::always(check),
        )
    };
    match action {
        Action::Invite { ting } => {
            let out = write(
                "POST",
                &format!("{}/invitations", ting_path(&ting)?),
                Some("{}"),
                "create invitation",
                "An unused invitation may exist until it expires. Create another if needed.",
                &check_invitation,
            )?;
            if json {
                println!("{out}")
            } else {
                // Bare secret on stdout for `invite=$(ting invite NAME)`.
                println!("{}", text(&out["invite"]));
                eprintln!(
                    "Single-use invitation, expires {}. Send it and your URL privately. It is shown once.",
                    expires(&out)
                );
            }
        }
        Action::Link { url, invite, slug } => {
            check_url(&url)?;
            let secret = invitation(&invite, io::stdin().lock())?;
            let mut body = json!({"url": url, "invite": secret});
            if let Some(slug) = slug {
                body["slug"] = json!(slug)
            }
            let body = body.to_string();
            let out = write(
                "POST",
                "links",
                Some(&body),
                "link ting",
                "Check with ting list. The invitation may be used. Ask the origin for another if not linked.",
                &check_entry,
            )
            .map_err(|e| scrub(e, &secret))?;
            if json {
                println!("{out}")
            } else {
                let name = handle(&out);
                println!(
                    "Linked {} ({})",
                    ting_skills::escape(name),
                    safe(&out["id"])
                );
                eprintln!("Join it with ting join {}.", ting_skills::escape(name));
            }
        }
        Action::List { ting } => {
            let out =
                client.call_read("GET", &format!("{}/links", ting_path(&ting)?), Value::Null)?;
            if json {
                println!("{out}")
            } else {
                let items = out["items"].as_array().context("Invalid links response")?;
                for item in items {
                    println!("{}", row(item))
                }
                if items.is_empty() {
                    eprintln!(
                        "No links. Share with ting invite {}.",
                        ting_skills::escape(&ting)
                    );
                }
            }
        }
        Action::Revoke { id } => {
            let out = write(
                "DELETE",
                &format!("links/{}", part(&id)?),
                None,
                "revoke link",
                "Check with ting links --in TING.",
                &check_revoked,
            )?;
            if json {
                println!("{out}")
            } else {
                println!("Revoked {}", safe(&out["id"]))
            }
        }
        Action::Unlink { ting } => {
            let out = write(
                "DELETE",
                &format!("{}/link", ting_path(&ting)?),
                None,
                "unlink ting",
                "Check with ting list.",
                &check_entry,
            )?;
            if json {
                println!("{out}")
            } else {
                println!("Unlinked {}", safe(&out["id"]))
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stdin_invitation_reads_one_line_and_never_echoes() {
        assert_eq!(
            invitation("-", &b"sec_1-abc\nrest"[..]).unwrap(),
            "sec_1-abc"
        );
        assert_eq!(invitation("  tok  ", &b""[..]).unwrap(), "tok");
        for bad in ["", "a b", "a\u{e9}"] {
            let e = invitation(bad, &b""[..]).unwrap_err().to_string();
            assert!(!e.contains(bad) || bad.is_empty(), "{e}");
        }
        assert!(invitation("-", &b"\n"[..]).is_err());
        assert!(invitation("-", &vec![b'x'; 9000][..]).is_err());
    }

    #[test]
    fn urls_are_plain_origins() {
        for ok in [
            "https://ting.example.org",
            "http://127.0.0.1:8080/base",
            "ssh://production",
            "ssh://ting@host:2222",
        ] {
            check_url(ok).unwrap();
        }
        for bad in [
            "origin.test",
            "ftp://x.org",
            "ssh://user:pw@host",
            "ssh://host/path",
            "https://u:p@x.org",
            "https://x.org?invite=s",
            "https://x.org#s",
        ] {
            let e = check_url(bad).unwrap_err().to_string();
            assert!(!e.contains(bad), "{e}");
        }
    }

    #[test]
    fn errors_lose_the_secret() {
        let e = scrub(anyhow::anyhow!("bad invite s3cret!"), "s3cret!");
        assert_eq!(e.to_string(), "bad invite [invitation]");
        assert_eq!(
            scrub(anyhow::anyhow!("other"), "s3cret!").to_string(),
            "other"
        );
    }

    #[test]
    fn responses_are_checked_and_listing_hides_nothing_secret() {
        assert!(check_invitation(&json!({"invite":"x","expires_ms":5})).is_ok());
        assert!(check_invitation(&json!({"expires_ms":5})).is_err());
        assert!(check_entry(&json!({"id":"l-1"})).is_ok());
        assert!(check_entry(&json!({"error":"no"})).is_err());
        assert!(check_revoked(&json!({"id":"l-1","revoked_ms":3})).is_ok());
        assert!(check_revoked(&json!({"id":"l-1"})).is_err());
        let line = row(&json!({"id":"l-1","peer":"key==","revoked_ms":3,"invite":"no"}));
        assert_eq!(line, "l-1  revoked  key==");
        assert_eq!(row(&json!({"id":"l-2","peer":"k"})), "l-2  active  k");
    }
}
