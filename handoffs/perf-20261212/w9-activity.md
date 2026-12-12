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
