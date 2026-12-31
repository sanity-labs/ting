//! Integration and fixture tests for `ting self-update [--check]`.
//! Every test runs in a disposable temporary HOME against a local loopback
//! HTTP server; nothing touches the real home directory or external networks.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use tempfile::TempDir;

const TING_BIN: &str = env!("CARGO_BIN_EXE_ting");
const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Copies the test binary to `dest` in a child process. With `fs::copy`, a
/// process spawned by a parallel test can briefly inherit the descriptor open
/// for writing, and running the copy then fails with ETXTBSY on Linux.
fn copy_ting(dest: &Path) {
    let status = Command::new("cp")
        .arg(TING_BIN)
        .arg(dest)
        .status()
        .expect("run cp");
    assert!(status.success(), "cp to {}: {status}", dest.display());
}

struct MockResponse {
    status: u16,
    content_type: String,
    body: Vec<u8>,
}

struct MockServer {
    base_url: String,
    requests: Arc<Mutex<Vec<String>>>,
    installer_hits: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockServer {
    fn start(make_routes: impl FnOnce(&str) -> HashMap<String, MockResponse>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        listener
            .set_nonblocking(true)
            .expect("set_nonblocking on listener");
        let addr = listener.local_addr().expect("local_addr");
        let base_url = format!("http://{addr}");
        let routes = Arc::new(make_routes(&base_url));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let installer_hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));

        let reqs = Arc::clone(&requests);
        let hits = Arc::clone(&installer_hits);
        let flag = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let mut buf = [0u8; 8192];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req_text = String::from_utf8_lossy(&buf[..n]);
                        let path = req_text
                            .lines()
                            .next()
                            .and_then(|line| line.split_whitespace().nth(1))
                            .unwrap_or("")
                            .to_owned();
                        reqs.lock().unwrap().push(path.clone());
                        if path.ends_with("-installer.sh") {
                            hits.fetch_add(1, Ordering::Relaxed);
                        }
                        let resp = routes.get(&path);
                        let (status, reason, ctype, body): (u16, &str, &str, &[u8]) = match resp {
                            Some(r) => (
                                r.status,
                                if r.status == 200 { "OK" } else { "ERR" },
                                &r.content_type,
                                &r.body,
                            ),
                            None => (404, "Not Found", "text/plain", b"not found"),
                        };
                        let header = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(header.as_bytes());
                        let _ = stream.write_all(body);
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            base_url,
            requests,
            installer_hits,
            stop,
            handle: Some(handle),
        }
    }

    fn installer_downloads(&self) -> usize {
        self.installer_hits.load(Ordering::Relaxed)
    }

    fn recorded_requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn write_receipt_json(config_root: &Path, json: &serde_json::Value) -> PathBuf {
    let dir = config_root.join("ting");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("ting-receipt.json");
    fs::write(&path, serde_json::to_string_pretty(json).unwrap()).unwrap();
    path
}

fn standard_receipt_json(install_prefix: &Path, version: &str) -> serde_json::Value {
    serde_json::json!({
        "install_prefix": install_prefix,
        "install_layout": "flat",
        "binaries": [format!("ting{}", std::env::consts::EXE_SUFFIX)],
        "cdylibs": [],
        "cstaticlibs": [],
        "source": {
            "release_type": "github",
            "owner": "sanity-labs",
            "name": "ting",
            "app_name": "ting"
        },
        "version": version,
        "provider": {
            "source": "cargo-dist",
            "version": "0.34.0"
        },
        "binary_aliases": {},
        "modify_path": false
    })
}

fn write_receipt(home: &Path, install_prefix: &Path, version: &str) -> PathBuf {
    write_receipt_json(
        &home.join(".config"),
        &standard_receipt_json(install_prefix, version),
    )
}

