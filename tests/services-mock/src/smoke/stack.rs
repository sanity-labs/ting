//! One private tingd per trial, with its own token, its own ting and the mock
//! enrolled. Nothing is shared between trials; the whole thing is thrown away
//! afterwards. The trial's container can reach only this tingd.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Value, json};

/// A child process that dies with its owner.
pub struct Proc(pub Option<Child>);

impl Proc {
    pub fn exited(&mut self) -> Option<std::process::ExitStatus> {
        self.0.as_mut().and_then(|c| c.try_wait().ok().flatten())
    }
    pub fn signal(&self, sig: i32) {
        if let Some(c) = &self.0 {
            unsafe { libc::kill(c.id() as i32, sig) };
        }
    }
    pub fn kill(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        self.signal(libc::SIGCONT);
        self.kill();
    }
}

pub fn rand_key() -> String {
    let mut b = [0u8; 22];
    SystemRandom::new().fill(&mut b).expect("random");
    let chars = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-";
    b.iter().map(|x| chars[*x as usize % 64] as char).collect()
}

/// A random version-4 UUID, for the session id the agent CLI runs under.
pub fn session_uuid() -> String {
    let mut b = [0u8; 16];
    SystemRandom::new().fill(&mut b).expect("random");
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    )
}

pub struct Stack {
    /// `http://127.0.0.1:PORT`
    pub base: String,
    pub port: u16,
    /// A general token of this tingd only.
    pub token: String,
    pub ting: String,
    /// The mock's directory: stores, trace, faults.
    pub dir: PathBuf,
    pub iam: String,
    pub tingd: Proc,
    mock_bin: PathBuf,
    mock: Vec<Proc>,
    pub tmp: tempfile::TempDir,
}

impl Stack {
    pub fn new(tingd_bin: &Path, mock_bin: &Path) -> anyhow::Result<Self> {
        let tmp = tempfile::Builder::new().prefix("stack-").tempdir()?;
        let port = std::net::TcpListener::bind("127.0.0.1:0")?
            .local_addr()?
            .port();
        let base = format!("http://127.0.0.1:{port}");
        let admin = rand_key() + &rand_key();
        let tingd = Proc(Some(
            Command::new(tingd_bin)
                .args(["--listen", &format!("127.0.0.1:{port}"), "--data-dir"])
                .arg(tmp.path().join("data"))
                .env_clear()
                .env("HOME", tmp.path())
                .env("TING_ADMIN_TOKEN", &admin)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .context("starting tingd")?,
        ));
        let t = Instant::now();
        while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
            if t.elapsed() > Duration::from_secs(30) {
                bail!("tingd did not listen");
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let post = |path: &str, auth: &str, body: Value| -> anyhow::Result<Value> {
            Ok(ureq::post(&format!("{base}{path}"))
                .set("Authorization", &format!("Bearer {auth}"))
                .send_json(body)?
                .into_json()?)
        };
        let token = post("/v1/admin/tokens", &admin, json!({"label": "trial"}))?["token"]
            .as_str()
            .context("no token")?
            .to_owned();
        let ting = post("/v1/tings", &token, json!({"title": "trial"}))?["id"]
            .as_str()
            .context("no ting id")?
            .to_owned();
        let dir = tmp.path().join("mock");
        let out = Command::new(mock_bin)
            .args(["enrol", "--dir"])
            .arg(&dir)
            .args(["--join", &ting])
            .env_clear()
            .env("TING_URL", &base)
            .env("TING_TOKEN", &token)
            .output()?;
        if !out.status.success() {
            bail!("enrol: {}", String::from_utf8_lossy(&out.stderr));
        }
        let iam = String::from_utf8(out.stdout)?.trim().to_owned();
        Ok(Self {
            base,
            port,
            token,
            ting,
            dir,
            iam,
            tingd,
            mock_bin: mock_bin.to_owned(),
            mock: Vec::new(),
            tmp,
        })
    }

    /// `mock-provider <sub>` for this stack, with only what it needs.
    pub fn mock_cmd(&self, sub: &str) -> Command {
        let mut c = Command::new(&self.mock_bin);
        c.arg(sub)
            .arg("--dir")
            .arg(&self.dir)
            .env_clear()
            .env("TING_URL", &self.base)
            .env("TING_TOKEN", &self.token)
            .env("MOCK_FAULTS", self.dir.join("faults.json"))
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        c
    }

    /// Starts the mock's worker and its connection to the tingd.
    pub fn start_mock(&mut self) -> anyhow::Result<()> {
        let mut w = self.mock_cmd("worker");
        w.args(["--iam", &self.iam]);
        self.mock.push(Proc(Some(w.spawn()?)));
        self.mock.push(Proc(Some(self.mock_cmd("run").spawn()?)));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_session_uuid_is_a_version_4_uuid() {
        let u = super::session_uuid();
        let p: Vec<_> = u.split('-').map(str::len).collect();
        assert_eq!(p, [8, 4, 4, 4, 12], "{u}");
        assert_eq!(&u[14..15], "4");
        assert!("89ab".contains(&u[19..20]));
        assert_ne!(u, super::session_uuid());
    }
}
