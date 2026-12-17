# Broker port benchmarks

Run from the root of an isolated checkout with Node 24.18.0, installed dependencies and a quiet
host. Use the same checkout, toolchains and settings for both brokers. Save the commit, dirty
state and build commands with the results. Rebuild stale binaries before collecting numbers.

## Socket-free preflight

```sh
./node_modules/.bin/tsc -p tsconfig.json --noEmit
./node_modules/.bin/vitest run --configLoader runner --config scripts/bench-broker-port/vitest.config.ts
node --import tsx scripts/bench-broker-port.ts --impl ts --fixture small --dry-run
node --import tsx scripts/bench-broker-port.ts --impl rust --fixture default --dry-run
```

The dry run generates, copies, inventories and removes the actual fixture. It prints the plan to
stdout without requiring broker binaries, running child processes or connecting to a socket. The
standalone `tsx` CLI opens its own IPC pipe. Use `node --import tsx` in a socket-restricted sandbox.

## Launch contract and isolation

Only use binaries verified to accept a private socket. A fresh HOME alone leaves the ordinary
per-UID socket unchanged. No benchmark CLI flag accepts a state directory or socket path.

- `--impl ts` defaults to the current Node with `--optimize-for-size` and
  `dist/src/broker/main.js`. A tiny child bootstrap calls the compiled entry's public
  `runBroker(privateSocket)` so the state directory still resolves from HOME. Running the
  compiled file directly would select the per-UID socket. A TS `--broker-cmd` must be a
  compiled module exporting that entry.
- `--impl rust` defaults to `native/target/release/cyberdeck-broker`. Pass
  `--broker-cmd /absolute/path/to/executable` to override. The program must run in the
  foreground, honor `--socket PATH`, resolve state from its environment, report its own
  PID in `broker.status` and handle SIGTERM. Confirm private socket support in the build
  before starting. Never use a wrapper that silently discards the argument.
- Both children get only a private HOME, TMPDIR, XDG_STATE_HOME, minimal PATH and C locale.
  The harness verifies a healthy answer from the spawned PID. Cleanup targets only that
  child via SIGTERM with a five-second SIGKILL fallback. The disposable directory is removed
  on success, error or handled interruption. A hard kill can leave it behind.
- All requests use JSONL over the private Unix socket. The driver consumes protocol frames
  and samples the broker process tree externally. It does not initialize broker services.

The [state-growth generator](broker-state-growth.md) writes deterministic synthetic history.
Each launch uses a copy under `/tmp/cd-bench-*/home`. State resolves under
`Library/Application Support/Cyberdeck` on macOS and `$XDG_STATE_HOME/cyberdeck` on Linux.
Allow several GiB free for the default seed, copy and broker maintenance. The inventory includes
per-file SHA-256, bytes, total file count and journal row counts before launch. This is a fresh
process with recently written files that may already be in the OS cache.

| Fixture | Threads | Snapshots | Coordination MiB minimum | Instructions | Bindings |
| --- | ---: | ---: | ---: | ---: | ---: |
| small | 30 | 100 | 2 | 100 | 20 |
| default | 600 | 10,000 | 300 | 10,000 | 1,000 |

## Host runs

Build on the integration worktree. A quick smoke run still includes the 30-second recovery wait.

```sh
./node_modules/.bin/tsc -p tsconfig.json
cargo build --offline --release --manifest-path native/Cargo.toml --target-dir native/target -p cyberdeck-broker
node --import tsx scripts/bench-broker-port.ts --impl ts --fixture small \
  --idle-seconds 2 --latency-calls 3 --load-clients 2 --load-seconds 2
node --import tsx scripts/bench-broker-port.ts --impl rust --fixture small \
  --broker-cmd native/target/release/cyberdeck-broker \
  --idle-seconds 2 --latency-calls 3 --load-clients 2 --load-seconds 2
```

For each phase alternate TS, Rust, TS, Rust, TS, Rust on the same host. Do not run these in
parallel. Keep scratch output outside the checkout so writing it cannot change Git metadata.
Use a fresh output file per invocation. Without `--out` the JSON goes to stdout. Progress and
errors go to stderr. Change `phase` for later phases.

```sh
(
  set -eu
  phase=1
  results=$(mktemp -d /tmp/cd-results-XXXXXX)
  echo "$results"
  for i in 1 2 3
  do
    node --import tsx scripts/bench-broker-port.ts --impl ts --fixture default \
      --out "$results/baseline-ts-$i.json"
    node --import tsx scripts/bench-broker-port.ts --impl rust --fixture default \
      --broker-cmd native/target/release/cyberdeck-broker --out "$results/phase$phase-rust-$i.json"
  done
  compare=scripts/bench-broker-port-compare.ts
  node --import tsx "$compare" --merge "$results"/baseline-ts-[123].json > "$results/baseline-ts-median.json"
  node --import tsx "$compare" --merge "$results"/phase"$phase"-rust-[123].json > "$results/phase$phase-rust-median.json"
  node --import tsx "$compare" "$results/baseline-ts-median.json" "$results/phase$phase-rust-median.json" \
    > "$results/phase$phase-comparison.md"
)
```

