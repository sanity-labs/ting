//! Structural isolation for trial agents: one container per trial.
//!
//! Each trial has its own tingd and token (`stack.rs`). The container has no
//! network. Its only ways out are two unix sockets from the host: a relay to
//! that trial's tingd and an allowlist CONNECT proxy for the model API hosts.
//! It sees only a fresh temporary directory (home, working directory, ting
//! config), regular files for the binaries and copies of the agent CLI's own
//! login files. No address, token or configuration of a real server is in it.
//! `sandbox/preflight.sh` proves this from inside before the agent starts.

use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};

use super::stack::Stack;

const PREFLIGHT: &str = include_str!("../../sandbox/preflight.sh");
const ENTRY: &str = include_str!("../../sandbox/entry.sh");
const PROXY: &str = include_str!("../../sandbox/proxy.py");

/// The only login files a trial may be given, and where they go in its home.
const LOGIN_FILES: [&str; 3] = [
    ".claude/.credentials.json",
    ".claude.json",
    ".codex/auth.json",
];
/// Helper files an agent CLI needs beside its binary: `(cli, helper)`. The helper is
/// resolved the same way as the CLI and mounted read-only next to it.
const CLI_HELPERS: [(&str, &str); 1] = [("codex", "codex-code-mode-host")];

/// The helper that sits beside the resolved CLI binary, when it is a regular file.
fn helper_for(cli: &str, real: &Path) -> Option<PathBuf> {
    let (_, helper) = CLI_HELPERS.iter().find(|(c, _)| *c == cli)?;
    let p = std::fs::canonicalize(real.with_file_name(helper)).ok()?;
    p.is_file().then_some(p)
}

/// The only hosts the egress proxy may ever reach (`proxy.py` has the same list).
const MODEL_HOSTS: [&str; 3] = ["api.anthropic.com", "api.openai.com", "chatgpt.com"];

/// The exit code of the entry script when the preflight failed.
pub const PREFLIGHT_EXIT: i32 = 97;

#[derive(Debug, Clone)]
pub struct Sandbox {
    pub image: String,
    /// The trial's own tingd, token and ting (`for_trial`).
    pub ting_url: String,
    pub ting_token: String,
    pub ting: String,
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

impl Sandbox {
    /// Reads `SMOKE_TING_BIN`, `SMOKE_SANDBOX_IMAGE`, `SMOKE_SANDBOX_BINS`,
    /// `SMOKE_ROOT_SKILL`, `SMOKE_FORBIDDEN_HOSTS`, `SMOKE_EGRESS_ALLOW`, and
    /// for one harness `SMOKE_HARNESS_<NAME>_AUTH` (`SRC:DEST,...`).
    pub fn from_lookup(
        get: &dyn Fn(&str) -> Option<String>,
        auth_var: &str,
    ) -> anyhow::Result<Self> {
        let need = |k: &str| {
            get(k)
                .filter(|v| !v.is_empty())
                .with_context(|| format!("{k} is not set"))
        };
        let split = |v: &str| -> Vec<String> {
            v.split(',')
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect()
        };
        let list = |k: &str| -> anyhow::Result<Vec<String>> {
            Ok(split(&need(k)?.to_lowercase())).and_then(|v| {
                if v.is_empty() {
                    bail!("{k} names nothing")
                } else {
                    Ok(v)
                }
            })
        };
        let forbidden = list("SMOKE_FORBIDDEN_HOSTS")?;
        let allow = list("SMOKE_EGRESS_ALLOW")?;
        if let Some(h) = allow.iter().find(|h| !MODEL_HOSTS.contains(&h.as_str())) {
            bail!("{h} is not a known model host ({})", MODEL_HOSTS.join(", "));
        }
        if let Some(h) = allow.iter().find(|h| forbidden.contains(h)) {
            bail!("{h} is both forbidden and allowed for egress");
        }
        let auth = split(&get(auth_var).unwrap_or_default())
            .iter()
            .map(|s| {
                let (src, dest) = s
                    .split_once(':')
                    .with_context(|| format!("{auth_var}: expected SRC:DEST, got {s}"))?;
                if !LOGIN_FILES.contains(&dest) {
                    bail!(
                        "{auth_var}: {dest} is not a known login file ({})",
                        LOGIN_FILES.join(", ")
                    );
                }
                let meta =
                    std::fs::symlink_metadata(src).with_context(|| format!("{auth_var}: {src}"))?;
                if !meta.is_file() {
                    bail!("{auth_var}: {src} must be a regular file, not a symlink or directory");
                }
                // The source must be that login file: same name, and JSON.
                if Path::new(src).file_name() != Path::new(dest).file_name()
                    || std::fs::read_to_string(src)
                        .ok()
                        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
                        .is_none()
                {
                    bail!("{auth_var}: {src} is not a JSON file named like {dest}");
                }
                Ok((PathBuf::from(src), dest.to_owned()))
            })
            .collect::<anyhow::Result<_>>()?;
        let paths = |k: &str| {
            split(&get(k).unwrap_or_default())
                .into_iter()
                .map(PathBuf::from)
        };
        Ok(Self {
            image: get("SMOKE_SANDBOX_IMAGE").unwrap_or_else(|| "smoke-agent:local".into()),
            ting_url: String::new(),
            ting_token: String::new(),
            ting: String::new(),
            ting_bin: PathBuf::from(need("SMOKE_TING_BIN")?),
            bins: paths("SMOKE_SANDBOX_BINS").collect(),
            root_skill: paths("SMOKE_ROOT_SKILL").next(),
            forbidden,
            allow,
            auth,
        })
    }

