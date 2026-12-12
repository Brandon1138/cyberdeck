# W10 execution sweep
Base 188968a. Finding G reports 9,205 frames and at least 303 distinct host sessions in tail alone. Current expiry clones every retained session each second. Goal: zero idle expiry work, durable candidate tracking and safe retries. No live broker access or commits per instructions.

Design: keep separate timeout and failed-acquisition indexes in memory from parsed records. Publish after sync, forward through activity wrapper. Revalidate each due entry after awaits. Schedule one-shot timers only after container admission, bound clock drift with occasional wall-clock rechecks. Keep independent retry and shutdown paths. Health takes one snapshot. CLI progress submission conflicts with brief rule 3 (no live broker socket), so reporting here.

First implementation typechecks. Candidate iteration snapshots only due references and checks object identity on each yield (all writes parse fresh objects). Timeout rechecks durable stopping identity before backend call. Health reuses one detached list. Updated two in-memory test doubles for required due() port. No journal rewrite or new disk state. Existing execution store reads external frames at open only.

Initial focused + architecture run 64 pass, 1 fail. File-size ratchet flags untouched broker/main.ts (517) and client/fleet/picker-orchestrator.ts (587). Outside W10, left to integration. No baseline edits.

New fixture tests 7/7 passed on first run. Replaced Promise.withResolvers test helper for ES2023 after tsc flagged TS2550. Fake-clock fixture replays 303 host IDs with/without container config. Across 120 s + forced expiry, zero timers, lists or structuredClone calls vs previous 303 per expiry (36,360 per 120 completed passes). Health 303 clones vs 606 for two lists. Before counts from source and same-size list cost; no live CPU claim.

## Final verification

- Direct tsc -p tsconfig.json --noEmit and git diff --check passed. Node v26.7.0, Vitest 5.0.3 via direct binary with --no-cache --configLoader runner.
- 74 passed, 0 failed across tests/orchestration/worker-execution.test.ts tests/orchestration/strigoi-launch-admission.test.ts tests/runtime/execution/execution-sweep.test.ts tests/runtime/execution/absent-retirement.test.ts tests/runtime/execution/orbstack-executor.test.ts tests/architecture/dependency-rule.test.ts. Includes 11 new sweep cases. Intermediate run before adding the last two generation fences was 72/72.
- tests/architecture/file-size.test.ts 1 passed, 1 failed. Both violations above verified with git show 188968a and zero diff. Integration must resolve outside W10. No EPERM failures in targeted tests. Full server suite reserved for orchestrator.
- Replay and failed-sync injection prove the index follows validated durable state. fsync failure leaves prior projection and notifications unchanged and poisons further writes. Existing worker-execution tests cover torn-tail preservation and malformed-frame refusal. Append-only path unchanged, no rename needed. No new live external-edit detection.
- Timeout and retirement each recheck execution ID, generation, backend, phase and deadline after the stopping sync and activity await. Injected replacement tests prove no stale backend stop or recovery overwrite. Same-generation renewal, clock rollback between candidates, forward jumps, failed stops, cleanup retries, retained registered sessions, shutdown during stop and destroy covered with temporary journals and mocked backends.
- Remaining tradeoffs: next-deadline search scans indexed entries only. Active deadline timer wakes at most 60 s apart to detect forward clock jumps; jumps may delay action up to that interval plus event-loop/in-flight work. Failed acquisitions keep 60 s cleanup cadence while indexed. Startup reconciliation still lists all records. No real container or live broker measurements.
- Dirty as requested. Orchestrator owns commit. Include new test and this handoff, exclude BRIEF.md and REPORT.md.

## Final git evidence
```
$ git status --short
 M src/orchestration/activity-execution-store.ts
 M src/orchestration/session/execution-ports.ts
 M src/orchestration/worker-execution-service.ts
 M src/persistence/worker-execution-store.ts
 M src/runtime/execution/broker-execution-runtime.ts
 M tests/orchestration/strigoi-launch-admission.test.ts
 M tests/runtime/execution/orbstack-executor.test.ts
?? handoffs/perf-20261212/
?? tests/runtime/execution/execution-sweep.test.ts
$ git log --oneline -5
188968a WIP: journal read reductions and Strigoi evidence reads (operator's uncommitted work)
46d3953 Derive worker wall-clock usage and persist only deadline transitions
e8159df Offer Cursor orchestrator models from the installed agent listing.
6871966 Merge pull request #176 from Brandon1138/fix/managed-worker-fold-and-cursor
1f65dbf Keep Cursor activity and readiness logic within architecture limits
```

