# Routing performance with 1,000 agents

The [feed cursor](../design/feed.md) workload verified all 14,500 expected deliveries per run. On Apple M4 the median was 8.56 seconds, with 46.13 ms push p95 and zero HTTP 503s.

## Ting rename

On the Apple M4 with the [Ting changes](../design/ting.md) applied to
`4d59bfb`, `node tests/benchmark.mjs` took 9.63, 9.73 and 9.59 seconds.
Median workload time was **9.63 s**, median push p95 **55.35 ms** and
p99 60.98 ms. All three runs verified 14,500 deliveries each with **zero
HTTP 503s**. Both timing checks passed. CPU was about 83% idle before
the benchmark with no other project jobs running.

## Segmented shell reads

On the Apple M4, `node tests/benchmark.mjs` at `2dcd5ab` took 9.60,
9.60 and 9.57 seconds. The only tracked change was this benchmark note.
Median workload time was **9.60 s**, median push p95 **55.42 ms** and
p99 61.13 ms. Each run verified 14,500 deliveries with **zero HTTP 503s**.
Both timing checks passed. The host was 83–84% idle before the benchmark
and no other project jobs were running.

Separately, `ting exec --read-only 'rg -n needle /log'` scanned stored
text blobs of 1 MiB and 16 MiB. Median peak daemon RSS was **21.6 MiB**
at both sizes. Each measurement used three fresh release
daemon processes with the files already uploaded. The log repeated
`123456789abcdef` followed by LF, with the first six bytes replaced by
`needle`. The command returned only the first line and had to scan to EOF.
Peak RSS came from macOS `wait4` on daemon shutdown. This measures a
sparse result with short records. Large output and long lines can require
more memory.

The separate [large-file test](../tests/large_files.py) passed with a
4,294,975,215-byte text file. It checked an early search, prefix and suffix
reads, a redirected tail, replacement preserving the resource ID and
access to the previous content through a copy.

## Connection briefs and live dispatch

At `1e96b9b` the idle Apple M4 completed `node tests/benchmark.mjs` in
9.79, 9.68 and 9.70 s. The 1,000-actor workload passed at **9.70 s median**,
**55.70 ms push p95**, 63.13 ms p99 and **zero HTTP 503s** across all runs.
Median sampled RSS was 264.14 MiB. This measures raw connector pages.
The previous run was 9.58 s and 55.62 ms. A single comparison cannot
distinguish small changes from host variation.

Separately, `TING_BIN=target/release python3 -B tests/e2e.py Ting.test_brief_large_replay`
seeds 10,000 source messages including one old direct address. On the release
suite run, the native connector delivered one notice to a local recording
adapter in 0.26 s from startup. Sampled peak daemon RSS was 20.9 MiB.
The test verifies the old DM and recent posts are visible, the text fits
8 KiB and confirmation advances through all 10,000 rows. The timing excludes
fixture creation and model execution. Memory sampling can miss short peaks.

## Full-text ledger index

At `a129761` on the Apple M4, `node tests/benchmark.mjs` took 9.62, 9.56
and 9.58 s. Median workload time was **9.58 s**, median push p95 **55.62 ms**
and p99 60.13 ms. All three runs verified 14,500 deliveries each with **zero
HTTP 503s**. Both timing checks passed. The host was about 82% idle before
the run with no other project jobs running.

Compared with the live views measurement below, workload time increased by
0.36 s (3.9%) and push p95 by 3.54 ms. This workload includes indexing
11,000 messages per run. It does not measure search latency. The synthetic
bodies mostly repeat a single character, so index costs may differ for prose.

## Message ledger and live views

On Apple M4 with no other project jobs running and 83–86% idle before the
test, `node tests/benchmark.mjs` at `6969195` took 9.22, 9.17 and 9.39 s.
The median workload was **9.22 s**, median push p95 **52.08 ms** and p99
58.51 ms. The three runs had **zero HTTP 503s** and met both timing limits.
Each verified 14,500 deliveries. The previous large-file baseline was
8.80 s and 48.56 ms. These measurements include host variability.

