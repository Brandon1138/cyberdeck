# Worker coordination storage review

Keep JSONL authoritative for the corrective release. Develop a broker-owned SQLite
store in shadow mode, then decide on cutover against the release gates below. Putting
the decision, its receipt and the indexes behind one durable commit would remove much
of the coordination code now needed to prove they agree.

In a [single Linux comparison](coordination-benchmark.md) on 337 MB of synthetic history,
JSONL startup with checkpoint took 54.41 s. SQLite with full semantic replay took 19.11 s,
with similar peak memory. Indexed open took 1.52 s but omitted semantic replay. The
database alone occupied 720 MB, compared with 534 MB for the active JSONL file and
its archive. Serial writes also favored SQLite. These numbers justify further work.
They cannot establish safety, macOS performance or the historical cause of a failed
launch. The prototype is test-only. No application state changes format in this PR.

## What the restart reproduction proves

The maintenance coordinator [waits for the child](../src/cli/strigoi-maintenance-local.ts)
for up to 180 seconds. On the automatic rebuild path a spawn failure or observed exit without
a listener permits [restoration of the verified backup](../src/cli/strigoi-maintenance.ts).
An unresolved deadline holds the request for reconciliation. The terminal rollback and
restored image identify a failed launch. The child PID on that completed receipt belongs
to the restored process. The old broker and its replacement can both write to the same log.

