# W2 Strigoi succession retry storm

## Intake

Branch `perf/w2-strigoi-backoff` started at `188968ac14a46e78457d92a3b885bcea58b429a0`. Only untracked handoff directory present at intake. Scope is succession, lifecycle, resident retirement, focused helpers and tests. No changes to W3 catalog or storage code.

Operator measurements in BRIEF.md give 5,665 snapshots/hour on Dec 7 and 858/hour on Dec 12 for cancelled b44dccac, plus 137 ENOSPC stacks on Dec 7. These are historical observations. Verification here uses isolated fixtures. Preserve matching generation exit evidence, durable acknowledgement, admission fencing and recovery after a blocker clears. No live broker connection or state writes.

## Findings before edits

- Read repository constraints, ADR 0001, product brief and approved design. A completed turn, stop or sentinel exit -1 alone cannot authorize replacement. Never drop a real retirement write or advance past an ambiguous result.
- Read-only tails only. Last 2 MiB of resident records show transition 1c5e1a8e entered deferred adoption with successor b44dccac at revision 221. Revision 222 (Nov 24 11:14:42 UTC) records `recovery-retries-exhausted`, `recoveryAttempts=3`. Same transition remained there until revision 223 on Dec 12 11:16:41 UTC reset the episode. Revisions 224–225 set deadline and superseded the transition. A 12 MiB catalog tail contained 489 byte-equivalent serialized records for b44dccac, one distinct payload, generation 1, `exited`, exit 0, updated Nov 24 11:14:42 UTC. Brief calls it cancelled. Both terminal labels take the same branch.
- Base strigoi-succession.ts:188–190 routes an unavailable committed/adopting/reconciling successor to replaceUnavailable. Lines 264–269 check retirement (unconditional persist in session-lifecycle-controller.ts:55) BEFORE the three-attempt limit. Unchanged exhausted hold returns false at lines 179–183. Lines 138–143 re-arm in one second on false or throw, including ENOSPC. Broker also reconciles on every session update, so a timer-only change would leave an event-driven storm.
- Exit observer sends an asynchronous catalog write and swallows failure. A terminal in-memory record alone cannot prove fsync. Host-group absence likewise needs durable confirmation before trusting an in-memory observation. StrigoiStore converts write/sync failures to STRIGOI_IO_ERROR.
- Integration dependency for W3 owner: base SessionStore.enqueue chains only on fulfilled writeTail. Real rejected append leaves future put calls rejected even after disk recovers until restart or store-level recovery. No W3 source edits here. Will inject failure at the catalog boundary to test retry independently.
- Worker reporting via `cyberdeck event submit` would connect to the prohibited live broker (src/cli/full-program.ts). No CLI event or MCP call. Progress here and in chat.

## First implementation pass

- Added process-local jittered polling (80–100% of 1 s doubling up to 300 s), revision/epoch/transition resets, exact persisted launch deadlines, and an event-driven retry gate. Explicit-resume holds stop the recovery driver. Existing launch counts, control operations, and generation checks remain authoritative.
- Reuse an acknowledged retirement for the same runtime and retirement facts. Reuse an exact recovered receipt, share pending fsync, evict failed attempts, and recheck runtime after awaiting a write. No change to catalog format or W3 sources. Fresh exit still requires one confirmation when the observer's asynchronous result is unavailable.
- Surface a storage hold via lifecycle inspection (Fleet and control), with a single concise error per episode. Keeping this transient avoids writing through a broken disk and preserves phase markers, interrupted mutation IDs, and other durable holds. Storage errors during packet preparation must retry instead of being mistaken for corrupt evidence.
- Node 24.18.0 from local mise installation. Direct tsc -p tsconfig.json --noEmit passed in first pass. Direct Vitest uses --configLoader runner --no-cache to avoid shared dependency writes.

## Interim checks

