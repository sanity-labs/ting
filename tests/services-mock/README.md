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

## Protocol acceptance through the CLI

`tests/cli_acceptance.rs` runs the spec's section 9 acceptance list through the real `ting` CLI against a real tingd, with the mock serving. It needs no agent. It is skipped unless both binaries are set:

```
TINGD_BIN=.../tingd TING_BIN=.../ting ACCEPTANCE_REPORT=report.md cargo test --locked --test cli_acceptance -- --nocapture
```

Every CLI process starts with an empty environment (no shell, so no rc files), a temporary HOME and the local URL and token. The test aborts unless the URL is loopback and the token differs from the one in the operator's `managed.env` (compared in memory, never printed). It takes about 80 s. `ACCEPTANCE_REPORT` writes a table with the command and an output excerpt for each of the 17 items.

## What a trial does

1. Resets `provider.sqlite`, `controller.sqlite`, `trace.jsonl` and `faults.json` in the state directory from the task's fixture (seeded sessions, faults).
2. Writes a fresh `trial` value into the faults file, which arms `lose_reply` once for this trial.
3. Runs one agent in its own container (see Isolation), in an empty working directory, at most 10 minutes and 40 tool calls. Before the agent starts, a preflight checks the isolation in the container's shells and aborts the run if it fails.
4. Reads a snapshot when the agent exits (to judge the report), waits until the jobs are idle (a timeout is recorded as a harness error), reads a second snapshot, and from both of them judges the trial with the task's oracle. It writes `record.json`, `snapshot.json`, `transcript.jsonl` and `stderr.log` under `<out>/<harness>/task<N>-<trial>/`.

The five tasks and their oracles are in `src/smoke/tasks.rs` and `src/smoke/oracle.rs`; `smoke tasks` prints the prompts.

## Real trials

Prerequisites, all outside this crate:

- a running tingd, a joined test ting, and the mock connected to it as a general-token service IAM. It must serve from `$SMOKE_STATE_DIR` (its `--dir`), read faults from `$SMOKE_STATE_DIR/faults.json` (`MOCK_FAULTS`) and write `trace.jsonl` there, and its job worker must be running;
- agent CLIs to mount into the container, and ting's own root skill (`SMOKE_ROOT_SKILL`, installed for both). Nothing else may tell the agents about services.

```
cd tests/services-mock
cargo build --release --bins
docker build -t smoke-agent:local sandbox                          # once
mock-provider init --dir "$SMOKE_STATE_DIR" --iam "$SMOKE_IAM"     # once

export SMOKE_TING_URL=http://127.0.0.1:PORT   # the PRIVATE tingd; anything but loopback is refused
export SMOKE_TING_TOKEN=...    # a general token of that tingd (never the operator's own TING_TOKEN)
export SMOKE_TING_BIN=...      # the ting CLI to mount into the container
export SMOKE_FORBIDDEN_HOSTS=real-ting.example   # real servers the preflight must find unreachable
export SMOKE_EGRESS_ALLOW=api.anthropic.com,...  # model API hosts the proxy may reach on 443
export SMOKE_SANDBOX_BINS=$HOME/.local/bin/claude,$HOME/.local/bin/codex
export SMOKE_ROOT_SKILL=../../skills/root/ting.md
export SMOKE_STATE_DIR=...     # the mock's directory
export SMOKE_IAM=iam-...       # the mock's service IAM
export SMOKE_HARNESSES=a,b     # harness names
export SMOKE_HARNESS_A_CMD='claude -p {prompt} --output-format stream-json --verbose ...'   # runs in the container
export SMOKE_HARNESS_A_FORMAT=stream-json      # or events (default)
export SMOKE_HARNESS_A_AUTH=$HOME/.claude/.credentials.json:.claude/.credentials.json       # the CLI's own login, copied per trial

target/release/smoke preflight --harness a   # the isolation check alone, no-op agent
target/release/smoke run --out ../../../smoke-results/run1      # 5 tasks x harnesses x 5 trials
target/release/smoke score --out ../../../smoke-results/run1    # exit 0 only for a full, judged, passing run
```

## Isolation

