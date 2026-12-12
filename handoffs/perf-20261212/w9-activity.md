# W9 activity storage · 2026-12-12

Started from perf/w9-activity @ 188968ac14a46e78457d92a3b885bcea58b429a0. Read BRIEF, REPORT A/B, CLAUDE and BUGS standing constraints. Worktree only. Leave edits unstaged for orchestrator.

## Initial findings

A. Replay re-observes evidence after retention forgets source keys. Need durable ancestry and gap repair plus export suppression.
B. Expiring one row copies retained bytes, updates every offset and runs VACUUM. W6 measured 272.7 ms vs 8.4 ms at 8,192 rows, and resurrected expired evidence at sequence 8,195. Targets are segment-local writes, durable prefix retirement, whole-segment cleanup, pins, byte budget and exact counts.

Reporting constraint under investigation. BRIEF forbids broker socket, REPORT notes CLI uses that socket. No MCP.

## Design

Verified UID 501 and src/cli/full-program.ts:71-73, cli/broker-process.ts:8-10, broker/app-paths.ts:29. Event submission would connect to expressly forbidden /tmp/cyberdeck-501.sock, so this handoff and chat carry progress. Using Node 24.18.0 from mise.

The coordination repository only supplies reconstructed state. Verify ordered prefixes by projection inputs including session mapping and clock eligibility. Bind skipped work to local capture history, retry pending repairs, and filter retained and retired keys on slow path. Keep coordination authority unchanged. For B use sequence-named segments, atomic private health manifest, exact retired-through sequence and disposable SQLite offsets. Publish migration and prefix removal before reclaim. Keep small legacy file in place as initial segment.

## Storage implementation checkpoint

activity-journal.ts now stages v1 segments, commits selection by synced atomic manifest rename, preserves partial tails, validates sealed digests, and commits retired bytes before reclaim. activity-disk-index.ts uses local offsets and proof lookups, in-memory rollback for disposable index transactions, page counts including freelist. agent-activity-store.ts probes exact index growth before admission. activity-sink.ts forwards inserted rows only on durable recorder. First direct Node 24 typecheck emitted no diagnostics. Existing persistence and coordination tests 13/13 passed. New fault tests and authority-prefix path still pending.

## First broad check

Typecheck passed. 74/76 tests passed. Existing native restart test uses a reader opened before a second recorder appends a gap. Strict stat rejection broke that snapshot. Changed reads to validate the complete indexed active prefix on growth, with no writer bypass. Fixed health to expose committed row count only. Remaining architecture finding predates W9. git show HEAD reports src/broker/main.ts 517 lines and src/client/fleet/picker-orchestrator.ts 587, neither in file-size baseline. Outside ownership, Fleet expressly W4. No baseline edit.

## Failure injection checkpoint

Native restart retest 11/11. New activity-segments tests 9/9 passed on first runtime run (including 140k rows). TypeScript test target ES2023 lacked Promise.withResolvers, changed test synchronization to ordinary Promise constructors. Added controlled ENOSPC for ledger and active tail, rename-boundary interruptions for migration and tombstones, torn-evidence replay, sealed corruption, same-length external edit, duplicate and sink durability checks. Node 24 fixture comparison against HEAD started using in-memory TypeScript hooks with private tmpdir data.

## Matched measurement and projection repair

Node 24.18.0, single disposable input per scale copied to separate directories, source loaded from HEAD or worktree via node:module TS transform. Synthetic coordination audit IDs, same run/session, 300-byte filler, 1 ms timestamp spacing. One baseline expiry then one no-expiry append. W9 ran 16 expiries then one no-expiry append. Concurrent host load, no latency guarantee.

- 8,192 rows / 6,133,594 B. Base 708.1 ms expiry, 26.0 ms steady. W9 34.2–161.1 ms expiry, 19.9 ms steady. Six segments.
- 140,000 rows / 105,197,790 B. Base 2,780.5 ms expiry replaced journal inode, 15.6 ms steady. W9 17.3–45.1 ms expiry, 3.9 ms steady, 101 segments, zero changed inodes, only active tail changed. Journal including retired keys grew 13,825 B across 17 inserts. Exactly 16 drops and 140,001 retained rows after restart. Base open/reopen 8.12/5.74 s, W9 migration/reopen 5.62/4.30 s. W9 reopened index 34,060,288 B vs base 29,136,896 B. Proof storage costs space.
- Direct typecheck emitted no diagnostics. Coordination tests 9/9 passed. Complete load verifies ordered projected fields per authority stream and local SHA-256 chain through saved capture count. Changed state, eligibility, mappings or missing proofs fall back to source reconciliation. Only successful complete loads save a watermark. New post-commit captures survive the window before next load via source proofs. Sink observes no retained/expired duplicates. Missing-session gaps use a separate key namespace and permit later repair.

