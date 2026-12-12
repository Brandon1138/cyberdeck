# C · Coordination archives

Branch `perf2/c-coord-archives` at `86dea65753eb881148aa14ceb0a3102e04e94e7d`. Uncommitted additions only. Orchestrator owns commit. No broker runtime changes, live state access, Cyberdeck CLI or MCP calls, installs or dependency edits.

- `scripts/coordination-archives.ts` implements recursive inventory, verification and optional offline moves.
- `tests/scripts/coordination-archives.test.ts` exercises temporary synthetic state including a checkpoint created by WorkerCoordinationStore.
- `handoffs/perf2-20261212/c-coord-archives.md` is this handoff. Existing `REPORT.md` untouched.

## Operator dry run

Use Node 24. Set `STATE_DIR` to an explicit existing state directory containing a real `orchestration/` directory. No default. From this worktree run

```sh
cd /Users/brandon/code/personal/cd-perf2-c-coord-archives
node --import tsx scripts/coordination-archives.ts --state-dir "${STATE_DIR:?Set STATE_DIR to the existing state directory}"
```

JSON lists relative names, kinds, logical bytes, UTC mtimes, broker references, actions and reasons. `moveCount`, `moveBytes` and proposed destination summarize the plan. Dry run creates no lock, directory or state file. Reference status reflects current broker source paths and detected aliases, not an inspection of running processes or external tools. A changed journal can invalidate a dry run. Repeat offline for a stable plan.

## Classification and evidence

All source paths below use this branch base. Store filenames without a directory are under `src/persistence/`.

- `worker-coordination-store.ts:89-94,197-206,309-310,336-345` reads `worker-coordination-v1.jsonl`. Checkpoint writes `.<randomUUID>.checkpoint`, hard-links old authority to `.<randomUUID>.archive`, then renames checkpoint over authority. Only the exact top-level journal name plus lowercase UUIDv4 and `.archive` qualifies. Hold temporary files, symlinks, multiply linked copies (including crash before rename), empty or newer copies, and copies lacking regular live authority.
- Other live journals come from `orchestrator-store.ts:21`, `instruction-store.ts:24`, `workflow-store.ts:17-18`, `scout-egress-grant-store.ts:41`, `modal-answer-grant-store.ts:45`, `orchestrator-notification-store.ts:67`, `strigoi-store.ts:41-43`. Live support and source state follow `orchestrator-attention-store.ts:17-34`, `strigoi-evidence-deletion.ts:14`, `strigoi-source-archive.ts:20-22,76-77`, `strigoi-source-journal.ts:59,67-69` and `journal-exclusivity.ts:23-26`.
- `REPORT.md:60` identifies `backup-20260919` and `worker-coordination-audits-archive.jsonl`. No current coordination writer found for either. Dated backups, .bak/.backup, audit exports, numbered copies and unknown names are inventory only. Numbered rotation resembles `thread-transcript-store.ts:698-730` in a different store. Never infer coordination recovery coverage from those names.
- `worker-coordination-store.ts:30-46,197-235,267-327,356-441` defines transaction validation and checkpoint retention. Tool mirrors private envelope using domain schemas, streams with `complete-jsonl-lines.ts`, rejects torn tails, invalid records, unsupported versions and duplicate IDs, and validates live suffix. Archive must match ordered prefix of transaction IDs, timestamps, parsed receipts and audits. Retained snapshots must match by value and order. Omitted subjects, events, checkpoints, liveness and handoffs require both earlier and later retained occurrences of same key. Identity, size, mtime and ctime rechecked. This verifies broker replay coverage. Archive can still contain unique intermediate history.

## Apply and limits

Only append `--apply` after review with broker and other writers stopped. Acquires `broker.lock.sqlite` first, then coordination journal lock, through inventory and moves. Same `tryAcquireFileLock` and SQLite `BEGIN IMMEDIATE` as `scripts/compact-session-catalog.ts:14-18`, `src/broker/main.ts:168`, `journal-exclusivity.ts:7-29`. Helper can create lock files and repair directory/file modes even on an empty plan. Contention refuses apply. Each verified file is renamed into a fresh private `<state-dir>/orchestration-pruned-<timestamp>/` with original basename. No deletion or disk space reclaimed. Keep recovery copies. A batch can partially finish on interruption or I/O error. Inspect both directories before retrying. Restore offline only to an absent original name.

Trusted local state assumed. Locks protect cooperating writers. Keep path changes and external writers stopped during apply. Full live replay per archive costs time, with memory proportional to transaction IDs, snapshot keys and largest record. Private envelope and broker path list need review when broker schema or writers change. No live eligibility or reclaimable-byte claim for the 2.12 GB sample. No heap work in this tooling slice.

## Verification

Node 24.18.0. Both commands exited 0. Vitest extra flags avoid shared node_modules cache and bundled config writes.

```sh
./node_modules/.bin/tsc -p tsconfig.json --noEmit
./node_modules/.bin/vitest run tests/scripts/coordination-archives.test.ts --no-cache --configLoader native
```

Typecheck clean. 1 file, 9/9 tests passed. Covers classification, read-only CLI dry run, cross-process broker contention, selective real checkpoint rename and rerun, alias/newer/divergent copies, CLI and path guards, missing/invalid authority, first and last snapshot preservation, journal contention and lock release. Synthetic only. No full suite or production-scale benchmark.