fn install_copy(home: &Path) -> (PathBuf, PathBuf) {
    let bin_dir = home.join(".local/bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let exe = bin_dir.join(format!("ting{}", std::env::consts::EXE_SUFFIX));
    copy_ting(&exe);
    let receipt = write_receipt(home, &bin_dir, CURRENT_VERSION);
    (exe, receipt)
}

fn ting_cmd(exe: &Path, home: &Path, args: &[&str], ghe_base_url: Option<&str>) -> Command {
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .env("HOME", home)
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("CARGO_HOME")
        .env_remove("TING_TOKEN")
        .env_remove("TING_ADMIN_TOKEN")
        .env_remove("TING_DISABLE_UPDATE")
        .env_remove("TING_UNMANAGED_INSTALL")
        .env_remove("AXOUPDATER_CONFIG_WORKING_DIR")
        .env_remove("AXOUPDATER_CONFIG_PATH")
        .env_remove("TING_INSTALLER_GITHUB_BASE_URL")
        // Unreachable Ting server proves self-update never contacts Ting.
        .env("TING_URL", "http://127.0.0.1:1");
    if let Some(url) = ghe_base_url {
        cmd.env("TING_INSTALLER_GHE_BASE_URL", url);
    } else {
        cmd.env_remove("TING_INSTALLER_GHE_BASE_URL");
    }
    cmd
}

fn run_ting(exe: &Path, home: &Path, args: &[&str], ghe_base_url: Option<&str>) -> Output {
    ting_cmd(exe, home, args, ghe_base_url)
        .output()
        .expect("spawn ting")
}

fn release_routes(
    base_url: &str,
    tag: &str,
    installer_script: &str,
) -> HashMap<String, MockResponse> {
    let installer_path = format!("/downloads/{tag}/ting-installer.sh");
    let release_json = serde_json::json!({
        "tag_name": tag,
        "name": tag,
        "url": format!("{base_url}/api/v3/repos/sanity-labs/ting/releases/1"),
        "prerelease": false,
        "assets": [
            {
                "name": "ting-installer.sh",
                "url": format!("{base_url}/api/v3/repos/sanity-labs/ting/releases/assets/1"),
                "browser_download_url": format!("{base_url}{installer_path}")
            }
        ]
    });
    let mut routes = HashMap::new();
    routes.insert(
        "/api/v3/repos/sanity-labs/ting/releases/latest".to_owned(),
        MockResponse {
            status: 200,
            content_type: "application/json".to_owned(),
            body: serde_json::to_vec(&release_json).unwrap(),
        },
    );
    routes.insert(
        installer_path,
        MockResponse {
            status: 200,
            content_type: "text/plain".to_owned(),
            body: installer_script.as_bytes().to_vec(),
        },
    );
    routes
}

#[test]
fn ting_update_keeps_its_meaning_and_self_update_help_works() {
    let home = TempDir::new().unwrap();
    let out = run_ting(
        Path::new(TING_BIN),
        home.path(),
        &["update", "--help"],
        None,
    );
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("--title") || stdout.contains("slug"),
        "{stdout}"
    );

    let out = run_ting(
        Path::new(TING_BIN),
        home.path(),
        &["self-update", "--help"],
        None,
    );
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("--check"), "{stdout}");
    assert!(stdout.contains("TING_TOKEN"), "{stdout}");
}

#[test]
fn refuses_source_build_without_and_with_other_receipt() {
    let home = TempDir::new().unwrap();
    let out = run_ting(
        Path::new(TING_BIN),
        home.path(),
        &["self-update", "--check"],
        None,
    );
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("not managed by the release installer"),
        "{stderr}"
    );

    // Even when a valid receipt exists for ~/.local/bin, running the source
    // build from target/debug/ting must still be refused.
    let (_installed, _receipt) = install_copy(home.path());
    let out = run_ting(
        Path::new(TING_BIN),
        home.path(),
        &["self-update", "--check"],
        None,
    );
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("not managed by the release installer"),
        "{stderr}"
    );
}