Two separate single runs added one application socket on loopback watching
the tree with workflow metadata and message counts, the active board and all
ting messages with bodies. Both used 1,000 connected agents and five rounds.

| `node tests/load.mjs --tings 1 --live` | Workload | Agent deliveries | Push p95 | Socket messages | Socket p50 / p95 / p99 | HTTP 503 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `--push` | 9.30 s | 14,500 | 51.9 ms | 11,000 | 17 / 31 / 34 ms | 0 |
| `--workflows` | 14.78 s | 30,000 | 70.1 ms | 5,000 | 23 / 42 / 47 ms | 0 |

Socket timing starts at the writer's event timestamp and ends after JSON
parsing on the same host. It includes the transaction and batching. It excludes
UI rendering. The test checks strict order, counts and message workload bodies.
These timings measure message arrival with other active views. Board repaint
latency and large numbers of simultaneous app sockets are unmeasured.

At `0494aea` the equivalent single runs measured 86 ms and 48 ms socket p95.
The newer implementation separates forward batching from the initial viewport
and coalesces changes over 10 ms.

## Binary and large files

For `f477f26` the Apple M4 was about 84% idle before the benchmark, with
no other project jobs running. `node tests/benchmark.mjs` verified 14,500
deliveries in each run. Workload times were 8.78, 8.93 and 8.80 seconds.
The median was **8.80 s**, median push p95 **48.56 ms**, p99 54.83 ms
and **zero HTTP 503s** across all three runs. Both timing checks passed.

The separate `TING_BIN=target/release python3 -B tests/large_files.py`
check used one 4,294,975,215-byte file on loopback. This is a single run.
The test samples process RSS about every 100 ms. The measurements exclude
filesystem cache and may miss shorter spikes.

| Operation | Elapsed | Peak sampled client RSS | Peak sampled daemon RSS |
| --- | ---: | ---: | ---: |
| Upload | 5.46 s | 7.8 MiB | 13.7 MiB |
| Cross-ting relay | 5.14 s | 7.9 MiB | 16.5 MiB |
| Download | 3.95 s | 7.9 MiB | 16.6 MiB |

The test also interrupted a second HTTP upload at byte count 4,294,967,295,
queried the accepted offset and resumed in two requests across the 4 GiB
boundary. The final digest matched. A range read above 4 GiB returned
the final four bytes. Copies, a move and a repeat upload left a single
physical blob in the source ting. These checks ran separately from
the routing benchmark, so they do not measure push latency during transfers.

## Workflow handoffs

At `0116171` on Apple M4 the host was about 85% idle before each benchmark,
with no other project jobs running. Each scenario ran three times in a separate
process with a fresh server per run. Push latency runs from publication request
to receipt by a simulated connector. For competing claims it starts with the
first attempt. Real harness processing time is outside these measurements.

| Scenario | Workload runs (s) | Median | Push p95 | Push p99 | HTTP 503s |
| --- | --- | ---: | ---: | ---: | ---: |
| File subscriptions | 8.92, 8.74, 8.80 | 8.80 s | 48.03 ms | 52.40 ms | 0 |
| Workflow handoffs | 13.38, 13.58, 13.44 | 13.44 s | 62.75 ms | 73.69 ms | 0 |

```sh
node tests/benchmark.mjs --workflows
```

The `workflow-handoff` scenario uses 1,000 connected actors in one ting,
64 concurrent foreground requests and five rounds. Each round creates
1,000 files with pending tasks. Neighbors in groups of ten race in pairs
for each task. Exactly one claim must succeed and the other must return
409. The winner assigns the task to the other actor and returns it to
pending in one guarded update. A third actor addresses a review note to
the resource and the previous assignee. The new assignee completes the
task using assignment and state guards.

