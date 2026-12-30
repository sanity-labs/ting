# File HTTP interface

**Direct file CRUD and atomic batches** · [Resource model](resources.md) · [Large files](large-files.md) · [Request proof](identity.md#wire-format)

Applications can read, write, delete and batch-commit ordinary files over plain HTTP without generating `exec` scripts. `exec` remains available for shell scripts and commits that combine file edits with messages or workflows. Messages already have `POST /v1/tings/{ting}/messages`.

## Routes

All routes live under `/v1/tings/{ting}`, accepting either a permanent ting ID or a [local slug](ting.md#local-slugs) (deprecated slugs return `X-Ting-Warning`).

| Route under `/v1/tings/{ting}` | Operation |
| --- | --- |
| `GET /files/{path}`, `HEAD /files/{path}` | Return the file's raw bytes (or headers alone). `If-None-Match` can return `304`. |
| `PUT /files/{path}` | Create or replace a file with the raw request body. |
| `DELETE /files/{path}` | Delete an existing file. |
| `POST /files` | Apply several puts, deletes and read checks in one atomic commit. |

Percent-decode `{path}` once and normalize it with standard ting path rules. Files only: folders, `/`, `/tmp` and `/.actors` return `422`. Files share the existing 8 MiB staging limit; larger files use [transfers](large-files.md) (and `GET` on a file above 8 MiB returns `422` pointing at transfers).

## Safe responses and ETags

`ETag` is the quoted lowercase BLAKE3 hex digest (`"<64 hex>"`) that live rows carry. Responses never emit a sniffable or HTML content type:

- Text files: `Content-Type: text/plain; charset=utf-8`
- Binary files (NUL byte or invalid UTF-8): `Content-Type: application/octet-stream`
- All file reads carry `X-Content-Type-Options: nosniff`, `Cache-Control: no-store` and `ETag`. `PUT` responses carry `ETag`.

## Conditional headers and proofs

`If-Match` and `If-None-Match` are optional headers covered by the [RFC 9421 request signature](identity.md#wire-format) immediately after `upload-offset` and before `x-ting-keys`. Requests without them keep their previous signature. Duplicate or empty condition headers are rejected with `422` even without a proof.

| Method | `If-Match` | `If-None-Match` |
| --- | --- | --- |
| `GET`, `HEAD` | Rejected (`422`) | `*`, tag list, or `W/` weakened tags → `304 Not Modified` |
| `PUT` | One strong tag `"<hash>"` → require matching content | `*` only → require absent path. Cannot combine with `If-Match`. |
| `DELETE` | One strong tag `"<hash>"` → require matching content | Rejected (`422`) |
| `POST /files` | Rejected (`422`); use per-change `if_match` | Rejected (`422`); use per-change `if_match` |

A failed precondition commits nothing and returns HTTP `412 precondition_failed`:

```json
{
  "error": "precondition_failed",
  "message": "Precondition failed. No changes committed. Failed paths: /todos/a1.json",
  "failed": [
    {"path": "/todos/a1.json", "expected": "df20119d…", "actual": "9a01bc…", "revision": 4}
  ]
}
```

`expected` is `null` when absence was required; `actual` and `revision` are `null` when the path is absent.

## Writes and atomic batches

`PUT` creates missing parent folders when the ting's [structure](structure.md) permits them and preserves the resource ID on overwrite. A write that changes nothing commits nothing, omits `version` and `commit`, and reports the existing `revision` (still carrying `ETag` on `PUT`).

- `PUT /files/{path}` returns `{"path", "id", "revision", "blake3", "commit"?, "version"?}` and `ETag`.
- `DELETE /files/{path}` returns `{"path", "id", "revision", "blake3": null, "commit", "version"}`. Deleting a missing path unconditionally returns `404`; deleting with `If-Match` on a missing path returns `412`.

`POST /files` takes an optional `message` (up to 1,024 characters) and a non-empty `changes` array (up to 8,192 unique paths after normalization):

```json
{
  "message": "Finish the review",
  "changes": [
    {"op": "put", "path": "/todos/a1.json", "content": "{…}", "if_match": "df20119d…"},
    {"op": "put", "path": "/todos/b2.json", "content": "{…}", "if_match": null},
    {"op": "check", "path": "/settings.json", "if_match": "c11df74d…"},
    {"op": "delete", "path": "/todos/c3.json"}
  ]
}
```

- In `changes`, `if_match` is a bare 64-hex BLAKE3 digest or `null` (path must be free). Omitting `if_match` on `put` or `delete` makes that entry unconditional. `delete` rejects `null`. `check` requires `if_match` and is omitted from the response `files` array.
- All conditions are evaluated against the request snapshot before staging. If any fail, the request returns `412` listing every failed path and commits nothing.
- On success, `POST /files` returns `{"commit"?, "version"?, "files": [{"path", "id", "revision", "blake3"}]}`. Only files that actually changed advance to `version`; no-op puts keep their existing `revision`. A pure no-op batch omits `commit` and `version`.

## Consistency, permissions and idempotency

File routes stage into the same tree and commit path as `exec`.

- **Permissions:** `GET` and `HEAD` require a joined actor and `resource.read`. `PUT`, `DELETE` and `POST /files` require `resource.read` and `resource.write`.
- **Integrity:** Structure validation, archived-resource freezes (`422`), active-workflow delete guards (`409`), events, history, search indexing and automations run identically to `exec`.
- **Concurrency:** A concurrent edit between snapshot evaluation and commit returns HTTP `409 edit_conflict` with `conflicts`, including races on `check` paths.
- **Idempotency:** Supply `Idempotency-Key` on `PUT`, `DELETE` or `POST /files` to replay committed receipts safely (including `ETag` on `PUT`). Reusing a key with a different method, path, body, condition header or credential returns `409`.