#[cfg(unix)]
#[test]
fn refuses_lab_ting_symlink_with_and_without_stale_receipt() {
    use std::os::unix::fs::symlink;

    let home = TempDir::new().unwrap();
    let lab_bin = home
        .path()
        .join(".local/share/lab-ting/versions/v0.2.0/ting");
    fs::create_dir_all(lab_bin.parent().unwrap()).unwrap();
    copy_ting(&lab_bin);

    let bin_dir = home.path().join(".local/bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let link = bin_dir.join("ting");
    symlink(&lab_bin, &link).unwrap();

    // Without receipt
    let out = run_ting(&link, home.path(), &["self-update"], None);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("lab-ting"), "{stderr}");
    assert!(
        stderr.contains("launchctl kickstart gui/$(id -u)/org.svale.ting-update"),
        "{stderr}"
    );
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );

    // Even with a stale receipt pointing to ~/.local/bin, lab-ting is still refused.
    write_receipt(home.path(), &bin_dir, CURRENT_VERSION);
    let out = run_ting(&link, home.path(), &["self-update"], None);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("lab-ting"), "{stderr}");
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[cfg(unix)]
#[test]
fn refuses_symlink_and_renamed_sibling_in_receipt_dir() {
    use std::os::unix::fs::symlink;

    let home = TempDir::new().unwrap();
    let bin_dir = home.path().join(".local/bin");
    let other_dir = home.path().join("other");
    fs::create_dir_all(&bin_dir).unwrap();
    fs::create_dir_all(&other_dir).unwrap();
    let real_other = other_dir.join("ting");
    copy_ting(&real_other);
    let link = bin_dir.join("ting");
    symlink(&real_other, &link).unwrap();
    write_receipt(home.path(), &bin_dir, CURRENT_VERSION);

    let out = run_ting(&link, home.path(), &["self-update"], None);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("not a regular file"), "{stderr}");
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );

    // Replace symlink with real binary and test a renamed sibling in the same dir.
    fs::remove_file(&link).unwrap();
    copy_ting(&link);
    let sibling = bin_dir.join("ting-old");
    copy_ting(&sibling);

    let out = run_ting(&sibling, home.path(), &["self-update"], None);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("not managed by the release installer"),
        "{stderr}"
    );
}

#[test]
fn refuses_cargo_home_drift_in_both_directions_and_legacy_prefix_rewrite() {
    let server = start_release_server("v99.0.0", "#!/bin/sh\nexit 1\n");

    // Direction 1: cargo-home receipt at <former_cargo>/bin/ting after CARGO_HOME changed,
    // with an unrelated sentinel file at <former_cargo>/ting.
    let home1 = TempDir::new().unwrap();
    let former_cargo = home1.path().join("former-cargo");
    let former_bin = former_cargo.join("bin");
    fs::create_dir_all(&former_bin).unwrap();
    let exe1 = former_bin.join(format!("ting{}", std::env::consts::EXE_SUFFIX));
    copy_ting(&exe1);
    let sentinel1 = former_cargo.join("ting");
    fs::write(&sentinel1, b"foreign-sentinel-1").unwrap();

    let mut r1 = standard_receipt_json(&former_cargo, CURRENT_VERSION);
    r1["install_layout"] = serde_json::json!("cargo-home");
    write_receipt_json(&home1.path().join(".config"), &r1);

    let out = ting_cmd(
        &exe1,
        home1.path(),
        &["self-update"],
        Some(&server.base_url),
    )
    .env("CARGO_HOME", home1.path().join("other-cargo"))
    .output()
    .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("unsupported install layout"), "{stderr}");
    assert_eq!(fs::read(&sentinel1).unwrap(), b"foreign-sentinel-1");
    assert!(server.recorded_requests().is_empty());

    // Direction 2: flat receipt whose install_prefix now equals CARGO_HOME,
    // with an unrelated sentinel file at <prefix>/bin/ting (where dist would write).
    let home2 = TempDir::new().unwrap();
    let flat_dir = home2.path().join("flat-dir");
    let nested_bin = flat_dir.join("bin");
    fs::create_dir_all(&nested_bin).unwrap();
    let exe2 = flat_dir.join(format!("ting{}", std::env::consts::EXE_SUFFIX));
    copy_ting(&exe2);
    let sentinel2 = nested_bin.join("ting");
    fs::write(&sentinel2, b"foreign-sentinel-2").unwrap();
    write_receipt(home2.path(), &flat_dir, CURRENT_VERSION);

    let out = ting_cmd(
        &exe2,
        home2.path(),
        &["self-update"],
        Some(&server.base_url),
    )
    .env("CARGO_HOME", &flat_dir)
    .output()
    .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("CARGO_HOME"), "{stderr}");
    assert_eq!(fs::read(&sentinel2).unwrap(), b"foreign-sentinel-2");
    assert!(server.recorded_requests().is_empty());

    // Legacy cargo-dist 0.14.0 receipt whose prefix ends in /bin: axoupdater's
    // install_prefix_root() strips /bin, which must be rejected before any network call.
    let home3 = TempDir::new().unwrap();
    let (exe3, _) = install_copy(home3.path());
    let mut legacy = standard_receipt_json(exe3.parent().unwrap(), CURRENT_VERSION);
    legacy["provider"]["version"] = serde_json::json!("0.14.0");
    write_receipt_json(&home3.path().join(".config"), &legacy);

    let out = run_ting(
        &exe3,
        home3.path(),
        &["self-update"],
        Some(&server.base_url),
    );
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("updater destination"), "{stderr}");
    assert!(server.recorded_requests().is_empty());
}

