# W5 — state-growth perf harness

Started on perf/w5-perf-harness. Scope limited to new benchmark scripts, performance docs and this handoff. No live state or socket access. Worker event CLI withheld because brief prohibits broker connection.

Base 188968ac14a46e78457d92a3b885bcea58b429a0 verified. Read CLAUDE, standing constraints, prior benches and Fleet performance notes. tsconfig includes scripts. Use mise Node 24.18.0 (default shell Node 26). Generate historical JSONL in batches and replay via public stores in fresh process. Separate warm versus post-renewal evidence/event times. Activate synthetic resident only in in-process mode so host cannot start succession. No production code changes.

First small run passed replay assertions in 1.56 s, 24,503 bytes per unchanged persist. Initial tsc flagged narrow options stub and optional IPC disconnect. Fixed both. Staggered event sampling across workers before default measurement. In-process read-after-own-append uses InstructionStore.put/get. Strigoi uses real CAS, independent evidence reader and unpinned worker.

Base default finished in 46.58 s incl generation. Catalog 245,031,102 bytes, load 1136 ms and 214,925,312 B process peak through load. Unchanged persist 24,503 B/call. Instruction read-after-append median 22.34 ms. Coordination 314,573,305 B, 168,367 transactions, 21,046 events. Evidence warm median 74.79 ms vs 9010 ms after renewal. Strigoi warm median 93.13 ms vs 9500 ms after renewal. Fleet full 12.39 ms / 722,675 B, idle median 8.16 ms / 134 B. No after numbers until integration. Final small and 3-thread all-flags override both passed. tsc clean. Investigating preexisting architecture gate.

## Verification and integration

Node v24.18.0, direct tsc -p tsconfig.json --noEmit passed including both scripts (123 and 202 lines). Invalid snapshots < threads rejected. Direct vitest run --configLoader runner --no-cache on tests/architecture/{file-size,dependency-rule}.test.ts, tests/persistence/{validated-journal,session-store,worker-coordination-store,strigoi-sources}.test.ts and tests/broker/fleet-projection.test.ts gave 80 passed, 2 failed.

- Only socket failure was tests/broker/fleet-projection.test.ts:95, "coalesces updates for every session kind on the wire, retains full details and resyncs new connections", listen EPERM. Other Fleet cases passed. Host --broker typechecked only, full suite deferred to orchestrator.
- Architecture rerun 14 passed, 1 failed. Dependency rules green. tests/architecture/file-size.test.ts:81 fails on src/broker/main.ts (517) and src/client/fleet/picker-orchestrator.ts (587), both over 500 on base. Verified counts with git show 188968a and zero diff under src, docs/architecture and tests. No permission for source edits or baseline changes.

Durability unchanged. Only disposable history uses batched fsynced writes. Production put, append and persist unchanged. validated-journal tests cover fsync error propagation, concurrent same-inode edits and same-size replacement. session-store tests cover compaction and preserving prior catalog on failed rewrite. Coordination tests cover crash tail vs corrupt committed records. Harness asserts fresh reopen, own append visibility and latest lease after renewal. No new crash guarantees or live measurements. Host startup, idle and shutdown require host validation. No resident enabled on host, so W2 retry rate still needs separate measurement.

Git add and commit blocked by "Unable to create '/Users/brandon/code/personal/cyberdeck/.git/worktrees/cd-perf-w5-perf-harness/index.lock': Operation not permitted". Per brief left files untracked. No lock manipulation, push or live connection. Integrator should stage scripts/bench-state-fixtures.ts, scripts/bench-state-growth.ts, docs/performance/broker-state-growth.md, docs/performance/broker-state-growth.before.json and this handoff only. Exclude BRIEF.md. Run comparisons per docs after integration.

## Final worktree

```text
$ git status --short
?? docs/performance/broker-state-growth.before.json
?? docs/performance/broker-state-growth.md
?? handoffs/perf-20261212/
?? scripts/bench-state-fixtures.ts
?? scripts/bench-state-growth.ts
$ git log --oneline -5
188968a WIP: journal read reductions and Strigoi evidence reads (operator's uncommitted work)
46d3953 Derive worker wall-clock usage and persist only deadline transitions
e8159df Offer Cursor orchestrator models from the installed agent listing.
6871966 Merge pull request #176 from Brandon1138/fix/managed-worker-fold-and-cursor
1f65dbf Keep Cursor activity and readiness logic within architecture limits
```
