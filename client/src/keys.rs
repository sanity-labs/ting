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

/// Manual identities minted from this config dir, newest last.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Recent {
    pub identity: String,
    pub name: String,
    pub created_ms: i64,
}
const RECENT_KEEP: usize = 5;
pub const RECENT_WINDOW_MS: i64 = 30 * 60 * 1000;
pub fn push_recent(mut list: Vec<Recent>, entry: Recent) -> Vec<Recent> {
    list.retain(|r| r.identity != entry.identity);
    list.push(entry);
    let extra = list.len().saturating_sub(RECENT_KEEP);
    list.drain(..extra);
    list
}
pub fn latest_recent(list: &[Recent], now: i64) -> Option<&Recent> {
    list.iter()
        .filter(|r| (0..RECENT_WINDOW_MS).contains(&(now - r.created_ms)))
        .max_by_key(|r| r.created_ms)
}
pub fn recent(base: &str) -> Vec<Recent> {
    identity_dir(base)
        .ok()
        .and_then(|d| fs::read(d.join("recent.json")).ok())
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .unwrap_or_default()
}
pub fn record_recent(base: &str, entry: Recent) -> Result<()> {
    let dir = identity_dir(base)?;
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&dir)?;
    let json = serde_json::to_vec(&push_recent(recent(base), entry))?;
    // tempfile creates 0600 files. Rename keeps concurrent readers consistent.
    let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
    tmp.write_all(&json)?;
    tmp.persist(dir.join("recent.json")).map_err(|e| e.error)?;
    Ok(())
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
    fn recent_identities_are_pruned_and_aged() {
        let entry = |n: i64| Recent {
            identity: format!("ses-{n}"),
            name: "N".into(),
            created_ms: n * 1000,
        };
        let mut list = vec![];
        for n in 1..=7 {
            list = push_recent(list, entry(n));
        }
        assert_eq!(list.len(), 5);
        assert_eq!(list[0].identity, "ses-3");
        assert_eq!(latest_recent(&list, 8_000).unwrap().identity, "ses-7");
        assert!(latest_recent(&list, 7_000 + RECENT_WINDOW_MS).is_none());
        assert!(latest_recent(&[], 0).is_none());
    }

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