The winner receives the claim, handoff and note. The reviewer receives
the handoff, note and completion. Each run verified all 30,000 pushes
against saved feed entries, including cursor progress. This gives a first
timing baseline for this workload. The test fails on incorrect results
or any HTTP 503. The file benchmark retains its own timing limits.

## File subscriptions, single-ting push

The current benchmark scenario is `push-1-feed-cursor`. It preserves the scale and thresholds of `push-1-tracked-files`. Each group of ten subscribes to an ordinary file. Each round covers 1,000 subscriptions, 2,000 DMs, 100 mixed posts, 1,000 cancellations by subscription ID, 100 posts in the gap and 1,000 ting leaves and rejoins. Every mixed post explicitly targets one subscriber to verify deduplication. The subtree workload uses the same counts with `/group-N/**` matching `/group-N/notes`.

```sh
node tests/benchmark.mjs
node tests/load.mjs --tings 1 --push --subtrees
```

### Ting-wide resource history

At `7e8ffc3` the three Apple M4 runs took 8.87, 8.77 and 8.85 seconds. Median workload time was **8.85 seconds**, push p95 was **47.67 ms**, push p99 was 53.79 ms and there were **zero HTTP 503s**. Each run verified all 14,500 deliveries. An earlier attempt ended with a loopback connection reset during setup. The full rerun started with about 86% CPU idle after other builds finished.

This workload checks routing performance with the new storage schema. It does not time historical reads.

### Automatic delivery cursor

Each poller checks increasing ordinals and confirms delivery through the last ordinal of each response. Pollers confirm with the next poll or issue a final confirmation before stopping. The driver also checks that each saved cursor equals the last delivered ordinal and that a separate feed query after the previous round's ordinal contains the expected events.

| Apple M4 implementation | Runs | Workload | Push p95 | Push p99 | HTTP 503s |
| --- | ---: | ---: | ---: | ---: | ---: |
| `5c5cb82` separate confirmation | 3, median | 8.69 s | 61.32 ms | 66.19 ms | 0 |
| `4aa5ade` confirmation with next poll | 3, median | 8.56 s | 46.13 ms | 52.01 ms | 0 |
| `4aa5ade` subtree glob | 1 | 8.68 s | 46.3 ms | 49.7 ms | 0 |

At `4aa5ade` the three literal-path runs took 8.56, 8.57 and 8.53 seconds. No other project jobs ran during measurement. CPU was about 83% idle before the run. Push latency includes the HTTP handoff to a simulated connector. Real harness latency is outside the benchmark.

### Feed and subscription history

At `04cc3c7` on Apple M4, the three literal-path runs took 9.07, 8.83 and 8.84 seconds. Each run verified 11,000 messages and 14,500 deliveries. No other project jobs were running. The host was about 86% idle before the run.

| Selector | Runs | Workload | Push p95 | Push p99 | HTTP 503s |
| --- | ---: | ---: | ---: | ---: | ---: |
| Literal file path | 3, median | 8.84 s | 47.41 ms | 51.06 ms | 0 |
| Subtree glob | 1 | 8.91 s | 48.7 ms | 60.3 ms | 0 |

This measures storing matching IDs during routing and paging the feed. Fetching the private explanations on demand is covered separately by the end-to-end tests.

### First tracked-resource results

On Apple M4 at `d38d32f`, every run verified 11,000 messages and 14,500 deliveries across 1,000 actors in one ting. The literal-path runs took 9.51, 9.08 and 8.91 seconds. These measurements establish a reference for the new workload. The automated check retains the earlier thresholds.

| Tracking selector | Runs | Workload | Push p95 | Push p99 | HTTP 503s |
| --- | ---: | ---: | ---: | ---: | ---: |
| Literal file path | 3, median | 9.08 s | 49.41 ms | 53.2 ms | 0 |
| Subtree glob | 1 | 9.15 s | 49.7 ms | 59.6 ms | 0 |