Archive the six raw reports, merged JSON and Markdown in the phase's benchmark handoff directory.
`--merge` checks the command, Git and host metadata, fixture hashes and settings and refuses
inconsistent load mixes within a batch. It preserves each run and takes the median of each
metric across runs, including the individual percentiles. Any unsupported observation keeps that
metric unsupported. A single-run report also has `runs` and `medians`.

## Reading results

| Section | Meaning |
| --- | --- |
| startup | Milliseconds from spawn to the first successful status reply, and to the CLI-style 50 ms retry loop's reply. A separate 5 ms probe runs concurrently. Both have a 180 s deadline. |
| idle | Process-tree RSS in KiB and %CPU at the start and every second for `--idle-seconds` (120). Min, median, p95 and max plus a least-squares RSS slope in KiB/min using actual timestamps. |
| latency | `--latency-calls` (200) sequential requests per method on one persistent connection. Round-trip p50, p95, p99 and max in ms include JSONL encoding and decoding. Percentiles use nearest ranks. |
| load | `--load-clients` (16) persistent connections, one outstanding call each, round-robin across supported core reads for `--load-seconds` (30). Calls/s includes draining outstanding calls. Latency uses the same units and ranks. Peak RSS is sampled about every 250 ms. |
| postLoad | Tree RSS 30 s after the load clients close, before any benchmark writes. Compare with idle median and load peak. |
| writes | One changed `session.rename` per latency call, sequentially against an exited worker. Confirm the returned ID and name. Report calls/s and round-trip latency. TS awaits the fsynced session catalog update. Compaction, serialization and RPC overhead count. |
| ptyIngest | Unsupported on this exited, provider-free fixture. PTY ingest needs a separate runtime workload. |

The load candidates are status, both session and thread lists, full Fleet projection, agent
thread list, worker events including closed events and notification reads without acknowledgement.
The first measured reply checks catalog size, visible thread counts and the presence of seeded
events or notification page structure where applicable. See `workload.latency` for the additional
read inventory. Requests that require absent data or authority, such as a job, scout artifact or
active resident, can return `unsupported` even on TS. Provider probes, session resumes, wait
acknowledgements, notice delivery and subscriptions are excluded. Explicit RPC refusals carry
the code and message. A protocol, transport, process or sampling failure aborts the run. Check
the stage, PID, private socket, method and broker output in stderr before retrying.

One `ps -axo pid=,ppid=,rss=,%cpu=` snapshot includes the root and all descendants. RSS can
double-count shared pages. A sampled peak may miss spikes. CPU is the host's `ps` estimate
and may include startup work or exceed 100% across cores. Compare only on the same OS.
Large list replies can saturate the Node driver. These numbers describe client-observed
performance. Use separate profiling before attributing the bottleneck to the broker.

The comparison uses `100 × (after − before) / abs(before)`. Negative latency and memory
changes usually indicate improvement, positive throughput changes likewise. A dash means
missing or unsupported data, a zero baseline, or a load comparison with different methods.
Inspect the individual runs for variance and fail the parity gate separately if required reads
are absent. A fast error response never counts as a successful call.

Call a change a **runtime** result only when the workloads, response contents, durability and
algorithms match. Report changes to caching, indexing, compaction, journal replay, retention or
fsync batching as **algorithmic** differences and list the affected metrics. If both changed,
label the result combined until a controlled run isolates the effect. Successful rename replies
alone cannot prove Rust fsync discipline. Check parity and crash/replay evidence before making
durability claims. In particular, a status-only spine can become ready without replaying stores.
Label its startup and idle measurements as partial implementation results until the same
recovery and maintenance work runs on both sides.

## Build and select the Rust broker locally

From the repository root, build the CLI with `pnpm build`, then run `pnpm build:native`
(`node scripts/build-native-core.mjs`) with Rust 1.97.1. It installs `cyberdeck-broker`
alongside `cyberdeck-index` in `dist/native/bin/<platform>-<arch>/`. The CLI and Fleet stay
TypeScript; only the broker is Rust.

The Rust broker is the default. `cyberdeck broker start` and `restart` run it whenever the
binary exists in `dist/native/bin/<platform>-<arch>/` or `native/target/release/`.
`CYBERDECK_BROKER_IMPL` changes that for new processes only:

- unset: Rust when the binary exists; otherwise the TypeScript broker, with a line in
  `broker.log` (and on stderr from the CLI) naming the paths it checked. The npm package
  ships no native binaries, so a packaged install runs TypeScript.
- `rust`: Rust or an error. A restart checks for the binary before it stops the running broker.
- `ts`: the TypeScript broker, even when the binary exists.

The start and restart lines name the implementation that was launched. Use copied fixtures
for performance comparisons.
