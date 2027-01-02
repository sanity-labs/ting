# Upload, download or copy files and check provenance

On the host, `:/path` is remote in the selected ting. Qualify it as `checks:/path` when working across tings. Unqualified paths are local. A single `-` streams stdin or stdout. Use `-p` to create parents and `-r` for trees.

```sh
ting cp -p notes.md :/docs/notes.md
ting cp - :/data.bin < data.bin
ting cp :/report.pdf - | pdftotext - -
ting cp --at 42 :/data.bin ./prior.bin
ting cp -r t-12345:/docs ./snapshot
ting cp -r t-12345:/docs t-abc12:/review
ting cp --in t-12345 :/report.pdf t-abc12:/report.pdf
ting meta /docs/notes.md --json
```

Overwrites preserve destination IDs. A recursive upload commits atomically. Downloads install each verified file individually. Each copy supports 8,192 entries, 8 MiB of inline text and up to 1 TiB per upload. Use `ting history current` for a snapshot version to pin with `--at`. Inside `ting exec`, shell `cp` only sees the current ting.

## Avoid a duplicate commit after a lost upload response

Let `ting cp` finish its retries. It reuses the upload commit key and can recover the saved receipt even if staging disappeared during a restart. If it reports `Outcome unknown`, a fresh upload could commit twice. Check `ting history /docs/notes.md` and compare the destination digest or download its bytes first. If it reports `interrupted transfer` with no ambiguous commit, restart from a fresh source. Upgrade the daemon first. Older servers can reject the upload manifest.

## Identify an upload

Uploads record the host on every file. Git sources also include relative path, commit, branch, dirty status (including untracked files) and a sanitized origin when recognized. The server records the uploader and digest. Downloads and copies between tings add no upload record.

`ting meta PATH --json` includes `provenance.host`, `git`, `by` (when visible), `by_name`, `digest` and `changed_since`. A later upload replaces provenance. Treat it as a hint because writers can edit metadata.
