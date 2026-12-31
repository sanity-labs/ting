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

pub(crate) const APP_NAME: &str = "ting";
const RELEASES_OWNER: &str = "sanity-labs";
const RELEASES_REPO: &str = "ting";

pub(crate) struct UpdatableCopy {
    pub(crate) expected_path: PathBuf,
    pub(crate) current_version: Version,
}
const RECEIPT_PROVIDER: &str = "cargo-dist";
const LOCK_FILENAME: &str = ".ting-self-update.lock";
const VERIFY_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Deserialize)]
struct ReceiptSource {
    release_type: String,
    owner: String,
    name: String,
    app_name: String,
}

#[derive(Debug, Clone, Deserialize)]
struct ReceiptProvider {
    source: String,
    version: String,
}

#[derive(Debug, Clone, Deserialize)]
struct Receipt {
    install_prefix: PathBuf,
    #[serde(default)]
    install_layout: Option<String>,
    #[serde(default)]
    binaries: Vec<String>,
    source: ReceiptSource,
    provider: ReceiptProvider,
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

fn not_installed(exe: &Path, reason: impl Display) -> anyhow::Error {
    anyhow::anyhow!(
        "this {APP_NAME} ({}) is not managed by the release installer for {RELEASES_OWNER}/{RELEASES_REPO}, so `{APP_NAME} self-update` will not modify it ({reason}).\n\
         Update it with whatever installed it. If you want to switch to the release installer, remove or disable that copy first and follow the install instructions in README.md.",
        exe.display()
    )
}

fn lab_ting_error(exe: &Path) -> anyhow::Error {
    anyhow::anyhow!(
        "this {APP_NAME} ({}) is managed by lab-ting, so `{APP_NAME} self-update` will not modify it.\n\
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

/// Refuse environment variables that suppress receipt updates in dist's shell
/// installer, which would leave the next `ting self-update` broken.
fn check_update_env_vars() -> Result<()> {
    if env::var_os("TING_DISABLE_UPDATE").is_some_and(|v| v == "1") {
        bail!(
            "refusing to run `{APP_NAME} self-update` with TING_DISABLE_UPDATE=1 because it prevents the installer from updating the install receipt; unset it and try again"
        );
    }
    if env::var_os("TING_UNMANAGED_INSTALL").is_some_and(|v| !v.is_empty()) {
        bail!(
            "refusing to run `{APP_NAME} self-update` with TING_UNMANAGED_INSTALL set because it prevents the installer from updating the install receipt; unset it and try again"
        );
    }
    Ok(())
}

fn effective_cargo_home() -> Option<PathBuf> {
    if let Some(cargo_home) = env::var_os("CARGO_HOME").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(cargo_home));
    }
    #[cfg(not(windows))]
    if let Some(home) = env::var_os("HOME").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(home).join(".cargo"));
    }
    #[cfg(windows)]
    if let Some(home) = env::var_os("USERPROFILE").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(home).join(".cargo"));
    }
    None
}

fn dirs_match(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if let (Ok(ca), Ok(cb)) = (fs::canonicalize(a), fs::canonicalize(b)) {
        return ca == cb;
    }
    false
}

