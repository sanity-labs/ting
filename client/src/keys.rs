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

fn draft_path(key: &str) -> Option<PathBuf> {
    let ok = !key.is_empty()
        && key
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c));
    ok.then(|| {
        directory()
            .ok()
            .map(|d| d.join("drafts").join(format!("{key}.txt")))
    })
    .flatten()
}
/// Keep the body of a failed send so a retry with its request ID can reuse it.
pub fn save_draft(key: &str, body: &str) {
    let Some(path) = draft_path(key) else { return };
    let dir = path.parent().unwrap();
    if fs::create_dir_all(dir).is_err() {
        return;
    }
    // Drop drafts older than a week.
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age.as_secs() > 7 * 86400);
        if old {
            let _ = fs::remove_file(entry.path());
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        if let Ok(mut f) = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)
        {
            let _ = f.write_all(body.as_bytes());
        }
    }
    #[cfg(not(unix))]
    let _ = fs::write(&path, body);
}
pub fn load_draft(key: &str) -> Option<String> {
    fs::read_to_string(draft_path(key)?).ok()
}
pub fn remove_draft(key: &str) {
    if let Some(path) = draft_path(key) {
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
