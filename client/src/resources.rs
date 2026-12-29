use super::*;
use nuum_skills::resources::{Action, History, Subscription, qualifier, render};
use std::{fs, io::Write, path::Path};

pub fn space(c: &Client, explicit: Option<&str>) -> Result<String> {
    if let Some(s) = explicit {
        return Ok(part(s)?.into());
    }
    if let Ok(s) = std::env::var("NUUM_SPACE") {
        return Ok(part(&s)?.into());
    }
    let status = c.call("GET", "status", Value::Null)?;
    let spaces = status["joined"].as_array().context("Expected space list")?;
    ensure!(
        spaces.len() == 1,
        "Select one space with NUUM_SPACE or a qualified reference (uu12345:/path)"
    );
    Ok(part(text(&spaces[0]["id"]))?.into())
}
pub fn subscribe(c: &Client, op: Subscription) -> Result<Value> {
    let explicit = match &op {
        Subscription::Subscribe { target, .. } => qualifier(target),
        Subscription::Unsubscribe { id } => id.split_once('.').map(|p| p.0),
    };
    let uu = space(c, explicit)?;
    c.send(&format!("spaces/{uu}/subscriptions"), json!(op), &key())
}
pub fn action(c: &Client, mut op: Action, json: bool) -> Result<()> {
    if let Action::Workflow {
        query: nuum_skills::workflow::Workflow::Create { content, .. },
    } = &mut op
        && !io::stdin().is_terminal()
    {
        io::stdin()
            .take(65537)
            .read_to_string(content)
            .context("Expected UTF-8 workflow file")?;
        ensure!(content.len() <= 65536, "Workflow file exceeds 65536 bytes");
    }
    let explicit = match &op {
        Action::History {
            query: Some(History::Current { space }),
            ..
        } => space.as_deref(),
        _ => op.target().and_then(qualifier),
    };
    let uu = space(c, explicit)?;
    let v = c.send(&format!("spaces/{uu}/resources"), json!(op), &key())?;
    if json {
        println!("{v}")
    } else {
        print!("{}", render(&v))
    }
    Ok(())
}
pub fn exec(
    c: &Client,
    uu: Option<String>,
    script: Option<String>,
    read_only: bool,
    message: Option<String>,
    request: Option<String>,
    json: bool,
) -> Result<()> {
    let uu = space(c, uu.as_deref())?;
    let script = body_input(script)?.context("Supply a script or pipe it to nuum exec")?;
    let request = request.unwrap_or_else(key);
    let reply = c
        .send(
            &format!("spaces/{uu}/exec"),
            json!({"script":script,"read_only":read_only,"message":message}),
            part(&request)?,
        )
        .with_context(|| format!("Execution failed (request {request})"))?;
    if json {
        println!("{reply}")
    } else {
        io::stdout().write_all(text(&reply["stdout"]).as_bytes())?;
        io::stderr().write_all(text(&reply["stderr"]).as_bytes())?;
    }
    let status = reply["exit_code"].as_i64().context("Expected exit code")?;
    if status != 0 {
        io::stdout().flush()?;
        std::process::exit(status.clamp(1, 255) as i32)
    }
    Ok(())
}
fn endpoint(c: &Client, s: &str) -> Result<Option<(String, String)>> {
    if let Some(rest) = s.strip_prefix(":/") {
        return Ok(Some((space(c, None)?, format!("/{rest}"))));
    }
    if let Some(uu) = qualifier(s) {
        let path = &s[uu.len() + 1..];
        ensure!(path.starts_with('/'), "Use {uu}:/path");
        return Ok(Some((uu.into(), path.into())));
    }
    ensure!(
        !s.split('/').next().unwrap_or_default().contains(':'),
        "Invalid space. Prefix local names with ./"
    );
    Ok(None)
}