#[test]
fn refuses_foreign_publisher_receipt_without_network() {
    let server = start_release_server("v99.0.0", "#!/bin/sh\nexit 1\n");
    let home = TempDir::new().unwrap();
    let (exe, _) = install_copy(home.path());
    let bin_dir = exe.parent().unwrap().to_path_buf();
    let before_bytes = fs::read(&exe).unwrap();

    let cases = [
        ("owner", serde_json::json!("other-org")),
        ("name", serde_json::json!("other-repo")),
        ("app_name", serde_json::json!("other-app")),
    ];
    for (field, val) in cases {
        let mut json = standard_receipt_json(&bin_dir, CURRENT_VERSION);
        json["source"][field] = val;
        write_receipt_json(&home.path().join(".config"), &json);

        let out = run_ting(&exe, home.path(), &["self-update"], Some(&server.base_url));
        assert!(!out.status.success(), "foreign {field} must be refused");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("not managed by the release installer"),
            "{stderr}"
        );
    }

    let mut bad_provider = standard_receipt_json(&bin_dir, CURRENT_VERSION);
    bad_provider["provider"]["source"] = serde_json::json!("other-installer");
    write_receipt_json(&home.path().join(".config"), &bad_provider);
    let out = run_ting(&exe, home.path(), &["self-update"], Some(&server.base_url));
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("other-installer"), "{stderr}");

    assert!(server.recorded_requests().is_empty());
    assert_eq!(fs::read(&exe).unwrap(), before_bytes);
}

#[test]
fn refuses_receipt_version_mismatch_and_env_overrides() {
    let server = start_release_server("v99.0.0", "#!/bin/sh\nexit 1\n");
    let home = TempDir::new().unwrap();
    let (exe, _) = install_copy(home.path());
    write_receipt(home.path(), exe.parent().unwrap(), "9.9.9");

    let out = run_ting(&exe, home.path(), &["self-update"], Some(&server.base_url));
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("9.9.9"), "{stderr}");
    assert!(
        stderr.contains("Another process may have updated"),
        "{stderr}"
    );

    // Restore matching receipt, then test config / receipt-disabling env overrides.
    write_receipt(home.path(), exe.parent().unwrap(), CURRENT_VERSION);

    let out = ting_cmd(
        &exe,
        home.path(),
        &["self-update", "--check"],
        Some(&server.base_url),
    )
    .env("AXOUPDATER_CONFIG_PATH", home.path())
    .output()
    .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("AXOUPDATER_CONFIG_PATH"));

    let out = ting_cmd(&exe, home.path(), &["self-update"], Some(&server.base_url))
        .env("TING_DISABLE_UPDATE", "1")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("TING_DISABLE_UPDATE"));

    let out = ting_cmd(&exe, home.path(), &["self-update"], Some(&server.base_url))
        .env("TING_UNMANAGED_INSTALL", "1")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("TING_UNMANAGED_INSTALL"));

    // XDG_CONFIG_HOME pointing at a dir without a receipt must NOT silently fall back to HOME/.config.
    let empty_xdg = home.path().join("other-xdg");
    fs::create_dir_all(&empty_xdg).unwrap();
    let out = ting_cmd(&exe, home.path(), &["self-update"], Some(&server.base_url))
        .env("XDG_CONFIG_HOME", &empty_xdg)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("XDG_CONFIG_HOME"), "{stderr}");

    assert!(server.recorded_requests().is_empty());
}

