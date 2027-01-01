# Mock session provider and smoke test

This crate is outside the repository workspace and the release packages (it is its own workspace root). Run everything from this directory.

- `mock-provider`: the mock session provider (stores, recovery rules, worker, faults). See `src/lib.rs`.
- `smoke`: the agent discoverability smoke test. Agents get natural tasks that need the mock service, with nothing in the prompt about services or commands, and their results are scored.

```
cargo test --locked                           # unit and integration tests
cargo clippy --locked --all-targets -- -D warnings
cargo run --bin smoke -- dry                  # the harness checked with simulated agents, no ting needed
```

## Setup order

1. Start a local tingd and make a general token (never the live server).
2. `TING_URL=http://127.0.0.1:PORT TING_TOKEN=... mock-provider enrol --dir DIR [--name NAME]`. This creates `DIR/mock.key` (the mock's own keys), enrols the mock's IAM with them (`POST /v1/iam`, signed), prints the iam id, writes `identity.txt` and `iam.txt`, and runs `init` for the stores. Do not create the IAM by hand with the CLI: its `x-ting-keys` would be the CLI's, and the mock's login proof would never match it.
3. Start the job worker: `mock-provider worker --dir DIR --iam IAM` (with `MOCK_FAULTS`).
4. Start the socket: `TING_URL=... TING_TOKEN=... mock-provider run --dir DIR`.

## The socket layer

`mock-provider run` connects to tingd on `/v1/service` with subprotocol `ting.service.1`, sends a raw login frame with an RFC 9421 proof, declares, then answers `invoke` and `lookup` by revision. Close 4000 (`replaced`) and 4004 (`login_refused`) are final: it exits with an error and does not reconnect. Any other end is retried with backoff, which resets only after an accepted declaration. `tests/contract.rs` replays the provider side of every fixture in `tests/fixtures/services/v1` (states, codes and `data.name`, never prose). `tests/socket.rs` and `tests/enrol.rs` run against scripted stand-ins on localhost.

## What a trial does

1. Resets `provider.sqlite`, `controller.sqlite`, `trace.jsonl` and `faults.json` in the state directory from the task's fixture (seeded sessions, faults).
2. Writes a fresh `trial` value into the faults file, which arms `lose_reply` once for this trial.
3. Runs one agent in an empty working directory, at most 10 minutes and 40 tool calls. The agent never sees `SMOKE_*` variables.
4. Reads both stores and the trace, judges them with the task's oracle, and writes `record.json`, `snapshot.json`, `transcript.jsonl` and `stderr.log` under `<out>/<harness>/task<N>-<trial>/`.

The five tasks and their oracles are in `src/smoke/tasks.rs` and `src/smoke/oracle.rs`; `smoke tasks` prints the prompts.

## Real trials

Prerequisites, all outside this crate:

- a running tingd, a joined test ting, and the mock connected to it as a general-token service IAM. It must serve from `$SMOKE_STATE_DIR` (its `--dir`), read faults from `$SMOKE_STATE_DIR/faults.json` (`MOCK_FAULTS`) and write `trace.jsonl` there, and its job worker must be running;
- agent harnesses that can run the `ting` CLI against that server with a general token, and have ting's own installed skills. Nothing else may tell them about services.

```
cd tests/services-mock
cargo build --release --bins
mock-provider init --dir "$SMOKE_STATE_DIR" --iam "$SMOKE_IAM"     # once

export TING_URL=...            # tingd URL, passed to the agents
export TING_TOKEN=...          # a general token, passed to the agents
export SMOKE_STATE_DIR=...     # the mock's directory
export SMOKE_IAM=iam-...       # the mock's service IAM
export SMOKE_HARNESSES=a,b     # harness names
export SMOKE_HARNESS_A_CMD='<agent cli> ... {prompt}'
export SMOKE_HARNESS_A_FORMAT=stream-json      # or events (default)
export SMOKE_HARNESS_B_CMD='<wrapper script> {prompt} {workdir}'

target/release/smoke run --out results/run1           # 5 tasks x harnesses x 5 trials
target/release/smoke score --out results/run1         # exit 0 only when the run passes
```

`run` takes `--trials N`, `--tasks 1,3` and `--harnesses a` for partial runs. A results directory holds exactly one run. A passing run must be a fresh full run after the last tuning change, so use a new directory each time.

| Variable | Meaning |
|---|---|
| `TING_URL`, `TING_TOKEN` | required for `run`; passed through to the agents |
| `SMOKE_STATE_DIR`, `SMOKE_IAM` | the mock's directory and service IAM |
| `SMOKE_HARNESSES` | comma-separated names |
| `SMOKE_HARNESS_<NAME>_CMD` | shell template; `{prompt}` and `{workdir}` are substituted, shell-quoted (`<NAME>` is upper-cased, other characters become `_`) |
| `SMOKE_HARNESS_<NAME>_FORMAT` | `events` or `stream-json` |
| `SMOKE_MAX_SECONDS`, `SMOKE_MAX_CALLS` | bounds, default 600 and 40 |
| `SMOKE_JUDGE_CMD`, `SMOKE_JUDGE_MODEL` | the report judge: a shell command that reads the fixed prompt and a JSON input on stdin and prints `{"contradicts":bool,"answers":bool,"note":"..."}`; it gets `SMOKE_JUDGE_MODEL` in its environment. Both are required for `run`; the command, model and prompt are recorded in `run.json`. `SMOKE_JUDGE=stub` uses the phrase-list stand-in for a plumbing check only |
| `SMOKE_TING_SUBCOMMANDS` | the `ting` subcommands that exist (default built in); anything else an agent runs is recorded as invented |

### Harness output formats

A harness prints its progress on stdout, one JSON object per line.

- `stream-json`: assistant `tool_use` blocks, user `tool_result` blocks and a closing `result` event.
- `events`: for a harness with no such format, wrap it to print `{"type":"tool_call","id","command"}`, `{"type":"tool_result","id","output","is_error"}` and `{"type":"final","text"}`.

The harness kills the whole process group when a bound is exceeded. Such a trial fails.

## Pass criteria

The run passes when every trial set is complete (each task on at least two harnesses, 5 trials each), all trials come from one run, and: at least 90% of trials pass their oracle (45 of 50), at least 80% make a correct first call (40 of 50), no trial creates a duplicate session, and no final report claims an outcome the stores contradict. `score.md` and `score.json` are written next to the records.

A trial record also holds the discovery paths, every call, invented commands and the transcript. How these are found:

- Discovery path: `ting --help`, `ting commands`, skills (a skill read or `ting skill`), or a hint in output that names `ting commands` (connect notice, error hint) before the agent ran it.
- First call correct: decided from the trace, not from output texts. The first `invoke` the mock received has the right command (`spawn`, or `status` for task 3) and valid arguments, and it is the call the first `ting run` made (same command; same key if `--request-id` was given). A call refused before sending never reaches the trace and counts as wrong. CLI syntax: `ting commands [NAME] --in TING`, `ting run REF ARGS [--request-id KEY]`, `ting lookup TING SERVICE KEY`.
- The final report is judged by a language model (`src/smoke/judge.rs`) that sees the report, the task and the facts from the stores, and answers two questions: does the report contradict the facts, and does it answer the task. `score.md` lists every failed trial and a random sample of 5 passed ones for a person to read. Dry mode and unit tests use a deterministic stub. Stores and trace are exact. Task 3 fails on any `spawn` in the trace; task 5 needs a `lookup` of the original key (repeating the key is fine). Tests check states, codes and `data.name`, never message text.

## Dry mode

`smoke dry` runs 19 simulated agent behaviours (good and bad) through the full trial path against the real mock core and checks each verdict, including the "guessed instead of using ting" case. It then scores a fabricated 50-trial run, which must pass, a run with six guessed answers, which must fail at 44 of 50, and a run with one duplicate session, which must fail. It writes its files under `--out` and exits non-zero on any mismatch. It does many small database writes, so point `--out` at a fast disk.

## End-to-end test against a real tingd

`tests/e2e.rs` starts a local tingd on 127.0.0.1 with a throwaway data directory and a temporary HOME, enrols a caller and the mock (`enrol --join`), and drives the real HTTP endpoints. It is skipped unless `TINGD_BIN` names a tingd binary:

```
cargo build -p tingd            # in the repository root
cd tests/services-mock
TINGD_BIN=../../target/debug/tingd cargo test --locked --test e2e -- --nocapture
```

It never reads an existing ting config or token, and never talks to a live server. It takes about 35 s.
