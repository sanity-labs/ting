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
        let hash = |s: &str| {
            ring::digest::digest(&ring::digest::SHA256, s.as_bytes())
                .as_ref()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        };
        let dir = directory()?
            .join("identities")
            .join(hash(&format!("{base}\ndefault")));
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