/// Locate the single install receipt path where dist's shell installer writes
/// (`$XDG_CONFIG_HOME/ting/ting-receipt.json` when `XDG_CONFIG_HOME` is set,
/// otherwise `$HOME/.config/ting/ting-receipt.json` on Unix or
/// `%LOCALAPPDATA%\ting\ting-receipt.json` on Windows). Never falls back from
/// a missing `XDG_CONFIG_HOME` receipt to `$HOME/.config` because dist would
/// write the new receipt under `XDG_CONFIG_HOME` and leave the old one stale.
fn locate_receipt(exe: &Path) -> Result<PathBuf> {
    for var in ["AXOUPDATER_CONFIG_WORKING_DIR", "AXOUPDATER_CONFIG_PATH"] {
        if env::var_os(var).is_some() {
            bail!(
                "refusing to run `{APP_NAME} self-update` with {var} set; unset it so the standard install receipt is used"
            );
        }
    }

    let filename = format!("{APP_NAME}-receipt.json");

    #[cfg(windows)]
    let receipt_path = {
        let local = env::var_os("LOCALAPPDATA")
            .filter(|s| !s.is_empty())
            .ok_or_else(|| not_installed(exe, "LOCALAPPDATA is not set"))?;
        PathBuf::from(local).join(APP_NAME).join(&filename)
    };

    #[cfg(not(windows))]
    let receipt_path = {
        if let Some(xdg) = env::var_os("XDG_CONFIG_HOME") {
            if xdg.is_empty() {
                bail!(
                    "refusing to run `{APP_NAME} self-update` with an empty XDG_CONFIG_HOME; unset it or set an absolute path"
                );
            }
            let xdg_path = PathBuf::from(&xdg);
            if !xdg_path.is_absolute() {
                bail!(
                    "refusing to run `{APP_NAME} self-update` with a relative XDG_CONFIG_HOME ({})",
                    xdg_path.display()
                );
            }
            let candidate = xdg_path.join(APP_NAME).join(&filename);
            if !candidate.exists() {
                let home_receipt = env::var_os("HOME").filter(|s| !s.is_empty()).map(|h| {
                    PathBuf::from(h)
                        .join(".config")
                        .join(APP_NAME)
                        .join(&filename)
                });
                if let Some(hr) = home_receipt.filter(|p| p.exists()) {
                    bail!(
                        "no install receipt at {} (XDG_CONFIG_HOME is set), although a receipt exists at {}.\n\
                         Unset XDG_CONFIG_HOME or point it at the config directory that owns this installation so the installer updates the same receipt.",
                        candidate.display(),
                        hr.display()
                    );
                }
                return Err(not_installed(
                    exe,
                    format!("no install receipt found at {}", candidate.display()),
                ));
            }
            candidate
        } else {
            let home = env::var_os("HOME")
                .filter(|s| !s.is_empty())
                .ok_or_else(|| not_installed(exe, "HOME is not set"))?;
            PathBuf::from(home)
                .join(".config")
                .join(APP_NAME)
                .join(&filename)
        }
    };

    if receipt_path.exists() {
        Ok(receipt_path)
    } else {
        Err(not_installed(
            exe,
            format!("no install receipt found at {}", receipt_path.display()),
        ))
    }
}

fn read_receipt(path: &Path, exe: &Path) -> Result<Receipt> {
    let text = fs::read_to_string(path)
        .map_err(|e| not_installed(exe, format!("cannot read install receipt: {e}")))?;
    serde_json::from_str(&text)
        .map_err(|e| not_installed(exe, format!("invalid install receipt: {e}")))
}

fn validate_receipt_ownership(receipt: &Receipt, exe: &Path) -> Result<()> {
    if receipt.source.release_type != "github"
        || receipt.source.owner != RELEASES_OWNER
        || receipt.source.name != RELEASES_REPO
        || receipt.source.app_name != APP_NAME
    {
        return Err(not_installed(
            exe,
            format!(
                "install receipt belongs to {}:{}/{}:{}, not github:{RELEASES_OWNER}/{RELEASES_REPO}:{APP_NAME}",
                receipt.source.release_type,
                receipt.source.owner,
                receipt.source.name,
                receipt.source.app_name
            ),
        ));
    }
    if receipt.provider.source != RECEIPT_PROVIDER {
        return Err(not_installed(
            exe,
            format!(
                "install receipt provider is {:?}, expected {RECEIPT_PROVIDER:?}",
                receipt.provider.source
            ),
        ));
    }
    Version::parse(&receipt.provider.version).map_err(|e| {
        not_installed(
            exe,
            format!(
                "invalid provider version {:?} in install receipt: {e}",
                receipt.provider.version
            ),
        )
    })?;
    let bin = binary_name();
    if !receipt.binaries.iter().any(|b| b == &bin) {
        return Err(not_installed(
            exe,
            format!("install receipt does not list {bin}"),
        ));
    }
    Ok(())
}

