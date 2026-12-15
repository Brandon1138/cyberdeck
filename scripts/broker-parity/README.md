# Broker parity

Run at repository root with Node 24.18.x and the existing dependencies. The inventory and
phase boundaries are in [contract.md](../../docs/architecture/rust-port/contract.md).
The runner sends JSONL requests over a private Unix socket. It does not import server,
dispatch, registry or client code. Only fixture construction uses the shared benchmark
generator. The same wire client and state digest handle both implementations.

## Offline checks

```sh
./node_modules/.bin/tsc -p tsconfig.json --noEmit
./node_modules/.bin/vitest run --configLoader runner --config scripts/broker-parity/vitest.config.ts
node --import tsx scripts/broker-parity/run.ts --impl ts --mode record --phase 3 --dry-run
```

The dedicated Vitest config includes the tests under scripts. The repository default
collects tests under tests. Dry run parses every selected scenario, generates each
seed in a fresh directory, prints its hashes and removes it. It opens no sockets and
never writes goldens. Use Node's tsx import so a CLI IPC listener is unnecessary.

## Host gate

Use a socket-capable host, the same OS, Node version and repository revision throughout.
The following commands select the Phase 1 gate. Run the first command only to establish
or deliberately refresh the oracle. Review the golden changes. Run the second with a
fresh TS process to detect nondeterminism before interpreting Rust differences.

```sh
node --import tsx scripts/broker-parity/run.ts --impl ts --mode record --phase 1
node --import tsx scripts/broker-parity/run.ts --impl ts --mode compare --phase 1
node --import tsx scripts/broker-parity/run.ts --impl rust --mode compare --phase 1 --broker-cmd native/target/release/cyberdeck-broker
```

Phases are cumulative and default to 1. Increase to 2 or 3 for subsequent gates.
`--scenario archive` filters by basename within that phase. Record is TS-only.
Goldens live in `test/fixtures/broker-parity/golden/<scenario>.json`. A missing golden,
unexpected record-time outcome, startup failure, timeout, invalid response, child exit
failure or comparison mismatch fails the run. Independent scenarios still run. Diffs
give up to 30 escaped JSON Pointer paths per scenario, showing expected and actual
values, missing keys and the first differing offset in long strings.

`--broker-cmd` takes one entrypoint path, without shell syntax. TS defaults to
`src/broker/main.ts` and also accepts `dist/src/broker/main.js` from the same source.
For either stock main the child preloads [private-socket.mjs](private-socket.mjs).
The TS default endpoint is UID-based, independent of HOME. This in-memory Node load
hook replaces just the exported socket constant in broker/app-paths, rejecting unexpected
assignment syntax. It leaves source files, UID, storage and request handling unchanged.
Do not start a stock broker manually in a temporary HOME. Other executable entrypoints,
including R1's Rust binary, must accept `--socket PATH`, honor HOME and run in the
foreground. Custom JS and TS fixture entrypoints outside broker/main get the same flag.

Each case owns a fresh 0700 directory under /tmp. Child environment is an allowlist
with isolated HOME, TMPDIR and XDG_STATE_HOME, private socket, minimal system PATH,
C locale and disabled tsx cache. Readiness requires a private 0600 socket and healthy
broker.status reporting the spawned PID. The probe consumes id 1. Close the connection
and send SIGTERM only to that child. A forced kill after 15 s fails the case. Hash the
state directory after exit and always remove the owned temporary directory. Never point
this suite at an installed launcher, daemonizing wrapper or live state.

## Adding a scenario

Each file in `test/fixtures/broker-parity/scenarios` contains a phase, seed and ordered
array of requests. Each request includes method and params. Optional `error` requires
that response code when recording. Absence expects RPC success, including domain
refusals represented inside results. An optional `concurrency` from 1 through 64
pipelines that many copies on one connection and waits for all before continuing.
Requests retain send order. Pushes retain arrival order in a separate array.
`fleet.snapshot` may use `"$previous.version"` to send the preceding result's real
version before normalization. The golden stores the parsed scenario, including defaults,
so changing inputs invalidates a stale recording.

| Seed | Contents |
| --- | --- |
| empty | Only the project migration marker, to suppress host Git discovery. |
| small | Six pinned terminal sessions, ten snapshots, one primary binding replayed twice, worker events, instructions, settled notifications, semantic transcript and preferences. |
| archive | Small plus a v2 Scout snapshot and paged evidence, settled job with delivered report-back and completed workflow with two messages. |
| big | 128 pinned sessions, 1024 snapshots totaling about 25 MB, 500 binding rows, 1000 instructions and at least 1 MiB of coordination history. |

Pinned sessions keep age-based pruning independent of the run date. A fixed disconnected
controller and pre-seeded settlement dedupe keys remove time-dependent recovery work.
The large catalog crosses the startup compaction ratio. Its coordination history limits
activity replay to one segment so a sealed manifest does not commit random observation
times. Fixtures never supply provider credentials, live workers or runnable jobs.
Phase 2 demonstrates persisted preference, session and notification changes. Phase 3
probes external capability queries and missing root errors with a restricted PATH.
Those examples leave runtime supervision, crash injection and provider integration to
later phase campaigns.

## What equality means

[normalize.ts](normalize.ts) is the single list of substitutions. Sort reply object keys,
preserve array order and assign UUID aliases on first sight across replies, paths and
contents. Preserve benchmark UUIDs and the distinction between repeated and different
generated ids. Substitute only this run's HOME (also its macOS /private alias), ISO
instants, supported epoch and elapsed fields, positive process ids and the variable
oldest-notice age. Keep revisions, sequence numbers, byte counts, policy values, hashes,
pid zero and error detail. String aliases make OS-level randomness comparable without
sorting domain arrays.

[digest.ts](digest.ts) emits sorted directory names and relative file names mapped to
SHA-256. Apply substitutions in the original UTF-8 text. Preserve JSON key order, spacing,
escapes, line endings and incomplete tails. Hash binary data and lock databases as bytes.
The disposable activity index is compared logically in sequence and retired-source order.
Before discarding its raw frame hash and observed milliseconds, check both against the
referenced journal frame. Keep the remaining fields including source and proof. This
exception avoids tying equivalence to SQLite page layout or random observation times.
Symlinks and special files fail the digest.

The strict state comparison includes startup and shutdown writes, empty directories and
extra files. A Rust implementation missing recovery or lifecycle effects will fail even
if all response values match. The digest cannot prove fsync ordering, crash safety,
permission enforcement or token security. Keep those as separate host and storage tests.
New scenarios introducing volatile data inside integrity commitments need an explicit
verification strategy before recording. Never replace arbitrary hashes to force parity.
