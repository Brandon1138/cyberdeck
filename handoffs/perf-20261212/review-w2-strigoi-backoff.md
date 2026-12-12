# W2 Strigoi succession backoff review

Review scope is `git diff perf/base-20261212..HEAD` on `perf/w2-strigoi-backoff`, from `188968ac14a46e78457d92a3b885bcea58b429a0` to `935a178b972a8425a829cf88c2d1808f0d060238`. Read both briefs and implementation handoff. Intake showed only two untracked briefs. Review focuses on stalled recovery, timer and event interleavings, durable retirement evidence and hold visibility. No live broker or production data access.

## Review checkpoints

Read CLAUDE.md, BUGS.md standing constraints, all source and test changes, and surrounding lifecycle, broker, persistence and delivery paths. No changes to peer grants, handoffs or terminal keys. No new unbounded strong cache identified. Retirement receipts use weak runtime keys. Checking restart after visible failed sync, actual repository error translation, and the 120 s / 600 s hold deadlines with disposable fixtures. Progress recorded locally because the CLI submits through the live broker socket barred by BRIEF.md rule 3.

## Findings by severity

### 1. Blocker, proven — restart can confirm an exit whose only catalog sync failed

`src/orchestration/session/session-lifecycle-controller.ts:81-82` treats an equal row from `recoveredSessions` as a completed durability barrier. A failed append can leave a complete newline-terminated exit row visible in the OS cache. Restart the broker before another successful catalog sync. With no expired threads, startup only loads the file. `SessionStore.load` (src/persistence/session-store.ts:64-66) validates bytes without syncing. The new shortcut returns `confirmed` even while catalog sync still fails. Succession can record retirement and authorize replacement without durable catalog evidence. A subsequent machine crash can lose that exit row.

Probe wrote a real terminal snapshot, injected EIO at its FileHandle.sync, checked the rejected put, reloaded via a fresh SessionStore and passed the recovered row to a fresh controller. Result was `confirmed` with exactly one sync attempt, the failed one. This proves missing barrier, not actual power-loss data loss. Base re-persisted before confirmation. The recovered-row unit test seeds a clone as trusted, and the handoff's combined fault probe retries in the original process. Neither covers restart between failure and confirmation.

Fix by establishing a successful sync of the validated catalog generation at recovery or on first retirement confirmation, serialized with catalog changes. Share that receipt, fail closed and retry on error. Keep zero duplicate appends. If the catalog cannot supply this guarantee, require one acknowledged confirmation before caching.

### 2. Major, proven — journal read EIO can strand a pending renewal

`src/orchestration/strigoi-lifecycle.ts:155-162` and `src/orchestration/strigoi-succession-retry.ts:12-18` depend on the exception retaining its I/O code or cause. The actual resident journal adapter (src/persistence/strigoi-store.ts:97-103) translates read errors to `STRIGOI_CORRUPT_STATE` without the cause. After a successful renewal, let the wake's first journal read fail once. It rejects before the driver runs and arms no replacement timer. With no further session updates, the requested transition stays pending indefinitely even after storage recovers. With frequent updates, the broker can log each failure.

Probe injected one EIO at the journal's readSelected below the real store. Reconcile rejected with `STRIGOI_CORRUPT_STATE`, zero retry wakes, phase still `requested` on successful reread. The new transient-read test injects EIO above translation at repository.read, so it exercises a different error. Preserve actual I/O causes at the store boundary and classify those for retry while keeping genuine validation errors fail-closed. Test the timer path through the real store.

### 3. Major, proven — polling skips existing operator hold deadlines

`src/orchestration/strigoi-succession-retry.ts:84-85,104-109` honors nextAttemptAt only. The 120 s and 600 s checks in src/orchestration/strigoi-succession.ts:203,364-366 run only when the gate admits a pass. With unchanged runtime and jitter at 80%, the last polls before those limits are 101.6 s and 408.8 s. Even a registry reconcile exactly at timeout is suppressed. Unknown checkpoint first shows a hold at **204 s** and observed native work at **648.8 s**. Both confirmed using fixture clock, polling at every scheduled due time and reconciling at the actual deadline. See docs/setup/strigoi-live-attempt.md:58-61 for the bounds.