/// Compute the exact binary path described by a dist install receipt without
/// dereferencing a symlink on the binary filename itself.
///
/// Only accepts the `flat` layout that Ting ships, with an absolute
/// `install_prefix` that does not collide with effective Cargo home (where
/// dist's shell installer silently switches from `<prefix>/ting` to
/// `<prefix>/bin/ting`).
fn expected_binary_path_with_cargo_home(
    receipt: &Receipt,
    exe: &Path,
    cargo_home: Option<&Path>,
) -> Result<PathBuf> {
    validate_receipt_ownership(receipt, exe)?;

    match receipt.install_layout.as_deref() {
        Some("flat") => {}
        other => {
            return Err(not_installed(
                exe,
                format!(
                    "unsupported install layout {} (only \"flat\" receipts are supported)",
                    other.unwrap_or("<missing>")
                ),
            ));
        }
    }

    if !receipt.install_prefix.is_absolute() {
        return Err(not_installed(
            exe,
            format!(
                "install_prefix {} in receipt is not an absolute path",
                receipt.install_prefix.display()
            ),
        ));
    }

    if let Some(ch) = cargo_home
        && dirs_match(&receipt.install_prefix, ch)
    {
        return Err(not_installed(
            exe,
            format!(
                "install_prefix {} matches CARGO_HOME ({}), which causes dist's installer to write into a bin/ subdirectory instead of this path",
                receipt.install_prefix.display(),
                ch.display()
            ),
        ));
    }

    let canonical_dir = fs::canonicalize(&receipt.install_prefix).map_err(|_| {
        not_installed(
            exe,
            format!(
                "install directory {} from receipt does not exist",
                receipt.install_prefix.display()
            ),
        )
    })?;
    Ok(canonical_dir.join(binary_name()))
}

fn expected_binary_path(receipt: &Receipt, exe: &Path) -> Result<PathBuf> {
    let cargo_home = effective_cargo_home();
    expected_binary_path_with_cargo_home(receipt, exe, cargo_home.as_deref())
}

/// Verify that `raw_exe` is a regular file at the exact path described by
/// `receipt`, never a symlink, a lab-ting copy, a source build, or a renamed
/// sibling in the same directory.
fn verify_running_exe_matches_receipt_with_cargo_home(
    raw_exe: &Path,
    receipt: &Receipt,
    cargo_home: Option<&Path>,
) -> Result<PathBuf> {
    check_not_lab_ting(raw_exe)?;

    let raw_meta = fs::symlink_metadata(raw_exe)
        .with_context(|| format!("cannot inspect running executable {}", raw_exe.display()))?;
    if !raw_meta.file_type().is_file() {
        return Err(not_installed(
            raw_exe,
            "the running executable is not a regular file",
        ));
    }

    let expected_path = expected_binary_path_with_cargo_home(receipt, raw_exe, cargo_home)?;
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

    // Confirm both path lookups resolve to the same on-disk inode (compares
    // current path metadata, not the already-loaded process image).
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (raw_meta.dev(), raw_meta.ino()) != (expected_meta.dev(), expected_meta.ino()) {
            return Err(not_installed(
                raw_exe,
                "running executable path does not match the file on disk at the receipt path",
            ));
        }
    }

    Ok(expected_path)
}

fn verify_running_exe_matches_receipt(raw_exe: &Path, receipt: &Receipt) -> Result<PathBuf> {
    let cargo_home = effective_cargo_home();
    verify_running_exe_matches_receipt_with_cargo_home(raw_exe, receipt, cargo_home.as_deref())
}

fn verify_receipt_version(
    receipt: &Receipt,
    receipt_path: &Path,
    expected_path: &Path,
    running_version: &Version,
) -> Result<()> {
    let receipt_version = Version::parse(&receipt.version)
        .with_context(|| format!("invalid version {:?} in install receipt", receipt.version))?;
    if receipt_version != *running_version {
        bail!(
            "install receipt at {} records version {receipt_version}, but this running {APP_NAME} is {running_version}.\n\
             Another process may have updated this copy—check `{APP_NAME} --version` and retry.\n\
             If this copy is managed by the release installer and its receipt is out of sync, reinstall it after confirming no other tool manages {}.",
            receipt_path.display(),
            expected_path.display()
        );
    }
    Ok(())
}

/// Acquire a non-blocking exclusive OS lock on a stable sidecar file beside
/// the canonical target executable so concurrent updates (even across different
/// `XDG_CONFIG_HOME` values) serialize on the binary they modify.
///
/// The lock file is intentionally left in place; closing the returned `File`
/// releases the OS lock via ordinary RAII.
/// An exclusively locked file that unlocks explicitly on drop. Closing alone is
/// not enough: a child process being spawned on another thread can briefly hold
/// an inherited copy of the descriptor, which would keep the lock alive.
#[derive(Debug)]
pub(crate) struct FileLock(File);

