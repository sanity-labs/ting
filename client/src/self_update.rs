//! `ting self-update [--check]`: update this executable from GitHub Releases
//! using the install receipt written by dist's shell installer and the
//! `axoupdater` crate. Needs no `TING_TOKEN` and never contacts a Ting server.

use anyhow::{Context, Result, bail};
use axoupdater::{
    AxoUpdater, AxoupdateError, ReleaseSource, ReleaseSourceType, UpdateRequest, Version,
};
use serde::Deserialize;
use std::env;
use std::ffi::OsStr;
use std::fmt::Display;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;
use wait_timeout::ChildExt;

const APP_NAME: &str = "ting";
const RELEASES_OWNER: &str = "sanity-labs";
const RELEASES_REPO: &str = "ting";
const INSTALLER_URL: &str =
    "https://github.com/sanity-labs/ting/releases/latest/download/ting-installer.sh";
const LOCK_FILENAME: &str = "ting-self-update.lock";
const VERIFY_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Deserialize)]
struct Receipt {
    install_prefix: PathBuf,
    #[serde(default)]
    install_layout: Option<String>,
    #[serde(default)]
    binaries: Vec<String>,
    version: String,
}

#[derive(Debug, PartialEq, Eq)]
enum Plan {
    UpToDate,
    UpdateAvailable,
}

fn plan(current: &Version, latest: &Version) -> Plan {
    if current < latest {
        Plan::UpdateAvailable
    } else {
        Plan::UpToDate
    }
}

fn binary_name() -> String {
    format!("{APP_NAME}{}", env::consts::EXE_SUFFIX)
}

fn install_hint() -> String {
    format!("curl -LsSf {INSTALLER_URL} | sh")
}

fn not_installed(exe: &Path, reason: impl Display) -> anyhow::Error {
    anyhow::anyhow!(
        "this {APP_NAME} ({}) was not installed by the release installer, so it cannot update itself ({reason}).\n\
         Update it with whatever installed it, or remove it and install with:\n  {}",
        exe.display(),
        install_hint()
    )
}

fn lab_ting_error(exe: &Path) -> anyhow::Error {
    anyhow::anyhow!(
        "this {APP_NAME} ({}) is managed by lab-ting, so `ting self-update` will not modify it.\n\
         lab-ting updates this copy every 5 minutes. To check now:\n  \
         launchctl kickstart gui/$(id -u)/org.svale.ting-update",
        exe.display()
    )
}

fn has_lab_ting_components(path: &Path) -> bool {
    let normals: Vec<&OsStr> = path
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s),
            _ => None,
        })
        .collect();
    normals
        .windows(3)
        .any(|w| w[0] == ".local" && w[1] == "share" && w[2] == "lab-ting")
}

fn check_not_lab_ting(raw_exe: &Path) -> Result<()> {
    if has_lab_ting_components(raw_exe) {
        return Err(lab_ting_error(raw_exe));
    }
    if let Ok(meta) = fs::symlink_metadata(raw_exe)
        && meta.file_type().is_symlink()
        && let Ok(target) = fs::read_link(raw_exe)
    {
        let resolved = if target.is_absolute() {
            target
        } else {
            raw_exe
                .parent()
                .map_or_else(|| target.clone(), |p| p.join(&target))
        };
        if has_lab_ting_components(&resolved) {
            return Err(lab_ting_error(raw_exe));
        }
    }
    if let Ok(canon) = fs::canonicalize(raw_exe)
        && has_lab_ting_components(&canon)
    {
        return Err(lab_ting_error(raw_exe));
    }
    Ok(())
}

