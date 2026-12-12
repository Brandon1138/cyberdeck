# W8 · Worker report lookups and event projections

Started on perf/w8-report-lookups at 188968ac14a46e78457d92a3b885bcea58b429a0. Read BRIEF, REPORT finding D, CLAUDE and BUGS standing constraints. Scope is broker event lookup, submission and projection, their attention/wait consumers, and tests. Leave dirty for orchestrator. No commit, live broker connection or live state writes. CLI event reporting to live broker is excluded by the brief's socket ban.

## Starting evidence and gates

Finding D counted 200 projections and 180.28 ms median for missing ID plus next sequence with 10,000 synthetic events across 100 workers. Channel enumerates every page twice and service separately scans history for rate and sequence/active checks. Each projected page sorts the suffix. These are fixture results, not live timings.

First replace channel traversals with isolated lookup and per-worker sequence state and test that slice. Then index submission and ordered projection, compare every page to the old algorithm, and check consumers. Keep publication behind durable append, preserve explicit acknowledgements, authorization and global cursors.

## Local before measurement

Node 24.18.0, real service, in-memory store, 100 workers with ordered active RISK rows. One warm-up, median of seven. Timings in ms for missing ID + next sequence (channel helpers), one scoped page (first worker, 10 rows requested, any state), and one accepted RISK submission to service including validation but no disk or transport. The projection counter covers only the lookup pair.

| Events | Calls | Pair | Page | Accept |
| ---: | ---: | ---: | ---: | ---: |
| 100 | 2 | 0.075916 | 0.020417 | 0.127500 |
| 1,000 | 20 | 1.977708 | 0.090125 | 0.210250 |
| 5,000 | 100 | 38.641875 | 0.265125 | 0.263458 |
| 10,000 | 200 | 232.174375 | 0.846958 | 0.793875 |

Scratch fixture passed 1/1. Vitest uses a temporary copy of repository test settings with cacheDir under /private/tmp, native config loading and --no-cache to keep the shared dependency tree untouched. Both tool binaries run directly with Node 24 first on PATH.

## Step 1 complete

WorkerEventChannel now calls service.findEvent and service.nextSequence. The index supplies a deeply frozen clone on an ID hit, no allocation of pages on a miss, and a per-worker maximum independent of the last moved ordinal. The service rechecks sequence inside its existing serialized mutation. Role, compact collision comparison, credential acquisition, prior hash and receipt paths remain intact.

Before step 2, tsc --noEmit passed. 58/58 tests passed across worker-event-index, worker-event-channel, worker-coordination and integration/worker-coordination-events. New tests spy on projectEvents (zero calls for new, duplicate and collision paths including restart), verify nested immutability, inject an append failure during supersession, retry the same mutation, move an older sequence and restart, then assert authoritative stale-sequence rejection. No EPERM.

## Step 2 · Ordered indexes

The service now derives per-worker active and all-event orders, maximum sequence, unresolved count, and newest N original receipt times for a rate limit of N. The Nth newest timestamp must strictly exceed the window floor to hit the limit. Moving existing IDs changes neither receipt time nor sequence. Latest progress and oldest unpinned eviction inspect the worker's bounded active queue. Ordered blocks contain current references only, binary seek skips old ordinals, and a min-heap merges deduplicated scoped streams. Read up to one extra match. A drained page advances over unrelated events to the last committed global ordinal, preserving an ahead cursor. No storage format changes.

Initial step 2 run passed 62/62 across the same four suites plus worker-event-projection. Differential oracle copied the old filter/sort/slice logic independently. Three deterministic seeds each replay 1,200 sparse, out-of-order IDs plus 850 replacements and then commit 32 resolutions. Every page checked before/after moves for all intervention modes, default, single, duplicate, empty, absent and many-worker scopes, task, wave, kinds, severities, clamped sizes, and ahead cursors. Separate tie and empty-history checks passed.

## Consumers

The first attention policy page now supplies display rows up to the shared budget. Never promote scanned-only ordinals to received. Continue scanning held targets with zero display slots, keep the 20 x 50 metadata cap and use the last matching event's ordinal for policy progress. Waits retain current session-to-subject mapping in one pass and use the ordered active subset, skipping workers with zero unresolved pins. The separate K polling cadence and subject lookup mechanism are outside W8.

6/6 index and differential tests passed including strict rate expiry at the window boundary, out-of-order received times on disk reload and clock rollback. 153/153 passed in worker-report-projections, agent-control-service, orchestrator-attention-control, orchestrator-attention-receipts, worker-control-service. New consumer tests cover the 1,000th policy row, 1,001st-row backlog, partial and exhausted display budgets, repeat reads, lease-version loss, aliases, redaction and truncated 16-row waits. No append on reads. Typecheck passed.

## Local after measurement and first full targeted run

Same scratch fixture and Node version. Each pair calls the two new service methods directly. 1/1 passed. Sub-microsecond values are sensitive to timer noise. Projection counts and equality checks are the stable evidence.