- Initial mixed run on the first implementation passed 128/130 (including all integration succession tests and the dependency rule). One restart-reliability case timed out at the default 10 s under concurrent load. Rerun with --testTimeout 30000 passed both restart reliability and the new storm tests, 13/13. The other failure is the unmodified file-size gate. Base 188968a already has src/broker/main.ts at 517 and src/client/fleet/picker-orchestrator.ts at 587 (git show and wc -l). Neither path is W2. No change to those files or the baseline.
- New timer test exercises the real lifecycle timer, fake time and failure at SessionStore.put before enqueue. 600 simulated seconds saw nine additional failed retirement puts after the first failed exit publication and confirmation, zero new durable phase revisions during the outage, one operator-facing ENOSPC message. Next deadline after recovery completed succession with one checkpoint, one adoption and at most one active resident.
- Two terminal variants seed the third replacement in deferred adoption and deliver a real fixture exit. Across restart, 10 registry reconciliations plus 10 direct driver passes over 10 simulated minutes issue zero retirement calls, zero catalog writes, zero scheduled wakes, stable revision. Explicit resume still replaces once without inference. Participant hold test confirms steady journal revision and growing retry delays while blocked.

## Baseline and broader validation

- Verified the comparison on an isolated git archive of 188968a under TMPDIR. Both terminal labels produced exactly **20 duplicate catalog puts per 20 passes** (two passing count assertions). Same workload on W2 produced **0/20** for each. Running the file-size test on the untouched archive reproduced exactly the same two violations (1/2 passed). Only baseline tests and outputs differ in the temporary comparison. No source patches applied to baseline.
- First broad W2 pass with three Vitest workers passed 352/354. Besides the file-size failure, the 1024-capture strigoi-source-journal stress test hit its own 120000 ms timeout and temporary-directory cleanup reported ENOTEMPTY. Isolated rerun pending. No socket EPERM in this run.
- Controller-only tests passed 3/3 including shared in-flight host absence write, failed sync and successful retry, generation change before completion, unknown sentinel, null exit, terminal finalization and a recovered receipt. tsc clean after typing mock and using ES2023 promise construction.

## Refinements and guarantees

- Isolated rerun of tests/persistence/strigoi-source-journal.test.ts passed 15/15 in 114.19 s, including the 1,024 captures with its original 120 s limit. The earlier timeout and cleanup error did not reproduce. Direct tsc passed again. Architecture run passed dependency rule 13/13 and file-size 1/2, same two baseline offenders.
- Retry timer and deadline calculations use the same injected clock. Polling is process-local. Durable 1/5/30 s launch/replacement deadlines still win. Coalesced background updates respect the pending retry. New runtime exit/attention/attachment or control input can wake a non-storage wait. Epoch changes clear the timer. Obsolete drain completions cannot wake another epoch.
- On an exhausted recovery the driver still confirms the last phase marker once after restart or visible failed sync. It does not re-enter retirement. Busy checkpoints and identical participant holds no longer create their own revision changes. A stalled I/O operation reports through lifecycle inspection and the error sink, preserving explicit failure for direct callers.
- Fsync-before-ack is preserved by awaiting the exact runtime's write and invalidating failed promises. Tests fence a second concurrent caller through failure, require a successful retry, and reject a generation change while awaiting completion. Terminal transition tests cover a recovered record and replay of the held phase. The existing succession integration suite exercises fsync failure before and after each phase. W2 leaves atomic rewrites, validated reads, external-edit detection, store format, grant derivation, admission, and attempt limits unchanged. No caching of repository decisions across revision changes. Existing source-journal tests verify external changes and sync/close ambiguity.
- The controller's receipt keys only retirement facts. Other session edits retain their normal independent catalog persistence. Fresh in-process exits still require one acknowledged confirmation because the separate exit observer can silently lose its own asynchronous write. No change to session-runtime-observer.ts. A new process relies on validated recovered sessions. This work does not repair or compact an existing catalog, reset the launch cap, or replace a missing exit with an assumption.

## Cross-track check and commit status

- W3 commit `1495c95` arrived during verification. Read its committed SessionStore only through git show. Its serialized queue recovers after rejection, syncs a visible uncertain append before allowing a deduplication hit, and compares normalized hashes on put. This addresses the base-only integration dependency above.
- Isolated temporary export of `1495c95` plus the current W2 source/fixture passed **15/15**. Eight W2 retry tests, six existing W3 store durability tests, and one temporary integration probe. Probe wrapped only the fixture catalog FileHandle.sync to throw ENOSPC after writing actual terminal bytes. The asynchronous exit plus first confirmation plus four scheduled retries hit six failed syncs, **one physical exit row**, one diagnostic and no second launch. Restoring sync completed the same transition, with a successful sync before spawn, exit 0 reloaded and still one terminal row. No W3 files changed in either worktree. This is a fault-injected integration check. W2 on 188968a alone still has the old SessionStore writeTail limitation.
- Full Strigoi run split around the isolated stress suite. All other orchestration and persistence Strigoi cases plus integration succession, resident retirement, dependency rule passed **403/403** (27 files). The isolated persistence suite passed **15/15**. Subsequently added a transient-read test and tightened hold equality and stale drain wake handling. Latest tsc clean, focused retry, wake and controller cases passed **13/13**.
- Staging explicitly named W2 sources and tests failed before touching the index. Per BRIEF rule 9 the changes are left **unstaged and uncommitted** on `perf/w2-strigoi-backoff`. No lock removal, bypass or push. Exact Git error follows.