## Replay comparison

Same Node 24 fixture loader, fake repository with 8,192 synthetic audits and matching retained source keys, 6,396,845 journal bytes. Timing covers wrapper.load() only, after opening the disk index. Base first/restart 13,960.3/7,356.0 ms, 8,192 recorder calls and 8,192 test sink calls each. W9 first reconciliation 358.8 ms, 8,192 proof checks, no sink calls. W9 restart 15.6 ms, zero recorder capture calls and zero sink calls. All runs retained 8,192 rows. No external export. Wall times under concurrent load vary.

## Recovery hardening

After metadata guards, tsc clean and 88/88 activity, runtime, observability and dependency tests passed. Added three more passing tests for a missing manifest, physical SQLite + segment + ledger sizes under 32 KiB including after restart, and a pin within an age-expiring segment. The fixture spy in tests/evals/sentry-outage.test.ts now delays capture (the method used by the sink) and asserts it ran. This one broker-backed test fails before reaching the scenario with listen EPERM at src/broker/server.ts:65 on its private fixture socket. Host rerun required.

## Final verification and ownership

- Node 24.18.0, direct /Users/brandon/code/personal/cyberdeck/node_modules/.bin/tsc -p tsconfig.json --noEmit passed. Direct vitest run --configLoader runner --no-cache --maxWorkers=3, 130/130 passed in 11 files including persistence/{agent-activity-store,activity-segments}, orchestration/activity-coordination-store, runtime/activity, observability/activity-projection, architecture/dependency-rule and orchestration/{strigoi-alfred,strigoi-succession,strigoi-restart-reliability}.
- Both required architecture files rerun together. 14/15 passed (dependency-rule 13/13, file-size 1/2). Only failures are the two inherited line counts above. No W9 file over 379 lines. No baseline changes. git diff --check clean.
- One EPERM-only case attempted, tests/evals/sentry-outage.test.ts, 0/1 passed. Full suite and real broker reserved for host. No MCP, socket contact with live broker, network, main checkout edits, live state writes, package manager or commits. User explicitly reserved commit for orchestrator. Five assigned source files, three tests and this handoff only. BRIEF and REPORT pre-existed untracked.

### Guarantees and remaining limits

1. Appends preflight capacity in a disposable SQLite transaction, sync the active file, then commit the index before returning or exporting. A deferred sync test holds two concurrent duplicates, checks no premature retained count or export, and sees one export on release. No optional batching. Full recovery reopens and syncs the journal before acknowledging further writes.
2. Segments target min(1 MiB, cap/64), with one whole frame as the minimum practical size. Small legacy journals become segment zero in place. Larger files migrate in bounded chunks with deterministic names and checksum-validated reuse. Atomic private writes sync file and directory. Crash tests bracket manifest rename for both migration and expiry. Original survives until switch, committed prefix survives until recovery cleanup. Migration needs temporary room for a second copy, plus index. Keep v2 metadata with all segments. Old binaries cannot safely operate on this format.
3. The cap covers actual segment bytes including partially dead prefixes, the fingerprint ledger, and SQLite including free pages. Health/pins/watermark metadata, preserved torn bytes and temporary migration files are outside that metric. A pin stops prefix deletion. If reclaiming a whole segment would pass a pin, admission fails. Age pruning uses strict observedAt cutoff. No payload or offset rewrite on expiry. Tombstones retain 64 B per retired coordination key or missing-mapping gap plus SQLite lookup space. They never expire, so an exhausted budget can eventually refuse new evidence. Non-coordination sources retain previous retention semantics.
4. Captures without a completed watermark are reconciled by stable key and attribution. Fresh observations are never inferred from occurrence time. Fully removed v1 keys have no historical record to migrate and cannot be distinguished from never-captured evidence. Guarantees cover retained v1 frames and v2 retirements. Reconciliation still hashes projection-relevant authority fields in linear time because repository exposes full reconstructed state only. The disposable index still rebuilds on open. A corrupt durable manifest, sealed hash or committed retirement ledger fails closed. There is no multi-writer protocol.
5. Added replay-time segment identity checks. Live tail replacement forces revalidation. Changed committed fingerprints are rejected. Final replay fixture repeat with these guards measured 216.6 ms initial reconciliation, 16.4 ms after restart, zero duplicate exports and zero restart capture calls. Performance figures are synthetic, no live startup claims. Existing docs/setup/sentry-agent-observability.md still describes v1 storage, outside W9 ownership.

