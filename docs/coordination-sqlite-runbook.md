# Worker coordination storage runbook

**Release position — keep JSONL authoritative.** Use these procedures on disposable
synthetic state. Production cutover requires the [release gates](coordination-storage-review.md#proposed-release-gates)
and separate operator authorization. A signed broker restart grants no permission to
change storage. The maintenance coordinator never performs an automatic migration.

The [optimization evidence](coordination-optimization.md) and
[independent restore drill](coordination-backup-rehearsal.md) describe the
latest test scope. A fresh generation uses 8 KiB SQLite pages. A preexisting
4 KiB store stays in that format. Do not vacuum a selected store to change its
geometry. A receipt lookup that disagrees with the validated history holds
the registry. Preserve the complete generation, stop admission and investigate
the mismatch. Only a fresh, fully validated owner may resume.

## Establish the authority

Paths below are relative to the private state's `orchestration/` directory. The native
broker takes `broker.lock.sqlite` at the state root, then the v1 journal lock. Every
offline action uses the same order and requires the broker to be stopped. Never remove
locks, kill a listener to proceed, or run a transition during a handoff.
During broker replacement the lock can be vacant between processes. All actions
except `verify` also refuse to proceed while either `strigoi-maintenance/current.json`
or `strigoi-maintenance.json` exists at the state root. Resolve that same maintenance
request through the supported CLI. Never remove these records to bypass the check.

| State | Authority and action |
| --- | --- |
| Regular `worker-coordination-v1.jsonl`, no control files | JSONL. Missing v1 means empty on a **new** root. Stop if history was expected. |
| Regular v1 and `coordination-sqlite.shadow` | JSONL. A disposable database mirrors broker writes. Verify offline before trusting the comparison. |
| v1 symlink to a private generation directory plus matching `coordination-sqlite.guard` | SQLite. Only a compatible native broker may serve. The TypeScript store refuses direct replay, append and cached evidence access. |
| Regular v1 plus guard | Interrupted transition. Freeze all clients. See `recover` below. |
| Missing v1 with a remaining generation or shadow control | Possible selector loss. Direct reads and writes must refuse, even if the guard is gone. |
| Any other combination, missing selected database, unexpected ownership, incompatible schema or integrity error | Hold. Preserve all evidence and investigate. Never initialize over a missing authority. |

The marker binds the generation UUID and the database device and inode. The directory
`coordination-sqlite-<uuid>/` contains `store.sqlite`. Activation also saves
`source.jsonl`, including any uncommitted suffix. It becomes stale on the first new
commit. The selected database's ordered history contains every committed envelope.
Receipt occurrences and current projections refer to that history. Existing session,
instruction, activity, approval and relay stores remain separate. A committed receipt
does not prove delivery of a message or completion of a provider action.

## Rehearse on a private fixture

From the integrated checkout, use the locked dependencies, Node 24.18 and Python 3.
Build both binaries separately. `v1` must point to a trusted, supervisor-capable **test**
build of the corrected JSONL branch. Never use an installed executable or production root.

```sh
export CARGO_TARGET_DIR="$PWD/native/target"
cargo build --offline --locked --manifest-path native/Cargo.toml -p cyberdeck-broker
pnpm check && pnpm build
pnpm exec vitest run tests/persistence/worker-coordination-*.test.ts \
  tests/cli/strigoi-maintenance*.test.ts tests/orchestration/instruction-queue.test.ts
node --test contrib/workspace-operator/pilot-maintain.test.mjs
CYBERDECK_TEST_PREVIOUS_BROKER="${v1:?set v1 to the previous test binary}" \
  CYBERDECK_TEST_SIGNED_SOLO=1 node --test scripts/prove-strigoi-cli.mjs
CYBERDECK_TEST_COORDINATION_STORE=shadow CYBERDECK_TEST_SIGNED_SOLO=1 \
  node --test scripts/prove-strigoi-cli.mjs
CYBERDECK_TEST_COORDINATION_STORE=activate CYBERDECK_TEST_SIGNED_SOLO=1 \
  CYBERDECK_TEST_V1_BROKER="$v1" node --test scripts/prove-strigoi-cli.mjs
CYBERDECK_TEST_COORDINATION_STORE=incompatible CYBERDECK_TEST_SIGNED_SOLO=1 \
  CYBERDECK_TEST_V1_BROKER="$v1" node --test scripts/prove-strigoi-cli.mjs
CYBERDECK_TEST_COORDINATION_STORE=rollback CYBERDECK_TEST_SIGNED_SOLO=1 \
  node --test scripts/prove-strigoi-cli.mjs
node --test scripts/prove-501-native.mjs
```

For a generation written by the pre-optimization candidate, set
`prior_sql` to a separately compiled test binary from `8768ee7`. This
variant checks the header with both brokers stopped on each side of the
signed upgrade. It refuses a predecessor that did not create 4 KiB pages.

```sh
CYBERDECK_TEST_PREVIOUS_BROKER="${prior_sql:?set prior_sql to the earlier SQL test binary}" \
  CYBERDECK_TEST_PREVIOUS_4K=1 CYBERDECK_TEST_COORDINATION_STORE=activate \
  CYBERDECK_TEST_SIGNED_SOLO=1 CYBERDECK_TEST_V1_BROKER="$v1" \
  node --test scripts/prove-strigoi-cli.mjs
node --test scripts/prove-coordination-backup.mjs
```

The first signed run exercises the v1 upgrade. The next two use the candidate on both
sides unless a distinct SQLite-compatible `CYBERDECK_TEST_PREVIOUS_BROKER` is supplied.
Repeat the successful paths without `CYBERDECK_TEST_SIGNED_SOLO` to exercise refusal
and explicit bystander stop. The private harness checks the build failure path,
request ID, generation, incarnation, provider identity, a new PTY reply, delayed
publication of the terminal receipt and exactly one startup disconnect with its
receipt after returning to JSONL. A second challenge checks the same boot counter
and provider parent PID against the recorded supervisor.
It seeds a queued instruction with an uncertain delivery attempt and an acknowledged
instruction. The former must stay queued with an explicit hold. The latter must
survive without a new submission or state change.
A newly configured resident can be passive with no packet to acknowledge. A live
resident's acknowledged adoption requires separate proof. The activation run also
compares two historical fixtures byte for byte and through TypeScript replay, exercises
the old direct append path and, with `CYBERDECK_TEST_V1_BROKER`, tests legacy refusal
and successful startup after downgrade.

The `incompatible` scenario stages the old v1 image with SQLite selected. It must abort
before shutdown, reattach the original provider under the original broker and leave no
hold. The `rollback` scenario uses a fixture executable that forwards both probes to
the compatible build and exits before opening state on actual launch. It requires
a definite failed launch, the exact terminal failure receipt, the original digest
restored under a new PID and a fresh reply from the same provider. Only the binary
is rolled back. Store downgrade is a subsequent offline operation.
See [maintenance acceptance](strigoi-maintenance-acceptance.md).

## Why the launcher must check compatibility

Two isolated Linux trials before adding the compatibility check showed that a v1-only
replacement can persist a resident `continuity-evidence-unavailable` hold while
reading startup evidence, **before** the v1 writer rejects the directory with
`EISDIR`. In both trials the compatible rollback image opened a listener but could
not reattach. The original request remained unresolved. This is a distinct
synthetic failure mode. It does not establish the cause of the earlier v1 outage.

Use the updated CLI for all maintenance. On selected SQLite the CLI checks the
selector and probes the trusted running image before prepare. After detach and build
it checks the verified backup and candidate before shutdown. The capability probe
`--coordination-store-version` must return exactly `cyberdeck-coordination-sqlite-v1`
and a newline. Any unsupported candidate follows the existing abort path. The
capability check establishes format support only. The trusted build, identity,
digest, ownership, supervisor and exact approval checks still apply. Unmodified
launchers and manual swaps can bypass this protection. **Do not activate** while
any such path is available.

## Offline procedure

1. Stop all writers and disable automatic relaunch in the isolated environment.
   Check the expected absolute path, build digests, ownership and authority above.
   Require local storage with reliable locking, rename and sync. Use private directories
   (0700) and single-link files (0600). Reserve space for the original, source copy,
   database and rollback journal, full export, temporary files and all prior generations.
   Include other application growth and a separately verified backup. Stop if headroom
   or a tested recovery path is missing.
2. Preserve a private, quiescent backup of the whole state with links and sidecars.
   Record hashes, transaction count, outstanding work and receipt IDs privately.
   An ordinary copy of selected SQLite state changes inode identity and will be refused.
   Test restoration through a verified v1 export in a fresh isolated root before relying
   on it. There is no operator override to rebind the guard to a copied database.
3. Use the following command form with the reviewed native binary. `verify` may create
   lock files and allow SQLite to recover a hot rollback journal. Stop on any nonzero exit.
   The older `--shadow` flag starts a different immutable broker mode.

```sh
broker="$CARGO_TARGET_DIR/debug/cyberdeck-broker"
"$broker" --state-dir "${fixture:?set fixture to an absolute private synthetic state root}" --coordination-store verify
"$broker" --state-dir "$fixture" --coordination-store shadow
"$broker" --state-dir "$fixture" --coordination-store verify
```

4. Exercise the candidate against the synthetic state using an isolated home, explicit
   private socket and fake provider. Quiesce it again. Run `verify` to compare the
   committed bytes and validate the database. A mirror error cannot undo a JSONL
   acknowledgement. External v1 writes and compaction can invalidate the mirror.
   Preserve the mismatch, investigate and use `off` then `shadow` to rebuild.
   `off` removes the shadow control and leaves the generation for inspection.
5. Only after successful comparison, disable shadow and import a fresh generation.
   `activate` verifies the reopened database before switching the v1 path. Only
   LF-terminated records enter history. Archives are excluded. The shadow is never
   promoted. The broker and its binary rollback target must both support the schema.

```sh
"$broker" --state-dir "$fixture" --coordination-store verify
"$broker" --state-dir "$fixture" --coordination-store off
"$broker" --state-dir "$fixture" --coordination-store activate
"$broker" --state-dir "$fixture" --coordination-store verify
```

6. After exercising new writes, quiesce again. For a v1 downgrade, export through the
   latest commit. The native command validates ordered history, stages and checks
   the export, atomically restores the regular v1 path and syncs before clearing
   the guard. Retain the database. Verify the resulting regular file and compare
   TypeScript replay, receipt IDs, ordering and outstanding work against the captured
   expectations before starting any legacy writer.

```sh
"$broker" --state-dir "$fixture" --coordination-store verify
"$broker" --state-dir "$fixture" --coordination-store downgrade
"$broker" --state-dir "$fixture" --coordination-store verify
```

## Failure and recovery

- If interrupted before publishing the guard, regular v1 remains authoritative.
  An incomplete generation carries no authority. Preserve it and verify v1.
  If interrupted just after the downgrade rename, regular v1 and the guard may
  both exist. With a regular v1 file **and**
  guard only, run `"$broker" --state-dir "$fixture" --coordination-store recover`.
  This clears the guard only after validating the selected generation and matching all
  committed v1 bytes. Follow with `verify`. With a valid symlink and guard, verify
  SQLite and downgrade explicitly if needed. An old binary cannot interpret a
  pending guard beside a regular file. Keep legacy clients stopped throughout.
  If the guard has already been cleared, verify the restored v1 file before use.
- After an interrupted write, preserve the entire generation before recovery.
  An owned startup, offline `verify` or `downgrade` can recover an interrupted
  DELETE transaction. SQLite replays sealed rollback records after preflight.
  If the process exited before the first flush, SQLite can ignore a journal
  whose first twelve bytes are zero. Under an exclusive transaction the broker
  checks the generation, record layout, checksums, every page image against
  main, database integrity, history and projections. Only an unchanged,
  validated store qualifies. The broker renames the unsealed journal to
  `unsealed-<uuid>.journal` in its private generation and syncs the directory.
  Keep this evidence in backups and storage estimates. No reader or active
  append performs this recovery. Empty files, incomplete first headers,
  truncated unsealed records, conflicting images and unknown formats hold
  for inspection. A hot journal can contain an unsealed tail after a spill.
  SQLite alone performs the rollback of its sealed prefix.
- On disk exhaustion, corruption, an unexpected sidecar, an unsupported version or
  mismatched identity, stop admission. Preserve the root, diagnostics and last known
  committed receipt privately. Restore headroom outside the state tree. Never delete a
  rollback journal, edit a selector, rewrite a version or substitute the source copy.
  If verification fails, keep the store held until the latest acknowledged sequence
  can be reconciled. A backup predating a receipt is insufficient.
- This schema uses SQLite rollback journaling (`DELETE`, `synchronous=EXTRA`,
  `fullfsync=ON`). WAL and shared-memory sidecars are refused. Do not enable WAL,
  even for inspection. An unexpected WAL-mode header can cause SQLite itself to
  create sidecars during open, even on a read-only connection, before refusal.
  Preserve all of them. Do not run manual checkpoints, compact history or purge
  receipts. Schema v1 rejects
  unknown versions and unexpected DDL. Future schema upgrades require a separately
  reviewed migration and downgrade proof.
- For an uncertain effect, reconcile the same request ID and exact payload before
  retry. Preserve queue holds and check the existing acknowledgement. Never repeat
  an external action based on storage recovery alone. A failed binary launch and a
  failed storage transition require separate recovery decisions.

Only Brandon can authorize the later [signed macOS check](coordination-storage-review.md#operator-checklist-for-a-later-macos-trial).
Require the expected binary digest, one healthy listener, original session, generation,
incarnation, provider and supervisor, matching readiness and adoption, one fresh remote
reply and no duplicate or lost work. Keep unresolved outcomes held under the same ID.
