//! One manifest and a bounded byte stream for host and inter-ting copies.
use super::*;
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};
use ting_skills::resources::Entry;

struct Transfer<'a> {
    client: &'a Client,
    url: String,
}
impl<'a> Transfer<'a> {
    fn start(
        client: &'a Client,
        ting_id: &str,
        body: Value,
        check_hint: &str,
    ) -> Result<(Self, Value)> {
        let url = format!("tings/{ting_id}/transfers");
        let body_str = body.to_string();
        let v = client.call_write(
            "POST",
            &url,
            Some(&body_str),
            None,
            retry::ReplayClass::ProvenPreSendOnly,
            "start transfer",
            check_hint,
            retry::ResponseValidation::always(&retry::require_transfer_start_receipt),
        )?;
        let id = part(v["id"].as_str().context("Missing transfer ID")?)?;
        Ok((
            Self {
                client,
                url: format!("{url}/{id}"),
            },
            v,
        ))
    }
    fn data(&self, method: &str) -> ureq::Request {
        self.client.raw(method, &format!("{}/data", self.url), None)
    }
    fn offset(&self) -> Result<u64> {
        let response = self
            .client
            .response(self.client.signed(self.data("HEAD"), Some(&[]))?.call())?;
        Ok(response
            .header("Upload-Offset")
            .context("Missing accepted byte offset")?
            .parse()?)
    }
    fn commit(mut self, size: u64, digests: &[String]) -> Result<Value> {
        let id = key();
        let body = json!({"size": size, "digests": digests}).to_string();
        let result = self.client.execute_json_with_policy(
            "POST",
            &format!("{}/commit", self.url),
            Some(&body),
            Some(&id),
            retry::ReplayClass::KeyedWrite,
            None,
            retry::ResponseValidation::always(&retry::require_commit_receipt),
        );
        match result {
            Ok(v) => {
                self.url.clear();
                Ok(v)
            }
            Err(fail) => {
                let missing_staging = matches!(
                    &fail.error,
                    retry::ExchangeError::Http(h)
                        if h.code == 404 && h.recognized && h.kind == "not_found"
                );
                if missing_staging {
                    self.url.clear();
                    if fail.may_have_committed {
                        return Err(retry::OutcomeUnknown::new(
                            "commit transfer",
                            fail.error.to_string(),
                            "Staging is no longer present on the server, but an earlier commit attempt may have succeeded. Inspect the destination before copying again.",
                        )
                        .into());
                    }
                    return Err(anyhow::anyhow!(
                        "Transfer interrupted: server staging is no longer available ({}). Restart the copy with a fresh source.",
                        fail.error
                    ));
                }
                if fail.may_have_committed {
                    return Err(retry::OutcomeUnknown::new(
                        "commit transfer",
                        fail.error.to_string(),
                        "Inspect the destination before copying again.",
                    )
                    .into());
                }
                Err(fail.error.into_anyhow())
            }
        }
    }
}
impl Drop for Transfer<'_> {
    fn drop(&mut self) {
        if self.url.is_empty() {
            return;
        }
        if let Ok(req) = self
            .client
            .signed(self.client.raw("DELETE", &self.url, None), Some(&[]))
        {
            let _ = req.timeout(std::time::Duration::from_secs(2)).call();
        }
    }
}