| Events | Calls | Pair ms | Page ms | Accept ms |
| ---: | ---: | ---: | ---: | ---: |
| 100 | 0 | 0.001208 | 0.013958 | 0.111625 |
| 1,000 | 0 | 0.000917 | 0.007083 | 0.049958 |
| 5,000 | 0 | 0.000417 | 0.004583 | 0.041709 |
| 10,000 | 0 | 0.000375 | 0.004500 | 0.034292 |

Tradeoff at 10k in the same fixture, one initialization sample each, 3.30 ms before and 15.28 ms after. Additional entry and order references per retained ID, not another payload copy. No live sampling, disk timing or transport claims. Scratch benchmark removed from the worktree.

23 targeted suites passed 363/363. Six storage checkpoint tests passed, two cross-process cases excluded by name (include child termination). No socket/listen tests needed, no EPERM failures observed.

Architecture result 14/15. dependency-rule passed 13/13. file-size passed 1/2, existing failures at src/broker/main.ts (517 > 500) and src/client/fleet/picker-orchestrator.ts (587 > 500). git show 188968a:<path> | wc -l reproduced both lengths. git diff --exit-code 188968a -- src/broker/main.ts src/client/fleet/picker-orchestrator.ts docs/architecture/file-size-baseline.json was clean. Neither file is W8-owned and Fleet belongs to W4. Orchestrator to reconcile these at integration. W8 coordination shrank from 2,801 lines to 2,718 with a ceiling of 2,807. Baseline untouched.

## Final guardrails

Projection returns a shallow row copy to protect scalar index keys. The new single-event lookup remains a deeply frozen detached snapshot. Added a 4,096-row access counter regression, including late seek, unrelated empty scope and real accepted mutation, plus a page mutation guard. Projection tests 6/6 passed and typecheck clean. Coordination is now 2,719 lines including the advisory-sequence API comment.

Final scratch rerun 1/1 passed. At 10,000 rows, 0 projections and 0.000416 ms per lookup pair, 0.004875 ms per scoped page, 0.031792 ms per accepted service submission. Initialization sample 12.65 ms. The integration decision should rely on projection counts and correctness over precise timings.

## Final verification and integration

- Node 24.18.0, direct tsc -p tsconfig.json --noEmit passed. git diff --check clean. No trailing whitespace found in new TypeScript files.
- Final targeted rerun passed 365/365 in 23 suites, replacing the earlier 363 count. Broker worker-event-{channel,index,projection}, worker-coordination, observed-worker-coordination, orchestrator-attention-*. Integration worker-coordination-{events,ownership}, worker-directed-handoff, orchestrator-attention-lifecycle. Orchestration orchestrator-attention-*, worker-control-service, worker-handoff-service, worker-report-projections, orchestrator-session-liveness, agent-control-service. Persistence worker-coordination-store and orchestrator-attention-store.
- Additional persistence/worker-coordination-checkpoint passed 6/6 selected. Two unrun cross-process tests, no EPERM failures. Full host suite left to orchestrator. Final architecture rerun reproduced 14 passed, 1 failed, same two unrelated size violations only.
- Fsync before acknowledgement remains at store.append (handle.sync), then service.commit records every event synchronously before returning. Failed append test preserves prior projection, global cursor, sequence and retry. Store timing and post-persistence observer tests passed. No new I/O, checkpoints, persistent caches or cross-process visibility rules. Existing checkpoint tests cover rename failure retaining original authority and serializing concurrent appends. Existing store tests rewrite versions, duplicate transactions and append malformed committed lines, all rejected on replay. A running service still uses its last loaded and locally committed state.
- Remaining costs include references for each retained event, replay CPU, active queue scans for progress or overflow, filtering sparse scoped matches until exhaustion, and subject and ledger reads. No journal pruning, new polling behavior or live performance claim.

Leave dirty per operator. Include both new broker modules and all three new test files along with tracked changes. Inputs BRIEF.md and REPORT.md were present on arrival. No staging, commit or push.

### git status --short

```
 M src/broker/worker-coordination.ts
 M src/broker/worker-event-channel.ts
 M src/orchestration/orchestrator-attention-source.ts
 M src/orchestration/worker-intervention-wait.ts
 M tests/broker/worker-event-channel.test.ts
?? handoffs/perf-20261212/
?? src/broker/worker-event-index.ts
?? src/broker/worker-event-order.ts
?? tests/broker/worker-event-index.test.ts
?? tests/broker/worker-event-projection.test.ts
?? tests/orchestration/worker-report-projections.test.ts
```

### git log --oneline -5

```
188968a WIP: journal read reductions and Strigoi evidence reads (operator's uncommitted work)
46d3953 Derive worker wall-clock usage and persist only deadline transitions
e8159df Offer Cursor orchestrator models from the installed agent listing.
6871966 Merge pull request #176 from Brandon1138/fix/managed-worker-fold-and-cursor
1f65dbf Keep Cursor activity and readiness logic within architecture limits
```
