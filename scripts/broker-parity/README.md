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
The following commands select the cumulative Phase 2 gate. Run the first command only to establish
or deliberately refresh the oracle. Review the golden changes. Run the second with a
fresh TS process to detect nondeterminism before interpreting Rust differences.

```sh
node --import tsx scripts/broker-parity/run.ts --impl ts --mode record --phase 2
node --import tsx scripts/broker-parity/run.ts --impl ts --mode compare --phase 2
node --import tsx scripts/broker-parity/run.ts --impl rust --mode compare --phase 2 --broker-cmd native/target/release/cyberdeck-broker
```

Ordinary modes default to Phase 1. Phase 2 also records the ten existing Phase 1 cases.
Use `--phase 1` for reads alone or `--phase 3` to include the runtime probes.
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

## Crash and replay on the host

Run both deterministic variants. In crash mode TS records unless given `--verify`.
Rust always compares with the TS recovery for the same cut. A missing oracle fails.
Review the isolated recordings in `test/fixtures/broker-parity/crash/{torn-4,committed}/`.

```sh
set -e
for point in torn committed; do
  node --import tsx scripts/broker-parity/run.ts --impl ts --mode crash --point "$point"
  node --import tsx scripts/broker-parity/run.ts --impl ts --mode crash --point "$point" --verify
  node --import tsx scripts/broker-parity/run.ts --impl rust --mode crash --point "$point" --broker-cmd native/target/release/cyberdeck-broker
done
```

Crash mode defaults to Phase 2 and `--point torn --bytes 4`. Add `--scenario p2-session`
to all three invocations to select one case. Use `--dry-run` to check selection and seeds
offline. The first request writes and the second is the independent recovery read. The
rest of the scenario runs only in ordinary mode. [scenario.ts](scenario.ts) fixes each
journal relative to private state and restricts the method pairs.

| Case | Journal | Recovery read |
| --- | --- | --- |
| preferences-write | ui/fleet-preferences.jsonl | fleet.nvimLayout |
| p2-peercreate | orchestration/bindings.jsonl | agent.actor.describe |
| p2-policy | orchestration/orchestrator-notifications-v1.jsonl | agent.notifications.read |
| p2-session | sessions/catalog.jsonl | session.list |
| p2-workflow | orchestration/workflow-runs.jsonl | workflow.list |

After readiness the runner measures the journal, sends one write and SIGKILLs only
the spawned child. It requires that signal as the exit status before touching the
journal or restarting. The same executable reopens the same HOME, state and socket
path, including any stale socket. A fresh PID check precedes the read. The comparison
includes the cut, recovered reply, recovery pushes and digest after normal shutdown.
The interrupted connection's arrival timing is excluded.

* `committed` waits for the expected success reply and requires journal growth.
  Compare the acknowledgement and recovered read together, sharing UUID aliases
  with state. The recovered read must meet the original post-write expectations.
  The first recovered workflow must have the exact acknowledged ID before aliasing.
* `torn` waits for that reply and checks for exactly one complete new JSONL row in
  a regular single-link file. With the child gone, it keeps only the first N bytes
  of that row, then syncs the file. The default four bytes precede any variable
  input. Custom cuts through partial timestamps or UUIDs can vary across runs.
* `sent` kills on the stream write callback without waiting for a reply.
* `append --bytes N` polls file size for at least N bytes above the pre-write size,
  with a 30-second deadline. It may observe a whole append in one poll.

The last two points are scheduling diagnostics. Compare only after TS repeats the
same outcome. Each point has a separate golden directory with the byte count suffix
where applicable. Process loss and constructed torn tails cannot simulate power loss
or prove fsync ordering.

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