struct Remote<'a> {
    transfer: Transfer<'a>,
    offset: u64,
    total: u64,
    body: Option<Box<dyn Read + Send + Sync>>,
    retries: u8,
}
impl Remote<'_> {
    fn connect(&mut self) -> Result<()> {
        let mut req = self.transfer.data("GET");
        if self.offset != 0 {
            req = req.set("Range", &format!("bytes={}-", self.offset));
        }
        let r = self
            .transfer
            .client
            .response(self.transfer.client.signed(req, Some(&[]))?.call())?;
        ensure!(
            self.offset == 0 || r.status() == 206,
            "Server declined the requested range"
        );
        ensure!(
            r.header("Content-Length").and_then(|s| s.parse().ok())
                == Some(self.total - self.offset),
            "Unexpected download length"
        );
        self.body = Some(r.into_reader());
        Ok(())
    }
}
impl Read for Remote<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.offset == self.total || buf.is_empty() {
            return Ok(0);
        }
        loop {
            if self.body.is_none() {
                self.connect().map_err(io::Error::other)?
            }
            match self.body.as_mut().unwrap().read(buf) {
                Ok(0) | Err(_) if self.retries < 2 => {
                    self.body = None;
                    self.retries += 1;
                }
                Ok(0) => return Err(io::Error::other("Incomplete download")),
                Ok(n) => {
                    self.offset += n as u64;
                    return Ok(n);
                }
                Err(e) => return Err(e),
            }
        }
    }
}
struct Source {
    path: PathBuf,
    meta: fs::Metadata,
}
fn gather(
    root: &Path,
    p: &Path,
    recurse: bool,
    entries: &mut Vec<Entry>,
    files: &mut Vec<Source>,
) -> Result<()> {
    let meta = p
        .symlink_metadata()
        .with_context(|| format!("Cannot inspect {}", p.display()))?;
    let path = p
        .strip_prefix(root)?
        .to_str()
        .context("Expected UTF-8 filenames")?
        .to_owned();
    ensure!(
        path.len() <= 2048 && entries.len() < 8192,
        "Copy exceeds 8192 entries or 2048 path bytes. Split the tree."
    );
    ensure!(
        meta.is_file() || meta.is_dir(),
        "Unsupported file {}",
        p.display()
    );
    entries.push(Entry {
        path,
        dir: meta.is_dir(),
        size: meta.is_file().then_some(meta.len()),
        digest: None,
        provenance: None,
    });
    if meta.is_dir() {
        ensure!(recurse, "Use -r to copy directories");
        for child in p.read_dir()? {
            gather(root, &child?.path(), true, entries, files)?
        }
    } else {
        files.push(Source {
            path: p.into(),
            meta,
        });
    }
    Ok(())
}
impl Source {
    fn verify(&self, f: &fs::File) -> io::Result<()> {
        let m = f.metadata()?;
        let mut same =
            m.is_file() && m.len() == self.meta.len() && m.modified()? == self.meta.modified()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            same &= m.dev() == self.meta.dev() && m.ino() == self.meta.ino();
        }
        if !same {
            return Err(io::Error::other(format!(
                "{} changed during upload",
                self.path.display()
            )));
        }
        Ok(())
    }
}
struct Local<'a> {
    sources: &'a [Source],
    current: Option<fs::File>,
    stdin: bool,
    digests: Vec<String>,
    hash: blake3::Hasher,
    size: u64,
    failure: Option<String>,
}
impl Local<'_> {
    fn next(&mut self, b: &mut [u8]) -> io::Result<usize> {
        loop {
            let n = if self.stdin {
                io::stdin().read(b)?
            } else {
                let Some(source) = self.sources.get(self.digests.len()) else {
                    return Ok(0);
                };
                if self.current.is_none() {
                    let f = fs::File::open(&source.path)?;
                    source.verify(&f)?;
                    self.current = Some(f);
                }
                let f = self.current.as_mut().unwrap();
                let n = f.read(b)?;
                if n == 0 {
                    source.verify(f)?;
                    self.current = None;
                }
                n
            };
            if n > 0 {
                self.hash.update(&b[..n]);
                self.size += n as u64;
                return Ok(n);
            }
            self.digests.push(self.hash.finalize().to_hex().to_string());
            self.hash.reset();
            if self.stdin {
                self.stdin = false;
                return Ok(0);
            }
        }
    }
}
impl Read for Local<'_> {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        if b.is_empty() {
            return Ok(0);
        }
        self.next(b)
            .inspect_err(|e| self.failure = Some(e.to_string()))
    }
}
fn component(v: &str) -> Result<()> {
    ensure!(
        !v.is_empty() && v != "." && v != ".." && !v.contains(['/', '\\', ':', '\0']),
        "Unsafe transfer name"
    );
    Ok(())
}
fn download(
    dst: &str,
    name: &str,
    entries: &[Entry],
    parents: bool,
    input: &mut Remote<'_>,
) -> Result<Value> {
    let stdout = dst == "-";
    ensure!(
        !entries.is_empty() && entries[0].path.is_empty(),
        "Missing transfer root"
    );
    ensure!(
        !stdout || (entries.len() == 1 && !entries[0].dir),
        "Expected a single file on stdout"
    );
    let dest = Path::new(dst);
    let root = if !stdout && dest.is_dir() {
        component(name)?;
        dest.join(name)
    } else {
        dest.into()
    };
    let mut buf = vec![0; 128 * 1024];
    for entry in entries {
        let mut p = root.clone();
        if !stdout {
            ensure!(!p.is_symlink(), "Refusing destination symlink");
            if !entry.path.is_empty() {
                for segment in entry.path.split('/') {
                    component(segment)?;
                    p.push(segment);
                    ensure!(!p.is_symlink(), "Refusing destination symlink");
                }
            }
        }
        if entry.path.is_empty()
            && !stdout
            && parents
            && let Some(up) = p.parent().filter(|u| !u.as_os_str().is_empty())
        {
            fs::create_dir_all(up)?;
        }
        if entry.dir {
            // Folders inside the tree are created; a missing destination
            // ancestor is created only with --parents.
            if entry.path.is_empty() && !p.is_dir() {
                fs::create_dir(&p).with_context(|| {
                    format!(
                        "Cannot create {}. Add --parents to create missing parents",
                        p.display()
                    )
                })?;
            } else {
                fs::create_dir_all(&p)?;
            }
            continue;
        }
        let temp = p.with_file_name(format!(".ting-{}", key()));
        let mut out: Box<dyn Write> = if stdout {
            Box::new(io::stdout().lock())
        } else {
            ensure!(!p.exists() || p.is_file(), "Expected file destination");
            Box::new(fs::File::create_new(&temp)?)
        };
        let result = (|| -> Result<()> {
            let mut left = entry.size.context("Missing file size")?;
            let mut hash = blake3::Hasher::new();
            while left > 0 {
                let n = left.min(buf.len() as u64) as usize;
                input.read_exact(&mut buf[..n])?;
                hash.update(&buf[..n]);
                out.write_all(&buf[..n])?;
                left -= n as u64;
            }
            out.flush()?;
            drop(out);
            ensure!(
                entry.digest.as_deref() == Some(hash.finalize().to_hex().as_str()),
                "BLAKE3 mismatch downloading {}",
                p.display()
            );
            if !stdout {
                fs::rename(&temp, &p)?;
            }
            Ok(())
        })();
        if result.is_err() && !stdout {
            let _ = fs::remove_file(temp);
        }
        result?;
    }
    ensure!(input.offset == input.total, "Unexpected trailing bytes");
    Ok(json!({"destination":dst}))
}