```text
fatal: Unable to create '/Users/brandon/code/personal/cyberdeck/.git/worktrees/cd-perf-w2-strigoi-backoff/index.lock': Operation not permitted
```

Intended host-side commit when writable, including only W2 files and this handoff. BRIEF.md and the dependency symlink are excluded.

```sh
cd /Users/brandon/code/personal/cd-perf-w2-strigoi-backoff
rtk git add -- src/orchestration/session/session-lifecycle-controller.ts src/orchestration/strigoi-lifecycle.ts src/orchestration/strigoi-succession.ts src/orchestration/strigoi-succession-retry.ts tests/orchestration/session/resident-retirement.test.ts tests/orchestration/strigoi-succession-fixture.ts tests/orchestration/strigoi-succession-retry.test.ts handoffs/perf-20261212/w2-strigoi-backoff.md
rtk git diff --cached --check
rtk git commit -m "fix(strigoi): park exhausted recovery and back off stalled succession"
```

## Final verification and handoff

- Latest code rerun passed **167/168** across ten files. All W2, lifecycle, wake, restart, integration succession and dependency tests passed. Only the same inherited file-size assertion failed. Combined distinct coverage across split runs is 419 passing tests outside file-size, plus one pass and one failure in file-size. No EPERM test failures. Full broker/server and live-provider tests were not run. No claim about live CPU, RSS or production recovery.
- W2 production line counts are 488 succession, 409 lifecycle, 408 session lifecycle controller, 111 retry helper. No baseline edit. `git diff --check` and an explicit whitespace check of new files passed. `git diff --cached --stat` empty. Temporary exports and the identified timed-out test residue removed.
- Host integration should include W3's recovered write queue and independent size fixes for broker/main and picker-orchestrator. Without W3 a fresh in-process exit may add one confirmation snapshot beyond the observer, because W2 cannot assume success of the observer's unacknowledged write. Confirmed and recovered retirement checks are quiet.

Reproduction from the worktree, using the same directly invoked binaries and no dependency cache writes.

```sh
cd /Users/brandon/code/personal/cd-perf-w2-strigoi-backoff
rtk proxy env PATH="$HOME/.local/share/mise/installs/node/24/bin:$PATH" /Users/brandon/code/personal/cyberdeck/node_modules/.bin/tsc -p tsconfig.json --noEmit
rtk proxy env PATH="$HOME/.local/share/mise/installs/node/24/bin:$PATH" /Users/brandon/code/personal/cyberdeck/node_modules/.bin/vitest run --configLoader runner --no-cache --maxWorkers 1 tests/persistence/strigoi-source-journal.test.ts
rtk proxy env PATH="$HOME/.local/share/mise/installs/node/24/bin:$PATH" /Users/brandon/code/personal/cyberdeck/node_modules/.bin/vitest run --configLoader runner --no-cache --maxWorkers 3 --testTimeout 30000 tests/orchestration/*strigoi*.test.ts tests/persistence/strigoi-*.test.ts --exclude tests/persistence/strigoi-source-journal.test.ts tests/integration/strigoi-succession.test.ts tests/orchestration/session/resident-retirement.test.ts tests/architecture/dependency-rule.test.ts
rtk proxy env PATH="$HOME/.local/share/mise/installs/node/24/bin:$PATH" /Users/brandon/code/personal/cyberdeck/node_modules/.bin/vitest run --configLoader runner --no-cache --maxWorkers 3 --testTimeout 30000 tests/orchestration/strigoi-{succession,succession-retry,restart-reliability,reconcile-wake,lifecycle,lifecycle-integration}.test.ts tests/integration/strigoi-succession.test.ts tests/orchestration/session/resident-retirement.test.ts tests/architecture/{file-size,dependency-rule}.test.ts
```

