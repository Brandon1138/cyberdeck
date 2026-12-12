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
