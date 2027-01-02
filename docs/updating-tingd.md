# Updating `tingd`

`tingd` is updated manually from a verified release archive, never in place
without a full backup. On startup, `tingd` can upgrade `registry.sqlite` and
live `tings/<id>.sqlite` schemas and run recovery before opening its listening
socket. Older `tingd` versions reject databases whose `PRAGMA user_version` is
newer than they support, so **rolling back the binary alone is not supported**.
Recovery always restores the old binary, configuration, and entire data
directory together into an empty folder.

> **Separate updaters:** Keep this runbook distinct from any automated daemon
> updater. If `tingd` is managed by another updater, use that updater's own
> upgrade and rollback procedure; or first disable the updater, wait for any
> current run to finish, and take over its binary path. Never swap files that
> an active updater manages.

*Tested scope:* This procedure was exercised on macOS ARM64 upgrading `v0.2.0`
to `v0.2.5` and rolling back, with `registry.sqlite` already at schema 13 and a
ting database migrating from schema 12 to 13. Earlier schema migrations exist in
`tingd` but were not exercised in that drill, nor were Linux hosts or specific
service managers.

Before upgrading a model-enabled server, check `ting automation runs` in each
ting. Let active missions finish where possible. Incompatible interpreter
checkpoints can fail permanently on resume. Keep the matching host configuration
and a full backup for recovery.

## Data directory layout

A complete backup must include the entire `--data-dir` tree, not just
`registry.sqlite`:

- `registry.sqlite` (and any `registry.sqlite-wal` / `registry.sqlite-shm` side
  files) — current schema **16** (upgrades schemas 10–15 on startup). The registry stores actor dismissals, actor slugs, command declarations and join-all preferences. Protect the private automation keys in this file.
- `tings/<id>.sqlite` (and any `-wal` / `-shm` side files) — current schema
  **19** (upgrades schemas 11–18 on startup/open). Schema 19 adds grouped processing,
  durable batches and per-resource message flags. Schema 18 adds file processors
  and records flag history, including assertions still present at upgrade.
  Flags discarded before the upgrade cannot be recovered.
  Schema 17 adds command and result metadata to messages. The schema 16 upgrade recovers creation
  times from the first commit for each live or deleted resource. For the root
  folder it uses the earliest recorded change or the stored update time if
  there is no change history.
- `tings/<id>/blobs/` — per-ting immutable content-addressed blobs for binary
  and large files.
- `actors/<id>.sqlite` (and any `-wal` / `-shm` side files) — current schema
  **4** (opened lazily per actor; startup does not necessarily visit every
  actor database).
- `server.lock` — advisory lock held while `tingd` owns the directory.

## 1. Download, verify, and unpack the target release

Pick one explicit release tag `vX.Y.Z` (avoid unpinned `latest`), verify its
build provenance attestation, and unpack it into a new versioned directory
without overwriting the running binary:

```sh
TAG=v0.2.5
TARGET=x86_64-unknown-linux-gnu   # or aarch64-unknown-linux-gnu / *-apple-darwin
ARCHIVE="tingd-${TARGET}.tar.xz"

mkdir -p "releases/${TAG}"
cd "releases/${TAG}"
gh release download "$TAG" -R sanity-labs/ting -p "$ARCHIVE" -p "${ARCHIVE}.sha256"

gh attestation verify "$ARCHIVE" -R sanity-labs/ting \
  --signer-workflow sanity-labs/ting/.github/workflows/release.yml \
  --source-ref "refs/tags/${TAG}" --deny-self-hosted-runners

sha256sum -c "${ARCHIVE}.sha256"   # macOS fallback: shasum -a 256 -c "${ARCHIVE}.sha256"
tar -xf "$ARCHIVE"
"./tingd-${TARGET}/tingd" --version
```

(`cargo-dist` `.sha256` files may end with a blank line, causing `sha256sum -c`
or `shasum -a 256 -c` to print a harmless formatting warning alongside `OK`.)