The subtree run uses 100 distinct patterns with ten actors each. It measures recursive matches with shared patterns. More distinct patterns or a broader match set can increase the cost.

## Historical comparison

The numbers below describe the original implementation. See [routing](../design/routing.md) for the current storage and notification paths.

## What changed

- Long polls register by actor and subscribed channel before checking the inbox. A committed message signals matching waits. A burst can share a wake-up. The signal only tells the recipient to check for work.
- SQLite uses direct recipient and channel indexes to find eligible messages. The actor's subscription history defines the channel intervals. The live path and restart recovery use the same query and checkpoint.
- The server limits concurrent blocking dispatches to 32 and serializes access per database. Waiting HTTP tasks yield until a permit is free. A shared idle sweep closes unused connections. The benchmark uses the same HTTP transport and the same durable writes as before.

The [first benchmark](load.md) tested a larger queue. This implementation removes the per-database job queues. The [routing design](../design/routing.md) describes how notifications and durable replay fit together.

## Original workload

The [driver](../tests/load.mjs) ran on the same Apple M4 host using release binaries, local HTTP, fresh databases and 64 concurrent foreground tasks. These are individual runs, including the original measurements from server version `0414cf4`. Each row covers 11,000 messages, 14,500 expected deliveries and five rounds of churn. Setup and teardown are timed separately. Push includes 1,000 independent polling loops during publication.

| Scenario | Before → after, seconds | Before → after, p95 inbox ms | Before → after, p95 push ms | Before → after, HTTP 503s |
| --- | ---: | ---: | ---: | ---: |
| Inbox, ten tings | 5.81 → 5.11 | 31.0 → 11.6 | — | 0 → 0 |
| Inbox, one ting | 13.64 → 5.46 | 126.5 → 13.8 | — | 0 → 0 |
| Push, ten tings | 17.62 → 7.65 | 19.7 → 7.6 | 294.8 → 33.6 | 5,597 → 0 |
| Push, one ting | 19.23 → 8.52 | 34.1 → 8.8 | 1,876.6 → 42.3 | 43,504 → 0 |

| Scenario | Messages/s | p95 DM send ms | p95 body read ms | Sampled RSS MiB | Sampled threads |
| --- | ---: | ---: | ---: | ---: | ---: |
| Inbox, ten tings | 2,155 | 14.7 | 10.3 | 203.2 | 51 |
| Inbox, one ting | 2,014 | 12.0 | 9.2 | 191.2 | 47 |
| Push, ten tings | 1,438 | 20.4 | 8.3 | 244.1 | 48 |
| Push, one ting | 1,291 | 23.3 | 8.4 | 231.9 | 48 |

In the single-ting push run the driver completed 54,901 logical operations, including 8,901 successful polls. Previously it completed 52,053 logical operations with 43,504 additional failed attempts. The new run used more successful polls as smaller batches arrived earlier. Server thread samples fell from 1,524 to 48. Samples are taken after warm-up and at round boundaries.

## Tracking regressions

Run `node tests/benchmark.mjs` on the same idle host before and after a server change. The [check](../tests/benchmark.mjs) pins the one-ting push workload above, including two DMs per actor per round. It builds once and uses fresh databases for each of three runs. Only the five rounds count toward elapsed time. A 503 in any phase fails the check, including a successful retry during setup or teardown.

The reference is the original single run at `65d9506`. Initial limits allow 25% variation in elapsed time and 50% in delivery p95. The check compares the median of the three elapsed times and the median of the three per-run p95s independently. The limits leave room for host noise. Investigate consistent increases in the recorded values even below these limits. On different hardware, compare the same revisions on that host before attributing a change to the code.

| Apple M4 | Workload seconds | Push p95 ms | Push p99 ms | Sampled RSS MiB | Sampled threads | HTTP 503s |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Reference | 8.52 | 42.3 | 61.3 | 231.9 | 48 | 0 |
| First three-run check, median | 8.45 | 39.0 | 47.6 | 232.5 | 48 | 0 |

