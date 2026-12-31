//! One private file per selector in this installation's shared trust domain.
use super::*;
use curve25519_dalek::montgomery::MontgomeryPoint;
use ring::signature::Ed25519KeyPair;
use std::{
    env, fs,
    io::Write,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

fn directory() -> Result<PathBuf> {
    if let Some(path) = env::var_os("TING_CONFIG_DIR").filter(|s| !s.is_empty()) {
        return Ok(path.into());
    }
    #[cfg(target_os = "windows")]
    return Ok(PathBuf::from(env::var_os("APPDATA").context("Set APPDATA")?).join("Ting"));
    #[cfg(target_os = "macos")]
    return Ok(std::env::home_dir()
        .context("Set HOME")?
        .join("Library/Application Support/Ting"));
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let config = env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::home_dir().map(|p| p.join(".config")))
            .context("Set HOME")?;
        Ok(config.join("ting"))
    }
}

fn hash(s: &str) -> String {
    ring::digest::digest(&ring::digest::SHA256, s.as_bytes())
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
fn identity_dir(base: &str) -> Result<PathBuf> {
    Ok(directory()?
        .join("identities")
        .join(hash(&format!("{base}\ndefault"))))
}

const DRAFT_DAYS: u64 = 7;
fn draft_path(scope: &str, key: &str) -> Option<PathBuf> {
    let ok = !key.is_empty()
        && key
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c));
    ok.then(|| {
        directory()
            .ok()
            .map(|d| d.join("drafts").join(hash(&format!("{scope}\n{key}"))))
    })
    .flatten()
}
fn expired(path: &std::path::Path) -> bool {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_none_or(|age| age.as_secs() > DRAFT_DAYS * 86400)
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Draft {
    pub body: Option<String>,
    pub ting: Option<String>,
    pub ambiguous: bool,
}

/// Keep the body and target scope of a failed send for this server and sender so
/// a retry with its request ID can reuse it safely without redirecting to another
/// ting. Returns whether the draft was written completely.
pub fn save_draft(
    scope: &str,
    key: &str,
    body: Option<&str>,
    ting: Option<&str>,
    ambiguous: bool,
) -> bool {
    let Some(path) = draft_path(scope, key) else {
        return false;
    };
    let dir = path.parent().unwrap();
    if fs::create_dir_all(dir).is_err() {
        return false;
    }
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        if expired(&entry.path()) {
            let _ = fs::remove_file(entry.path());
        }
    }
    let payload = json!({
        "ting_draft_v1": true,
        "body": body,
        "ting": ting,
        "ambiguous": ambiguous,
    })
    .to_string();
    let temp = dir.join(format!(
        ".tmp-{}",
        hash(&format!("{scope}{key}{}{}", now_ms(), crate::key()))
    ));
    let written = (|| -> std::io::Result<()> {
        #[cfg(unix)]
        let mut f = {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temp)?
        };
        #[cfg(not(unix))]
        let mut f = fs::File::create_new(&temp)?;
        f.write_all(payload.as_bytes())?;
        f.sync_all()?;
        fs::rename(&temp, &path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temp);
        return false;
    }
    fs::read_to_string(&path).is_ok_and(|saved| saved == payload)
}
pub fn load_draft(scope: &str, key: &str) -> Option<Draft> {
    let path = draft_path(scope, key)?;
    if expired(&path) {
        let _ = fs::remove_file(&path);
        return None;
    }
    let raw = fs::read_to_string(path).ok()?;
    if let Ok(v) = serde_json::from_str::<Value>(&raw)
        && v.is_object()
        && v["ting_draft_v1"] == true
    {
        return Some(Draft {
            body: v["body"].as_str().map(str::to_owned),
            ting: v["ting"].as_str().map(str::to_owned),
            ambiguous: v["ambiguous"].as_bool().unwrap_or(false),
        });
    }
    Some(Draft {
        body: Some(raw),
        ting: None,
        ambiguous: false,
    })
}
pub fn remove_draft(scope: &str, key: &str) {
    if let Some(path) = draft_path(scope, key) {
        let _ = fs::remove_file(path);
    }
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

pub struct Keys {
    path: PathBuf,
    signing: Ed25519KeyPair,
    public: String,
}
impl Keys {
    pub fn load(base: &str, identity: &str, create: bool) -> Result<Option<Self>> {
        if identity.is_empty() {
            return Ok(None);
        }
        let dir = identity_dir(base)?;
        let path = dir.join(format!("{}.key", hash(identity)));
        if create && !path.try_exists()? {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(&dir)?;
            let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
            tmp.write_all(&OsRng.r#gen::<[u8; 32]>())?;
            tmp.write_all(&OsRng.r#gen::<[u8; 32]>())?;
            tmp.as_file().sync_all()?;
            if let Err(e) = tmp.persist_noclobber(&path)
                && e.error.kind() != io::ErrorKind::AlreadyExists
            {
                return Err(e.error.into());
            }
        }
        let keys = Self::read(path)?;
        ensure!(
            !create || keys.is_some(),
            "Identity closed during enrollment. Retry the command."
        );
        Ok(keys)
    }

    fn read(path: PathBuf) -> Result<Option<Self>> {
        let raw = match fs::read(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            r => r.context("Cannot read Ting identity keys")?,
        };
        ensure!(
            raw.len() == 64,
            "Invalid Ting identity key file. Restore the original keys."
        );
        let signing = Ed25519KeyPair::from_seed_unchecked(&raw[..32])
            .map_err(|_| anyhow::anyhow!("Invalid signing key"))?;
        let enc = MontgomeryPoint::mul_base_clamped(raw[32..].try_into().unwrap()).to_bytes();
        let public = ting_proof::public_keys(&signing, enc);
        Ok(Some(Self {
            path,
            signing,
            public,
        }))
    }

    pub fn retire(&self) -> Result<()> {
        // Serialize close acknowledgments. Enrollment only creates absent files.
        // A delayed response must never remove a successor's newly installed key.
        let lock = fs::File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.path.with_file_name(".close.lock"))?;
        lock.lock()?;
        if let Some(current) = Self::read(self.path.clone())?
            && current.public == self.public
        {
            fs::remove_file(&self.path)?;
        }
        Ok(())
    }

    pub fn sign(&self, mut r: ureq::Request, body: Option<&[u8]>) -> Result<ureq::Request> {
        r = r.set("X-Ting-Keys", &self.public);
        if let Some(bytes) = body {
            r = r.set("Content-Digest", &ting_proof::digest_header(bytes));
        }
        let url = url::Url::parse(r.url())?;
        let req = ting_proof::Request {
            method: r.method(),
            authority: &url[url::Position::BeforeHost..url::Position::AfterPort],
            target: &url[url::Position::BeforePath..],
        };
        let (input, sig) = req.sign(
            |k| r.header(k),
            &self.signing,
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
            &key(),
        );
        Ok(r.set("Signature-Input", &input).set("Signature", &sig))
    }

    /// Sign a standalone request represented as header pairs (used for `/v1/live`
    /// WebSocket upgrade requests). Returns the added proof headers.
    pub fn sign_headers(
        &self,
        method: &str,
        url_str: &str,
        existing: &[(String, String)],
        body: Option<&[u8]>,
    ) -> Result<Vec<(String, String)>> {
        let mut added = vec![("X-Ting-Keys".to_owned(), self.public.clone())];
        if let Some(bytes) = body {
            added.push((
                "Content-Digest".to_owned(),
                ting_proof::digest_header(bytes),
            ));
        }
        let url = url::Url::parse(url_str)?;
        let req = ting_proof::Request {
            method,
            authority: &url[url::Position::BeforeHost..url::Position::AfterPort],
            target: &url[url::Position::BeforePath..],
        };
        let lookup = |k: &str| {
            added
                .iter()
                .chain(existing.iter())
                .find(|(name, _)| name.eq_ignore_ascii_case(k))
                .map(|(_, v)| v.as_str())
        };
        let (input, sig) = req.sign(
            lookup,
            &self.signing,
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
            &key(),
        );
        added.push(("Signature-Input".to_owned(), input));
        added.push(("Signature".to_owned(), sig));
        Ok(added)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_close_preserves_replacement_keys() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("selector.key");
        fs::write(&path, [1; 64]).unwrap();
        let old = Keys::read(path.clone()).unwrap().unwrap();
        old.retire().unwrap();
        assert!(!path.exists());
        fs::write(&path, [2; 64]).unwrap();
        old.retire().unwrap();
        assert_eq!(fs::read(path).unwrap(), [2; 64]);
    }
}
