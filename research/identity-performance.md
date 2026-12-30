# Request signatures and replay storage

We ran release builds on an Apple M4 with Node 26.14.0. The identity build
and its base commit `b9fa1ca` used the same [push workload](../tests/benchmark.mjs).
The benchmark's older 8.52 s reference comes from `65d9506`.

| Configuration | Runs | Median workload | Median push p95 | HTTP 503s |
| --- | ---: | ---: | ---: | ---: |
| Base client and server | 3 | 9.83 s | 58.62 ms | 0 |
| Identity server with unsigned legacy actors | 3 | 10.22 s | 61.91 ms | 0 |
| Signed client with base server | 2 | 10.05 s | 60.48 ms | 0 |
| Signed requests with registry SQLite | 3 | 12.64 s | 74.92 ms | 0 |
| Signed requests with separate SQLite | 3 | 11.81 s | 71.91 ms | 0 |
| Signed requests with a shared hash map | 3 | 10.68 s | 63.25 ms | 0 |

Each run verified all 14,500 deliveries and 11,000 messages with 1,000 agents,
one ting, five rounds, two DMs and concurrency 64. The harness checked the
operation counts and monitored other builds and Ting tests. We excluded
runs with detected overlap. Background desktop activity varied. The loader
renews 1,000 leases if a round starts past its ten-second deadline, so a slower
run can also do additional work.

Replacing the nonce insert with a shared map saved 1.96 s of the 2.81 s
gap between the signed build and the base. The map retained signature
checks. It met the push p95 target of 63.45 ms and narrowly missed the
10.65 s workload target. Separate SQLite missed both targets.

## What the comparisons measure

- The legacy control used the base client and preexisting actors seeded in a
  version 10 registry. It exercises the new lifecycle checks without proofs.
- The base server ignores the new proof headers. Signing in the Node load
  client against that server measures the combined cost of signing, header
  construction and transport. It excludes verification and nonce storage.
- In a separate Rust loop with 10,000 operations per sample, median
  `Request::sign` took 15 µs and `Request::verify` took 32 µs. The inputs
  were a fixed small request and precomputed body digest. These CPU costs
  overlap under load and cannot be added directly to workload time.

## Storage experiments

Both temporary builds retained signature verification. The separate SQLite
prototype wrote to its own WAL database outside the registry lock on the
benchmark path, with an extra token check before admission. The shared map
replaced the insert with a synchronized nonce-to-expiry lookup and insertion
in the existing admission path. The experiment measures the combined effect
of storage, synchronization and queueing.

The [replay test](../tests/e2e.py) rejected immediate duplicates in both
builds. Repeating the signed profile update after a restart returned HTTP 403
with separate SQLite and HTTP 200 with the map.

## Decision

Use the [shared in-memory cache](../design/identity.md#replay-protection)
and accept that a still-fresh request may run again after a restart. This
keeps the existing request format and avoids a database write on every
signed read. The production cache is capped at one million entries. When
full, it returns HTTP 503 and preserves existing entries until expiry.

A future protocol could include a random server instance ID in each signed
request. Refreshing it on restart would let the daemon reject earlier proofs
but would require clients to learn the current ID.

## Validation after implementation

On the same Apple M4 with 83.61% CPU idle before the run,
`node tests/benchmark.mjs` measured 10.54, 10.63 and 10.65 s with the
one-million-entry cache. The median workload was **10.63 s**, median push
p95 was **62.55 ms**, and all three runs had **zero HTTP 503s**. Both
median checks passed by small margins. One run reached 65.4 ms push p95.

## Selector reuse after closure

With registry version 12, live bindings use partial unique indexes and
a lookup by retired keys runs only on a missing or mismatched binding.
On the same M4 (85.80% idle before the benchmark), the three workloads
took 10.57, 10.60 and 10.70 s. The medians passed both checks at **10.60 s**
and **63.01 ms push p95**, with **zero HTTP 503s** across the three runs.