Git output after the staging refusal, before appending this section. The untracked handoff directory contains BRIEF.md and w2-strigoi-backoff.md.

```text
$ git status --short
 M src/orchestration/session/session-lifecycle-controller.ts
 M src/orchestration/strigoi-lifecycle.ts
 M src/orchestration/strigoi-succession.ts
 M tests/orchestration/strigoi-succession-fixture.ts
?? handoffs/perf-20261212/
?? src/orchestration/strigoi-succession-retry.ts
?? tests/orchestration/session/resident-retirement.test.ts
?? tests/orchestration/strigoi-succession-retry.test.ts

$ git log --oneline -5
188968a WIP: journal read reductions and Strigoi evidence reads (operator's uncommitted work)
46d3953 Derive worker wall-clock usage and persist only deadline transitions
e8159df Offer Cursor orchestrator models from the installed agent listing.
6871966 Merge pull request #176 from Brandon1138/fix/managed-worker-fold-and-cursor
1f65dbf Keep Cursor activity and readiness logic within architecture limits
```

## Fix round 1

Intake HEAD `935a178` on `perf/w2-strigoi-backoff`. Four untracked brief/review files already present. Reviewed all five findings, original constraints and resident design. Plan to reproduce each with permanent tests on this HEAD before changing production code. W2 owns one acknowledged retirement persist per recovered runtime. W3 owns store sync and deduplication. No staging, commit or push per fix brief. CLI worker events require `withClient` on /tmp/cyberdeck-501.sock (UID 501), forbidden by BRIEF rule 3. Recording progress here and in chat.

### Finding 1 — restart barrier

Red on 935a178 production code. `rejects a visible exit after restart until a catalog sync succeeds` injected EIO on a real SessionStore FileHandle.sync, loaded the complete row in a new store and got `confirmed` instead of rejection. The corrected unit expectation also saw zero acknowledged puts instead of one. Controller tests 2/4 passed. Before any source change, file-size passed 1/2 with only inherited src/broker/main.ts (517) and src/client/fleet/picker-orchestrator.ts (587).

### Red suite before source edits

Focused Vitest on the three W2 test files passed 9/21 and failed 12/21. All five findings reproduced. Corrected one test-only TypeScript cast after the first typecheck.

- 2. `retries the first journal read EIO after renewal from the timer alone` failed with StrigoiStoreError from the real readSelected translation. Syntax failure control stayed closed.
- 3. `caps accumulated backoff at the %s hold deadline` missed all five deadlines with deterministic 80% jitter. Busy, unknown checkpoint and adoption were 84 s late, refused retry 84.8 s late, observed native checkpoint 48.8 s late.
- 4. `keeps an explicit submit wake fired during a capped deferred-adoption poll` used StrigoiControl.submit, InstructionQueue and StrigoiDelivery. Real timer fired while demand was unresolved at the 240 s cap. No adoption on the coalesced pass.
- 5. `blocks subscription flushes during a storage hold and recovers on the timer` used the composed registry subscription and a failing InstructionStore.list. Startup plus five spaced updates gave seven real flushes and seven diagnostics (one hold plus six raw errors).

### Findings 1 and 2 — green

9/9 selected controller, restart and journal cases passed. Removed the recovered-row shortcut. First exact retirement now shares an awaited catalog.persist, evicts failed attempts, and rechecks runtime identity, generation and terminal facts before confirming. The real sync test proves two rejected syncs across restart, then one successful sync and zero additional puts in 20 checks. W3 sources untouched. No catalog format, rewrite, external-edit or retention changes.

Required W1 overlap under BRIEF's minimal-change exception: two lines in `src/persistence/strigoi-store.ts` pass the original read error via ErrorOptions.cause. The wrapper code and validation behavior stay intact. Without this boundary change W2 cannot distinguish an actual read EIO from corruption. Existing storageFailure follows the cause. Timer alone completed renewal after EIO, one diagnostic. `does not turn a journal validation failure into a transient storage retry` rejected with no wake or submission. Preserve this cause in W1's rewritten select catch during integration.

### Finding 3 — green

All 5 deadline cases passed at exactly 120 s or 600 s. Waiting steps return pollBy from the durable request/attempt timestamp and current native evidence. It caps jittered polling until publication. Published holds resume ordinary backoff and persisted launch/replacement times still take precedence. No extra inference or inferred completion.

### Finding 4 — green