/// Find the install receipt using the same standard config locations as dist and
/// axoupdater (`$XDG_CONFIG_HOME/ting` then `$HOME/.config/ting` on Unix, or
/// `%LOCALAPPDATA%\ting` on Windows). Refuses axoupdater's custom receipt
/// override variables so the receipt path cannot be redirected away from the
/// standard install receipt.
fn locate_receipt(exe: &Path) -> Result<PathBuf> {
    for var in ["AXOUPDATER_CONFIG_WORKING_DIR", "AXOUPDATER_CONFIG_PATH"] {
        if env::var_os(var).is_some() {
            bail!(
                "refusing to run `ting self-update` with {var} set; unset it so the standard install receipt is used"
            );
        }
    }

    let filename = format!("{APP_NAME}-receipt.json");
    let mut candidates = Vec::new();
    if let Some(xdg) = env::var_os("XDG_CONFIG_HOME").filter(|s| !s.is_empty()) {
        let dir = PathBuf::from(xdg).join(APP_NAME);
        if dir.exists() {
            candidates.push(dir.join(&filename));
        }
    }

    #[cfg(windows)]
    if let Some(local) = env::var_os("LOCALAPPDATA").filter(|s| !s.is_empty()) {
        candidates.push(PathBuf::from(local).join(APP_NAME).join(&filename));
    }
    #[cfg(not(windows))]
    if let Some(home) = env::var_os("HOME").filter(|s| !s.is_empty()) {
        candidates.push(
            PathBuf::from(home)
                .join(".config")
                .join(APP_NAME)
                .join(&filename),
        );
    }

    for path in candidates {
        if path.exists() {
            return Ok(path);
        }
    }
    Err(not_installed(exe, "no install receipt found"))
}

fn read_receipt(path: &Path, exe: &Path) -> Result<Receipt> {
    let text = fs::read_to_string(path)
        .map_err(|e| not_installed(exe, format!("cannot read install receipt: {e}")))?;
    serde_json::from_str(&text)
        .map_err(|e| not_installed(exe, format!("invalid install receipt: {e}")))
}

/// Compute the exact binary path described by a dist install receipt without
/// dereferencing a symlink on the binary filename itself.
fn expected_binary_path(receipt: &Receipt, exe: &Path) -> Result<PathBuf> {
    let bin = binary_name();
    if !receipt.binaries.iter().any(|b| b == &bin) {
        return Err(not_installed(
            exe,
            format!("install receipt does not list {bin}"),
        ));
    }

    let bin_dir = match receipt.install_layout.as_deref() {
        Some("hierarchical" | "cargo-home") => receipt.install_prefix.join("bin"),
        _ => receipt.install_prefix.clone(),
    };
    let canonical_dir = fs::canonicalize(&bin_dir).map_err(|_| {
        not_installed(
            exe,
            format!(
                "install directory {} from receipt does not exist",
                bin_dir.display()
            ),
        )
    })?;
    Ok(canonical_dir.join(bin))
}

/// Verify that `raw_exe` is a regular file at the exact path described by
/// `receipt`, never a symlink, a lab-ting copy, a source build, or a renamed
/// sibling in the same directory.
fn verify_running_exe_matches_receipt(raw_exe: &Path, receipt: &Receipt) -> Result<PathBuf> {
    check_not_lab_ting(raw_exe)?;

    let raw_meta = fs::symlink_metadata(raw_exe)
        .with_context(|| format!("cannot inspect running executable {}", raw_exe.display()))?;
    if !raw_meta.file_type().is_file() {
        return Err(not_installed(
            raw_exe,
            "the running executable is not a regular file",
        ));
    }

    let expected_path = expected_binary_path(receipt, raw_exe)?;
    let expected_meta = fs::symlink_metadata(&expected_path).map_err(|_| {
        not_installed(
            raw_exe,
            format!("expected binary {} does not exist", expected_path.display()),
        )
    })?;
    if !expected_meta.file_type().is_file() {
        return Err(not_installed(
            raw_exe,
            format!(
                "receipt path {} is not a regular file",
                expected_path.display()
            ),
        ));
    }

    let canon_exe = fs::canonicalize(raw_exe)
        .with_context(|| format!("cannot resolve running executable {}", raw_exe.display()))?;
    if canon_exe != expected_path {
        return Err(not_installed(
            raw_exe,
            format!(
                "install receipt is for {}, not {}",
                expected_path.display(),
                canon_exe.display()
            ),
        ));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (raw_meta.dev(), raw_meta.ino()) != (expected_meta.dev(), expected_meta.ino()) {
            return Err(not_installed(
                raw_exe,
                "running executable does not match the file on disk at the receipt path",
            ));
        }
    }

    Ok(expected_path)
}

