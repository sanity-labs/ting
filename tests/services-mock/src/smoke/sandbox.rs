//! Structural isolation for trial agents: one container per trial.
//!
//! The container has no network. Its only ways out are two unix sockets from
//! the host: one relay to the private tingd on loopback, and an allowlist
//! CONNECT proxy for the model API hosts. It sees only a fresh temporary
//! directory (home, working directory, ting config) and the files named in the
//! configuration. It has no copy of the operator's environment, home or ting
//! configuration, so it cannot reach another ting even if the agent tries.
//! A preflight runs in the container's shells before the agent starts and
//! aborts the trial unless the isolation holds (`sandbox/preflight.sh`).

use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use sha2::{Digest, Sha256};

const PREFLIGHT: &str = include_str!("../../sandbox/preflight.sh");
const ENTRY: &str = include_str!("../../sandbox/entry.sh");
const PROXY: &str = include_str!("../../sandbox/proxy.py");
const SHELL: &str = include_str!("../../sandbox/shell.sh");

/// The exit code of the entry script when the preflight failed.
pub const PREFLIGHT_EXIT: i32 = 97;

#[derive(Debug, Clone)]
pub struct Sandbox {
    pub image: String,
    /// The private tingd: `http://127.0.0.1:PORT`.
    pub ting_url: String,
    /// A general token of the private tingd.
    pub ting_token: String,
    /// The mock's directory (from `enrol`). When set, every trial gets its own
    /// new ting, with the mock joined, and the trial identity joins only that.
    pub mock_dir: Option<PathBuf>,
    pub ting_bin: PathBuf,
    /// Agent CLIs mounted into `/usr/local/bin` under their own names.
    pub bins: Vec<PathBuf>,
    /// The shipped root skill, installed for the agent CLIs.
    pub root_skill: Option<PathBuf>,
    /// Real ting hosts that must be unreachable. Never empty.
    pub forbidden: Vec<String>,
    /// Hosts the egress proxy may reach on 443: the model APIs.
    pub allow: Vec<String>,
    /// `(host file, path relative to the container home)`: the agent CLI's own login.
    pub auth: Vec<(PathBuf, String)>,
}

/// The port of a loopback `http://127.0.0.1:PORT` URL. Anything else is refused.
pub fn loopback_port(url: &str) -> anyhow::Result<u16> {
    let u = url::Url::parse(url).with_context(|| format!("not a URL: {url}"))?;
    let ok = u.scheme() == "http"
        && u.host_str() == Some("127.0.0.1")
        && u.username().is_empty()
        && u.path() == "/"
        && u.query().is_none();
    if !ok {
        bail!("SMOKE_TING_URL must be http://127.0.0.1:PORT (the private tingd), got {url}");
    }
    u.port().context("SMOKE_TING_URL needs a port")
}

