# W4 Fleet projection review

Reviewed range on perf/w4-fleet-projection
`188968ac14a46e78457d92a3b885bcea58b429a0..b77b9fad2c2ed3113beaf4b102b72e9550a67578` (22 files). Initial status only untracked BRIEF.md and REVIEW-BRIEF.md. Review scoped to changes in this range. Host suite result supplied by reviewer brief.

## Review log

Read wave intent and implementation handoff. Checked revision ownership, failure recovery, read ordering, client resync and rendering against base.

Compared both benchmark JSON files with the handoff. The reported means, counts and bytes match. The script measures warm reads separately from timed validation, with synthetic ports. No live CPU or RSS inference. Read PR #133 guarantees, CLAUDE.md invariants and BUGS.md standing constraints. No key decoder, grant derivation, lease mutation, handoff transaction, delivery, fragment or persistence writer changed.

## Findings by severity

### 1. Major, proven — one atomic handoff can appear split across controllers

`src/broker/fleet-projection.ts:98-110,145-163,209-219`

A warm read checks the deadline before awaiting metadata. Notifications stop being recorded at that deadline, but the already-running read still uses the partial dirty set after it resumes. Reproduced with real ObservedWorkerCoordinationService and a disposable WorkerCoordinationStore. No clock change inside a synchronous loop was necessary.

1. At 0 ms, project two workers owned by the same old controller. At 1,900 ms reconcile worker A's lifecycle, marking only A's subject dirty. Change the project stamp and hold the ensuing projects.list() read.
2. At 2,001 ms, commit handoffBatch for A and B to the new controller. Both post-commit IDs are ignored by mark(). The service reports both new owners.
3. Release the project read. The pending poll fetches A's new custody, reuses B's old custody and publishes a one-row delta. Observed owner pairs were [old, old], [new, old], [new, new]. Only the next poll repaired the impossible middle view.

The journal and lease transfer remain atomic. The display presents a partial transfer that never existed. The cache handoff test signals one subject at a fixed time, and the asynchronous generation test enters full validation before waiting.

Second handoff reproduction, same fault without deadline expiry. At 1,910 ms, made the project promise resolve via queueMicrotask immediately after the real store append finished. The recorded sequence was [appended, read new, observed]. The service installs all subjects synchronously after append (`src/broker/worker-coordination.ts:2419-2422`) and reports the batch only after another await (`src/broker/observed-worker-coordination.ts:110-115`). The incremental read sees A's new controller before receiving B's invalidation. The same split was observed. This is a controlled promise interleaving, not a measured frequency on a live broker.

**Fix for both paths.** Recheck the deadline before consuming dirty IDs. Also ensure custody is read from one commit. A local conservative fix is to rebuild the coordination join from one listSubjects() when a dirty subject's projected ownership changes, then mark every changed row before publishing. A longer-term alternative is to publish the complete changed-ID set synchronously with the authoritative map swap. A deadline check alone misses the second case.

### 2. Major, proven — one slow validation stalls every Fleet connection and accumulates abandoned reads

`src/broker/fleet-projection.ts:119-128,255-257`, `src/client/fleet/snapshot-feed.ts:86-104`

One broker-wide pending promise gates every reader. Hold only the first native inventory call, leaving every later call fast. Client A starts at 0 ms, B at 1 ms. Both hit their 5 s deadlines, then B's retry also times out. Only one inventory call has run. Dispose both feeds and release A. Inventory calls jump from one to three as both abandoned B requests run full resyncs. Reproduced using two real feeds, separate retained versions, one projection and a deferred source. Base let B read independently.

The caller deadline only bounds observation. Broker handlers survive disconnection and retain waiting requests and previous snapshots. An indefinite stall permits unbounded waiters. Even finite slow discovery can grow a backlog as clients keep retrying and each missing base forces another validation. Production inventory awaits binding and rollout reads in sequence (`src/persistence/codex-native-agent-inventory.ts:26-29,56-61`).

Existing simultaneous-client test uses successful warm reads. Deadline tests use a mock transport without a shared projection. Bound source work and queued demand. Coalesce compatible requests, keep at most one follow-up validation for later resync fences and reject excess or expired waiters. Stage results under a generation guard so abandoned work cannot publish over a newer refresh.