fn verify_receipt_version(receipt: &Receipt, running_version: &Version) -> Result<()> {
    let receipt_version = Version::parse(&receipt.version)
        .with_context(|| format!("invalid version {:?} in install receipt", receipt.version))?;
    if receipt_version != *running_version {
        bail!(
            "install receipt records version {receipt_version}, but this running {APP_NAME} is {running_version}.\n\
             Another process may have just updated this copy—run `{APP_NAME} self-update` again.\n\
             If this repeats, reinstall with:\n  {}",
            install_hint()
        );
    }
    Ok(())
}

#[derive(Debug)]
struct UpdateLock(File);

impl Drop for UpdateLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn acquire_update_lock(receipt_path: &Path) -> Result<UpdateLock> {
    let lock_dir = receipt_path
        .parent()
        .context("install receipt has no parent directory")?;
    let lock_path = lock_dir.join(LOCK_FILENAME);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("cannot open update lock {}", lock_path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(UpdateLock(file)),
        Err(TryLockError::WouldBlock) => {
            bail!("another `{APP_NAME} self-update` is already running; try again once it finishes")
        }
        Err(TryLockError::Error(err)) => {
            Err(err).with_context(|| format!("cannot lock {}", lock_path.display()))
        }
    }
}

fn version_output_matches(stdout: &str, expected: &Version) -> bool {
    let expected_prefix = format!("{APP_NAME} {expected}");
    stdout.lines().next().map(str::trim).is_some_and(|line| {
        line == expected_prefix
            || line
                .strip_prefix(&expected_prefix)
                .is_some_and(|rest| rest.starts_with(char::is_whitespace))
    })
}

/// Confirm the installed file is still a regular file, executes `--version`,
/// and reports the expected new version.
fn verify_installed_binary(installed_path: &Path, expected_version: &Version) -> Result<()> {
    let meta = fs::symlink_metadata(installed_path)
        .with_context(|| format!("updated {APP_NAME} missing at {}", installed_path.display()))?;
    if !meta.file_type().is_file() {
        bail!(
            "updated {APP_NAME} at {} is not a regular file",
            installed_path.display()
        );
    }

    let mut child = Command::new(installed_path)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| {
            format!(
                "failed to execute updated {APP_NAME} at {}",
                installed_path.display()
            )
        })?;

    let status = match child
        .wait_timeout(VERIFY_TIMEOUT)
        .context("failed while waiting for updated binary verification")?
    {
        Some(status) => status,
        None => {
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "updated {APP_NAME} at {} did not respond to --version within {}s",
                installed_path.display(),
                VERIFY_TIMEOUT.as_secs()
            );
        }
    };

    let mut stdout = String::new();
    let mut stderr = String::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = out.read_to_string(&mut stdout);
    }
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_string(&mut stderr);
    }

    if !status.success() {
        bail!(
            "updated {APP_NAME} at {} failed `--version` ({status}): {}",
            installed_path.display(),
            stderr.trim()
        );
    }
    if !version_output_matches(&stdout, expected_version) {
        bail!(
            "updated {APP_NAME} at {} reported {:?}, expected \"{APP_NAME} {expected_version}\"",
            installed_path.display(),
            stdout.trim()
        );
    }
    Ok(())
}

fn update_failed(error: &AxoupdateError) -> anyhow::Error {
    anyhow::anyhow!("self-update failed: {error}")
}