    /// This sandbox pointed at one trial's private tingd.
    pub fn for_trial(&self, stack: &Stack) -> Self {
        Self {
            ting_url: stack.base.clone(),
            ting_token: stack.token.clone(),
            ting: stack.ting.clone(),
            ..self.clone()
        }
    }

    /// Prepares one trial's container. `cmdline` runs after the preflight;
    /// with `preflight_only` the container exits after it.
    pub fn prepare(
        &self,
        cmdline: &str,
        preflight_only: bool,
        identity: Option<&str>,
    ) -> anyhow::Result<Prepared> {
        let port: u16 = self
            .ting_url
            .rsplit(':')
            .next()
            .and_then(|p| p.parse().ok())
            .context("no trial tingd")?;
        let dir = tempfile::Builder::new().prefix("w-").tempdir()?;
        let root = dir.path().to_path_buf();
        let root = root.as_path();
        for d in ["home", "work", "relay", "ting", "opt"] {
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
            cmd: Command::new("docker"),
        };
        for (f, body) in [
            ("preflight.sh", PREFLIGHT),
            ("entry.sh", ENTRY),
            ("proxy.py", PROXY),
        ] {
            let to = root.join("opt").join(f);
            std::fs::write(&to, body)?;
            std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o755))?;
        }
        // Docker would pass on the host's search domain; the container gets none.
        std::fs::write(root.join("opt/resolv.conf"), "")?;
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
        let identity = identity.map_or_else(|| format!("agent:trial-{nanos}"), str::to_owned);
        let cli_env = |c: &mut Command| {
            c.env_clear().envs([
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
            ]);
        };
        let ting = |args: &[&str]| {
            let mut c = Command::new(&self.ting_bin);
            cli_env(&mut c);
            c.args(args)
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
        };
        if !ting(&["join", &self.ting])?.status.success() {
            bail!("ting join {} failed against the trial's tingd", self.ting);
        }
        // The mock connects on its own; the agent starts once it serves.
        let t = Instant::now();
        while !String::from_utf8_lossy(&ting(&["commands", "--json", "--in", &self.ting])?.stdout)
            .contains("spawn")
        {
            if t.elapsed() > Duration::from_secs(30) {
                bail!("the mock did not serve its commands within 30 s");
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let relay = root.join("relay");
        prepared.relays.push(
            Command::new("socat")
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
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
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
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
            ("PATH", "/usr/local/bin:/usr/bin:/bin".into()),
            ("LANG", "C.UTF-8".into()),
            ("TERM", "dumb".into()),
            ("HTTPS_PROXY", proxy.into()),
            ("HTTP_PROXY", proxy.into()),
            ("https_proxy", proxy.into()),
            ("http_proxy", proxy.into()),
            ("NO_PROXY", "127.0.0.1,localhost".into()),
        ];
        let expect = format!(
            "EXPECT_URL='{}'\nEXPECT_TING='{}'\nALLOW_HOSTS='{}'\n",
            self.ting_url,
            self.ting,
            self.allow.join(","),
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
        mount(&root.join("opt/resolv.conf"), "/etc/resolv.conf", true);
        let ting_bin = std::fs::canonicalize(&self.ting_bin)?;
        mount(&ting_bin, "/usr/local/bin/ting", true);
        for b in &self.bins {
            let real = std::fs::canonicalize(b)?;
            if !real.is_file() {
                bail!("{} is not a regular file", b.display());
            }
            let file = b.file_name().context("a bin has no file name")?;
            mount(
                &real,
                &format!("/usr/local/bin/{}", file.to_string_lossy()),
                true,
            );
            if let Some(h) = helper_for(&file.to_string_lossy(), &real) {
                let name = h.file_name().context("a helper has no file name")?;
                mount(
                    &h,
                    &format!("/usr/local/bin/{}", name.to_string_lossy()),
                    true,
                );
            }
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
        let mut p = self.prepare("true", true, None)?;
        let out = p.cmd.output()?;
        Ok((
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ))
    }
}

/// One trial's container command and everything to clean up after it.
pub struct Prepared {
    pub dir: tempfile::TempDir,
    name: String,
    relays: Vec<Child>,
    pub cmd: Command,
}

impl Prepared {
    /// Kills the egress proxy (tests: a dead proxy must fail the preflight).
    pub fn stop_egress(&mut self) {
        if let Some(r) = self.relays.last_mut() {
            unsafe { libc::kill(-(r.id() as i32), libc::SIGKILL) };
            let _ = r.wait();
        }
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
mod tests {
    use super::*;

    fn get(auth: String) -> impl Fn(&str) -> Option<String> {
        move |k| match k {
            "SMOKE_TING_BIN" => Some("/bin/true".into()),
            "SMOKE_FORBIDDEN_HOSTS" => Some("real.example".into()),
            "SMOKE_EGRESS_ALLOW" => Some("api.anthropic.com".into()),
            "A" => Some(auth.clone()),
            _ => None,
        }
    }

    #[test]
    fn only_the_known_helper_is_found_beside_its_cli() {
        let d = tempfile::tempdir().unwrap();
        let codex = d.path().join("codex");
        std::fs::write(&codex, "").unwrap();
        assert!(helper_for("codex", &codex).is_none(), "absent helper");
        let h = d.path().join("codex-code-mode-host");
        std::fs::write(&h, "").unwrap();
        std::fs::write(d.path().join("other"), "").unwrap();
        assert_eq!(
            helper_for("codex", &codex),
            Some(std::fs::canonicalize(&h).unwrap())
        );
        assert!(
            helper_for("claude", &codex).is_none(),
            "no helper for other CLIs"
        );
        std::fs::remove_file(&h).unwrap();
        std::os::unix::fs::symlink(d.path().join("other"), &h).unwrap();
        assert_eq!(
            helper_for("codex", &codex),
            Some(std::fs::canonicalize(d.path().join("other")).unwrap()),
            "a symlink resolves to a regular file, as the CLI does"
        );
    }

    #[test]
    fn only_known_login_files_and_model_hosts_are_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("auth.json");
        std::fs::write(&f, "{}").unwrap();
        let bashrc = dir.path().join(".bashrc");
        std::fs::write(&bashrc, "{}").unwrap();
        let text = dir.path().join("text").join("auth.json");
        std::fs::create_dir(text.parent().unwrap()).unwrap();
        std::fs::write(&text, "export X=1").unwrap();
        let link = dir.path().join("l");
        std::os::unix::fs::symlink(&f, &link).unwrap();
        let ok = |a: String| Sandbox::from_lookup(&get(a), "A").is_ok();
        assert!(ok(format!("{}:.codex/auth.json", f.display())));
        assert!(!ok(format!("{}:.bashrc", f.display())));
        assert!(
            !ok(format!("{}:.codex/auth.json", bashrc.display())),
            "wrong name"
        );
        assert!(
            !ok(format!("{}:.codex/auth.json", text.display())),
            "not JSON"
        );
        assert!(!ok(format!("{}:.codex/auth.json", link.display())));
        assert!(!ok(format!("{}:.codex/auth.json", dir.path().display())));
        let other = |k: &'static str, v: &'static str| {
            let g = get(String::new());
            move |x: &str| if x == k { Some(v.to_string()) } else { g(x) }
        };
        assert!(Sandbox::from_lookup(&other("SMOKE_EGRESS_ALLOW", "example.com"), "A").is_err());
    }
}