impl FileLock {
    pub(crate) fn try_acquire(file: File) -> Result<Self, TryLockError> {
        file.try_lock()?;
        Ok(Self(file))
    }

    pub(crate) fn file(&mut self) -> &mut File {
        &mut self.0
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn acquire_update_lock(expected_path: &Path) -> Result<FileLock> {
    let lock_dir = expected_path
        .parent()
        .context("install target has no parent directory")?;
    let lock_path = lock_dir.join(LOCK_FILENAME);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("cannot open update lock {}", lock_path.display()))?;
    match FileLock::try_acquire(file) {
        Ok(lock) => Ok(lock),
        Err(TryLockError::WouldBlock) => {
            bail!(
                "another `{APP_NAME} self-update` is already running for {}; try again once it finishes",
                expected_path.display()
            )
        }
        Err(TryLockError::Error(err)) => {
            Err(err).with_context(|| format!("cannot lock {}", lock_path.display()))
        }
    }
}

/// Verify that `axoupdater`'s actual `install_prefix_root()` (passed to dist's
/// shell installer as `TING_INSTALL_DIR`) still resolves to `expected_path`
/// without any legacy `/bin` strip rewrite or Cargo home collision.
fn verify_updater_destination(
    updater: &AxoUpdater,
    raw_exe: &Path,
    expected_path: &Path,
) -> Result<()> {
    let prefix_root = updater
        .install_prefix_root()
        .map_err(|error| update_failed(&error))?;
    let prefix_path = Path::new(prefix_root.as_str());
    if !prefix_path.is_absolute() {
        return Err(not_installed(
            raw_exe,
            format!(
                "updater install prefix {} is not an absolute path",
                prefix_path.display()
            ),
        ));
    }
    if let Some(ch) = effective_cargo_home()
        && dirs_match(prefix_path, &ch)
    {
        return Err(not_installed(
            raw_exe,
            format!(
                "updater install prefix {} matches CARGO_HOME ({}), which would write to a bin/ subdirectory",
                prefix_path.display(),
                ch.display()
            ),
        ));
    }
    let canon_prefix = fs::canonicalize(prefix_path).map_err(|_| {
        not_installed(
            raw_exe,
            format!(
                "updater install prefix {} does not exist",
                prefix_path.display()
            ),
        )
    })?;
    let actual_dest = canon_prefix.join(binary_name());
    if actual_dest != expected_path {
        return Err(not_installed(
            raw_exe,
            format!(
                "updater destination {} does not match validated executable {}",
                actual_dest.display(),
                expected_path.display()
            ),
        ));
    }
    Ok(())
}

fn version_output_matches(stdout: &str, expected: &Version) -> bool {
    stdout.trim() == format!("{APP_NAME} {expected}")
}

/// Confirm the installed file is still a regular file, executes `--version`,
/// and reports the exact expected new version.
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

/// Re-read the active install receipt after the installer finishes and confirm
/// it still owns `expected_path` and records `expected_version`.
fn verify_post_update_receipt(
    receipt_path: &Path,
    expected_path: &Path,
    expected_version: &Version,
) -> Result<()> {
    let text = fs::read_to_string(receipt_path).with_context(|| {
        format!(
            "updated install receipt missing or unreadable at {}",
            receipt_path.display()
        )
    })?;
    let updated: Receipt = serde_json::from_str(&text).with_context(|| {
        format!(
            "updated install receipt at {} is invalid JSON",
            receipt_path.display()
        )
    })?;
    let updated_dest = expected_binary_path(&updated, expected_path)?;
    if updated_dest != expected_path {
        bail!(
            "updated install receipt at {} points to {}, expected {}",
            receipt_path.display(),
            updated_dest.display(),
            expected_path.display()
        );
    }
    let receipt_version = Version::parse(&updated.version).with_context(|| {
        format!(
            "invalid version {:?} in updated install receipt {}",
            updated.version,
            receipt_path.display()
        )
    })?;
    if receipt_version != *expected_version {
        bail!(
            "updated install receipt at {} still records version {receipt_version}, expected {expected_version}",
            receipt_path.display()
        );
    }
    Ok(())
}

fn post_update_error(
    expected_path: &Path,
    receipt_path: &Path,
    err: anyhow::Error,
) -> anyhow::Error {
    anyhow::anyhow!(
        "self-update verification failed: {err}\n\
         The file at {} or receipt at {} may have been partially updated.\n\
         Inspect `{APP_NAME} --version` and {}; if this copy is managed by the release installer, re-run the release installer after confirming no other tool manages {}.",
        expected_path.display(),
        receipt_path.display(),
        receipt_path.display(),
        expected_path.display()
    )
}

fn update_failed(error: &AxoupdateError) -> anyhow::Error {
    anyhow::anyhow!("self-update failed: {error}")
}

fn load_and_verify_updater(raw_exe: &Path, expected_path: &Path) -> Result<AxoUpdater> {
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
    verify_updater_destination(&updater, raw_exe, expected_path)?;
    Ok(updater)
}

/// Verify every local precondition required for `ting self-update` to update
/// the running executable, without touching the network or disk.
pub(crate) fn validate_updatable_copy() -> Result<UpdatableCopy> {
    let raw_exe = env::current_exe().context("cannot determine current executable path")?;
    check_not_lab_ting(&raw_exe)?;
    check_update_env_vars()?;

    let current =
        Version::parse(env!("CARGO_PKG_VERSION")).context("invalid built-in package version")?;
    let receipt_path = locate_receipt(&raw_exe)?;
    let receipt = read_receipt(&receipt_path, &raw_exe)?;
    let expected_path = verify_running_exe_matches_receipt(&raw_exe, &receipt)?;
    verify_receipt_version(&receipt, &receipt_path, &expected_path, &current)?;
    let _updater = load_and_verify_updater(&raw_exe, &expected_path)?;

    Ok(UpdatableCopy {
        expected_path,
        current_version: current,
    })
}

/// Entry point for `ting self-update [--check]`.
pub fn run(check: bool) -> Result<()> {
    // Ensure rustls has a deterministic CryptoProvider before reqwest/axoupdater
    // initializes TLS (consistent with client/src/tui/net.rs).
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();

    let raw_exe = env::current_exe().context("cannot determine current executable path")?;
    check_not_lab_ting(&raw_exe)?;
    if !check {
        check_update_env_vars()?;
    }

    let current =
        Version::parse(env!("CARGO_PKG_VERSION")).context("invalid built-in package version")?;

    let receipt_path = locate_receipt(&raw_exe)?;
    let initial_receipt = read_receipt(&receipt_path, &raw_exe)?;
    let expected_path = verify_running_exe_matches_receipt(&raw_exe, &initial_receipt)?;

    // Acquire the target-binary lock only for mutating updates; `--check` is read-only.
    let _lock = if check {
        None
    } else {
        Some(acquire_update_lock(&expected_path)?)
    };

    // Re-read and re-validate the receipt under the lock for updates so a
    // concurrent update or out-of-band replacement is detected before touching
    // anything.
    let (receipt, expected_path) = if check {
        (initial_receipt, expected_path)
    } else {
        let receipt = read_receipt(&receipt_path, &raw_exe)?;
        let expected_under_lock = verify_running_exe_matches_receipt(&raw_exe, &receipt)?;
        if expected_under_lock != expected_path {
            bail!(
                "install receipt target changed from {} to {} while acquiring lock; retry `{APP_NAME} self-update`",
                expected_path.display(),
                expected_under_lock.display()
            );
        }
        (receipt, expected_under_lock)
    };
    verify_receipt_version(&receipt, &receipt_path, &expected_path, &current)?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to start async runtime for self-update")?;

    runtime.block_on(execute(
        check,
        &current,
        &raw_exe,
        &expected_path,
        &receipt_path,
    ))
}

async fn execute(
    check: bool,
    current: &Version,
    raw_exe: &Path,
    expected_path: &Path,
    receipt_path: &Path,
) -> Result<()> {
    let mut updater = load_and_verify_updater(raw_exe, expected_path)?;

    // Always fetch releases from sanity-labs/ting and compare against the
    // running binary's compiled version.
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
                return Err(post_update_error(
                    expected_path,
                    receipt_path,
                    anyhow::anyhow!(
                        "installer reported unexpected version {} (expected {latest})",
                        result.new_version
                    ),
                ));
            }
            verify_installed_binary(expected_path, &result.new_version)
                .map_err(|err| post_update_error(expected_path, receipt_path, err))?;
            verify_post_update_receipt(receipt_path, expected_path, &result.new_version)
                .map_err(|err| post_update_error(expected_path, receipt_path, err))?;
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
            source: ReceiptSource {
                release_type: "github".to_owned(),
                owner: RELEASES_OWNER.to_owned(),
                name: RELEASES_REPO.to_owned(),
                app_name: APP_NAME.to_owned(),
            },
            provider: ReceiptProvider {
                source: RECEIPT_PROVIDER.to_owned(),
                version: "0.34.0".to_owned(),
            },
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
    fn accepts_flat_receipt_and_rejects_other_layouts_relative_and_cargo_home() {
        let dir = TempDir::new().unwrap();
        let flat_dir = dir.path().join("flat");
        fs::create_dir_all(&flat_dir).unwrap();
        let flat_bin = flat_dir.join(binary_name());
        fs::write(&flat_bin, b"bin").unwrap();

        let unrelated_cargo = dir.path().join(".cargo");
        let r = receipt(&flat_dir, Some("flat"), "0.2.0");
        let resolved = verify_running_exe_matches_receipt_with_cargo_home(
            &flat_bin,
            &r,
            Some(&unrelated_cargo),
        )
        .unwrap();
        assert_eq!(
            resolved,
            fs::canonicalize(&flat_dir).unwrap().join(binary_name())
        );

        // Flat receipt whose prefix equals CARGO_HOME must be refused (dist would write into bin/).
        let err =
            verify_running_exe_matches_receipt_with_cargo_home(&flat_bin, &r, Some(&flat_dir))
                .unwrap_err()
                .to_string();
        assert!(err.contains("CARGO_HOME"), "{err}");

        // Non-flat layouts (cargo-home, hierarchical, missing) are rejected.
        let hier_root = dir.path().join("hier");
        let hier_bin_dir = hier_root.join("bin");
        fs::create_dir_all(&hier_bin_dir).unwrap();
        let hier_bin = hier_bin_dir.join(binary_name());
        fs::write(&hier_bin, b"bin").unwrap();
        for bad_layout in [Some("cargo-home"), Some("hierarchical"), None] {
            let bad = receipt(&hier_root, bad_layout, "0.2.0");
            let err = verify_running_exe_matches_receipt_with_cargo_home(
                &hier_bin,
                &bad,
                Some(&unrelated_cargo),
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains("unsupported install layout"), "{err}");
        }

        // Relative install_prefix is rejected.
        let rel = receipt(Path::new(".local/bin"), Some("flat"), "0.2.0");
        let err = verify_running_exe_matches_receipt_with_cargo_home(
            &flat_bin,
            &rel,
            Some(&unrelated_cargo),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("not an absolute path"), "{err}");
    }