## 2. Confirm service paths, pause writers, and stop `tingd`

Before stopping anything, confirm from your service manager (systemd unit,
launchd plist, or supervisor config) the **exact** live `tingd` binary path
(`OLD_TINGD_BIN`), every service configuration and environment file
(`TING_ADMIN_TOKEN`, `--listen`, `--data-dir`, `--retention-days`, optional
`--models-file` or `TING_MODELS_FILE`, provider credential sources), and
the data directory. Resolve `DATA_DIR` up front and use only the resolved path
for the rest of the runbook:

```sh
DATA_DIR=$(cd "$DATA_DIR" && pwd -P)
```

1. **Disable any separate updater** (and wait for any in-flight run to finish)
   and **disable automatic service restarts** so nothing restarts or replaces
   `tingd` while you back up or roll back.
2. **Keep users and local writers out** by blocking or draining external
   traffic at the TLS reverse proxy **and** stopping any local clients or
   scripts on the same host that connect directly to `tingd`'s listen port.
3. **Stop `tingd`** with `SIGTERM` (or your service manager's stop command).
   `tingd` drains in-flight requests and running automations for up to **30 s**
   before exiting; that 30 s limit is the drain budget, not total maintenance
   downtime. Ensure your service manager's stop timeout is greater than 30 s.
4. **Confirm `tingd` has exited and released `server.lock`:**

```sh
# Confirm no tingd process is using $DATA_DIR
ps -ef | grep '[t]ingd'

# Confirm server.lock can be acquired non-blockingly (Linux: flock; portable: python3)
python3 -c '
import fcntl, sys
with open(sys.argv[1], "a+") as f:
    fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
print("server.lock is free")
' "$DATA_DIR/server.lock"
```

Do not copy the data directory while `tingd` is running or `server.lock` is
held.

## 3. Back up binary, configuration, and the whole data directory

Keep the backup directory private (`0700`) because `tingd` data and environment
files contain unencrypted messages, blobs, and secrets. Do **not** `chmod` the
backed-up configuration files; the `0700` backup directory already protects
them, and preserving original permissions and ownership ensures group-readable
files (such as `0640`) still work if restored.

Stop immediately if any `cp`, `cmp`, or inventory command prints an error or
exits non-zero.

```sh
: "${DATA_DIR:?}" "${OLD_TINGD_BIN:?}"
DATA_DIR=$(cd "$DATA_DIR" && pwd -P)

backup_config() {
  name="$1"
  src="$2"
  real=$(python3 -c 'import os, sys; print(os.path.realpath(sys.argv[1]))' "$src") || return 1
  test -f "$real" &&
  cp -p "$real" "$BACKUP_DIR/config/${name}" &&
  cmp -s "$real" "$BACKUP_DIR/config/${name}" &&
  printf '%s\n' "$src" > "$BACKUP_DIR/config/${name}.path" &&
  printf '%s\n' "$real" > "$BACKUP_DIR/config/${name}.real" &&
  if [ -L "$src" ]; then
    readlink "$src" > "$BACKUP_DIR/config/${name}.link"
  fi
}

BACKUP_DIR="/path/to/backups/tingd-$(date -u +%Y%m%dT%H%M%SZ)"
install -d -m 700 "$BACKUP_DIR" "$BACKUP_DIR/data" "$BACKUP_DIR/config" &&

# 1. Copy the contents of the data directory into a real directory
#    (preserves blobs and any -wal/-shm files; never copies a symlink as a symlink)
cp -a "$DATA_DIR/." "$BACKUP_DIR/data/" &&

# 2. Save the exact old binary (resolved regular file) and record its path/symlink
OLD_TINGD_REAL=$(python3 -c 'import os, sys; print(os.path.realpath(sys.argv[1]))' "$OLD_TINGD_BIN") &&
test -f "$OLD_TINGD_REAL" &&
cp -p "$OLD_TINGD_REAL" "$BACKUP_DIR/tingd" &&
cmp -s "$OLD_TINGD_REAL" "$BACKUP_DIR/tingd" &&
printf '%s\n' "$OLD_TINGD_BIN" > "$BACKUP_DIR/old-bin-path.txt" &&
printf '%s\n' "$OLD_TINGD_REAL" > "$BACKUP_DIR/old-bin-real.txt" &&
if [ -L "$OLD_TINGD_BIN" ]; then
  readlink "$OLD_TINGD_BIN" > "$BACKUP_DIR/old-bin-link-target.txt"
fi &&

# 3. Back up every service configuration file (unit/plist + environment file),
#    resolving any symlink to its real file and preserving mode/owner (adapt paths to your host)
backup_config tingd.service /etc/systemd/system/tingd.service &&
backup_config tingd.env /etc/tingd/tingd.env
```

Record and compare a full file inventory (including `tings/*/blobs/**` and any
`-wal`/`-shm` side files), keeping `$BACKUP_DIR/data` strictly unmodified after
the copy:

```sh
if command -v sha256sum >/dev/null 2>&1; then
  hash_file() { sha256sum "$1"; }
elif command -v shasum >/dev/null 2>&1; then
  hash_file() { shasum -a 256 "$1"; }
else
  echo "Neither sha256sum nor shasum found" >&2
  exit 1
fi

inventory() {
  (
    cd "$1" || exit 1
    list=$(mktemp) || exit 1
    trap 'rm -f "$list"' EXIT
    find . -type f ! -name 'server.lock' > "$list" || exit 1
    test -s "$list" || exit 1
    LC_ALL=C sort -o "$list" "$list" || exit 1
    while IFS= read -r f; do
      hash_file "$f" || exit 1
    done < "$list"
  )
}

check_inventories() {
  test -s "$1" && test -s "$2" &&
  grep -qE '^[0-9a-f]{64} [ *]\./registry\.sqlite$' "$1" &&
  grep -qE '^[0-9a-f]{64} [ *]\./registry\.sqlite$' "$2" &&
  diff -u "$1" "$2"
}

inventory "$DATA_DIR" > "$BACKUP_DIR/source.inventory" &&
inventory "$BACKUP_DIR/data" > "$BACKUP_DIR/backup.inventory" &&
check_inventories "$BACKUP_DIR/source.inventory" "$BACKUP_DIR/backup.inventory"
```

`check_inventories` must exit `0` with no `diff` output. Do not run `sqlite3`
directly on `$BACKUP_DIR/data`, because opening a WAL-mode database can
checkpoint side files and alter the backup inventory; run SQLite checks on the
disposable copy in Step 4 instead.

## 4. Verify the backup in isolation

Make a **second disposable copy** of `$BACKUP_DIR/data` and verify both every
SQLite file (including `actors/*.sqlite`, which startup alone will not open) and
a live loopback start of the **old** `tingd` binary with no external access.
Never test directly against `$BACKUP_DIR/data`. Stop if the copy fails.
Keep provider credentials and network access out of the verification copy.
Starting a restored copy can resume pending automations. Before a real
rollback, reconcile any external requests made since the backup.

```sh
VERIFY_DIR="$(mktemp -d)" &&
chmod 700 "$VERIFY_DIR" &&
install -d -m 700 "$VERIFY_DIR/data" &&
cp -a "$BACKUP_DIR/data/." "$VERIFY_DIR/data/"

# 1. Check SQLite integrity and schema versions across registry, tings, and actors
find "$VERIFY_DIR/data" -name '*.sqlite' | LC_ALL=C sort | while IFS= read -r db; do
  printf '%s  version=%s  check=%s\n' \
    "$db" \
    "$(sqlite3 "$db" 'PRAGMA user_version;')" \
    "$(sqlite3 "$db" 'PRAGMA integrity_check;')"
done

# 2. Start the old binary on loopback (uses the same TING_ADMIN_TOKEN)
env -u TING_MODELS_FILE "$BACKUP_DIR/tingd" --data-dir "$VERIFY_DIR/data" --listen 127.0.0.1:17744 &
verify_pid=$!

# Verify listing, reading, blobs, and actor feeds against http://127.0.0.1:17744
TING_URL=http://127.0.0.1:17744 ting list
# Also verify a known ting's messages, a blob download (ting cp), and an actor feed

kill -TERM "$verify_pid"
wait "$verify_pid" || true
rm -rf "$VERIFY_DIR"
```

Every database must report `check=ok`. Note that `ting` binds client identity
signing keys to `TING_URL`: if you verify existing actor identities rather than
a fresh verification identity, either listen on the original loopback port
(while live `tingd` is stopped and the reverse proxy is blocking traffic) or
verify messages/blobs with a fresh test identity on the disposable copy. Older
`tingd` releases (before graceful `SIGTERM` handling) exit with signal 15 on
`kill -TERM`, so `wait "$verify_pid" || true` is expected.

Do not proceed to the upgrade until the isolated backup check succeeds.

## 5. Start the new `tingd` and check go/no-go

Keep external user traffic blocked at the reverse proxy, local clients stopped,
automatic restarts paused, and any separate updater disabled. Note that `tingd`
starts automation recovery before opening its listening socket, so enabled
automations can run before you reach the go/no-go decision.

1. Point the service configuration (or `current` symlink) at the new versioned
   `tingd` binary, leaving both the old versioned binary and `$BACKUP_DIR/tingd`
   untouched.
2. Start `tingd` and inspect its startup output/logs for schema upgrade or
   recovery errors.
3. Run loopback verification checks against `tingd`:
   - `ting list` and `ting status`
   - Read existing messages (`ting messages --in <ting>`) and an actor feed
     (`ting feed`)
   - Download and verify an existing blob (`ting cp <ting>:/path/to/blob -`)
   - Confirm writes work (for example, post and read back a small check in a
     scratch/test ting)
4. **Go / No-Go decision:**
   - **Go:** If startup, reads, blobs, actor feeds, and writes all pass,
     restore reverse-proxy traffic, restart local clients, re-enable automatic
     service restarts, and **only after confirming live health** re-enable any
     separate updater.
   - **No-Go:** If anything fails or behaves unexpectedly, **leave traffic
     blocked, local clients stopped, and the updater disabled**, and perform
     Step 6 immediately.

## 6. Rollback: restore binary, config, and whole backup together

If the new `tingd` fails to start or fails post-upgrade checks:

1. **Confirm traffic is still blocked, local clients are stopped, and any
   separate updater is still disabled** (otherwise the updater may immediately
   reinstall the failed release).
2. **Stop the new `tingd`** with `SIGTERM` and confirm it exited and released
   `server.lock` (as in Step 2).
3. **If running in a new shell**, set `DATA_DIR` and `BACKUP_DIR` and redefine
   `hash_file`, `inventory`, and `check_inventories` from Step 3 before running
   the commands below.
4. **Move the failed data directory aside and restore into a fresh empty
   directory.** Do not unpack or copy over a dirty upgraded directory, because
   leftover `-wal`, `-shm`, or newly created files can corrupt recovery. (If
   `$DATA_DIR` is itself a mount point, `mv "$DATA_DIR"` will fail; use a
   different swap such as moving its contents aside into a sibling folder on
   the same mount or pointing `--data-dir` at a fresh empty subdirectory.)

```sh
: "${DATA_DIR:?}" "${BACKUP_DIR:?}"
DATA_DIR=$(cd "$DATA_DIR" && pwd -P)

mv "$DATA_DIR" "${DATA_DIR}.failed-$(date -u +%Y%m%dT%H%M%SZ)" &&
install -d -m 700 "$DATA_DIR" &&
cp -a "$BACKUP_DIR/data/." "$DATA_DIR/" &&
inventory "$DATA_DIR" > "$BACKUP_DIR/restored.inventory" &&
check_inventories "$BACKUP_DIR/backup.inventory" "$BACKUP_DIR/restored.inventory"
```

5. **Restore the old binary pointer and every service configuration file
   together.** Never copy `$BACKUP_DIR/tingd` over a symlink (that overwrites
   the *new* release's binary through the link). If the old-binary check prints
   `STOP`, do **not** continue — install `$BACKUP_DIR/tingd` at a fresh
   versioned path and point the service configuration (or symlink) there:

```sh
restore_config() {
  name="$1"
  src=$(cat "$BACKUP_DIR/config/${name}.path") || return 1
  real=$(cat "$BACKUP_DIR/config/${name}.real") || return 1
  test -f "$BACKUP_DIR/config/${name}" && test ! -L "$real" &&
  cp -p "$BACKUP_DIR/config/${name}" "$real" &&
  cmp -s "$BACKUP_DIR/config/${name}" "$real" &&
  if [ -f "$BACKUP_DIR/config/${name}.link" ]; then
    ln -sfn "$(cat "$BACKUP_DIR/config/${name}.link")" "$src" &&
    cmp -s "$BACKUP_DIR/config/${name}" "$src"
  fi
}

OLD_TINGD_BIN=$(cat "$BACKUP_DIR/old-bin-path.txt") &&
OLD_TINGD_REAL=$(cat "$BACKUP_DIR/old-bin-real.txt") &&

# 1. Verify the original versioned binary is still intact and unchanged
if ! (test -f "$OLD_TINGD_REAL" && test ! -L "$OLD_TINGD_REAL" && cmp -s "$BACKUP_DIR/tingd" "$OLD_TINGD_REAL"); then
  echo "STOP: old binary is missing or changed; install $BACKUP_DIR/tingd at a fresh versioned path instead of continuing" >&2
  false
fi &&

# 2. If the service uses a current-style symlink (binary or parent dir), restore the symlink itself
if [ -f "$BACKUP_DIR/old-bin-link-target.txt" ]; then
  ln -sfn "$(cat "$BACKUP_DIR/old-bin-link-target.txt")" "$OLD_TINGD_BIN"
fi &&
# (If a parent directory such as /opt/tingd/current is the symlink, record its
#  target in Step 3 with `readlink` and restore it with `ln -sfn` here.)

# 3. Restore every backed-up service configuration file (real file + any symlink)
#    keeping mode and owner, then reload your service manager
restore_config tingd.service &&
restore_config tingd.env
```

6. **Start the old `tingd`** and verify `ting list`, reads, blobs, and actor
   feeds on loopback before restoring reverse-proxy traffic, local clients, and
   automatic restarts.
7. **Keep any separate updater disabled** until the failed release is replaced
   or pinned out.

**Recovery tradeoffs:** Any writes committed after the Step 3 backup are lost
when restoring the backup. If automations ran during the failed upgrade window
(including before the listener opened) and caused side effects in external
systems, reconcile those effects manually.

## Moving to grouped processing in schema 19

Drain active runs before stopping the old daemon. Back up the complete data directory. Each ting upgrades in a transaction. A failure rolls back that ting. Resolve the reported issue and start again. For rollback use the complete backup with the old binary.

All existing automation approvals close at upgrade. Source, IAMs, evidence, flags, workflow state and run IDs remain. Pending or in-flight runs become interrupted and cannot resume old checkpoints. Check `ting automation list`, `status`, `show NAME` (including `upgrade_review` for previous timer positions) and the affected run receipts. Fix invalid declarations. Replace `concurrency="folder"` with `group_by="folder"`. Separate handlers no longer lock each other. Consolidate writers that need serialization.

Reauthorize each reviewed script with `ting automation enable NAME --allow ...`. Schedules restart from enable time and subscriptions handle new events. Processors rebuild coverage from flags. Previously failed and interrupted inputs remain held. Inspect earlier effects before `ting automation reconcile NAME --group KEY --apply`. See the [processing guide](../design/automation/processing.md).
