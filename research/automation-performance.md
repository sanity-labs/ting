# Running Monty handlers alongside requests

Build the release binaries and run these tests separately on an idle multicore host.

```sh
cargo build --locked --release
python3 tests/automation_benchmark.py
node tests/benchmark.mjs
```

## Parallelism and responsiveness

[The automation benchmark](../tests/automation_benchmark.py) starts a temporary
loopback daemon. It calibrates a CPU-bound integer sum and triggers two identical
calculations in a single commit. One definition processes two events serially.
Two independent definitions can process the same amount of work concurrently.
Elapsed time covers publication through observation of both committed runs.
The test checks the recorded execution intervals as well as elapsed time. It
requires over 50% overlap of the shorter interval and a speedup above 1.25×.

A separate phase triggers a quick handler while a slow one runs in the same ting.
The quick handler must finish before the slow one. A client repeatedly reads
metadata, writes an unrelated file through the shell and inspects engine status.
Each sample includes signing and the HTTP round trip. A persistent Node process
signs requests so the sample excludes process startup. The benchmark requires
at least 20 samples per operation and p95 below both 100 ms and one quarter of
the slow run's duration. It also verifies the sum in the committed file.

Measurements use release builds of `fc2993d` on an Apple M4 with Node 26.14.0.

| Run | Serial ms | Parallel ms | Overlap ms | Speedup | Slow handler ms | Quick handler ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 1,498.0 | 678.5 | 669 | 2.21× | 666 | 1 |
| 2 | 1,511.6 | 677.0 | 668 | 2.23× | 674 | 1 |
| 3 | 1,498.7 | 667.5 | 663 | 2.25× | 663 | 2 |

The same probes also ran during a foreground `ting exec` in a separate signed
CLI process. A quick automation finished before that process returned in all
three runs. Each foreground call took 713–716 ms including startup and polling.

| Median of three p95 values | Idle | Background handler | Foreground Monty |
| --- | ---: | ---: | ---: |
| Metadata | 0.51 ms | 0.62 ms | 0.52 ms |
| Shell write | 0.95 ms | 0.92 ms | 0.80 ms |
| Engine status | 0.69 ms | 0.70 ms | 0.61 ms |
| Samples per operation in each run | 30 | 99–100 | 102–103 |

These results demonstrate overlap and continued service under one long script.
They do not predict throughput at saturation. CPU scheduling, polling and
commit overhead affect the ratio. A speedup above two here does not establish
superlinear scaling.

## Existing push workload

[The push benchmark](../tests/benchmark.mjs) exercises a ting without installed
automations, including 1,000 connected agents, 11,000 messages and 14,500
deliveries per run. The first three runs on `089551a` missed the limits with
medians of 10.69 s and 65.13 ms. We then cached prepared SQLite statements
for subscription changes, address checks, message inserts and activity updates.

| Run on `fc2993d` | Workload | Push p95 | HTTP 503s |
| --- | ---: | ---: | ---: |
| 1 | 10.45 s | 62.59 ms | 0 |
| 2 | 10.38 s | 62.19 ms | 0 |
| 3 | 12.60 s | 107.96 ms | 0 |
| Median | 10.45 s | 62.59 ms | 0 |

The medians passed the existing 10.65 s and 63.45 ms limits. The third run
exceeded both and remains in the results. The cause of the variation is
unknown. See the [signed workload measurements](identity-performance.md)
for context on the baseline.