The original message at `cb3dd02` occurs in
[`Publication::write` and `recover`](https://github.com/Brandon1138/cyberdeck/blob/cb3dd021d4a22adf56ac0c7d31ef40e2b24c9f6b/native/broker/src/store/coordination_write/publication.rs).
The guard before write compares the selected version with the descriptor and path.
After write it checks exact growth. After sync and close it compares the descriptor's
post-write version with the path. Recovery separately checks the pending write's
identity, length, prefix of expected append bytes and version across its own barrier.
An ordinary replay conflict has a different message. A new process starts with no in-memory
uncertain append. A startup write, including a liveness correction, can fail before listen.
A resident already recorded as disconnected at the same generation does not by itself
require a write. Shutdown can also drain earlier observations. Without a per-line PID,
time or failed guard, the historical message cannot distinguish these possibilities.
No evidence establishes overlapping writers, a specific filesystem behavior, a changed
binding or a causal link to earlier catalog or disk errors.

The [two-process fixture](../native/broker/src/lifecycle/resident_tests.rs) prepares and
detaches a synthetic shell PTY, shuts down its broker, and exchanges data while detached.
While the broker is offline it seeds a connected observation for a controller without a
binding. This forces the replacement to persist one disconnect, even with no workers.
After the writer's post-write descriptor stat and before its real fsync, a test hook sets
the mtime to the Unix epoch. This models one metadata change without changing file bytes.
The scaled variant adds sparse, receipt-heavy v1 transactions until the file exceeds
337 million bytes. The storage comparison uses a different, mixed workload.

With the unpatched production code (reproduction revision `51c3c2f`), both sizes produced
`Worker coordination journal changed during publication` and the child exited before listen.
The fixture changes the timestamp deterministically. Size alone is unnecessary for that
failure. The Linux experiment does not identify an APFS trigger.

### Why the correction is bounded

The pre-write version and path check and exact append length remain mandatory. A failed
write, sync or close still returns an error. Only a **successful** sync and close followed
by a changed stamp enters a single confirmation under the existing publication fence and
journal exclusion.

1. Require the same device, inode and expected length, a private regular file owned by the
   effective user, unchanged group, mode 0600 and one link. Reopen without following symlinks.
2. Stream the complete file through SHA-256. The expected digest comes from the original
   validated raw bytes, extended by the exact serialized lines in this selection. A newly
   created file starts at the empty hash. Re-encoding normalized records could lose historical
   byte differences. A repaired tail or checkpoint invalidates this proof for the batch.
3. Require a stable descriptor and path across the scan. Sync and close again and check
   the final path without following links. Only then publish the updated version and
   projections. Never repeat the mutation. A failed second barrier leaves the authenticated
   version pending for normal retry. A second version change fails closed.

This adds one incremental hash of each new line. A discrepancy can cost one additional
streaming scan and sync. It does not relax the single-writer assumption or try to secure a
host against a malicious account owner. The public error code remains `JOURNAL_CHANGED`
with a guard-specific message suffix. The successful confirmation emits a tracing event
when a subscriber is configured. The default executable does not install one.
A follow-up should record PID, phase, elapsed time and which fields changed in the
default startup log, without recording payloads. Also review multi-commit operations
across a checkpoint. The existing maintenance path re-stats the file. The ordinary
batch loop stops there and the new byte proof never crosses that boundary.

### Verify with disposable state

Run these commands from the repository root. For the before/after comparison run the
first two Cargo commands on `51c3c2f` in a separate worktree, then on the proposed
head. Both tests must fail before listen on the former.
No installed broker or provider is needed.

```sh
export CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
cargo test --locked --manifest-path native/Cargo.toml -p cyberdeck-broker --lib \
  lifecycle::resident_tests::startup_liveness_survives_timestamp_drift -- --nocapture
cargo test --locked --manifest-path native/Cargo.toml -p cyberdeck-broker --lib --release \
  scaled_startup_liveness_survives_timestamp_drift -- --ignored --nocapture
cargo test --locked --manifest-path native/Cargo.toml -p cyberdeck-broker --lib -- \
  publication_drift leases::tests::publication leases::tests::batches
pnpm exec vitest run tests/cli/strigoi-maintenance*.test.ts
```

The corrected fixture requires exactly one recovered observation with its receipt, adoption
with the same session, incarnation, generation and supervisor, a different broker PID,
one provider fixture launch and a fresh challenge response from the original shell.
The [storage tests](../native/broker/src/store/coordination_write/journal/tests/publication_drift.rs)
also require refusal on stale selection, different bytes in either prefix or new line,
truncation, extra growth, replacement, hard link, symlink, permission loss and renewed drift.
They exercise separate in-process registries contending on the same SQLite sidecar.
The forced drift and the signed launcher tests are separate experiments. Only the
native test binary includes the before-sync hook.
Use the [CLI and signed relay harnesses](strigoi-maintenance-acceptance.md) separately for
the real launcher and approval path. The deadline regression advances a test clock.
No production timeout or approval rule changes.

### Observed on the Linux fixture host

| Experiment | Observation |
| --- | --- |
| Unpatched write with timestamp change | Both the small and scaled replacements exited before listen with the original error. The scaled release child failed after 6.69 s. |
| Corrected write with the same change | The small case passed. Three consecutive 337,007,569-byte release runs reached the socket in 12.34 s, 7.91 s and 7.72 s. All three passed the disconnect count, identity and fresh reply checks. |
| Publication, retry and batch tests | All 12 regular tests passed in release. The separate throughput test in that module is opt-in. |
| CLI and signed 501 | All 79 maintenance tests passed. The private launcher upgraded between distinct Linux builds under a signed request with no other sessions. The default harness also exercised refusal and a signed stop of a synthetic bystander. |

An earlier scaled run reached listen and adoption, then read the shell's output
between file creation and the write. The fixture now waits for a separate marker
after the write and still compares the exact reply. An early signed test also
encountered an unavailable status at the bystander preflight under load. It failed
closed. The rerun passed. The cause of that preflight failure remains unknown.
These tests use synthetic histories, shell or scripted providers, private sockets
and an in-memory relay. They do not model APFS, the full instruction history,
live credentials, device power loss or the original session.

## What has accumulated

Under the [v1 contract](architecture/worker-coordination-journal.md), one line
carries a whole mutation, history is inspectable, and Rust and TypeScript can read the same
state. Only an unterminated final fragment can be ignored. Every committed transaction ID,
audit and receipt must survive.

Repository history at `cb3dd02` shows several different engineering problems.

| Commit | Change |
| --- | --- |
| `d97a9a5`, `f5b4a0b` | Introduced lease ownership and then protected immutable origin during legacy migration. |
| `71abb3b` (#146) | Streamed records, checkpointed snapshots and serialized file replacement across processes. |
| `21d7653`, `40a6d71` | Reused validated prefixes and live ownership, then handled ambiguous close and a tail repair race. |
| `b2da68d` (#182) | Introduced the native publication fence and its pending-write recovery. |
| `803988c` (#183) | Shared one native startup writer. Avoided a redundant chmod that changed ctime and forced replay. |
| `2261bd4` (#185) | Built the disposable SQLite reader during the validated startup fold. |

These commits document fixes and performance work. They cannot establish a count of user
outages. The worker **turn ledger** in #156 and the **session catalog** in
`store/session_write.rs` are separate stores.

### Why startup is exposed

Paths below are relative to [native/broker/src](../native/broker/src). In
[lifecycle/mod.rs](../native/broker/src/lifecycle/mod.rs), writable startup takes
`broker.lock.sqlite`, loads notifications, opens best-effort activity, initializes transcripts
and configuration, gathers resident protection evidence and recovers the retained session catalog.
For a pinned resident, `StrigoiStore::startup_evidence` calls `verify_continuity` and
[`capture_sources`](../native/broker/src/store/strigoi/sources.rs). This can read linked
coordination evidence and instructions **before** catalog retention and the writer's own
replay. A continuity error holds evidence and suppresses destructive retention. Timing the
writer alone therefore misses part of a supervised restart.

After registry setup and best-effort Fleet seeding the broker completes these steps before bind.

1. `Writer::startup` validates the coordination journal and builds the writer and disposable
   reader projections. Activity reconciles from that selection.
2. Legacy worker migration runs against retained sessions. `observe_recovered` uses recovered
   registry records and current bindings. Either can commit a mutation. For example, a changed
   controller session or generation can require liveness with zero active workers.
3. The configured feed recovers launch instructions, starts catch-up and worker observation,
   then recovers pending instructions. Control starts before listen. Resident startup follows
   bind and the started event. Shutdown drains observers and outstanding writes before releasing
   broker ownership.

`store/files.rs` already uses SQLite `BEGIN IMMEDIATE` on an adjacent **lock file**.
The authority remains JSONL. The lock serializes cooperating processes while the native
writer selects, decides, appends, syncs, closes and considers maintenance. A separate
in-process fence blocks ordinary shared replay and mutation during uncertain appends.
Evidence-only readers can fall back to disk without publishing a mutation. Device, inode, length, timestamps,
prefix hashes and exact pending bytes serve different purposes. Eliminating a timestamp check
or increasing the launch deadline would leave the underlying publication problem.

A cold selection parses history even for one live controller. Validating a cached own append
can still hash the entire file. At 64 MiB a checkpoint can add two scans and a candidate write
under exclusion, even if it saves too little to install. It retains all transactions, audits
and receipts and archives the prior inode on replacement. Consequently neither disk use nor
replay work is bounded by the number of workers. An archive consumes space but contributes no
records to ordinary replay. Instruction recovery still has its own cost.

## Options

| Option | Useful gain | Cost or unresolved failure mode |
| --- | --- | --- |
| Harden v1 | Small release, unchanged rollback. Report the failing stage and whether identity, size, mode, time or bytes changed, with PID and elapsed time. | Full replay, uncertain append recovery and publication across caches still belong to Cyberdeck. |
| Segmented log with durable snapshots and a rebuildable index | Seal immutable segments by length and digest. Fsync a snapshot at a committed sequence, then atomically replace a synced manifest. Rebuild a bad index from verified segments and replay only the active suffix when proofs match. | Needs fencing of legacy writers, crash-safe segment retirement, a transaction ID and receipt index, and proof the old bytes still match. Verifying every segment still reads history. Compaction cannot expire receipts. |
| SQLite with the history and its indexes in one transaction | Commit the decision, searchable result and evidence together. Use a single read snapshot for a query. Avoid rebuilding every in-memory map at boot. | Schema and migration obligations, extra index and WAL bytes, checkpoint stalls under long reads, and a new downgrade boundary. Physical integrity alone cannot validate a lease. |

Prefer SQLite if the gates below pass. Keeping a writable side index alongside writable JSONL
would create two separate commit points. A shadow index can measure parity while v1 remains
the only writer. Existing [Matters storage](../native/broker/src/store/matters.rs) provides
a local pattern for strict tables and durability. The scratch database in
`projection/sessions/history.rs` deliberately disables sync and journaling and must stay disposable.

## Proposed coordination database

**Ownership.** Retain the broker lifetime lock, including shutdown drain. One blocking writer
owns the database connection, checkpoint policy and bounded admission queue. All mutations,
including startup, flow through it. Keep the existing binding and resident admission gates in
a fixed order before storage. Give readers short read-only transactions pinned to a committed
sequence. Recheck a stale decision under the writer or reject it. A process, cache or shadow
reader cannot claim ownership from a PID, timestamp or cached lease. Keep session, instruction,
maintenance and approval stores separate. A coordination commit cannot attest to an external
side effect.

**Schema.** Use a private database with an application ID, `user_version`, an immutable store
UUID, migration history, a validator version and a committed high-water sequence. Require
strict types, explicit nullability and foreign keys. Refuse an unknown schema, missing selected
database or mismatched identity. An empty store requires explicit initialization.

| Logical table | Key and contract |
| --- | --- |
| Transactions | Increasing sequence, unique transaction ID, format version, exact envelope bytes and digest. This ordered history is canonical within the database. |
| Audit and receipt occurrences | Transaction sequence and array position, with external IDs indexed. Preserve every occurrence. Keep a separate latest receipt per mutation ID referencing its occurrence. |
| Current subjects, events, checkpoints, liveness and handoffs | Key respectively by subject, event, worker plus correlation, controller and handoff. Preserve first sequence and array position for stable order, latest revision for state, and the historical maximum event ordinal. |
| Query indexes | Session and creator/controller evidence, worker plus ordinal and tie order, pinned/active events, recipient and pending order. Derive rate and sequence state from the same revisions as v1. |

The distinction is observable in the committed
[checkpoint fixture](../native/broker/tests/oracles/p2-coord/checkpoint.jsonl). Its 70
transactions contain three audits sharing one audit ID, three receipts sharing one mutation
ID, and ten event revisions for five event IDs. A uniqueness constraint on the historical
audit or mutation ID would reject valid input or discard evidence.

**Commit and recovery.** In one immediate transaction, recheck current admission, identity,
lease version, token and mutation rules. Look up the mutation ID, enforce the existing
operation and request-hash rules (including legacy handoff hashes), and validate matched
results before replay. Never synthesize missing approvals or restore volatile credentials at
startup. Write the validated transaction and all affected rows together. Publish caches,
notify and reply only after durable commit. Keep ordered, retryable delivery keyed by the
existing durable IDs. On ambiguous commit, fence affected reads and effects, reopen under
ownership and reconcile the same ID and exact expected result before retrying. Unresolved
evidence holds. A failed notification never reverses a committed mutation.

**Durability and integrity.** Permit WAL on qualified local filesystems. Verify actual mode,
`synchronous=FULL`, foreign keys and, on macOS, `fullfsync=ON` on the writer. Require a build
with the WAL-reset fix before enablement. The bundled header in the locked `libsqlite3-sys 0.35.0`
reports 3.50.2. [SQLite’s WAL guidance](https://sqlite.org/wal.html#the_wal_reset_bug) lists
3.51.3 and later, with backports 3.50.7 and 3.44.6. This is a future dependency gate, unrelated
to v1 publication. See [SQLite’s durability settings](https://sqlite.org/pragma.html#pragma_synchronous).
A separately qualified rollback journal with `synchronous=EXTRA` is an alternative where
read contention is acceptable. Refuse unsupported filesystems or unexpected mode changes.

At open, check the selected identity and schema, run `integrity_check` and `foreign_key_check`,
then verify contiguous sequence and digests covering both ordered history and materialized
state. Update affected row digests and counts inside each commit and verify independently
at startup. A changed validator requires revalidation.
Until equivalent validation is proven, retain a full semantic pass. Count that cost in startup.
Detect unexpected file replacement or another writer and stop admission. A digest stored
beside data protects against accidental inconsistency within a trusted local account. It cannot
authenticate an arbitrary replacement of all state.

Use mode 0700 for state directories and 0600 for the database, sidecars and backups. Schedule
passive WAL checkpoints on the writer, monitor busy readers, uncheckpointed frames and free
space, and bound reader lifetimes. Apply backpressure before disk exhaustion. Reserve
truncating checkpoints and space reclamation for quiescent maintenance with verified headroom. WAL checkpointing never
deletes application history. Use the [SQLite backup API](https://sqlite.org/backup.html), verify
the restored copy and retain the original. Never unlink the WAL or copy an active main file alone.
On corruption preserve all evidence, block mutation and compare the latest verified sequence
against receipts. An older backup alone cannot justify reopening for writes.

## Migration and rollback protocol

1. **Ship compatibility first.** Make Rust, TypeScript, evidence readers, activity references,
   offline tools, launchers and the rollback build understand the selected store or refuse it
   before any writes. A side marker ignored by an old binary is insufficient. Block cutover if
   any writer or automatic rollback target can bypass the fence. In particular, the v1
   TypeScript `WorkerCoordinationStore.append` takes the journal lock without replaying first.
   Upgrade direct appenders to check the selector under that lock before opening the file.
2. **Shadow import.** Under the broker and v1 journal locks in that order, capture a stable
   source digest and committed LF boundary. Preserve the private original including any torn
   suffix. Import only committed lines through existing validators into a new private generation.
   Reject any committed corruption, duplicate transaction or unsupported nested version.
   Preserve exact bytes, omitted fields, deeply nested results, ordering and repeated revisions.
   Archives stay separate. Recheck the source before installation. Shadow results grant no authority.
3. **Compare and select.** Compare full replay, all receipts and audit occurrences, queries and
   subsequent decisions against both v1 readers. Quiesce, catch up and repeat if the source moved.
   Verify the closed and reopened database and sync files and directories. One possible selector
   is a single versioned record installed atomically at the old JSONL path that v1 replay rejects
   as unsupported. Bind it to a fixed private generation and UUID. Sync its parent before admitting
   writes. Any missing, extended or inconsistent selector with migration evidence holds recovery.
   Test old direct appenders separately. The selector alone cannot prevent an unvalidated append.
4. **Roll back safely.** Before selection, discard only the private candidate. After selection,
   roll the binary back to a reader of the selected schema. For a required v1 downgrade, freeze
   writes, export **through the latest committed sequence** to a private v1 file, replay with
   both readers and verify parity before sync, atomic replacement and directory sync. Retain the
   database. Keep new transactions v1-representable throughout this window. Refuse downgrade on
   any loss. A stale pre-import copy would erase later decisions.

## Proposed release gates

- **Functional.** Zero response, order, receipt or ownership mismatches on the checked-in
  `p2-coord`, `p2-replay`, `p2-startup` and resident fixtures and randomized mutation streams.
  Include repeated IDs, stale leases, contested ownership, transfer and acknowledgement retries,
  checkpoint correlation, pinned events and terminal workers.
- **Safety.** Race two processes and stale readers. Exactly one broker owns writes. Reject
  altered requests, approvals, channels, generations and targets under the existing rules.
  Inject process death before and after each commit, checkpoint, backup and selector transition,
  plus short writes, I/O errors, disk full, same-size edits and replacement. Every acknowledged
  mutation survives exactly once. Every other outcome resolves to a complete transaction,
  absence or explicit hold. No automatic redelivery of ambiguous effects.
- **Scale.** On matched hosts run at least 20 alternating starts per implementation at 337 MB
  of coordination plus 229 MB of instructions and at 1 GiB of coordination. Include a separate
  546 MB archive, high receipt retention, reader pressure and uncheckpointed recovery.
  Require p95 time to a healthy socket within 60 s and 120 s respectively, p95 coordination
  startup at most half that of v1, no increase in peak RSS and at most 10% regression in
  durable mutation p95 latency or throughput. Report CPU, tail latency, database plus WAL
  growth and maximum migration headroom. Include all integrity work. A storage microbenchmark
  cannot pass this gate.
- **Migration.** Repeat import and downgrade, including post-cutover writes, under every crash
  boundary. Require byte-exact committed export and equivalent replay, verified backups, zero
  archive consumption, and a demonstrated refusal by old writers and incompatible rollback builds.
- **Operator verification.** Pass the [isolated CLI and 501 checks](strigoi-maintenance-acceptance.md)
  with distinct old and new binaries first. Leave the [signed macOS restart](strigoi-maintenance.md)
  to Brandon under a fresh, explicit approval. Verify the intended digest, one healthy listener,
  unchanged supervised session and generation, acknowledged adoption, fresh remote response,
  unchanged obligations and no duplicate provider. Exercise forced rollback only on a disposable
  fixture. A timeout or uncertain ownership must stay held under the same request ID.

## Operator checklist for a later macOS trial

A code review or test run grants no restart approval. Keep the serving installation
untouched until the operator explicitly chooses a maintenance window.

1. Confirm that the checkout used by the launcher contains the reviewed revision with
   no unintended local changes. Preserve the running executable and rollback path.
   Record the broker PID, resident session ID, provider PID, generation, incarnation,
   ownership, readiness and all active sessions. Stop on a hold or identity mismatch.
2. Use a fresh request through the [paired 501 flow](../contrib/workspace-operator/PILOT.md#restart-cyberdeck-from-chat)
   with `stopOtherSessions=false`. Review the entire challenge, including the stopping
   count. Sign only that exact request within its validity window. If other sessions
   block it, wait for them to finish unless separately authorized to end them.
3. Follow that request through completion. Check the original ID, the new listener PID,
   the installed digest against the staged digest and the acknowledged adoption against
   the original supervisor and resident identity. Require one provider, expected workers,
   no duplicate outstanding work and a fresh reply from the same conversation.

```sh
cyberdeck strigoi maintain --request-id "$request_id" --status
cyberdeck broker status
cyberdeck strigoi status
cyberdeck list --json
```

On an unresolved outcome keep the same ID and artifacts for reconciliation. On rollback,
verify the known-good digest, listener and original conversation and stop. Preserve the
private receipt and the failing phase locally. Do not retry under a new ID, delete a lock,
edit an authority file or force a live failure to test rollback.