Final 140k fixture repeat with identity guards. 15.0–19.2 ms across 16 expiry appends, 3.1 ms steady, 5.41 s migration and 4.16 s reopen. Same 101 segments, zero changed inodes, same exact counts.

## Worktree at handoff

```text
$ git status --short
 M src/orchestration/activity-coordination-store.ts
 M src/orchestration/activity-sink.ts
 M src/persistence/activity-disk-index.ts
 M src/persistence/activity-journal.ts
 M src/persistence/agent-activity-store.ts
 M tests/evals/sentry-outage.test.ts
 M tests/orchestration/activity-coordination-store.test.ts
?? handoffs/perf-20261212/
?? tests/persistence/activity-segments.test.ts

$ git log --oneline -5
188968a WIP: journal read reductions and Strigoi evidence reads (operator's uncommitted work)
46d3953 Derive worker wall-clock usage and persist only deadline transitions
e8159df Offer Cursor orchestrator models from the installed agent listing.
6871966 Merge pull request #176 from Brandon1138/fix/managed-worker-fold-and-cursor
1f65dbf Keep Cursor activity and readiness logic within architecture limits
```

## Fix round 1

Started from perf/w9-activity @ 629660a (review on top of 3e96baa). Read FIX-BRIEF, review, BRIEF, REPORT A/B and project constraints. Blocker first. Tests and fixes remain dirty for orchestrator. UID 501 and CLI routing still require the socket excluded by BRIEF rule 3. No CLI events or MCP. Reporting here and in chat.

### Blocker 1

Three new tests failed on the reviewed code (all three promises incorrectly resolved). `preserves pinned segment zero when its sealed entry is missing`, `refuses to delete changed bytes after a committed retirement`, `refuses to overwrite a nonempty future segment during rotation` now pass. Retirement and migration commit exact cleanup records with last sequence, byte count and SHA-256. Cleanup validates every candidate before deleting, syncs the directory and clears the intent. Unexplained nonempty files stop recovery. New active tails use exclusive creation. 15/15 segment tests passed excluding the large fixture reserved for the final run.

### Major 1

`reconciles a skipped audit when queued recovery invalidates its proof before the next capture` initially retained only B across restart. Generation now accompanies the restored prefix. The serialized save checks after queue recovery and verifies backing files. A mismatch restarts reconciliation against the same authority and subject mapping. Three unstable passes withhold the checkpoint and report a gap. 5/5 recovery, replacement and replay tests passed. Both audits survived reopen with zero new capture calls.

### Major 2

`rejects reads and sealing after a same-size edit inside append` initially exposed edited payload and published a bad seal. Disposable index now holds SHA-256 for each original frame. Page reads compare exact bytes and rotation rehashes the bounded active file under stable identity before committing. Projection validation also checks that digest. 9/9 related segment, capacity and recovery tests passed. The second append can finish before detection, but a conflicting read and seal both reject and restart finds no poisoned seal.

### Major 3

`refuses to checkpoint an operation change against a %s audit` failed for both retained and retired rows. Old code reported no new drop and replaced the checkpoint. V2 proofs now hash the schema-normalized event except local sequence and observedAt. V2 authority prefixes invalidate weak hints. The 64-byte record and key digest are unchanged. Retained v1 frames rebuild stronger proofs. Older weak retired proofs cannot establish equivalence and conflict visibly without reimport. 13/13 coordination cases passed excluding major 4. Both conflicts preserve the old checkpoint and retry on the next load.

### Major 4

`degrades when a missing-session gap cannot fit and retries it once after restart` originally left health green with 16 bytes free. Failed admission now invalidates outstanding replay, reports pendingGap immediately and persists it in the manifest where possible. Pending recovery bypasses skips. Only a successful reconciliation clears it. No speculative drop count. 14/14 coordination cases passed. Two failed loads followed by reopen and two successful loads produced one 64-byte keyed gap and exactly one drop.

### Major 5

`resumes a staged migration with its original target after a cap change` failed when retrying six staged files under defaults. The initial manifest now commits the exact migration chunk target through cleanup. Both reopens reuse all six chunks with 30 rows. 6/6 migration, tail and pin checks passed including major 6.

### Major 6

`never lowers a durable high water mark when migrating a truncated legacy file` initially allowed the switch despite checkpoint 31 and only 30 rows. The active scan now rejects missing high water before torn repair or manifest switch. Both retries failed closed as expected with the source intact, sequence 31 and five drops.

### Major 7

`retains the original when a legacy frame contains invalid UTF-8`, `verifies staged bytes before switching away from the original`, and `keeps the legacy original if the staged active chunk changes after the switch` all initially opened successfully despite damage. Complete frames require valid UTF-8. Each staged file must match original size and digest under stable identity before the switch. A manifest hash binds the entire replacement including its active tail until cleanup, protecting restart after rename. 7/7 migration checks passed. Original preserved in each corruption case.