#[test]
fn refuses_concurrent_update_when_target_lock_is_held_across_xdg() {
    let home = TempDir::new().unwrap();
    let (exe, _receipt) = install_copy(home.path());
    let lock_path = exe.parent().unwrap().join(".ting-self-update.lock");
    let lock_file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    lock_file.try_lock().unwrap();

    // Same HOME config is refused.
    let out = run_ting(&exe, home.path(), &["self-update"], None);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("already running"), "{stderr}");

    // A second XDG_CONFIG_HOME with its own valid receipt for the same binary is ALSO refused.
    let second_xdg = home.path().join("second-xdg");
    write_receipt_json(
        &second_xdg,
        &standard_receipt_json(exe.parent().unwrap(), CURRENT_VERSION),
    );
    let out = ting_cmd(&exe, home.path(), &["self-update"], None)
        .env("XDG_CONFIG_HOME", &second_xdg)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("already running"), "{stderr}");

    drop(lock_file);
}

#[test]
fn check_and_up_to_date_and_no_downgrade_against_local_http() {
    let home = TempDir::new().unwrap();
    let (exe, _) = install_copy(home.path());
    let before_bytes = fs::read(&exe).unwrap();

    // Newer release available, --check only:
    let server = start_release_server("v99.0.0", "#!/bin/sh\nexit 1\n");
    let out = run_ting(
        &exe,
        home.path(),
        &["self-update", "--check"],
        Some(&server.base_url),
    );
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(&format!("current version: {CURRENT_VERSION}")),
        "{stdout}"
    );
    assert!(stdout.contains("latest version:  99.0.0"), "{stdout}");
    assert!(stdout.contains("an update is available"), "{stdout}");
    assert_eq!(server.installer_downloads(), 0);
    assert_eq!(fs::read(&exe).unwrap(), before_bytes);

    // Same version: up to date, never downloads installer.
    let same_tag = format!("v{CURRENT_VERSION}");
    let server = start_release_server(&same_tag, "#!/bin/sh\nexit 1\n");
    let out = run_ting(&exe, home.path(), &["self-update"], Some(&server.base_url));
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("ting is up to date"), "{stdout}");
    assert_eq!(server.installer_downloads(), 0);

    // Older version advertised as latest: never downgrades!
    let server = start_release_server("v0.0.1", "#!/bin/sh\nexit 1\n");
    let out = run_ting(&exe, home.path(), &["self-update"], Some(&server.base_url));
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("latest version:  0.0.1"), "{stdout}");
    assert!(stdout.contains("ting is up to date"), "{stdout}");
    assert_eq!(server.installer_downloads(), 0);
    assert_eq!(fs::read(&exe).unwrap(), before_bytes);
}

