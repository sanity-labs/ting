"""Race the proposed Ting session upsert with independent SQLite connections."""

import sqlite3
import tempfile
import threading
import uuid
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

schema = """CREATE TABLE sessions (
    id            TEXT PRIMARY KEY,
    workspace_id  TEXT NOT NULL,
    principal_id  TEXT NOT NULL,
    harness       TEXT NOT NULL,
    external_id   TEXT NOT NULL,
    last_seen_ms  INTEGER NOT NULL,
    UNIQUE (workspace_id, principal_id, harness, external_id)
) STRICT;"""
upsert = """INSERT INTO sessions
    (id, workspace_id, principal_id, harness, external_id, last_seen_ms)
VALUES
    (:candidate, :workspace, :principal, :harness, :external, :now)
ON CONFLICT (workspace_id, principal_id, harness, external_id)
DO UPDATE SET last_seen_ms = max(sessions.last_seen_ms, excluded.last_seen_ms)
RETURNING id;"""


def resolve(i, workspace="w", principal="a", harness="codex", external="thread-X", sync=False):
    db = sqlite3.connect(path, timeout=5)
    try:
        if sync:
            barrier.wait(timeout=5)
        with db:
            return db.execute(
                upsert,
                {
                    "candidate": str(uuid.uuid4()),
                    "workspace": workspace,
                    "principal": principal,
                    "harness": harness,
                    "external": external,
                    "now": i,
                },
            ).fetchone()[0]
    finally:
        db.close()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="ting-db-") as root:
        path = Path(root) / "sessions.db"
        db = sqlite3.connect(path)
        db.execute("PRAGMA journal_mode=WAL")
        db.execute(schema)
        barrier = threading.Barrier(16)
        with ThreadPoolExecutor(max_workers=16) as pool:
            ids = set(pool.map(lambda i: resolve(i, sync=True), range(16)))
        assert len(ids) == 1 and resolve(4) in ids
        assert db.execute("select last_seen_ms from sessions").fetchall() == [(15,)]
        ids.update(
            [
                resolve(1, workspace="w2"),
                resolve(1, principal="b"),
                resolve(1, harness="claude"),
                resolve(1, external="thread-Y"),
            ]
        )
        assert len(ids) == 5 and db.execute("select count(*) from sessions").fetchone()[0] == 5
        db.close()
        print(
            sqlite3.sqlite_version,
            "PASS 16 simultaneous connections, stable resume, no timestamp regression, 4 isolated changes",
        )