### 3. Major, proven — two-second fallback can leave expired custody visible for almost four seconds

`src/broker/fleet-projection.ts:145,207-218,298`, `src/client/fleet/snapshot-feed.ts:49-55,76,99-104`

Connected the real feed to the projection and ObservedWorkerCoordinationService with a fake clock and in-memory initial state. Full read at 0 ms, subscription refresh at 100 ms, external controller lease expires at 110 ms. At 1,800 ms the service reports orphaned. An unrelated invalidation produces a 1,900 ms warm poll returning unchanged. It cancels the fallback and schedules the next poll for 3,900 ms. At 3,899 ms Fleet still shows active custody without a stale warning. It receives the orphaned delta at 3,900 ms. Base rechecked leases on the invalidation read. This affects displayed ownership and adoptability only. Authorization remains authoritative.

The cache test advances exactly 2,000 ms before polling. The feed timer test uses canned replies. Neither combines the two clocks. Schedule validation against the last authoritative check, independently of warm refreshes. For example, expose the remaining validation interval in replies or request a forced validation on an independent cadence while preserving the delta base. Add the above intervening invalidation case.

### 4. Minor, proven — repairing an ordinary binding conflict only restores half the Strigoi row

`src/broker/fleet-projection.ts:150-160`

Activated Strigoi #1 in a disposable OrchestratorStore and added a conflicting primary binding to bindings.jsonl. StrigoiStore correctly raised STRIGOI_SESSION_CONFLICT and the first projection omitted the resident. Removed the ordinary binding only. The store immediately returned the active resident. The warm projection restored controllerId but omitted strigoi and the Strigoi #1 name. A forced read against identical files restored both. The stale row lacks the canonical flag used for Fleet grouping and focus until revalidation.

The resident store also depends on the ordinary journal (`src/persistence/strigoi-store.ts:90-98`). OrchestratorStore filters conflicting bindings at `src/persistence/orchestrator-store.ts:42-51`. The conditional inspect only notices a resident stamp change or a dirty previously canonical ID. The cache fixture changes independent mock ports, and the store collision test ends at the store. Reinspect on either journal stamp change, including recovery when the prior resident map is empty.

## Verification and boundaries

Node 24.18.0, direct Vitest 5.0.3 binary with `run --configLoader runner --no-cache --maxWorkers 1`. Eight files, 54/54 checks passed. Five W4 checks asserted the defects above, including both handoff interleavings. Five matching controls used the base projection and feed extracted with git show and import paths adjusted for the scratch directory. Base showed both new owners on the first read in both races, let B complete twice while A hung, dropped expired custody at 1,900 ms and restored canonical identity on the first repaired read. The other 44 checks were existing coverage in fleet-projection-cache, observed-worker-coordination, fleet-render-cache, fleet-snapshot-feed, fleet-lifecycle-persistence and strigoi-store.

Checked epoch and one-generation resync, order validation, retry fences, unchanged-row reuse, visible picker labels and confirmation expiry. No additional defect found there. Row maps are replaced on validation, the projection retains only the latest delta, and client line and preview caches use weak keys. Finding 2 concerns outstanding operations. No durability regression found in writer paths.

Scratch files and fixtures removed. No tracked changes or staging. No host suite rerun, live broker connection, deployment or network. Worker CLI reporting omitted because it uses worker.event.submit over the live socket excluded by wave rule 3 (`src/cli/full-program.ts:71-73`). No Cyberdeck MCP calls.

```text
$ git status --short
?? handoffs/perf-20261212/BRIEF.md
?? handoffs/perf-20261212/REVIEW-BRIEF.md
?? handoffs/perf-20261212/review-w4-fleet-projection.md
$ git log --oneline -5
b77b9fa perf(fleet): revisioned projection cache and render gating; stop re-parsing previews per frame
188968a WIP: journal read reductions and Strigoi evidence reads (operator's uncommitted work)
46d3953 Derive worker wall-clock usage and persist only deadline transitions
e8159df Offer Cursor orchestrator models from the installed agent listing.
6871966 Merge pull request #176 from Brandon1138/fix/managed-worker-fold-and-cursor
```

VERDICT: changes-required (0 blockers, 3 majors)