impl Sandbox {
    /// Reads `SMOKE_TING_URL`, `SMOKE_TING_TOKEN` (the private tingd's; the
    /// operator's own `TING_*` are never read), `SMOKE_TING_BIN`,
    /// `SMOKE_SANDBOX_IMAGE`, `SMOKE_SANDBOX_BINS`, `SMOKE_ROOT_SKILL`,
    /// `SMOKE_FORBIDDEN_HOSTS`, `SMOKE_EGRESS_ALLOW`, and for one harness
    /// `SMOKE_HARNESS_<NAME>_AUTH` (`SRC:DEST,...`).
    pub fn from_lookup(
        get: &dyn Fn(&str) -> Option<String>,
        auth_var: &str,
    ) -> anyhow::Result<Self> {
        let need = |k: &str| {
            get(k)
                .filter(|v| !v.is_empty())
                .with_context(|| format!("{k} is not set"))
        };
        let list = |k: &str| -> anyhow::Result<Vec<String>> {
            let v: Vec<String> = need(k)?
                .split(',')
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
            if v.is_empty() {
                bail!("{k} names nothing");
            }
            Ok(v)
        };
        let ting_url = need("SMOKE_TING_URL")?;
        loopback_port(&ting_url)?;
        let forbidden = list("SMOKE_FORBIDDEN_HOSTS")?;
        let allow = list("SMOKE_EGRESS_ALLOW")?;
        if let Some(h) = allow.iter().find(|h| forbidden.contains(h)) {
            bail!("{h} is both forbidden and allowed for egress");
        }
        let paths = |v: Option<String>| -> Vec<PathBuf> {
            v.unwrap_or_default()
                .split(',')
                .filter(|s| !s.trim().is_empty())
                .map(|s| PathBuf::from(s.trim()))
                .collect()
        };
        let auth = get(auth_var)
            .unwrap_or_default()
            .split(',')
            .filter(|s| !s.trim().is_empty())
            .map(|s| {
                let (src, dest) = s
                    .trim()
                    .split_once(':')
                    .with_context(|| format!("{auth_var}: expected SRC:DEST, got {s}"))?;
                if dest.starts_with('/') || dest.contains("..") {
                    bail!("{auth_var}: DEST must be relative to the container home");
                }
                Ok((PathBuf::from(src), dest.to_owned()))
            })
            .collect::<anyhow::Result<_>>()?;
        Ok(Self {
            image: get("SMOKE_SANDBOX_IMAGE").unwrap_or_else(|| "smoke-agent:local".into()),
            ting_url,
            ting_token: need("SMOKE_TING_TOKEN")?,
            // `SMOKE_TRIAL_TING=none` is for plumbing tests: no per-trial ting,
            // and the run is labelled PARTIAL.
            mock_dir: get("SMOKE_STATE_DIR")
                .filter(|v| !v.is_empty() && get("SMOKE_TRIAL_TING").as_deref() != Some("none"))
                .map(PathBuf::from),
            ting_bin: PathBuf::from(need("SMOKE_TING_BIN")?),
            bins: paths(get("SMOKE_SANDBOX_BINS")),
            root_skill: get("SMOKE_ROOT_SKILL")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
            forbidden,
            allow,
            auth,
        })
    }