## Fix round 1

Starting from 1041d17 (review of 9a10116). Reproducing both findings with fake timers, a real temporary journal and mocked container backend. Cover initial and repeated stop failures, independent future renewals and a new deadline during backoff. Keeping the per-session guard, post-sync projection and one-shot timer. Orchestrator owns commit.

Red before production edits. Direct Vitest execution-sweep.test.ts had 11 passes and 4 failures.
- Major. `retries after a fallback journal open fails on stop %i` failed for stop 2 (review probe) and stop 1. Both had zero timers after EMFILE despite a successful host append.
- Minor. `keeps the original retry time across five unrelated renewals` saw 6 stops in 255 ms instead of 1. `stops a newly due worker during another worker's retry delay` saw 2 sweeps before the 250 ms deadline instead of 1.

Major fix. Index timeout stopping frames with an attempt deadline until a synced transition supersedes them. This also covers first-stop EMFILE, when cleanupFailed is still unset. Existing service guard still serializes by session. Focused rerun passed both variants (2/2). Each reached stopped 1 s after the error with no restart or remaining timer.

Minor fix. A runtime sweep marks each visited attempt still indexed, including busy sessions and rejected fallback writes. A per-session monotonic 1 s floor applies to both timer selection and due iteration. The next durable record clears that session's floor, including replacement at the same deadline. No global delay for unrelated candidates. Both minor cases passed in a 15/15 sweep run. Five renewals left 1 stop at 255 ms and 2 at 1000 ms. A second worker stopped at 250 ms, the first retried at 1000 ms.

### Fix verification

- Final direct Vitest 5.0.3 with `--no-cache --configLoader runner` passed 79/79 across the same six execution, launch and dependency-rule suites listed above. Sweep suite passed 16/16, including an extra guard, `keeps backoff across a wall clock jump but releases a replacement at the same deadline`. Both fallback tests also verify independent journal replay while the original runtime recovers.
- Performance preserved. Across 120 simulated seconds with 303 host records, with and without container configuration, idle expiry plus a forced pass still took 0 timers, 0 lists and 0 structured clones. Health used 1 list and 303 clones. The previous per-second approach would have made 36,360 clones in 120 completed passes. Retry state is memory-only, at most one entry per indexed timeout. No new periodic work.
- No changes to append, fsync, torn-tail handling or external-edit behavior. Only validated replay or synced writes publish records. Pre-write EMFILE preserves the last intent, while the existing failed-sync case still proves uncertain writes poison the store and leave the projection unchanged. Retry timing is discarded on restart. Startup reconciliation remains authoritative.
- Direct `tsc -p tsconfig.json --noEmit` and `git diff --check` passed. Combined run with file-size had 80 passes and 1 failure. File-size alone accounts for 1 pass and 1 failure, unchanged `src/broker/main.ts` (517) and `src/client/fleet/picker-orchestrator.ts` (587). Both and the baseline have zero diff from 188968a. Outside scope, left for integration. Largest W10 file changed this round is 328 lines.
- No EPERM test failures. No live broker or container calls. Full server suite left to orchestrator. CLI event submission requires the broker socket forbidden by BRIEF.md rule 3, so progress recorded here. No commit or staging. Four untracked brief/report files predate this round.

### Fix round 1 git evidence

```
$ git status --short
 M handoffs/perf-20261212/w10-execution-sweep.md
 M src/orchestration/worker-execution-service.ts
 M src/persistence/worker-execution-store.ts
 M src/runtime/execution/broker-execution-runtime.ts
 M tests/runtime/execution/execution-sweep.test.ts
?? handoffs/perf-20261212/BRIEF.md
?? handoffs/perf-20261212/FIX-BRIEF.md
?? handoffs/perf-20261212/REPORT.md
?? handoffs/perf-20261212/REVIEW-BRIEF.md
$ git log --oneline -5
1041d17 docs(perf): w10-execution-sweep review
9a10116 perf(execution): index sweep candidates instead of cloning every execution each second
188968a WIP: journal read reductions and Strigoi evidence reads (operator's uncommitted work)
46d3953 Derive worker wall-clock usage and persist only deadline transitions
e8159df Offer Cursor orchestrator models from the installed agent listing.
```