### Additional deletion checks and first broad run

Two further regressions failed before hardening and passed afterward. `keeps a concurrently completed frame while preserving torn evidence` rechecks the descriptor and path after verifying durable torn evidence and before truncation. A completion during marker publication remains intact with no recorded drop. `rejects a retirement cursor that hides the entire pinned active file` rejects impossible fully retired active tails before a subsequent rotation can unlink them. The retirement ledger now verifies stable identity before suffix rollback. 5/5 focused checks passed including both crash cases, ENOSPC, and the large replay measurement.

Initial broader run passed 140/143 including all activity tests and 140k fixture. Three unrelated Strigoi cases exceeded 10 seconds under parallel load (two restart reliability and one succession). Rerunning. Direct typecheck was clean before the extra tests.

`replays 8192 verified audits after restart with zero captures and exports` used 6,642,605 journal bytes and 2,311,168 SQLite bytes. First load verified 8,192 proofs in 809.8 ms. Restart load took 22.1 ms with zero capture calls. No exports, drops or duplicate observations on either pass. Compared with prior baseline's 8,192 restart captures, replay win survives. Timing covers wrapper.load() with a synthetic authority after opening the disk index.

### Large expiry measurement and required gates

Node 24.18.0, direct Vitest 5.0.3 with --configLoader runner --no-cache, W9_METRICS=1 --reporter=default --silent=false. The isolated 140k test passed in 25.82 s. 105,197,790 input bytes, 101 segments, zero inode replacements and only one changed file across 16 age-expiry appends at 19.7–45.5 ms each. First prior baseline expiry took 2,780.5 ms and copied the journal. Win survives. Steady append 28.9 ms. Exactly 16 drops, 140,001 retained after restart. Journal plus ledger grew 13,825 bytes across all 17 inserts. Migration 11.96 s and reopen 12.34 s on a loaded host. Frame integrity costs disk, reopened SQLite 40,094,720 bytes versus previous W9 34,060,288. No live timing claim.

Required architecture run passed 14/15. Dependency-rule 13/13, file-size 1/2. Confirmed at HEAD with git show that src/broker/main.ts already has 517 lines and src/client/fleet/picker-orchestrator.ts has 587. Both outside W9. No baseline edit. Single attempted broker fixture tests/evals/sentry-outage.test.ts 0/1, listen EPERM on the private fixture socket at src/broker/server.ts:65, before its scenario. Host suite pending. No use of live broker, state or network.

### Final verification and ownership

Direct tsc -p tsconfig.json --noEmit passed with final source and tests. The three W9 suites passed 48/48 in 44.09 s with default timeouts and two workers, including the 140k and 8,192 fixtures. Wider 11-file rerun used two workers, --testTimeout=60000 and a filter excluding only the separately measured 140k test. 145/145 selected passed in 67.83 s including all three prior Strigoi timeouts. Together 146 distinct passing cases. File-size and EPERM exceptions above remain separate. git diff --check clean. Largest W9 source is activity-journal.ts at 456 lines, largest test 461.

Only five W9 production files, two W9 tests and this handoff changed. Single writer assumption remains. Pre-round v2 interrupted migrations without a migrationTarget may require the initial cap to match old staged files. Unproven cleanup and old weak retired proofs fail closed. No mechanism for reconstructing evidence already deleted by an older build. Synthetic local tests only, no live or real power-loss validation. No commits or staging per instruction. Orchestrator owns commit and host verification.

### Fix round 1 worktree

```text
$ git status --short
 M handoffs/perf-20261212/w9-activity.md
 M src/orchestration/activity-coordination-store.ts
 M src/orchestration/activity-sink.ts
 M src/persistence/activity-disk-index.ts
 M src/persistence/activity-journal.ts
 M src/persistence/agent-activity-store.ts
 M tests/orchestration/activity-coordination-store.test.ts
 M tests/persistence/activity-segments.test.ts
?? handoffs/perf-20261212/BRIEF.md
?? handoffs/perf-20261212/FIX-BRIEF.md
?? handoffs/perf-20261212/REPORT.md
?? handoffs/perf-20261212/REVIEW-BRIEF.md

$ git log --oneline -5
629660a docs(perf): w9-activity review
3e96baa perf(activity): segmented journal, durable retirement, no restart replay of expired evidence
188968a WIP: journal read reductions and Strigoi evidence reads (operator's uncommitted work)
46d3953 Derive worker wall-clock usage and persist only deadline transitions
e8159df Offer Cursor orchestrator models from the installed agent listing.
```
