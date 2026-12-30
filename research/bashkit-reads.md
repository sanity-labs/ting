# Bounded file reads in Bashkit

**Nuum implementation** · [Large files](../design/large-files.md#shell-search-and-history) · [Execution](../design/execution.md#permissions-and-limits)

[server/Cargo.toml](../server/Cargo.toml) pins [sanity-labs/bashkit at 04727677](https://github.com/sanity-labs/bashkit/tree/047276771fb4fc8af447a0f088dafc9e00c3293d), based on Everruns `ff825694`. The public fork handles commands and optional seekable inputs. Nuum owns version selection, storage, permissions and space budgets. The daemon uses only the `jq` feature, with the same command filter and shell features as before.

Upstream [added its own partial file API](https://github.com/everruns/bashkit/commit/4c09f75da24f2e54e67f4f10d5a9a374800eedf7) after this fork branched. That change does not cover `rg`. Its `open_reader` contract also allows retrying failed opens as whole reads. When updating the fork, preserve the rule that only an explicit decline allows fallback and check command output for mixed readable and unreadable operands.

## Integration

The [adapter](../server/src/tree/vfs.rs) resolves the path once, records the observation for conflict detection and opens the visible text version. Each reader owns a cursor over shared bytes or an open file and retains the request's snapshot pin. The tree lock protects the shared allowance. Blob opens, seeks and reads happen outside that lock. A read that needs more than the remaining allowance can return one last short block. Needing a further byte fails the transaction. The interpreter can also exhaust its own cumulative input budget first, for example after processing a pipeline.

Keep buffered command output for this implementation. Bashkit live output can turn one file redirect into repeated appends. In a test, redirecting a 2 MB `cat` that way exceeded the 8 MiB staging limit because each append staged the entire growing result. The [end-to-end regression](../tests/e2e.py) covers this case. [Tree tests](../server/src/tree/tests.rs) cover read counts, pinned versions, storage errors and conflicts. The [multi-GiB test](../tests/large_files.py) exercises previews and replacement on the transfer path.

## Why the original Bashkit interface reads whole files

The [original shell](https://github.com/everruns/bashkit/blob/8493559d0b27e5fe5276bced9228b6775b6dd8bc/crates/bashkit/src/fs/memory.rs#L108-L141) stored each file as a byte vector under a lock. Returning a clone gave the command a stable view and let the filesystem release the lock immediately. The [original trait](https://github.com/everruns/bashkit/blob/8493559d0b27e5fe5276bced9228b6775b6dd8bc/crates/bashkit/src/fs/traits.rs#L12-L22) made that convenient representation the interface for every backend. The later [bounded read change](https://github.com/everruns/bashkit/commit/c7098c393a6957dbb8c9888b9fb9de9f6ffd42ff) added memory accounting for embedded runtimes while keeping the whole result.

Atomic mutation only requires keeping the previous version visible until the replacement is ready. Bashkit's [disk backend](https://github.com/everruns/bashkit/blob/ff825694adf8f875060fd4af955cac4004f7d0ae/crates/bashkit/src/fs/realfs.rs#L281-L327) already streams the original into a staging file for append. Nuum can keep its simpler bounded edit path because immutable versions make reads and replacement independent.

## Before segmented reads

Nuum previously pinned Bashkit 0.25.0. Both [that release](https://github.com/everruns/bashkit/tree/72941a5f07bc0326a883d1912de429a180e17199) and [main as inspected](https://github.com/everruns/bashkit/tree/ff825694adf8f875060fd4af955cac4004f7d0ae) have the same boundary for ordinary file operands.

- [`read_file_bounded`](https://github.com/everruns/bashkit/blob/v0.25.0/crates/bashkit/src/fs/traits.rs#L277-L295) can charge storage before allocation. It still returns the entire `Vec<u8>`. [Nuum's adapter](../server/src/tree/vfs.rs) used to invoke the optional callback after reading. Its separate [tree check](../server/src/tree/mod.rs) rejects binary files and files bigger than the remaining 32 MiB before loading them.
- [`head` and `tail`](https://github.com/everruns/bashkit/blob/v0.25.0/crates/bashkit/src/builtins/headtail.rs#L288-L357) select a slice after reading the file. [Input redirection](https://github.com/everruns/bashkit/blob/v0.25.0/crates/bashkit/src/interpreter/redirection.rs#L355-L374) has its own whole-file path. Optimizing `tail /log` leaves `tail < /log` and `cat /log | tail` as separate work.
- The ordinary [`rg` walk](https://github.com/everruns/bashkit/blob/v0.25.0/crates/bashkit/src/builtins/rg/mod.rs#L4121-L4141) can process one file at a time. Each candidate still goes through a [whole-file read](https://github.com/everruns/bashkit/blob/v0.25.0/crates/bashkit/src/builtins/rg/mod.rs#L2997-L3016), a [byte copy and decoding](https://github.com/everruns/bashkit/blob/v0.25.0/crates/bashkit/src/builtins/rg/mod.rs#L2863-L2892) before the input budget check. [Summary modes](https://github.com/everruns/bashkit/blob/v0.25.0/crates/bashkit/src/builtins/rg/mod.rs#L6170-L6185) iterate the resulting string. Ordinary numbered output also [collects line descriptors](https://github.com/everruns/bashkit/blob/v0.25.0/crates/bashkit/src/builtins/rg/mod.rs#L6288).
- [Indexed search](https://github.com/everruns/bashkit/blob/v0.25.0/crates/bashkit/src/builtins/rg/mod.rs#L4150-L4273) can retain multiple candidate bodies and rereads hits to apply command semantics. Nuum indexes only metadata for large blobs. An authoritative index over those paths would miss matches. Keep `nuum search` separate.

### Measured baseline

The [probe](bashkit_reads.rs) generates `/log` only when Bashkit requests it. Each record is 16 bytes including LF. Only the first line contains `needle`. Each file command requested **one complete file** at each size. All exit codes, stderr and stdout matched expectations.

| Command | Output bytes | Peak RSS, 1 MiB file | Peak RSS, 16 MiB file |
| --- | ---: | ---: | ---: |
| `echo ok` | 3 | 14.3 MiB | 14.3 MiB |
| `head -n 1 /log` | 16 | 16.2 MiB | 31.2 MiB |
| `tail -n 1 /log` | 16 | 16.0 MiB | 31.0 MiB |
| `tail -c 1 /log` | 1 | 16.0 MiB | 31.0 MiB |
| `rg -q needle /log` | 0 | 26.4 MiB | 71.9 MiB |
| `rg -n needle /log` | 18 | 31.0 MiB | 129.4 MiB |
| `rg -c needle /log` | 2 | 26.5 MiB | 71.8 MiB |

Median of three fresh processes on macOS arm64, Rust 1.101, dev profile without debug symbols. RSS includes the interpreter and allocator. The synthetic backend uses Nuum's Bashkit feature set and byte limits. It omits the daemon, disk, SQLite and hashing. Line density strongly affects the numbered case. These numbers measure the release baseline.

### Segmented probe

The same generated log with a seekable text backend on [the initial fork revision](https://github.com/sanity-labs/bashkit/tree/e51cfc176eb63f2c49d68e3caf49907af35a401e) gave these measurements. RSS is the median peak of three fresh processes on macOS arm64, Rust 1.100, dev profile without debug symbols. These are interpreter measurements. The two runs used different Rust versions.

| Command | File size | Bytes read | Peak RSS |
| --- | ---: | ---: | ---: |
| `tail -c 1 /log` | 8 GiB | 1 | 16.3 MiB |
| `tail -n 1 /log` | 8 GiB | 65,536 | 16.5 MiB |
| `head -n 1 /log` | 8 GiB | 65,536 | 16.5 MiB |
| `rg -q needle /log` | 8 GiB | 65,536 | 25.3 MiB |
| `rg -n needle /log` | 1 MiB | 1,048,576 | 25.4 MiB |
| `rg -n needle /log` | 16 MiB | 16,777,216 | 25.4 MiB |
| `rg -c needle /log` | 16 MiB | 16,777,216 | 25.4 MiB |

See the [fork guide](https://github.com/sanity-labs/bashkit/blob/047276771fb4fc8af447a0f088dafc9e00c3293d/crates/bashkit/docs/streaming.md#seekable-file-inputs) for the optional interface, text hint and supported modes.

**Content identity.** Nuum trusts stored blobs. BLAKE3 identifies content for versioning, deduplication and addressing. Compute the digest when creating content. Segmented readers use the pinned version and existing length check, with no rehash or per-segment proofs. Report missing files, premature EOF and I/O failures. Whole-file blob reads retain their digest check.

## Read and mutation policy

| Operation | Bytes needed | Limit or behavior |
| --- | --- | --- |
| Read a prefix, suffix or early match | Blocks visited | Charge actual reads and bound live memory independently |
| Scan to EOF | Entire input over time | Stop with an explicit error if the scan exceeds the read or time budget |
| Replace with `>` | New content only | [`Tree::put_file`](../server/src/tree/mod.rs) preserves the destination ID and compares digests. Shell writes share the 8 MiB staging limit |
| Replace with a large upload | New content streamed outside Bashkit | Use `nuum cp` and the existing [transfer path](../server/src/tree/stream.rs) |
| Move, delete or copy a stored blob within a space | Metadata and immutable references | Keep [native tree operations](../server/src/tree/transfer.rs) independent of blob size |
| Append with `>>` or edit with `sed -i` | Old content and a staged result | Keep the 32 MiB cumulative read limit and 8 MiB cumulative shell staging limit. Reject oversized edits without publishing changes |

For [append](../server/src/tree/vfs.rs), check the known old size plus appended bytes against remaining staging capacity before fetching the old contents. For transforms that can shrink the file, limit input and produced output separately. A read handle opened before replacement keeps reading its original version. A subsequent open in the same script sees the staged replacement.

### Future large-file append

Keep append independent of the optional reader. Bashkit already delegates [`>>`](https://github.com/everruns/bashkit/blob/ff825694adf8f875060fd4af955cac4004f7d0ae/crates/bashkit/src/interpreter/output.rs#L870-L885) and [`tee -a` flushes](https://github.com/everruns/bashkit/blob/ff825694adf8f875060fd4af955cac4004f7d0ae/crates/bashkit/src/builtins/streamed_files.rs#L98-L123) to `FileSystem::append_file`. The [fork tests](https://github.com/sanity-labs/bashkit/blob/047276771fb4fc8af447a0f088dafc9e00c3293d/crates/bashkit/tests/integration/segmented_reads.rs) exercise both commands with a backend that accepts append and refuses reads of the destination, including empty appends and ordered writes across repeated flushes. Nuum rejects oversized appends.

Later, Nuum can stage an immutable base plus appended bytes privately. An open reader keeps its view, and later opens see the staged suffix. At publication, stream the base and suffix once through [`Spool`](../server/src/tree/blob.rs) to compute the new content address and classification. Reuse the normal authorization, conflict detection, versioning and atomic commit path. Discard staging on failure. This bounds memory but still costs a full rewrite with today's blob format. Avoid copying the base on every flush. Decide the I/O and staging allowances for this operation when implementing it.

With the current 32 MiB cumulative read allowance, a 4 GiB log can yield a small tail or an early match. An exhaustive search still fails once the allowance runs out. Supporting larger scans requires a separate policy for total I/O and time, independent of live memory.

## Reproduce the baseline

From the Nuum checkout on macOS, build outside the workspace. Divide the maximum resident set size in bytes by 1,048,576 for MiB.

```sh
probe=$(mktemp -d)
mkdir "$probe/src"
cp research/bashkit_reads.rs "$probe/src/main.rs"
cp Cargo.lock "$probe/"
cat > "$probe/Cargo.toml" <<'TOML'
[package]
name = "nuum-bashkit-probe"
version = "0.0.0"
edition = "2024"

[dependencies]
bashkit = { version = "=0.25.0", default-features = false, features = ["jq"] }
async-trait = "0.1"
tokio = { version = "1", features = ["macros", "rt", "time"] }

[profile.dev]
debug = 0
TOML
cargo build --manifest-path "$probe/Cargo.toml" --target-dir "$probe/target"
for size in 1 16; do
  for mode in base head tail byte quiet number count; do
    for run in 1 2 3; do
      /usr/bin/time -l "$probe/target/debug/nuum-bashkit-probe" "$size" "$mode"
    done
  done
done
```
