# Worker coordination SQLite qualification

**Release decision — keep corrected JSONL in service.** This candidate integrates
SQLite with the writable native broker. It is suitable for isolated qualification.
Do not activate it on an operator installation or enable shadow writes by default.
The [runbook](coordination-sqlite-runbook.md) covers synthetic rehearsals, recovery
and downgrade. The [measurements](coordination-qualification-benchmark.md) explain
why faster durable mutations alone do not justify switching.

## What changes

The original [incident analysis and gates](coordination-storage-review.md) still
apply. Timestamp drift after a successful v1 sync reproduced the publication error.
The incident log does not identify the failed guard or prove that mechanism was
responsible. Keep the separately reviewable v1 repair and its strict byte proof.
The selected database bypasses that file append path. It has its own integrity,
ownership and commit checks. Selecting it cannot repair a corrupt input journal.

The broker still acquires its lifetime lock before opening state. It resolves the
authority and allows SQLite to recover an interrupted transaction before continuity
evidence is read. Session recovery, retention, activity, instructions, resident
supervision, lease migration, startup liveness and notification recovery still run.
The listener opens after recovery. A database open or a quick status query cannot
represent that startup cost.

| Authority | Decision and recovery rule |
| --- | --- |
| Default v1 | The original broker mutation queue decides against a validated v1 cut. Acknowledgement still requires the JSONL durability barrier. |
| Explicit mirror | v1 commits first. The broker mirrors the same envelope under the same exclusion lock. Reopening a mirror verifies the entire committed history. A changed prefix, external writer, compaction or mirror I/O error can require an offline rebuild. A mirror can lag and never answers a query or grants a lease. Activation always builds a fresh generation. |
| Explicit SQLite | The v1 name points to a private generation directory. A second marker must agree on generation, device and inode. A registry pins its selection. Writers retain the original publication and coordination locks. The database transaction rechecks the validated tip and connection change counter before committing. Standalone migration and lease helpers must also own the broker lock. |
| Interrupted or ambiguous | Fail closed. A lost acknowledgement fences later mutations, warmed pages and registry ownership lookups. Restart under exclusive ownership and submit the same request identity. Compare the original operation and hash where the v1 method requires them. Never assume a missing reply means the effect did not happen. |

### Transaction boundary and recovery cost

An ordered history record holds the exact transaction body. The unique transaction
ID, all event, audit, receipt, checkpoint, handoff, liveness and subject occurrences,
first and latest revision pointers, maximum ordinal and generation-bound SHA-256
chain advance in one SQLite transaction. Positions distinguish multiple entries
in one envelope. A mutation ID can have historical occurrences. Replacing them with
a unique constraint would change replay. The same service code still resolves
receipt retries and conflicting payloads before an append. Local credentials,
effect delivery and the instruction journal retain their existing boundaries.
There is no cross-store exactly-once guarantee.

On open, verify the application ID, schema version, validator version, exact schema,
generation and file extent. Before serving a writer projection, run SQLite integrity
and foreign-key checks, decode the raw history with the broker validator and verify
the sequence, digests, import boundary, occurrences and first/last pointers. The
chain detects inconsistencies. It does not authenticate a malicious rewrite, or
detect restoration of an entire old, internally consistent state tree.

This is the first schema. Unknown or modified schemas hold. There is no implicit
DDL upgrade. For a future version, qualify a reader for both schemas, import a
quiesced verified export into a new generation, prove full replay in both directions
and retain the old generation until rollback qualification. Stop if a newer field
cannot be represented. The existing version can downgrade only to v1 JSONL.

The writer uses the existing bundled SQLite with rollback journaling in DELETE mode,
`synchronous=EXTRA`, `fullfsync=ON` and foreign keys enabled. This avoids the
[WAL reset issue discussed in the review](coordination-storage-review.md) on this
dependency. WAL and shared-memory sidecars are refused. No WAL checkpoint runs.
A long reader can block a commit. An ambiguous error requires reconciliation.
Quiesce before backup or storage reclamation. Keep the entire directory and any
hot journal. Neither history pruning nor automatic generation deletion is enabled.
A switch to WAL requires a reviewed fixed SQLite version and separate tests for
busy readers, checkpoints, power loss and bounded growth.

## Why a binary rollback needs a separate check

On a private signed rehearsal, an old broker encountered the directory at the v1
path and refused to open it as JSONL. **It had already recorded a continuity
hold.** The restored compatible broker could listen, but the supervisor could not
complete reattachment. A pathname fence protects coordination bytes and cannot
protect every earlier side effect of launching an incompatible broker.