The real submit wake now initiates one adoption on the coalesced pass with zero additional simulated time at the 240 s cap. Lifecycle records accepted immediate wakes across each drive. A newer wake leaves the gate open instead of overwriting it with stale polling. A future launch deadline or storage failure still installs its delay. Selected signal, journal, storage, deadlines and participant cases passed 11/11.

### Finding 5 — green

One necessary line in `src/broker/strigoi-runtime.ts` gates the caller's automatic flush on lifecycle storage backoff. Only the broker knows about this extra flush after a resolved reconcile. No changes to instruction acceptance, delivery state or the instruction store. Same startup and five updates now cause **1 flush, 1 diagnostic, 0 raw errors**. Timer alone triggers the second, successful flush and clears the hold. First full focused pass 27/27 across polling, retry, retirement, wake and broker runtime, direct tsc clean.

Isolated source-journal stress run passed 15/15 in 55.27 s including the original 1,024-capture test (unchanged 120 s limit). Adding signal interleavings on both sides of poll completion and explicit checks for storage and launch fences.

### Extra race checks and integration boundaries

Additional wake checks 4/4 passed. Final test name for finding 4 is `keeps an explicit submit wake fired %s a capped deferred-adoption poll returns` with both before and after cases. Both submit exactly one adoption at the current clock value. `preserves storage backoff when a wake races a failing demand read` and `preserves a durable launch deadline across an in-flight wake` passed. The latter verifies no second preparation at 999 ms and exactly one at 1,000 ms. Moved the decision about an outstanding launch delay into retry.wait alongside scheduling. Direct tsc passed again.

The new test file `tests/orchestration/strigoi-succession-polling.test.ts` is untracked and belongs in the orchestrator's commit along with tracked changes. Exclude all four pre-existing untracked handoff files. No changes to W3, dependencies, shared checkout, live data or git index. This run covers injected failures and real temporary files, no live broker, provider or actual power loss. W3's separate fresh-load sync fix is still required on integration for a zero-byte first confirmation. On this branch the base store appends once for that barrier and its rejected write queue still requires a new store after a real failed append.

Independent final architecture run 14/15. Dependency rule 13/13. File-size 1/2, identical to red run. `git show HEAD` confirms 517 and 587 lines respectively in the two untouched files. Largest changed source is strigoi-succession.ts at 496 lines. No baseline edit. Broad run with three workers hit the delivery integration file's 30 s per-case limit for routine, workflow, workflow-participant and transfer. Isolated verification pending.

Three-worker broad run passed 443/448 across 33 files in 411.35 s. Only failures were the four 30 s timeouts and the identical inherited architecture failure. No EPERM test failures. All W2 regressions passed, including both terminal variants. Performance preserved in the fixture. Cancelled and exited exhausted residents each issue **0 catalog puts, 0 retirement calls and 0 wakes for 20 passes** over 10 simulated minutes, compared to 20 puts per 20 passes on 188968a measured above. Persistent ENOSPC still yields **9 scheduled retries in 600 s**, at most 11 total attempts including initial publication and confirmation, one diagnostic, unchanged durable revision during outage and automatic recovery. No optimization reverted.

### Fix round 1 final verification

Isolated delivery rerun passed **5/5** in 67.35 s with unchanged per-case limits. Routine 15.170 s, workflow 17.914 s, workflow participant 14.748 s, passive 4.197 s and transfer 12.610 s. Across the broad run and disjoint journal stress file, with delivery retried separately, **462/463 distinct tests passed**. Only inherited file-size failure remains. No host-wide or socket suite run. TypeScript clean, no staged changes, no commit attempt. `git diff --check` and separate new-file whitespace scan clean.

Reproduction in this worktree using Node 24.18.0. The parallel run includes the known size violation. Use the last command to isolate delivery under contention.