Existing timeout tests drive advance directly or reconstruct at timeout, bypassing accumulated backoff. Pass the applicable absolute deadline from the waiting step to the scheduler and cap the next poll at that deadline. Use persisted attempt start and native observation, preserve launch lower bounds, then resume backoff once the hold is published.

### 4. Major, proven — in-flight poll overwrites an explicit control wake

`src/orchestration/strigoi-lifecycle.ts:72-86,149-163` and `src/orchestration/strigoi-succession-retry.ts:79-85`. During deferred adoption at the cap, needsAdoption has already read the instruction list and is awaiting other demand evidence. Operator submits new work. This changes the instruction journal without changing resident revision or runtime. StrigoiControl.submit wakes succession immediately. If that wake fires before the older poll returns false, it sets reconcileAgain. The older pass then installs a fresh delay, and blocked() rejects the coalesced pass. The newly accepted instruction can wait another 240–300 s before adoption starts.

Probe advanced ten polls to the cap, held the next demand result open, switched subsequent demand to true and fired the real immediate wake timer before returning false. No adoption at 239,999 ms, one at 240,000 ms. The wake coalescing test uses suspended state without a retry gate. The storm test covers suppressed storage wakes only. Track a monotonic explicit signal counter across a drive. For a newer signal, consume it with one immediate follow-up instead of installing stale non-storage backoff. Preserve storage and launch fences.

### 5. Major, proven — background flush retries through a storage hold

`src/orchestration/strigoi-lifecycle.ts:153-162` resolves both the failed and blocked reconcile calls. After a completed succession, delivery.flush inside src/orchestration/strigoi-succession.ts:140 can fail with EIO reading instructions. The driver arms a timer and reports one hold. Since reconcile now resolves, src/broker/strigoi-runtime.ts:36-38 immediately invokes the same flush again, then on every session update before the deadline. StrigoiDelivery.flush checks durable state, which lacks the transient hold. The broker reports each raw error through onError.

Probe used the composed runtime and real StrigoiDelivery.flush with a failing instruction list. Startup plus five spaced notifications without advancing the retry clock produced **seven flush calls and six raw errors** in addition to the hold. The retry fixture's default delivery lacks flush and its storage test calls lifecycle directly. Have the broker skip its automatic flush while storage-blocked, or put both background flush sites under one retry owner. Exercise the subscription path with an instruction-store fault and verify a single diagnostic and automatic recovery.

## Verification

Direct Node 24 Vitest run with runner config loader, cache disabled and one worker passed 19/19 across four files. Six disposable assertions reproduced the five defects above. Existing succession retry, resident retirement and wake coalescing tests passed 13/13. The restart probe also passed through evidence startup and reconstructed SessionRegistry, still with only the failed sync. An initial probe poisoned its fixture's own cleanup queue, so the final run isolated the failing writer in a separate SessionStore over the same fixture path. No socket tests, full suite, live state, actual power cuts or other branches used. The base write-tail dependency is already disclosed in the implementation handoff and is separate from the restart barrier.

Scratch removed. Tracked worktree and index unchanged. Range whitespace check clean. Final Git state follows.

```text
$ git status --short
?? handoffs/perf-20261212/BRIEF.md
?? handoffs/perf-20261212/REVIEW-BRIEF.md
?? handoffs/perf-20261212/review-w2-strigoi-backoff.md

$ git log --oneline -5
935a178 perf(strigoi): bounded succession retries and no-op retirement writes
188968a WIP: journal read reductions and Strigoi evidence reads (operator's uncommitted work)
46d3953 Derive worker wall-clock usage and persist only deadline transitions
e8159df Offer Cursor orchestrator models from the installed agent listing.
6871966 Merge pull request #176 from Brandon1138/fix/managed-worker-fold-and-cursor
```

VERDICT: changes-required (1 blockers, 4 majors)