/// Entry point for `ting self-update [--check]`.
pub fn run(check: bool) -> Result<()> {
    // Ensure rustls has a deterministic CryptoProvider before reqwest/axoupdater
    // initializes TLS (consistent with client/src/tui/net.rs).
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();

    let raw_exe = env::current_exe().context("cannot determine current executable path")?;
    check_not_lab_ting(&raw_exe)?;

    let current =
        Version::parse(env!("CARGO_PKG_VERSION")).context("invalid built-in package version")?;

    let receipt_path = locate_receipt(&raw_exe)?;
    let initial_receipt = read_receipt(&receipt_path, &raw_exe)?;
    let expected_path = verify_running_exe_matches_receipt(&raw_exe, &initial_receipt)?;

    // Acquire the update lock only for mutating updates; `--check` is read-only.
    let _lock = if check {
        None
    } else {
        Some(acquire_update_lock(&receipt_path)?)
    };

    // Re-read and re-validate the receipt (under the lock for updates) so a
    // concurrent update or out-of-band replacement is detected before we touch
    // anything.
    let receipt = read_receipt(&receipt_path, &raw_exe)?;
    let expected_path = if check {
        expected_path
    } else {
        verify_running_exe_matches_receipt(&raw_exe, &receipt)?
    };
    verify_receipt_version(&receipt, &current)?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to start async runtime for self-update")?;

    runtime.block_on(execute(check, &current, &raw_exe, &expected_path))
}