```sh
cd /Users/brandon/code/personal/cd-perf-w2-strigoi-backoff
rtk proxy env PATH="$HOME/.local/share/mise/installs/node/24/bin:$PATH" /Users/brandon/code/personal/cyberdeck/node_modules/.bin/tsc -p tsconfig.json --noEmit
rtk proxy env PATH="$HOME/.local/share/mise/installs/node/24/bin:$PATH" /Users/brandon/code/personal/cyberdeck/node_modules/.bin/vitest run --configLoader runner --no-cache --maxWorkers 1 --testTimeout 30000 tests/orchestration/strigoi-succession-polling.test.ts tests/orchestration/session/resident-retirement.test.ts tests/orchestration/strigoi-succession-retry.test.ts tests/broker/strigoi-runtime.test.ts tests/orchestration/strigoi-reconcile-wake.test.ts
rtk proxy env PATH="$HOME/.local/share/mise/installs/node/24/bin:$PATH" /Users/brandon/code/personal/cyberdeck/node_modules/.bin/vitest run --configLoader runner --no-cache --maxWorkers 1 --testTimeout 30000 tests/persistence/strigoi-source-journal.test.ts
rtk proxy env PATH="$HOME/.local/share/mise/installs/node/24/bin:$PATH" /Users/brandon/code/personal/cyberdeck/node_modules/.bin/vitest run --configLoader runner --no-cache --maxWorkers 3 --testTimeout 30000 tests/orchestration/*strigoi*.test.ts tests/persistence/strigoi-*.test.ts --exclude tests/persistence/strigoi-source-journal.test.ts tests/broker/strigoi-*.test.ts tests/integration/strigoi-{succession,delivery,delivery-retry}.test.ts tests/orchestration/session/resident-retirement.test.ts tests/architecture/{file-size,dependency-rule}.test.ts
rtk proxy env PATH="$HOME/.local/share/mise/installs/node/24/bin:$PATH" /Users/brandon/code/personal/cyberdeck/node_modules/.bin/vitest run --configLoader runner --no-cache --maxWorkers 1 --testTimeout 30000 tests/integration/strigoi-delivery.test.ts --reporter=verbose
```

```text
$ git log --oneline -5
935a178 perf(strigoi): bounded succession retries and no-op retirement writes
188968a WIP: journal read reductions and Strigoi evidence reads (operator's uncommitted work)
46d3953 Derive worker wall-clock usage and persist only deadline transitions
e8159df Offer Cursor orchestrator models from the installed agent listing.
6871966 Merge pull request #176 from Brandon1138/fix/managed-worker-fold-and-cursor

$ git status --short
 M handoffs/perf-20261212/w2-strigoi-backoff.md
 M src/broker/strigoi-runtime.ts
 M src/orchestration/session/session-lifecycle-controller.ts
 M src/orchestration/strigoi-lifecycle.ts
 M src/orchestration/strigoi-succession-retry.ts
 M src/orchestration/strigoi-succession.ts
 M src/persistence/strigoi-store.ts
 M tests/orchestration/session/resident-retirement.test.ts
 M tests/orchestration/strigoi-succession-retry.test.ts
?? handoffs/perf-20261212/BRIEF.md
?? handoffs/perf-20261212/FIX-BRIEF.md
?? handoffs/perf-20261212/REVIEW-BRIEF.md
?? handoffs/perf-20261212/review-w2-strigoi-backoff.md
?? tests/orchestration/strigoi-succession-polling.test.ts
```

## Fix round 2

Intake HEAD `7607446b026a08062f15d9b7d5bd820ff56792a9` on `perf/w2-strigoi-backoff` includes W1. Four untracked brief files, no tracked edits or competing round-2 notes. This worker owns the second checkpoint deadline, suppressed first-resident flush and W1 resident read fault coverage. First reproduce each on this merge before production changes. No staging, commit or push per FIX-BRIEF. CLI event submit uses withClient and /tmp/cyberdeck-501.sock (UID 501), forbidden by BRIEF rule 3. Progress recorded here and in chat.

### W1 read seam and baseline

Before test or source edits, direct Vitest on polling and architecture passed 24/27. EIO spy got zero calls and the validation case resolved. Both targeted the old resident readSelected. The merged StrigoiStore.snapshot already preserves the original error in cause around journal.readSnapshot. Its fold rejects invalid records with STRIGOI_CORRUPT_STATE. No W1 source change needed. Dependency rule 13/13, file-size 1/2. Only src/client/fleet/picker-orchestrator.ts exceeded the limit at 587 lines, outside W2.

### Permanent regression probes on unchanged 7607446 production code

Focused subset passed 3/6. Both W1 tests now inject faults through readSnapshot. `retries the first journal read EIO after renewal from the timer alone` produced one EIO diagnostic, held the requested phase, then completed on its timers. `does not turn a journal validation failure into a transient storage retry` rejected with STRIGOI_CORRUPT_STATE and the injected SyntaxError cause, no wake or submission. The existing completed-succession storm control also passed.