#[cfg(unix)]
#[test]
fn full_update_verifies_binary_and_receipt_and_rejects_broken_noop_or_stale_receipt() {
    let home = TempDir::new().unwrap();
    let (exe, receipt_path) = install_copy(home.path());

    // 1. No-op installer (exits 0 without replacing binary): post-update check MUST fail!
    let noop_server = start_release_server("v99.1.0", "#!/bin/sh\nexit 0\n");
    let out = run_ting(
        &exe,
        home.path(),
        &["self-update"],
        Some(&noop_server.base_url),
    );
    assert!(
        !out.status.success(),
        "no-op installer must not report success"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("expected \"ting 99.1.0\""), "{stderr}");
    assert_eq!(noop_server.installer_downloads(), 1);

    // 2. Broken binary installer (installed binary fails --version): MUST fail!
    let broken_script = r#"#!/bin/sh
set -eu
dest="${TING_INSTALL_DIR}/ting"
cat > "${dest}.new" <<'EOF'
#!/bin/sh
echo "crash" >&2
exit 1
EOF
chmod 755 "${dest}.new"
mv "${dest}.new" "$dest"
"#;
    let broken_server = start_release_server("v99.1.0", broken_script);
    let out = run_ting(
        &exe,
        home.path(),
        &["self-update"],
        Some(&broken_server.base_url),
    );
    assert!(
        !out.status.success(),
        "broken binary must not report success"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("failed `--version`"), "{stderr}");

    // 3. Installer updates binary to 99.1.0 but leaves receipt stale at old version: MUST fail!
    let (exe, _) = install_copy(home.path());
    let stale_receipt_script = r#"#!/bin/sh
set -eu
dest="${TING_INSTALL_DIR}/ting"
cat > "${dest}.new" <<'EOF'
#!/bin/sh
if [ "${1:-}" = "--version" ]; then
  echo "ting 99.1.0"
  exit 0
fi
exit 0
EOF
chmod 755 "${dest}.new"
mv "${dest}.new" "$dest"
"#;
    let stale_server = start_release_server("v99.1.0", stale_receipt_script);
    let out = run_ting(
        &exe,
        home.path(),
        &["self-update"],
        Some(&stale_server.base_url),
    );
    assert!(
        !out.status.success(),
        "stale receipt after update must not report success"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("still records version") && stderr.contains("expected 99.1.0"),
        "{stderr}"
    );

    // 4. Valid installer replaces binary AND updates receipt -> succeeds and prints connector note!
    let (exe, _) = install_copy(home.path());
    let valid_script = r#"#!/bin/sh
set -eu
dest="${TING_INSTALL_DIR}/ting"
cat > "${dest}.new" <<'EOF'
#!/bin/sh
if [ "${1:-}" = "--version" ]; then
  echo "ting 99.1.0"
  exit 0
fi
exit 0
EOF
chmod 755 "${dest}.new"
mv "${dest}.new" "$dest"

receipt_dir="${XDG_CONFIG_HOME:-$HOME/.config}/ting"
mkdir -p "$receipt_dir"
cat > "$receipt_dir/ting-receipt.json" <<EOF
{"install_prefix":"${TING_INSTALL_DIR}","install_layout":"flat","binaries":["ting"],"cdylibs":[],"cstaticlibs":[],"source":{"release_type":"github","owner":"sanity-labs","name":"ting","app_name":"ting"},"version":"99.1.0","provider":{"source":"cargo-dist","version":"0.34.0"},"binary_aliases":{},"modify_path":false}
EOF
"#;
    let valid_server = start_release_server("v99.1.0", valid_script);
    let out = run_ting(
        &exe,
        home.path(),
        &["self-update"],
        Some(&valid_server.base_url),
    );
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(&format!(
            "updated ting {CURRENT_VERSION} -> 99.1.0 (v99.1.0)"
        )),
        "{stdout}"
    );
    assert!(
        stdout.contains("Running ting connect processes keep the old version until restarted."),
        "{stdout}"
    );
    assert_eq!(valid_server.installer_downloads(), 1);
    assert!(
        valid_server
            .recorded_requests()
            .iter()
            .any(|p| p == "/api/v3/repos/sanity-labs/ting/releases/latest")
    );

    // Confirm both the installed binary and updated receipt record 99.1.0.
    let check_ver = Command::new(&exe).arg("--version").output().unwrap();
    assert!(check_ver.status.success());
    assert_eq!(
        String::from_utf8_lossy(&check_ver.stdout).trim(),
        "ting 99.1.0"
    );
    let receipt_after: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&receipt_path).unwrap()).unwrap();
    assert_eq!(receipt_after["version"], "99.1.0");
}

fn start_release_server(tag: &str, installer_script: &str) -> MockServer {
    MockServer::start(|base_url| release_routes(base_url, tag, installer_script))
}