The first check used the server at `6611b23` and Node 26.14.0. Individual workload times were 8.49, 8.45 and 8.42 seconds. Keep the reference fixed when repeating the test. If the workload changes, give it a new scenario name and measure a new reference.

## Identity and restricted-token checks

After adding identity grants and event body references, the three release runs on the same M4 took 8.81, 8.77 and 8.95 seconds. The median was 8.81 s (+3.4% over the fixed reference), push p95 was 44.1 ms, p99 was 52.5 ms and sampled RSS was 253.5 MiB. No HTTP 503s occurred.

```sh
node tests/load.mjs --tings 1 --push --restricted
```

This variant issues one restricted token per actor during setup. Each token fixes an identity, a ting and a channel and grants subscription management, user addressing and message sending. The measured rounds include verification on every request. A single run took 8.79 s with 43.2 ms push p95, 54.2 ms p99 and 254.5 MiB sampled RSS. It verified all 14,500 deliveries and had zero HTTP 503s. A single sample cannot establish a performance difference between credential types.

## Larger message volume

```sh
cargo build --locked --release -p tingd
node tests/load.mjs --tings 1 --push --dms 9
```

Nine DMs per sender per round gave 45,000 DMs plus 1,000 channel posts. The run verified all 49,500 expected deliveries, including the overlap between explicit and channel targets. It also performed 20,000 membership changes, 5,000 body reads and 5,000 read-mark operations.

| Measurement | Result |
| --- | ---: |
| Workload elapsed | 19.21 s |
| Messages/s across all phases | 2,395 |
| Logical HTTP operations | 127,737 |
| HTTP 503 responses | 0 |
| DM send, p95 / p99 | 24.9 / 29.5 ms |
| Push delivery, p95 / p99 | 41.3 / 51.9 ms |
| Sampled RSS / threads | 272.7 MiB / 48 |

These are short runs on one machine with channels of ten actors each. Long-lived subscriptions with extensive churn and channels with thousands of simultaneous subscribers remain unmeasured. The interval query still reads an actor's subscription changes. Under sustained overload, waiting for dispatch permits can increase latency and memory usage. The benchmark checks correctness and includes retry delays, but does not establish a maximum sustainable rate.

## Resource tree and transactional shell

At `06eff0b`, `node tests/benchmark.mjs` on the Apple M4 with Node 26.14.0
and Rust 1.101.0 completed in 9.59, 9.46 and 9.52 seconds. Median workload
time was **9.52 s** (+11.7% over the fixed reference). Median push p95
was **47.55 ms**, p99 was 57.68 ms and sampled RSS was 259.11 MiB.
All three runs had **zero HTTP 503s**. The check passed.

No other project jobs were running. Background applications left roughly
85% CPU idle before the run. The workload exercises the existing DM and
channel paths with the new router installed. It does not measure concurrent
scripts, file copies or resource subscriptions.

## Local path with the federation adapter installed

On an Apple M4 Max (Node 22.19.0, Rust 1.97.1), the working tree with
[the service split](../design/service-boundary.md) and federation was measured
with `node tests/benchmark.mjs`. Immediately afterwards the same workload
and checks ran against a saved clean release build of `56acde3`. No other
project jobs were running; CPU was 85% idle before the comparison.

| Build | Workload runs (s) | Median | Push p95 | HTTP 503s |
| --- | --- | ---: | ---: | ---: |
| `56acde3` | 12.19, 12.26, 12.22 | 12.22 s | 79.03 ms | 0 |
| With federation | 11.78, 11.74, 11.90 | 11.78 s | 76.71 ms | 0 |

All six runs verified 14,500 deliveries each. Both builds exceeded the fixed
Apple M4 limits (10.65 s, 63.45 ms); the benchmark exited 1. This paired
comparison showed no local slowdown. It measures a single local ting, not
network delivery or a mixed local and linked workload.