- Major 1. `keeps the first checkpoint deadline when readiness changes at %i ms` used production StrigoiTurns.boundary, real lifecycle timers under fake time and 80% jitter. At 101,600 ms, a safe first check and unsafe second check scheduled the next wake 84,000 ms past deadline. Flipping only at 120,000 ms gave no hold. Both failed, zero checkpoint attempts on the deadline tick.
- Major 2. `replays one suppressed flush on the first resident after timer recovery without another update` used started InstructionQueue, StrigoiControl, StrigoiDelivery, real admission, fixture stores and registry subscription. A resident readSnapshot EIO in delivery preparation queued the instruction. A binding readSelected EIO suppressed the update pass. After recovery and another simulated 600 s the status was queued with 0 flushes and 0 provider calls.

### Deadline fix and W1 verification

Both checkpoint preflights now use waitForCheckpointBoundary to cap non-modal waits at requestedAt + 120 s or publish awaiting-safe-boundary immediately if due. Both readiness checks remain, as do the immediate modal holds, admission fences and attempt limits. Focused journal and deadline cases passed 10/10 including both readiness changes. No provider submission at 120 s and no zero-delay repoll. Direct Vitest with one worker passed 121/121 across all 12 tests/persistence/strigoi-*.test.ts and validated-journal*.test.ts files in 154.78 s, including the 1,024-capture test. No persistence edits.

### Suppressed flush fix

StrigoiSuccessionRetry retains one callback on the storage hold. Successful passive reconciliation consumes it once. Terminal succession already flushes and clears the hold itself. The broker serializer in src/broker/strigoi-runtime.ts owns both updates and this deferred pass. Recovery skips redundant lifecycle work and checks disposal and the storage gate before delivery. No new timer or unbounded queue. Only the broker knows when a subscription flush was suppressed, so this is the same W2 integration file as round 1.

Initial direct tsc clean. Polling, broker runtime and reconcile wake passed 21/21. The first resident had 0 flushes through 799 ms, then 1 flush, 1 provider-facing fixture call and a rendered receipt on the original instruction at 800 ms, still 1 after another 600 s. The completed-succession control still made 1 failed flush and 1 diagnostic through startup and five updates, then 1 successful recovery flush.

### Timer isolation and disposal

Added `discards the suppressed passive flush when disposed during storage recovery`. No delivery after disposal during reconcileActive. The passive recovery case also counts exactly three lifecycle calls over the full interval (startup, update and retry).

Under concurrent load, the existing completed-succession control once counted 4 flushes instead of 2 on both archived 7607446 and patched source. A three-case instrumented temporary export reproduced it once. Trace showed WorkerTurnEngine.mergeNativeObservation at worker-turn-engine.ts:1431 publishing an extra registry update during recovery, after the five explicit updates. Its native poll started under wall time before fake timers were installed. Started the successor under fake time and excluded the first resident's unrelated startup poll before enabling broker recovery timers. All original assertions retained. The three delivery and disposal cases then passed 3/3 under load. Scratch exports self-removed. No change to production native polling.

### Differential and wider checks

A fresh temporary git archive of 7607446 with the final polling file passed 4/7 in the selected regression subset. Both journal tests, the disposal guard and the completed-succession storm control passed. Only the two changing-readiness cases and the passive recovery case failed as expected. Final tsc -p tsconfig.json --noEmit passed.

Two-worker Strigoi, retirement and architecture run passed 375/382 across 26 files in 600.30 s. Seven failures included the inherited Fleet picker file size and the native polling race diagnosed above, before fixture isolation. Delivery integration hit its explicit 30 s limit on routine, workflow, workflow-participant and transfer. The restart test at strigoi-restart-reliability.test.ts:21 found nextAttemptAt undefined after a 20 ms wait for the fixture exit. No socket EPERM. Rerunning delivery integration, restart and the complete final polling file with one worker.

Performance assertions passed in the wider run. For both exhausted cancelled and exited successors, 20 checks over 600 simulated seconds gave **0 catalog puts, 0 retirement calls, 0 scheduled wakes** compared with 20 puts per 20 checks on 188968a measured earlier. Persistent ENOSPC still caused **9 scheduled retries in 600 s**, at most 11 attempts including initial publication and confirmation, one diagnostic and no durable revision growth during failure. Automatic recovery completed with one checkpoint and one adoption. No optimization reverted.