    #[test]
    fn refuses_foreign_source_or_provider_receipt() {
        let dir = TempDir::new().unwrap();
        let bin_dir = dir.path().join(".local/bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let exe = bin_dir.join(binary_name());
        fs::write(&exe, b"bin").unwrap();

        let mut wrong_owner = receipt(&bin_dir, Some("flat"), "0.2.0");
        wrong_owner.source.owner = "other".to_owned();
        let err = expected_binary_path_with_cargo_home(&wrong_owner, &exe, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("other"), "{err}");

        let mut wrong_repo = receipt(&bin_dir, Some("flat"), "0.2.0");
        wrong_repo.source.name = "other-ting".to_owned();
        let err = expected_binary_path_with_cargo_home(&wrong_repo, &exe, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("other-ting"), "{err}");

        let mut wrong_app = receipt(&bin_dir, Some("flat"), "0.2.0");
        wrong_app.source.app_name = "not-ting".to_owned();
        let err = expected_binary_path_with_cargo_home(&wrong_app, &exe, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("not-ting"), "{err}");

        let mut wrong_provider = receipt(&bin_dir, Some("flat"), "0.2.0");
        wrong_provider.provider.source = "homebrew".to_owned();
        let err = expected_binary_path_with_cargo_home(&wrong_provider, &exe, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("homebrew"), "{err}");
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

        let err = verify_running_exe_matches_receipt_with_cargo_home(&sibling, &r, None)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("not managed by the release installer"),
            "{err}"
        );

        let err = verify_running_exe_matches_receipt_with_cargo_home(&source_bin, &r, None)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("not managed by the release installer"),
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
        let err = verify_running_exe_matches_receipt_with_cargo_home(&link, &r, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a regular file"), "{err}");

        // Even if current_exe() already resolved to `real_bin` (Linux behavior),
        // the symlink at `expected_path` is still rejected.
        let err = verify_running_exe_matches_receipt_with_cargo_home(&real_bin, &r, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a regular file"), "{err}");
    }

    #[test]
    fn receipt_version_must_match_running_version() {
        let dir = TempDir::new().unwrap();
        let r = receipt(dir.path(), Some("flat"), "0.2.1");
        let receipt_path = dir.path().join("ting-receipt.json");
        let expected_path = dir.path().join(binary_name());
        assert!(verify_receipt_version(&r, &receipt_path, &expected_path, &ver("0.2.1")).is_ok());

        let err = verify_receipt_version(&r, &receipt_path, &expected_path, &ver("0.2.0"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("0.2.1"), "{err}");
        assert!(err.contains("0.2.0"), "{err}");
        assert!(err.contains("Another process may have updated"), "{err}");
    }

    #[test]
    fn lock_beside_target_rejects_second_concurrent_holder() {
        let dir = TempDir::new().unwrap();
        let target_exe = dir.path().join(binary_name());
        let guard = acquire_update_lock(&target_exe).unwrap();

        let err = acquire_update_lock(&target_exe).unwrap_err().to_string();
        assert!(err.contains("already running"), "{err}");
        assert!(dir.path().join(LOCK_FILENAME).exists());

        drop(guard);
        acquire_update_lock(&target_exe).unwrap();
    }

    #[test]
    fn version_output_matching_is_exact() {
        let v = ver("0.2.1");
        assert!(version_output_matches("ting 0.2.1\n", &v));
        assert!(version_output_matches("ting 0.2.1\r\n", &v));
        assert!(!version_output_matches("ting 0.2.1 (abc1234)\n", &v));
        assert!(!version_output_matches("ting 0.2.1\nextra\n", &v));
        assert!(!version_output_matches("ting 0.2.10\n", &v));
        assert!(!version_output_matches("ting 0.2.0\n", &v));
        assert!(!version_output_matches("other 0.2.1\n", &v));
        assert!(!version_output_matches("", &v));
    }

    #[cfg(unix)]
    #[test]
    fn verify_installed_binary_checks_exit_and_exact_version() {
        let dir = TempDir::new().unwrap();
        let bin = dir.path().join("ting");
        let write_script = |body: &str| {
            // Written by a child process: a process spawned by a parallel test
            // could inherit our descriptor open for writing, and running the
            // script would then fail with ETXTBSY on Linux.
            let status = std::process::Command::new("/bin/sh")
                .args([
                    "-c",
                    r#"printf %s "$1" > "$2" && chmod 755 "$2""#,
                    "sh",
                    body,
                ])
                .arg(&bin)
                .status()
                .unwrap();
            assert!(status.success());
        };

        write_script("#!/bin/sh\necho 'ting 0.2.1'\n");
        verify_installed_binary(&bin, &ver("0.2.1")).unwrap();

        write_script("#!/bin/sh\necho 'ting 0.2.1 extra'\n");
        let err = verify_installed_binary(&bin, &ver("0.2.1"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("expected \"ting 0.2.1\""), "{err}");

        write_script("#!/bin/sh\necho 'ting 0.2.1'\necho 'more'\n");
        let err = verify_installed_binary(&bin, &ver("0.2.1"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("expected \"ting 0.2.1\""), "{err}");

        write_script("#!/bin/sh\necho 'broken' >&2\nexit 1\n");
        let err = verify_installed_binary(&bin, &ver("0.2.1"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("failed `--version`"), "{err}");
    }
}