async fn execute(
    check: bool,
    current: &Version,
    raw_exe: &Path,
    expected_path: &Path,
) -> Result<()> {
    let mut updater = AxoUpdater::new_for(APP_NAME);
    match updater.load_receipt() {
        Ok(_) => {}
        Err(AxoupdateError::NoReceipt { .. } | AxoupdateError::ReceiptLoadFailed { .. }) => {
            return Err(not_installed(raw_exe, "no install receipt found"));
        }
        Err(error) => return Err(update_failed(&error)),
    }
    match updater.check_receipt_is_for_this_executable() {
        Ok(true) => {}
        Ok(false) => {
            return Err(not_installed(
                raw_exe,
                "install receipt belongs to a different executable",
            ));
        }
        Err(error) => return Err(update_failed(&error)),
    }

    // Always fetch releases from sanity-labs/ting, regardless of what the
    // receipt says, and compare against the running binary's compiled version.
    updater.set_release_source(ReleaseSource {
        release_type: ReleaseSourceType::GitHub,
        owner: RELEASES_OWNER.to_owned(),
        name: RELEASES_REPO.to_owned(),
        app_name: APP_NAME.to_owned(),
    });
    updater.configure_version_specifier(UpdateRequest::Latest);
    updater
        .set_current_version(current.clone())
        .map_err(|error| update_failed(&error))?;

    let latest = match updater.query_new_version().await {
        Ok(Some(version)) => version.clone(),
        Ok(None) => {
            bail!(
                "self-update failed: no {APP_NAME} release was found in {RELEASES_OWNER}/{RELEASES_REPO}"
            );
        }
        Err(error) => return Err(update_failed(&error)),
    };

    println!("current version: {current}");
    println!("latest version:  {latest}");
    if plan(current, &latest) == Plan::UpToDate {
        println!("{APP_NAME} is up to date");
        return Ok(());
    }
    if check {
        println!("an update is available; run `{APP_NAME} self-update` to install it");
        return Ok(());
    }

    println!("updating {APP_NAME} {current} -> {latest} ...");
    match updater.run().await {
        Ok(Some(result)) => {
            if result.new_version != latest {
                bail!(
                    "self-update installed unexpected version {} (expected {latest})",
                    result.new_version
                );
            }
            verify_installed_binary(expected_path, &result.new_version)?;
            println!(
                "updated {APP_NAME} {current} -> {} ({})",
                result.new_version, result.new_version_tag
            );
            println!("Running ting connect processes keep the old version until restarted.");
            Ok(())
        }
        Ok(None) => {
            bail!("self-update did not install {latest}; run `{APP_NAME} self-update` again")
        }
        Err(error) => Err(update_failed(&error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn ver(s: &str) -> Version {
        Version::parse(s).expect("valid semver")
    }

    fn receipt(prefix: &Path, layout: Option<&str>, version: &str) -> Receipt {
        Receipt {
            install_prefix: prefix.to_path_buf(),
            install_layout: layout.map(str::to_owned),
            binaries: vec![binary_name()],
            version: version.to_owned(),
        }
    }

    #[test]
    fn plan_never_downgrades() {
        assert_eq!(plan(&ver("0.2.0"), &ver("0.2.1")), Plan::UpdateAvailable);
        assert_eq!(plan(&ver("0.2.0"), &ver("0.3.0")), Plan::UpdateAvailable);
        assert_eq!(plan(&ver("0.2.1"), &ver("0.2.1")), Plan::UpToDate);
        assert_eq!(plan(&ver("0.2.10"), &ver("0.2.9")), Plan::UpToDate);
        assert_eq!(plan(&ver("0.3.0"), &ver("0.2.99")), Plan::UpToDate);
    }

    #[test]
    fn detects_lab_ting_paths() {
        assert!(has_lab_ting_components(Path::new(
            "/Users/me/.local/share/lab-ting/versions/v0.2.3/ting"
        )));
        assert!(has_lab_ting_components(Path::new(
            "/tmp/home/.local/share/lab-ting/current/ting"
        )));
        assert!(!has_lab_ting_components(Path::new(
            "/Users/me/.local/bin/ting"
        )));
        assert!(!has_lab_ting_components(Path::new(
            "/Users/me/dev/ting/target/release/ting"
        )));
    }

    #[cfg(unix)]
    #[test]
    fn refuses_lab_ting_symlink_with_guidance() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new().unwrap();
        let lab_bin = dir
            .path()
            .join(".local/share/lab-ting/versions/v0.2.3/ting");
        fs::create_dir_all(lab_bin.parent().unwrap()).unwrap();
        fs::write(&lab_bin, b"fake").unwrap();

        let link_dir = dir.path().join(".local/bin");
        fs::create_dir_all(&link_dir).unwrap();
        let link = link_dir.join("ting");
        symlink(&lab_bin, &link).unwrap();

        let err = check_not_lab_ting(&link).unwrap_err().to_string();
        assert!(err.contains("lab-ting"), "{err}");
        assert!(
            err.contains("launchctl kickstart gui/$(id -u)/org.svale.ting-update"),
            "{err}"
        );

        // Also catches the resolved target path directly (as on Linux /proc/self/exe).
        let err = check_not_lab_ting(&lab_bin).unwrap_err().to_string();
        assert!(err.contains("lab-ting"), "{err}");
    }

    #[test]
    fn accepts_regular_file_matching_flat_and_hierarchical_receipts() {
        let dir = TempDir::new().unwrap();
        let flat_dir = dir.path().join("flat");
        fs::create_dir_all(&flat_dir).unwrap();
        let flat_bin = flat_dir.join(binary_name());
        fs::write(&flat_bin, b"bin").unwrap();

        let r = receipt(&flat_dir, Some("flat"), "0.2.0");
        let resolved = verify_running_exe_matches_receipt(&flat_bin, &r).unwrap();
        assert_eq!(
            resolved,
            fs::canonicalize(&flat_dir).unwrap().join(binary_name())
        );

        let hier_root = dir.path().join("hier");
        let hier_bin_dir = hier_root.join("bin");
        fs::create_dir_all(&hier_bin_dir).unwrap();
        let hier_bin = hier_bin_dir.join(binary_name());
        fs::write(&hier_bin, b"bin").unwrap();

        let r = receipt(&hier_root, Some("cargo-home"), "0.2.0");
        let resolved = verify_running_exe_matches_receipt(&hier_bin, &r).unwrap();
        assert_eq!(
            resolved,
            fs::canonicalize(&hier_bin_dir).unwrap().join(binary_name())
        );
    }

    #[test]
    fn refuses_renamed_sibling_and_source_build() {
        let dir = TempDir::new().unwrap();
        let bin_dir = dir.path().join(".local/bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let installed = bin_dir.join(binary_name());
        let sibling = bin_dir.join("ting-old");
        fs::write(&installed, b"bin").unwrap();
        fs::write(&sibling, b"old").unwrap();

        let source_bin = dir.path().join("target/release").join(binary_name());
        fs::create_dir_all(source_bin.parent().unwrap()).unwrap();
        fs::write(&source_bin, b"src").unwrap();

        let r = receipt(&bin_dir, Some("flat"), "0.2.0");

        let err = verify_running_exe_matches_receipt(&sibling, &r)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("not installed by the release installer"),
            "{err}"
        );

        let err = verify_running_exe_matches_receipt(&source_bin, &r)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("not installed by the release installer"),
            "{err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn refuses_non_lab_symlink_even_when_receipt_names_its_dir() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new().unwrap();
        let bin_dir = dir.path().join(".local/bin");
        let other_dir = dir.path().join("other");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(&other_dir).unwrap();
        let real_bin = other_dir.join("ting");
        fs::write(&real_bin, b"bin").unwrap();
        let link = bin_dir.join("ting");
        symlink(&real_bin, &link).unwrap();

        let r = receipt(&bin_dir, Some("flat"), "0.2.0");
        let err = verify_running_exe_matches_receipt(&link, &r)
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a regular file"), "{err}");

        // Even if current_exe() already resolved to `real_bin` (Linux behavior),
        // the symlink at `expected_path` is still rejected.
        let err = verify_running_exe_matches_receipt(&real_bin, &r)
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a regular file"), "{err}");
    }

    #[test]
    fn receipt_version_must_match_running_version() {
        let dir = TempDir::new().unwrap();
        let r = receipt(dir.path(), Some("flat"), "0.2.1");
        assert!(verify_receipt_version(&r, &ver("0.2.1")).is_ok());

        let err = verify_receipt_version(&r, &ver("0.2.0"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("0.2.1"), "{err}");
        assert!(err.contains("0.2.0"), "{err}");
        assert!(
            err.contains("Another process may have just updated"),
            "{err}"
        );
    }

    #[test]
    fn lock_rejects_second_concurrent_holder() {
        let dir = TempDir::new().unwrap();
        let receipt_path = dir.path().join("ting-receipt.json");
        let guard = acquire_update_lock(&receipt_path).unwrap();

        let err = acquire_update_lock(&receipt_path).unwrap_err().to_string();
        assert!(err.contains("already running"), "{err}");

        drop(guard);
        acquire_update_lock(&receipt_path).unwrap();
    }

    #[test]
    fn version_output_matching_is_exact() {
        let v = ver("0.2.1");
        assert!(version_output_matches("ting 0.2.1\n", &v));
        assert!(version_output_matches("ting 0.2.1 (abc1234)\n", &v));
        assert!(!version_output_matches("ting 0.2.10\n", &v));
        assert!(!version_output_matches("ting 0.2.0\n", &v));
        assert!(!version_output_matches("other 0.2.1\n", &v));
        assert!(!version_output_matches("", &v));
    }

    #[cfg(unix)]
    #[test]
    fn verify_installed_binary_checks_exit_and_exact_version() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let bin = dir.path().join("ting");
        let write_script = |body: &str| {
            fs::write(&bin, body).unwrap();
            let mut perms = fs::metadata(&bin).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&bin, perms).unwrap();
        };

        write_script("#!/bin/sh\necho 'ting 0.2.1'\n");
        verify_installed_binary(&bin, &ver("0.2.1")).unwrap();

        let err = verify_installed_binary(&bin, &ver("0.2.2"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("expected \"ting 0.2.2\""), "{err}");

        write_script("#!/bin/sh\necho 'broken' >&2\nexit 1\n");
        let err = verify_installed_binary(&bin, &ver("0.2.1"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("failed `--version`"), "{err}");
    }
}