fn endpoint(s: &str, default: Option<&str>) -> Result<Option<(String, String)>> {
    if let Some(rest) = s.strip_prefix(":/") {
        let ting = default.context("Missing default ting")?;
        return Ok(Some((ting.into(), format!("/{rest}"))));
    }
    if let Some(id) = qualifier(s) {
        let path = &s[id.len() + 1..];
        ensure!(path.starts_with('/'), "Use {id}:/path");
        return Ok(Some((id.into(), path.into())));
    }
    ensure!(
        !s.split('/').next().unwrap_or_default().contains(':'),
        "Invalid ting. Prefix local names with ./"
    );
    Ok(None)
}

#[allow(clippy::too_many_arguments)]
pub fn run(
    c: &Client,
    scope: Option<&str>,
    source: &str,
    dest: &str,
    recursive: bool,
    parents: bool,
    at: Option<i64>,
    json: bool,
) -> Result<Value> {
    // Resolve both :/ endpoints once. A qualified endpoint can name a
    // different ting for a cross-ting copy.
    let default = if source.starts_with(":/") || dest.starts_with(":/") {
        Some(resources::select(c, scope)?)
    } else {
        ensure!(scope.is_none(), "Use --in with a :/ path");
        None
    };
    let mut src = endpoint(source, default.as_deref())?;
    let mut dst = endpoint(dest, default.as_deref())?;
    for (ting, _) in src.iter_mut().chain(dst.iter_mut()) {
        *ting = resources::canonical(c, ting)?;
    }
    ensure!(
        src.is_some() || dst.is_some(),
        "Mark a Ting path with :/ or t-12345:/"
    );
    ensure!(src.is_some() || at.is_none(), "--at requires a ting source");
    ensure!(
        !recursive || (source != "-" && dest != "-"),
        "Pipes require a single file"
    );
    ensure!(!json || dest != "-", "Omit --json for raw stdout");
    let mut files = vec![];
    let mut remote = None;
    let mut entries: Vec<Entry>;
    let name: String;
    if let Some((ting_id, p)) = src {
        if let Some((to, d)) = &dst
            && *to == ting_id
        {
            ensure!(
                !parents,
                "--parents is not supported for copies within a ting. Create the folder first with ting exec 'mkdir -p'"
            );
            let body = json!({"source":p,"dest":d,"recursive":recursive,"at":at}).to_string();
            let req_key = key();
            return c.call_write(
                "POST",
                &format!("tings/{ting_id}/copy"),
                Some(&body),
                Some(&req_key),
                retry::ReplayClass::KeyedWrite,
                "copy",
                "Inspect the destination before copying again.",
                retry::ResponseValidation::both(
                    &retry::require_copy_result,
                    &retry::require_commit_receipt,
                ),
            );
        }
        let (transfer, v) = Transfer::start(
            c,
            &ting_id,
            json!({"source":p,"recursive":recursive,"at":at}),
            "Retry the copy; any orphaned server transfer expires automatically.",
        )?;
        name = v["name"].as_str().context("Missing name")?.into();
        entries = serde_json::from_value(v["entries"].clone())?;
        let mut input = Remote {
            transfer,
            offset: 0,
            total: v["size"].as_u64().context("Missing size")?,
            body: None,
            retries: 0,
        };
        if dst.is_none() {
            return download(dest, &name, &entries, parents, &mut input)
                .context("Download failed. Earlier files or stdout may be incomplete");
        }
        remote = Some(input);
    } else if source == "-" {
        name = String::new();
        entries = vec![Entry {
            path: String::new(),
            dir: false,
            size: None,
            digest: None,
            provenance: None,
        }];
    } else {
        let root = Path::new(source);
        name = root
            .file_name()
            .and_then(|s| s.to_str())
            .context("Expected filename")?
            .into();
        let mut list = vec![];
        gather(root, root, recursive, &mut list, &mut files)?;
        entries = list;
    }
    let (ting_id, p) = dst.context("Missing destination")?;
    if remote.is_none() {
        let root = (source != "-").then(|| PathBuf::from(source));
        provenance::annotate(&mut entries, root.as_deref());
    }
    let (upload, _) = Transfer::start(
        c,
        &ting_id,
        json!({"name":name,"dest":p,"entries":entries,"parents":parents}),
        "Inspect the destination and retry the copy.",
    )?;
    let mut offset = 0;
    let mut attempts = 0;
    loop {
        let mut local = Local {
            sources: &files,
            current: None,
            stdin: source == "-",
            digests: vec![],
            hash: blake3::Hasher::new(),
            size: 0,
            failure: None,
        };
        let reader: &mut dyn Read = if let Some(input) = &mut remote {
            input.offset = offset;
            input.body = None;
            input
        } else {
            if offset != 0 {
                // Rebuild digests on retry without resending the accepted prefix.
                ensure!(
                    io::copy(&mut local.by_ref().take(offset), &mut io::sink())? == offset,
                    "Source truncated"
                );
            }
            &mut local
        };
        let sent = c
            .signed(
                upload
                    .data("PATCH")
                    .set("Upload-Offset", &offset.to_string())
                    .set("Content-Type", "application/octet-stream"),
                None,
            )?
            .send(reader);
        if let Some(error) = local.failure {
            bail!("Upload failed. {error}")
        }
        if matches!(sent, Err(ureq::Error::Transport(_))) && attempts < 2 && source != "-" {
            attempts += 1;
            std::thread::sleep(std::time::Duration::from_millis(200));
            offset = upload.offset()?;
            continue;
        }
        let reply: Value = c.response(sent)?.into_json()?;
        let (size, digests) = if let Some(input) = remote {
            ensure!(input.offset == input.total, "Incomplete relay");
            (
                input.total,
                entries
                    .into_iter()
                    .filter_map(|e| e.digest)
                    .collect::<Vec<_>>(),
            )
        } else {
            (local.size, local.digests)
        };
        ensure!(reply["offset"] == size, "Unexpected upload offset");
        return upload.commit(size, &digests);
    }
}