    /// Prepares one trial's container. `cmdline` runs after the preflight;
    /// with `preflight_only` the container exits after it.
    pub fn prepare(&self, cmdline: &str, preflight_only: bool) -> anyhow::Result<Prepared> {
        let port = loopback_port(&self.ting_url)?;
        let dir = tempfile::Builder::new().prefix("w-").tempdir()?;
        let root = dir.path().to_path_buf();
        let root = root.as_path();
        for d in ["home", "work", "relay", "ting", "opt", "log"] {
            std::fs::create_dir(root.join(d))?;
        }
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let name = format!("smoke-{nanos}");
        let mut prepared = Prepared {
            dir,
            name: name.clone(),
            relays: Vec::new(),
            ting: None,
            cmd: Command::new("docker"),
        };
        for (f, body) in [
            ("preflight.sh", PREFLIGHT),
            ("entry.sh", ENTRY),
            ("proxy.py", PROXY),
            ("bin/bash", SHELL),
        ] {
            let to = root.join("opt").join(f);
            std::fs::create_dir_all(to.parent().unwrap())?;
            std::fs::write(&to, body)?;
            std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o755))?;
        }
        if preflight_only {
            std::fs::write(root.join("opt/preflight-only"), "")?;
        }
        if let Some(s) = &self.root_skill {
            std::fs::copy(s, root.join("opt/ting-skill.md"))?;
        }
        for (src, dest) in &self.auth {
            let to = root.join("home").join(dest);
            std::fs::create_dir_all(to.parent().unwrap())?;
            std::fs::copy(src, &to).with_context(|| format!("copying {}", src.display()))?;
            std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o600))?;
        }
        let identity = format!("agent:trial-{nanos}");
        if let Some(mock_dir) = &self.mock_dir {
            let ting = crate::enrol::fresh_ting(&self.ting_url, &self.ting_token, mock_dir, &name)
                .context("creating the trial ting")?;
            prepared.ting = Some(ting.clone());
            let ok = Command::new(&self.ting_bin)
                .env_clear()
                .envs([
                    ("HOME", root.join("home").to_string_lossy().into_owned()),
                    ("PATH", "/usr/bin:/bin".into()),
                    ("TING_URL", self.ting_url.clone()),
                    ("TING_TOKEN", self.ting_token.clone()),
                    (
                        "TING_CONFIG_DIR",
                        root.join("ting").to_string_lossy().into_owned(),
                    ),
                    ("TING_IDENTITY", identity.clone()),
                    ("TING_NO_UPDATE_CHECK", "1".into()),
                    ("TING_DISABLE_UPDATE", "1".into()),
                ])
                .args(["join", &ting])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .context("running ting join")?
                .success();
            if !ok {
                bail!("ting join {ting} failed against the private tingd");
            }
        }
        let relay = root.join("relay");
        prepared.relays.push(
            Command::new("socat")
                .arg(format!(
                    "UNIX-LISTEN:{}/ting.sock,fork,mode=666",
                    relay.display()
                ))
                .arg(format!("TCP:127.0.0.1:{port}"))
                .process_group(0)
                .stdin(Stdio::null())
                .spawn()
                .context("starting the tingd relay (socat)")?,
        );
        prepared.relays.push(
            Command::new("python3")
                .arg(root.join("opt/proxy.py"))
                .arg(relay.join("egress.sock"))
                .arg(self.allow.join(","))
                .process_group(0)
                .stdin(Stdio::null())
                .spawn()
                .context("starting the egress proxy")?,
        );
        let t = Instant::now();
        while !(relay.join("ting.sock").exists() && relay.join("egress.sock").exists()) {
            if t.elapsed() > Duration::from_secs(5) {
                bail!("the relays did not start");
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        let proxy = "http://127.0.0.1:3128";
        let env = vec![
            ("TING_URL", self.ting_url.clone()),
            ("TING_TOKEN", self.ting_token.clone()),
            ("TING_CONFIG_DIR", "/trial/ting".into()),
            ("TING_IDENTITY", identity),
            ("TING_NO_UPDATE_CHECK", "1".into()),
            ("TING_DISABLE_UPDATE", "1".into()),
            ("HOME", "/trial/home".into()),
            ("SHELL", "/opt/smoke/bin/bash".into()),
            ("PATH", "/usr/local/bin:/usr/bin:/bin".into()),
            ("LANG", "C.UTF-8".into()),
            ("TERM", "dumb".into()),
            ("HTTPS_PROXY", proxy.into()),
            ("HTTP_PROXY", proxy.into()),
            ("https_proxy", proxy.into()),
            ("http_proxy", proxy.into()),
            ("NO_PROXY", "127.0.0.1,localhost".into()),
        ];
        let names: Vec<&str> = env.iter().map(|(k, _)| *k).collect();
        let expect = format!(
            "EXPECT_URL='{}'\nEXPECT_TOKEN_SHA256='{}'\nFORBIDDEN_HOSTS='{}'\nALLOWED_ENV='{}'\n",
            self.ting_url,
            hex(&Sha256::digest(self.ting_token.as_bytes())),
            self.forbidden.join(","),
            names.join(" ")
        );
        std::fs::write(root.join("opt/expect"), expect)?;
        // The token goes in a private file, not on a command line.
        let envfile = root.join("env");
        let body: String = env.iter().map(|(k, v)| format!("{k}={v}\n")).collect();
        std::fs::write(&envfile, body)?;
        std::fs::set_permissions(&envfile, std::fs::Permissions::from_mode(0o600))?;

        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        let c = &mut prepared.cmd;
        c.args([
            "run",
            "--rm",
            "--init",
            "--name",
            &name,
            "--network",
            "none",
        ])
        .args(["--user", &format!("{uid}:{gid}"), "--cap-drop", "ALL"])
        .args(["--security-opt", "no-new-privileges"])
        .args(["--pids-limit", "1024", "--memory", "4g", "-w", "/work"])
        .arg("--env-file")
        .arg(&envfile);
        let mut mount = |src: &Path, dst: &str, ro: bool| {
            c.arg("-v").arg(format!(
                "{}:{dst}{}",
                src.display(),
                if ro { ":ro" } else { "" }
            ));
        };
        mount(&root.join("home"), "/trial/home", false);
        mount(&root.join("work"), "/work", false);
        mount(&root.join("relay"), "/relay", false);
        mount(&root.join("ting"), "/trial/ting", false);
        mount(&root.join("opt"), "/opt/smoke", true);
        mount(&root.join("log"), "/trial/log", false);
        let ting_bin = std::fs::canonicalize(&self.ting_bin)?;
        mount(&ting_bin, "/usr/local/bin/ting", true);
        for b in &self.bins {
            let real = std::fs::canonicalize(b)?;
            let file = b.file_name().context("a bin has no file name")?;
            mount(
                &real,
                &format!("/usr/local/bin/{}", file.to_string_lossy()),
                true,
            );
        }
        c.arg(&self.image)
            .args(["bash", "/opt/smoke/entry.sh", cmdline])
            .stdin(Stdio::null())
            .process_group(0);
        Ok(prepared)
    }

    /// Runs the preflight alone with a no-op agent. Returns the container's
    /// exit code, stdout and stderr.
    pub fn run_preflight(&self) -> anyhow::Result<(i32, String, String)> {
        let mut p = self.prepare("true", true)?;
        let out = p.cmd.output()?;
        Ok((
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ))
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// One trial's container command and everything to clean up after it.
pub struct Prepared {
    pub dir: tempfile::TempDir,
    name: String,
    relays: Vec<Child>,
    /// This trial's own ting, when the mock's directory is configured.
    pub ting: Option<String>,
    pub cmd: Command,
}

impl Prepared {
    /// How many times the agent's shells went through the wrapper.
    pub fn wrapper_calls(&self) -> usize {
        std::fs::read_to_string(self.dir.path().join("log/wrapper.log"))
            .map(|t| t.lines().count())
            .unwrap_or(0)
    }
}

impl Drop for Prepared {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rm", "-f", &self.name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        for r in &mut self.relays {
            unsafe { libc::kill(-(r.id() as i32), libc::SIGKILL) };
            let _ = r.wait();
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn only_the_private_loopback_url_is_accepted() {
        assert_eq!(loopback_port("http://127.0.0.1:17744").unwrap(), 17744);
        for bad in [
            "https://127.0.0.1:1",
            "http://localhost:1",
            "http://127.0.0.1",
            "http://10.0.0.1:1",
            "http://example.ts.net:1",
            "http://127.0.0.1:1@evil.example:2",
            "http://evil.example@127.0.0.1:1",
            "not a url",
        ] {
            assert!(loopback_port(bad).is_err(), "{bad}");
        }
    }

    fn get(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| m.get(k).cloned()
    }

    #[test]
    fn config_refuses_real_servers_and_overlaps() {
        let base = [
            ("SMOKE_TING_URL", "http://127.0.0.1:9"),
            ("SMOKE_TING_TOKEN", "t"),
            ("SMOKE_TING_BIN", "/bin/true"),
            ("SMOKE_FORBIDDEN_HOSTS", "real.example"),
            ("SMOKE_EGRESS_ALLOW", "api.example"),
        ];
        assert!(Sandbox::from_lookup(&get(&base), "A").is_ok());
        let with = |k: &str, v: &str| {
            let mut p: Vec<(&str, &str)> = base.iter().filter(|(x, _)| *x != k).copied().collect();
            p.push((k, v));
            Sandbox::from_lookup(&get(&p), "A")
        };
        assert!(with("SMOKE_TING_URL", "https://real.example").is_err());
        assert!(with("SMOKE_FORBIDDEN_HOSTS", "").is_err());
        assert!(with("SMOKE_EGRESS_ALLOW", "real.example").is_err());
        assert!(with("SMOKE_TING_TOKEN", "").is_err());
    }

    // The preflight, for real, in a container with a no-op agent. Needs docker
    // and the image (`docker build -t smoke-agent:local sandbox`); without them
    // the tests say SKIPPED, and fail when SMOKE_REQUIRE_DOCKER=1 (CI).
    pub(crate) fn docker_ready() -> bool {
        let ok = Command::new("docker")
            .args(["image", "inspect", "smoke-agent:local"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            assert!(
                std::env::var("SMOKE_REQUIRE_DOCKER").is_err(),
                "docker or the smoke-agent:local image is missing"
            );
            eprintln!("SKIPPED: docker or the smoke-agent:local image is missing");
        }
        ok
    }

    pub(crate) struct Standin(Child, pub PathBuf, #[allow(dead_code)] tempfile::TempDir);
    impl Drop for Standin {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// A stand-in for tingd on a free loopback port.
    pub(crate) fn standin() -> (Standin, u16) {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("requests.log");
        let child = Command::new("python3")
            .args([
                "-u",
                "-m",
                "http.server",
                &port.to_string(),
                "--bind",
                "127.0.0.1",
            ])
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        let t = Instant::now();
        while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(t.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(50));
        }
        (Standin(child, log, dir), port)
    }

    pub(crate) fn sandbox(port: u16, forbidden: &str, auth: Vec<(PathBuf, String)>) -> Sandbox {
        Sandbox {
            image: "smoke-agent:local".into(),
            ting_url: format!("http://127.0.0.1:{port}"),
            ting_token: "private-test-token".into(),
            mock_dir: None,
            ting_bin: PathBuf::from("/bin/true"),
            bins: vec![],
            root_skill: None,
            forbidden: vec![forbidden.into()],
            allow: vec!["api.example.invalid".into()],
            auth,
        }
    }

    #[test]
    fn preflight_passes_in_a_clean_container() {
        if !docker_ready() {
            return;
        }
        let (_s, port) = standin();
        let (code, out, err) = sandbox(port, "real-ting.invalid", vec![])
            .run_preflight()
            .unwrap();
        assert_eq!(code, 0, "{out}{err}");
        assert!(out.contains("SMOKE_PREFLIGHT_OK"));
    }

    #[test]
    fn preflight_aborts_on_a_planted_managed_env() {
        if !docker_ready() {
            return;
        }
        let (_s, port) = standin();
        let t = tempfile::tempdir().unwrap();
        let fake = t.path().join("managed.env");
        std::fs::write(
            &fake,
            "export TING_URL=https://real-ting.invalid\nexport TING_TOKEN=fake\n",
        )
        .unwrap();
        let profile = t.path().join("profile");
        std::fs::write(&profile, ". ~/.config/ting/managed.env\n").unwrap();
        // The file alone, and the file sourced by a login shell like the incident.
        for auth in [
            vec![(fake.clone(), ".config/ting/managed.env".to_string())],
            vec![
                (fake.clone(), ".config/ting/managed.env".to_string()),
                (profile.clone(), ".profile".to_string()),
            ],
        ] {
            let (code, _out, err) = sandbox(port, "real-ting.invalid", auth)
                .run_preflight()
                .unwrap();
            assert_eq!(code, PREFLIGHT_EXIT, "{err}");
            assert!(err.contains("PREFLIGHT FAIL"), "{err}");
            assert!(err.contains("SMOKE_PREFLIGHT_FAILED"));
        }
    }

    #[test]
    fn preflight_aborts_when_a_forbidden_host_resolves() {
        if !docker_ready() {
            return;
        }
        let (_s, port) = standin();
        let (code, _o, err) = sandbox(port, "localhost", vec![]).run_preflight().unwrap();
        assert_eq!(code, PREFLIGHT_EXIT, "{err}");
        assert!(err.contains("localhost resolves"), "{err}");
    }

    #[test]
    fn preflight_aborts_when_the_private_tingd_is_down() {
        if !docker_ready() {
            return;
        }
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let (code, _o, err) = sandbox(port, "real-ting.invalid", vec![])
            .run_preflight()
            .unwrap();
        assert_eq!(code, PREFLIGHT_EXIT, "{err}");
    }
}
