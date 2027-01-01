//! The mock's own keys, in the same 64-byte file format the `ting` client
//! uses: a 32-byte ed25519 seed, then a 32-byte encryption secret.
//! `x-ting-keys` is the public half of both, so an IAM enrolled with these
//! keys only ever matches the mock that holds this file.

use std::path::Path;

use anyhow::{Context, ensure};
use curve25519_dalek::montgomery::MontgomeryPoint;
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::Ed25519KeyPair;

pub struct MockKeys {
    pub signing: Ed25519KeyPair,
    pub encryption_public: [u8; 32],
}

impl MockKeys {
    pub fn from_bytes(raw: &[u8]) -> anyhow::Result<Self> {
        ensure!(raw.len() == 64, "a key file holds exactly 64 bytes");
        let signing = Ed25519KeyPair::from_seed_unchecked(&raw[..32])
            .map_err(|_| anyhow::anyhow!("invalid signing seed"))?;
        let secret: [u8; 32] = raw[32..].try_into()?;
        Ok(Self {
            signing,
            encryption_public: MontgomeryPoint::mul_base_clamped(secret).to_bytes(),
        })
    }

    /// Loads the file, creating it (mode 0600) when absent.
    pub fn load_or_create(path: &Path) -> anyhow::Result<Self> {
        if !path.exists() {
            let mut raw = [0u8; 64];
            SystemRandom::new()
                .fill(&mut raw)
                .map_err(|_| anyhow::anyhow!("no randomness"))?;
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            write_private(path, &raw)?;
        }
        let raw = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        Self::from_bytes(&raw)
    }

    /// The `x-ting-keys` value.
    pub fn public(&self) -> String {
        ting_proof::public_keys(&self.signing, self.encryption_public)
    }
}

fn write_private(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_once_and_reloads_the_same_keys() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("mock.key");
        let a = MockKeys::load_or_create(&p).unwrap().public();
        let b = MockKeys::load_or_create(&p).unwrap().public();
        assert_eq!(a, b);
        assert_eq!(std::fs::read(&p).unwrap().len(), 64);
    }
}