The maintenance CLI therefore verifies the selected store and checks support in
trusted artifacts with `--coordination-store-version`. The probe does not open
state. Staging still follows preparation. If the candidate is incompatible, unwind
through the verified original before shutdown. A binary rollback after a definite
launch failure must use a compatible backup. An ambiguous launch, changed identity
or interrupted selection stays held. This protects the upgraded maintenance route.
An old launcher or manual invocation can bypass it. Inventory and upgrade every
launcher and rollback image before any future cutover.

## Reproducing the regression checks

Run the [offline rehearsal](coordination-sqlite-runbook.md) for the native CLI,
signed relay and legacy-reader paths. With the pinned Rust toolchain and installed
Node dependencies, run the following from the repository root.

```sh
cd native
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
CD_BENCH_TS=1 cargo test --locked -p cyberdeck-broker --lib benchmark::integrated::compatibility
CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 \
  cargo test --locked --release -p cyberdeck-broker --lib -- \
  scaled_sqlite_startup_disconnect_preserves_conversation \
  scaled_startup_liveness_survives_timestamp_drift --ignored --nocapture --test-threads=1
```

The scaled rehearsal uses a 337 MB v1 seed, a supervised fake provider, a broker
outage and a new listener. The JSONL arm injects timestamp drift at the original
sync boundary. The SQLite arm imports offline **before the first launch**. The
first broker commits a connected observation through its own selected writer.
Between processes the test requires an attempted downgrade to fail because the
handoff is outstanding. It then requires exactly one recovery disconnect and its
receipt, the same session, generation, incarnation and supervisor, one provider
launch and an answer that depends on the original conversation.

The timer covers replacement process start through socket connection. It excludes
import, full signed maintenance, the separate instruction workload and the historical
archive. This seed differs from the high-receipt
[storage workload](coordination-qualification-benchmark.md). Do not combine samples
or use an earlier run which selected SQLite between broker processes.

The SQL path also runs the activity stream and cursor oracle from `p2-replay` and the
`small` and `retirement` histories from `p2-startup`. The latter compare the complete
downgraded v1 tree with the existing TypeScript digest after two native recoveries.
The signed isolated tests cover compatible replacement, early refusal of an
incompatible image and definite pre-listener failure with compatible rollback.
A status probe can still refuse under CPU contention. Preserve that refusal and
reconcile the same request before further action.

## Qualification gates

| Gate from the original review | Evidence and disposition |
| --- | --- |
| Functional | **Partial.** Exercise the existing TypeScript service oracle on selected and mirrored storage, compare exact exports and check generated repeated and conflicting reports, historical revisions, RPC handoff and acknowledgement. Require full parity on every supported historical fixture and randomized long-running mixed production scenarios before release. |
| Safety | **Partial.** Test independent processes at both sides of COMMIT and four selector boundaries, stale writers, busy readers, disk full, schema and projection damage, mode and inode changes, ambiguous acknowledgement and a held queue. Remaining work includes device-level short writes, actual power loss, failures at every file and directory sync, backup restore and an extended multi-client soak. |
| Scale | **Fail.** The measured 337 MB median coordination startup did not halve and peak memory increased. The required 20 alternating starts per backend at both 337 MB and 1 GiB with the 229 MB instruction load, separate 546 MB archive and reader pressure are still required. Measure p95 healthy socket within 60 and 120 seconds respectively, at least 2× improvement in coordination p95, no RSS increase and at most 10% regression in durable p95 or throughput. |
| Migration | **Partial.** Rehearse historical committed-byte import, post-selection writes, exact export, both readers, repeated cycles, stale-backup refusal and interrupted transitions. A copied database changes inode identity. No supported automatic restore can rebind that copy. Require verified independent backup recovery, a complete fault matrix and a compatible tool inventory. |
| Operator | **Pending.** Synthetic signed maintenance, preserved supervised identity and instruction holds are functional evidence only. Hosted tests cannot verify an installed macOS broker, filesystem barriers, real resident adoption or a remote reply. Brandon alone can authorize a later live trial after the other gates pass. |

## Next implementation decision

Retain the integrated service and import tests. The present design still pays for
full validation and reconstructs the in-memory decision projection on each process
start. It also stores the original and the indexed history. Optimize the startup
path before proposing a switch. Measure the cost of validation separately from
materializing the reader and writer. Test a bounded, verified projection and
incremental catch-up against the same corruption cases. Do not skip integrity
work simply to hit a deadline. Budget for retained generations, verify independent
backup restoration and qualify recovery after a true host crash. Keep the version
and receipt contracts stable throughout.