fn gather(
    root: &Path,
    p: &Path,
    recursive: bool,
    entries: &mut Vec<Value>,
    total: &mut usize,
) -> Result<()> {
    let meta = p
        .symlink_metadata()
        .with_context(|| format!("Cannot inspect {}", p.display()))?;
    let path = p
        .strip_prefix(root)?
        .to_str()
        .context("Expected UTF-8 filenames")?;
    *total += path.len();
    ensure!(
        entries.len() < 8192 && *total <= 8 * 1024 * 1024,
        "Transfer exceeds limits"
    );
    if meta.is_dir() {
        ensure!(recursive, "Use -r to copy directories");
        entries.push(json!({"path":path,"content":null}));
        for item in p.read_dir()? {
            gather(root, &item?.path(), true, entries, total)?
        }
    } else {
        ensure!(meta.is_file(), "Unsupported file {}", p.display());
        let mut data = vec![];
        fs::File::open(p)?.take(65537).read_to_end(&mut data)?;
        *total += data.len();
        ensure!(data.len() <= 65536, "{} exceeds 65536 bytes", p.display());
        ensure!(*total <= 8 * 1024 * 1024, "Transfer exceeds 8 MiB");
        ensure!(!data.contains(&0), "{} contains NUL bytes", p.display());
        let content =
            std::str::from_utf8(&data).with_context(|| format!("{} is not UTF-8", p.display()))?;
        entries.push(json!({"path":path,"content":content}))
    }
    Ok(())
}
fn component(v: &str) -> Result<()> {
    ensure!(
        !v.is_empty() && v != "." && v != ".." && !v.contains(['/', '\\', ':', '\0']),
        "Unsafe transfer name"
    );
    Ok(())
}
fn receive(dst: &Path, batch: &Value) -> Result<()> {
    let name = batch["name"].as_str().context("Missing source name")?;
    component(name)?;
    let root = if dst.is_dir() {
        dst.join(name)
    } else {
        dst.to_owned()
    };
    let mut count = 0;
    for entry in batch["entries"].as_array().context("Invalid transfer")? {
        let path = entry["path"].as_str().context("Invalid transfer path")?;
        let mut p = root.clone();
        ensure!(!p.is_symlink(), "Refusing destination symlink");
        if !path.is_empty() {
            for segment in path.split('/') {
                component(segment)?;
                p.push(segment);
                ensure!(!p.is_symlink(), "Refusing destination symlink");
            }
        }
        if entry["content"].is_null() {
            fs::create_dir_all(&p)?
        } else {
            let data = entry["content"].as_str().context("Expected text")?;
            ensure!(data.len() <= 65536 && !data.contains('\0'), "Invalid text");
            ensure!(!p.exists() || p.is_file(), "Expected a file destination");
            // Install a fresh inode so overwriting a hard link cannot
            // modify a second path outside the requested directory.
            let temp = p.with_file_name(format!(".nuum-{}", key()));
            let mut f = fs::File::create_new(&temp)?;
            if let Err(e) = f
                .write_all(data.as_bytes())
                .and_then(|_| fs::rename(&temp, &p))
            {
                let _ = fs::remove_file(temp);
                return Err(e.into());
            }
        }
        count += 1;
    }
    ensure!(count > 0, "Missing transfer entries");
    Ok(())
}
pub fn copy(c: &Client, source: &str, dest: &str, recursive: bool) -> Result<Value> {
    let src = endpoint(c, source)?;
    let dst = endpoint(c, dest)?;
    let mut batch = if let Some((uu, p)) = src {
        if let Some((to, d)) = &dst
            && *to == uu
        {
            return c.send(
                &format!("spaces/{uu}/copy"),
                json!({"source":p,"dest":d,"recursive":recursive}),
                &key(),
            );
        }
        c.call(
            "POST",
            &format!("spaces/{uu}/copy"),
            json!({"source":p,"recursive":recursive}),
        )?
    } else {
        ensure!(dst.is_some(), "Mark a Nuum path with :/ or uu12345:/");
        let p = Path::new(source);
        let name = p
            .file_name()
            .and_then(|s| s.to_str())
            .context("Expected filename")?;
        let mut entries = vec![];
        gather(p, p, recursive, &mut entries, &mut 0)?;
        json!({"name":name,"entries":entries})
    };
    if let Some((uu, p)) = dst {
        batch["dest"] = json!(p);
        c.send(&format!("spaces/{uu}/copy"), batch, &key())
    } else {
        receive(Path::new(dest), &batch)
            .context("Download failed. Local files may be incomplete")?;
        Ok(json!({"destination":dest}))
    }
}