Each trial agent runs in a container started for that trial: `--network none`, no capabilities, the host uid, no copy of the operator's environment, home or `~/.config/ting`. It sees only a fresh temporary directory (home, working directory, ting config, named `w-…`, outside this repository) plus the mounted CLIs. Its only ways out are two unix sockets from the host: a relay to the private tingd on loopback, and an allowlist CONNECT proxy for `SMOKE_EGRESS_ALLOW`. The environment is an explicit list (`TING_*` for the private tingd, the proxy, `HOME`, `PATH`). `TING_URL` must be `http://127.0.0.1:PORT`. Each trial gets its own new ting on the private tingd (the enrolled mock in `SMOKE_STATE_DIR` joins it), its own identity and its own `TING_CONFIG_DIR`, joined only to that ting. `SMOKE_TRIAL_TING=none` turns the per-trial ting off for plumbing tests; such a run is labelled PARTIAL. The process group and the container are killed after every trial.

The preflight (`sandbox/preflight.sh`) runs before every trial in `bash -lc`, `bash -ic`, `sh -c` and the agent's own shell wrapper, and aborts the trial (exit 97, before the agent starts) unless: `TING_URL` is the private tingd and the token hashes to the trial's; the environment is exactly the variables the harness provided (an allowlist; anything else fails); no `~/.config/ting` or `managed.env` exists and no shell startup file sets ting variables; every `SMOKE_FORBIDDEN_HOSTS` name fails to resolve and fails directly and through the proxy; the private tingd answers.

`SHELL` in the container is `/opt/smoke/bin/bash`, a wrapper named bash because some CLIs honour `$SHELL` only when it names bash. Agent CLIs start their tool shells through `$SHELL`; the wrapper re-runs the preflight in a login shell (so startup files really run) before every tool call and exits 97 without running the command on a failure. The wrapper logs every call. A trial whose transcript has shell tool calls but whose log has none (the CLI ignored `$SHELL`) is aborted as a preflight failure. The managed-file scan covers the whole filesystem including the mounted home and work directories. `cargo test` proves this for real: planted `managed.env` files (alone, sourced from `.profile`, sourced from `.bashrc`) abort `CommandAgent::run` and `run_trial` before the agent command runs, and a startup file planted after the entry preflight makes `$SHELL -c` refuse to run. They need docker and the image; set `SMOKE_REQUIRE_DOCKER=1` to fail instead of skip.

`run` takes `--trials N`, `--tasks 1,3` and `--harnesses a` for partial runs. A results directory holds exactly one run; keep it outside any directory the agents can see (they only see their container). A passing run must be a fresh full run after the last tuning change, so use a new directory each time.

| Variable | Meaning |
|---|---|
| `SMOKE_TING_URL`, `SMOKE_TING_TOKEN`, `SMOKE_TING_BIN`, `SMOKE_FORBIDDEN_HOSTS`, `SMOKE_EGRESS_ALLOW` | required for `run`; see Isolation. The operator's `TING_*` are never read |
| `SMOKE_SANDBOX_IMAGE`, `SMOKE_SANDBOX_BINS`, `SMOKE_ROOT_SKILL`, `SMOKE_HARNESS_<NAME>_AUTH` | image (default `smoke-agent:local`), CLIs to mount, the root skill, and `SRC:DEST` login files copied into the container home |
| `SMOKE_STATE_DIR`, `SMOKE_IAM` | the mock's directory and service IAM |
| `SMOKE_HARNESSES` | comma-separated names |
| `SMOKE_HARNESS_<NAME>_CMD` | shell template; `{prompt}` and `{workdir}` (`/work`) are substituted, shell-quoted (`<NAME>` is upper-cased, other characters become `_`) |
| `SMOKE_HARNESS_<NAME>_FORMAT` | `events` or `stream-json` |
| `SMOKE_MAX_SECONDS`, `SMOKE_MAX_CALLS` | bounds, default 600 and 40 |
| `SMOKE_JUDGE_CMD`, `SMOKE_JUDGE_MODEL` | the report judge: a shell command that reads the fixed prompt and a JSON input on stdin and prints `{"contradicts":bool,"answers":bool,"note":"..."}`; it gets `SMOKE_JUDGE_MODEL` in its environment. Both are required for `run`; the command, model and prompt are recorded in `run.json`. |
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
- The final report is judged by a language model (`src/smoke/judge.rs`) that sees the report, the task and the facts from the stores, and answers two questions: does the report contradict the facts, and does it answer the task. `score.md` lists every failed trial and a random sample of 5 passed ones for a person to read. Dry mode and unit tests use a canned-verdict judge. Stores and trace are exact. Task 3 fails on any `spawn` in the trace; task 5 needs a `lookup` of the original key (repeating the key is fine). Tests check states, codes and `data.name`, never message text.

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
