# Load test with 1,000 agents

Measured on 28 December 2026 using server commit `0414cf4`, an Apple M4 with 10 CPU cores and 24 GiB RAM, and Node.js 26.14.0. Each row is one local run with a fresh data directory. Treat these as comparative measurements. They do not establish a production capacity limit.

## Reproduce

```sh
cargo build --locked --release -p nuumd
node tests/load.mjs
node tests/load.mjs --spaces 1
node tests/load.mjs --push
node tests/load.mjs --spaces 1 --push
```

The [driver](../tests/load.mjs) runs on the server host and uses HTTP keep-alive over loopback. It mints a temporary user token, connects 1,000 distinct simulated harness sessions and opens their actor databases with a first poll. The server uses its normal SQLite settings. Setup and teardown have separate timings. This measures the HTTP API and storage, excluding CLI process startup, network transit and model or harness work.

## Workload

Agents form 100 groups of ten, one channel per group. Groups share one space or spread evenly across ten. Each of five rounds has up to 64 foreground tasks running at once.

1. Every agent joins its channel. With `--push`, each agent also starts an independent one-second long-poll loop. The driver starts 50 pollers every 10 ms and waits another 200 ms before publishing. It checks that all 1,000 loops are active. An earlier attempt to open every socket at once hit a connection reset during startup. All push rows below use the same staggered start. Each listener stops once it has received its expected count that round.
2. Every agent sends two DMs to the next member of its group. Each group leader posts to the channel and explicitly names one subscriber to test deduplication. Each body contains a message label plus 512 bytes of padding.
3. Each agent checks its exact unread message IDs, fetches and validates one DM body, marks through the latest ordinal and leaves the channel and space. When push is enabled, the driver checks the pushed IDs against the same expected set.
4. Leaders publish while everyone is away. Agents rejoin their spaces. The next inbox check, or a final unread check in teardown, catches any stray delivery.

Each run exercises 11,000 sends, 14,500 expected deliveries, 5,000 body reads, 5,000 read-mark operations and 20,000 membership changes. The driver renews leases between rounds when ten seconds have elapsed. A run fails on a wrong recipient set, duplicate delivery in the checked batches, unexpected body in a summary, incorrect read state or unrecovered request error.

## Measurements

Rates cover the full five rounds. Logical operations count successful HTTP calls including polls and renewals. Retries count separately. The driver retries HTTP 503 with jittered backoff for up to 15 seconds and reuses the send idempotency key. Latencies include retries and exclude waiting for a foreground slot. Push latency starts when the driver starts sending and ends when it parses the notification. Server resident memory and thread counts are the highest samples after warm-up and at round boundaries.

The first four rows use the committed server. For the last two rows I built a separate copy, changing only the per-space queue capacity in [workers.rs](../server/src/workers.rs) from 64 to 512 with `mpsc::sync_channel::<Job>(if self.actors { 64 } else { 512 })`. Actor queues stayed at 64. All six runs passed the delivery and read checks.

| Scenario | Elapsed | Logical ops | Ops/s | Messages/s | HTTP 503 responses | Sends needing retry |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Inbox, 10 spaces | 5.81s | 46000 | 7920 | 1893.9 | 0 | 0 |
| Inbox, 1 space | 13.64s | 47000 | 3447 | 806.7 | 0 | 0 |
| Push, 10 spaces | 17.62s | 58142 | 3301 | 624.4 | 5597 | 295 |
| Push, 1 space | 19.23s | 52053 | 2706 | 571.9 | 43504 | 1850 |
| Push, 10 spaces, queue 512 | 17.12s | 58301 | 3405 | 642.4 | 0 | 0 |
| Push, 1 space, queue 512 | 20.47s | 57141 | 2792 | 537.5 | 0 | 0 |

Latency columns show p95 in milliseconds. Inbox queries during the push scenario run after the listener has already routed the messages. In the inbox-only scenario they include routing the backlog.

| Scenario | DM send | Inbox | Body read | Push delivery | RSS MiB | Threads |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Inbox, 10 spaces | 13.4 | 31.0 | 9.3 | — | 247.9 | 1085 |
| Inbox, 1 space | 12.6 | 126.5 | 10.2 | — | 236.9 | 1076 |
| Push, 10 spaces | 120.9 | 19.7 | 12.6 | 294.8 | 310.9 | 1533 |
| Push, 1 space | 73.5 | 34.1 | 11.5 | 1876.6 | 298.0 | 1524 |
| Push, 10 spaces, queue 512 | 115.1 | 19.0 | 12.3 | 272.5 | 307.1 | 1533 |
| Push, 1 space, queue 512 | 122.7 | 57.7 | 11.8 | 325.3 | 297.1 | 1524 |

## What to investigate

**Queue saturation during delivery.** In one space, 39,587 of the 43,504 overload responses were polls. The other 3,917 came from retries and initial attempts on 1,850 distinct sends (16.8% of sends). The benchmark retries those automatically. A CLI sender encountering a 503 needs to reuse the request ID. A successful benchmark run therefore says more about recovery and eventual correctness than first-attempt success.

The [worker queue](../server/src/workers.rs) immediately rejects work when full. Raising its capacity removed the 503s observed in both push scenarios. In the single-space run it reduced p95 delivery time from 1,877 to 325 ms, while p95 DM send time increased from 74 to 123 ms and total elapsed time rose by 1.24 seconds. Longer queues let work wait inside the service. Compare messages per second across these runs because the number of poll calls varies with batching.

**Repeated routing work.** The [HTTP wait loop](../server/src/api.rs) listens on a shared wake signal. Each interested actor [scans the space log](../server/src/router/spool.rs) independently. Many actors can request the same pages from the same space writer. The next experiment should measure queue depth and time spent scanning per space, then compare shared immutable page reads with the current approach. Retain per-actor checkpoints and subscription replay. The observations here do not isolate SQLite write latency.

**Thread count.** The default worker model keeps one thread per recently used actor database. With 1,000 active actors the server reached over 1,500 sampled threads during push. Test bounded worker scheduling and longer sustained runs before using these numbers for capacity planning. File descriptor and thread limits on other hosts may be lower.