Use `"expect":{"results.0.code":"RELEASED"}` to require a scalar at a dotted path
when recording and in Phase 2 comparison. An empty path selects the entire result.
`"expectEmpty":true` requires exactly `{}`. The second notice must be suppressed
while peek still counts four pending items. Use `"$result.0.id"` or
`"$result.0.epoch"` as a top-level parameter value to reuse an earlier, zero-based
step's raw string before normalization. References require one non-error request.
For asynchronous resume on the reserved seed the last `strigoi.inspect` can set
`waitForHold:true` and expect `state.hold.code`. All probes share five seconds,
including the first call and 25 ms polling intervals. Every probe must preserve
the absent successor's reservation, unknown ownership and held readiness. Retain
the final inspection with the first probe's logical ID. Wire correlation applies
to each probe. Set `crash:true` only for an allowlisted write and independent read.

| Seed | Contents |
| --- | --- |
| empty | Only the project migration marker, to suppress host Git discovery. |
| small | Six pinned terminal sessions, ten snapshots, one primary binding replayed twice, worker events, instructions, settled notifications, semantic transcript and preferences. |
| archive | Small plus a v2 Scout snapshot and paged evidence, settled job with delivered report-back and completed workflow with two messages. |
| catalog | Small without large launch and provider padding on session records. |
| mailbox | Stale detach and queued instruction with a refused delivery attempt. |
| leases | Synthetic grant receipt, matching token hash and a fixed 2099 disconnect inside grace. Replay restores custody for release and worker reporting. |
| jobs | Interrupted job with an exited parent for late report and acknowledgement. |
| resident | Frozen resident with an immutable zero-source packet for recovery adoption. |
| renewal | Suspended resident with a prior renewal receipt for idempotent retry. |
| reserved | Suspended resident with an assigned, absent successor. Resume must hold without dispatching a duplicate launch. |
| big | 128 pinned sessions, 1024 snapshots totaling about 25 MB, 500 binding rows, 1000 instructions and at least 1 MiB of coordination history. |

Pinned sessions keep age-based pruning independent of the run date. A fixed disconnected
controller and pre-seeded settlement dedupe keys remove time-dependent recovery work.
The large catalog crosses the startup compaction ratio. Its coordination history limits
activity replay to one segment so a sealed manifest does not commit random observation
times. Fixtures never supply provider credentials, live workers or runnable jobs.
Phase 2 covers all 36 write RPCs. See the [contract](../../docs/architecture/rust-port/contract.md)
for runtime restrictions and read-back limits. Phase 3 probes external capability queries
and missing root errors with a restricted PATH.

## What equality means

[normalize.ts](normalize.ts) defines ordinary substitutions. Sort reply object keys,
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
referenced journal frame. Phase 1 keeps the remaining fields including source and proof. This
exception avoids tying equivalence to SQLite page layout or random observation times.
Symlinks and special files fail the digest.

Phase 2 compares entry permission bits and records the original key lists recursively
for responses and pushes before sorting. The structural diff includes both the lists
and normalized frames. Seed and request instants stay literal. Substitute only known
clock fields in UTC millisecond format and the time in verified instruction keys.
Check workflow UUIDv4 and UTC millisecond fields in results and complete journal rows.
Hash an incomplete workflow suffix unchanged. For the fresh wait ticket, check
integer seconds, request and segment bounds and the rounded deadline, then compare
the actual elapsed, remaining and segment seconds. A slow run crossing a rounding
boundary can differ. Investigate it with an isolated TS repeat.

[proofs.ts](proofs.ts) verifies commitments against their
raw inputs before substitution. These include Strigoi CAS hashes, source chain and
head, the synthetic progress submission and its activity link, and the attention
snapshot for a worker with no active intervention, block or backlog. The Phase 2
SQLite digest verifies source and proof against the raw frame, omits the proof and
keeps deterministic source hashes. Rehash volatile keys using journal aliases.
Each instruction activity must name the persisted ID, status and update time, and
its occurrence must equal that time. The journal remains byte-compared after substitutions.
Refresh Phase 2 and crash goldens on the host when adopting these checks.

The strict state comparison includes startup and shutdown writes, empty directories and
extra files. A Rust implementation missing recovery or lifecycle effects will fail even
if all response values match. The digest cannot prove fsync ordering, crash safety,
permission enforcement or token security. Keep those as separate host and storage tests.
New scenarios introducing volatile data inside integrity commitments need an explicit
verification strategy before recording. Never replace arbitrary hashes to force parity.
