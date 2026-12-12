# W10 execution sweep review

Reviewed range `perf/base-20261212..HEAD` on `perf/w10-execution-sweep`, from `188968ac14a46e78457d92a3b885bcea58b429a0` to `9a10116b2e5d80295faa56b37d831b1eecf38010`. Scope follows finding G and REVIEW-BRIEF.md.

## Findings

### 1. Major · proven · A transient journal-open failure can leave an overdue guest running indefinitely

`src/persistence/worker-execution-store.ts:57-59`, `src/orchestration/worker-execution-service.ts:62-71`, `src/runtime/execution/broker-execution-runtime.ts:82-83`

An overdue container fails to stop. The service persists `failed / timeout / cleanupFailed=true`. On retry the synced `stopping` frame retains both failure flags but drops out of both indexes. The backend again fails to stop. This time opening the append file for the fallback `failed` frame throws `EMFILE`. Open occurs before the poison-on-write block (store lines 107–112), so the store can recover. The last durable frame stays `stopping`. No deadline remains to rearm the sweep. A guest that never stopped can keep running until another intervention or restart.

In a fake-clock comparison, a subsequent host append succeeded on both versions. Base attempted stop a third time and reached `stopped`. HEAD made two attempts, remained `stopping` and had zero timers. Base tested the timeout and cleanup flags independently of phase.

The existing failed-sync test poisons the store. The failed-stop test always commits its fallback. Neither exercises a recoverable open failure after a retry intent. Keep `stopping` timeout retries with `cleanupFailed=true` indexed until superseded by a durable result, preserving the per-session guard. Test one failed fallback open followed by recovery without restart.

### 2. Minor · proven · Unrelated renewals bypass timeout retry delay

`src/runtime/execution/broker-execution-runtime.ts:79-94,124`

After A fails to stop, `scheduleTimeout(true)` arms a one-second retry. Renewing B changes its future deadline. The callback clears A's timer and calls `scheduleTimeout()` with the default `retry=false`. A is still overdue, so it runs again immediately. Each such retry can issue another backend call and two more synced execution frames during an outage.

With one overdue A, five successful renewals of B spaced 51 ms apart and an offline stop stub, HEAD attempted six stops in 255 ms including the initial attempt. Base attempted one. The existing test changes the clock between retries and never changes an unrelated deadline during backoff.

Retain a retry floor for failed attempts across unrelated timer recalculations. Keep genuinely new earlier deadlines prompt. Test both a future renewal during backoff and a newly due worker while A waits.

## Verification and limits

- Compared all nine changed files with finding G, the implementation handoff, CLAUDE.md invariants and BUGS.md standing constraints. No additional finding on replay, fsync-before-publication, external-edit handling, generation checks before stop, registered-session retention, shutdown drain or health snapshots. Each index holds at most one entry per eligible session. No change to lease authority, handoff, delivery, Strigoi or terminal code.
- Four disposable comparison cases passed, two per revision. Loaded base runtime, service, activity wrapper and store from `git show` with local import paths adjusted. Used real temporary journals, fake timers, mocked gateway, proxy and OrbStack stop. Injected the single open error before any fallback bytes were written. Assertions verified the differing outcomes reported above. Removed scratch files. No live container or broker measurements.
- Direct Vitest with cache disabled and runner config loader passed 61 execution and launch cases across five suites plus 13 dependency-rule cases. This reproduces the handoff's 74 passes. File-size suite had one pass and one failure. Both violations predate W10, in unchanged `src/broker/main.ts` (517) and `src/client/fleet/picker-orchestrator.ts` (587). Direct TypeScript no-emit and range diff whitespace checks passed. No full server suite.
- CLI progress submission failed with `connect EPERM /tmp/cyberdeck-501.sock`. Review left uncommitted. No tracked changes.

## Final worktree

```
$ git status --short
?? handoffs/perf-20261212/BRIEF.md
?? handoffs/perf-20261212/REPORT.md
?? handoffs/perf-20261212/REVIEW-BRIEF.md
?? handoffs/perf-20261212/review-w10-execution-sweep.md
$ git log --oneline -5
9a10116 perf(execution): index sweep candidates instead of cloning every execution each second
188968a WIP: journal read reductions and Strigoi evidence reads (operator's uncommitted work)
46d3953 Derive worker wall-clock usage and persist only deadline transitions
e8159df Offer Cursor orchestrator models from the installed agent listing.
6871966 Merge pull request #176 from Brandon1138/fix/managed-worker-fold-and-cursor
```

VERDICT: changes-required (0 blockers, 1 majors)
