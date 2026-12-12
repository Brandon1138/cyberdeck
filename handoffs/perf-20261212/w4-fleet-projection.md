# W4 — Fleet projection and TUI CPU

Branch `perf/w4-fleet-projection`, base `188968ac14a46e78457d92a3b885bcea58b429a0`. Initial status only untracked handoff directory. Worktree only. Local synthetic measurements, no live socket, state, build, key handling or persistence edits. Worker CLI event submission conflicts with live socket ban. Progress recorded here.

## Intake

Brief reports 575 retained threads, repeated full projection and JSON work, ~36% live TUI CPU. Establish 600-thread baseline and CPU profile, trace mutation signals and resync fences, then test and compare.

## Baseline and trace

Read CLAUDE, BUGS standing constraints and PR #133 handoff/script. Pinned Node v24.18.0. Compiled base before source edits under ignored worktree dist/base. Added isolated `--fleet-only` bench, 600 synthetic sessions (24 live), 595 coordination subjects, 110×32, in-memory sources, no socket or terminal writes. Base run mean idle 8.992 ms / 134 bytes, one-row 16.399 ms / 1,483 bytes, full 745,360 bytes. Idle client refresh 0.015 ms, forced Live frame including normalize/save 66.305 ms, one-row refresh plus frame 78.493 ms, History frame 73.113 ms. These are local synthetic timings only.

`node --cpu-prof --cpu-prof-dir=dist --cpu-prof-name=base.cpuprofile scripts/bench-fleet-performance.mjs dist/base --fleet-only` showed 77.5% inclusive samples in reconcileReplyWatermarks, 77.3% conversationPreview, 74.8% extractProse. Every frame normalized twice, reclassifying even unchanged historical replies. Lifecycle reconciliation and visit saving compared watermarks via JSON strings, even for unchanged entries. ANSI rendering already slices to viewport, but tree probes expanded hidden history, width/layout walked offscreen rows and the 100 ms wakeup still ran the whole loop.

## Client iteration

Memoized classified previews and tree lines by weak identity plus content. Turn/generation evidence short-circuits preview work. Lifecycle and visit comparisons use fields or copy-on-write identities, retaining save acknowledgement and retry behavior. Frame-local tree row reuse and ancestor lookup replace full expansion probes. Compact refresh now uses one resettable fallback timer and suppresses unchanged wakeups except on recovery. Runtime skips redundant frames, checks PR changes, confirmation expiry, mascot and terminal dimensions. No key handling changed.

First run (client Fleet + architecture) 411 pass, 2 fail. Test exposed offscreen structural insertion repaint requirement, so restored complete row-key topology. Both size violations predate this change (git show base, main.ts 517 lines and picker-orchestrator.ts 587). Split out W4 picker rendering, including lazy offscreen labels. main.ts is outside W4. No baseline edit.

## Broker design

Production coordination uses ObservedWorkerCoordinationService (subject, handoff and event notifications after commit). Registry publishes updates by session ID. Binding, project and Strigoi read ports have no general change subscription. Explicit resync and independent two-second validation must still consult authoritative ports, including native inventory and silent lifecycle edits. Retain one latest delta, keyed to its exact base, plus current read model. Serialize refreshes so old async metadata never overwrites newer reads. Last client retry 412 pass, one base size failure (main.ts only).

## Incremental path and initial broker verification

Projection now observes per-session and instruction events, controller release, and post-commit coordination changes including handoff. File identity stamps (before reads) on exposed binding, resident, and preference journal paths invalidate those views independently. Reads still use the validated ports. Revision advances only for a display change. No whole-snapshot hashes or reply-size serialization. Unchanged warm polls skip enumeration, updates shallow-copy the immutable row reference vector only once per changed batch. Periodic validation and structural changes remain linear.

First broker run 23 passed, one sandbox failure: tests/broker/fleet-projection.test.ts, “coalesces updates for every session kind on the wire, retains full details and resyncs new connections”, listen EPERM on disposable broker.sock at src/broker/server.ts:65. Includes successful actual Strigoi fixture and ownership tests. Five new cache tests passed separately, including zero unchanged serialization during both warm and timed validation, and one serializer call on one changed row.

## Client and metadata checks

Targeted feed and render checks 20/20 passed. Existing coalescing, deadline, action-fence and reconnect behavior retained. Added assertions for no wakeup on unchanged health, error recovery wakeup, positional updates after reordering, invalid-order rollback, selection and PR cache keys, confirmation expiry, lazy picker labels and no repeat JSON comparison after preference acknowledgement. Added separate broker coverage of runtime presence vs truth, order-only updates and notice clearing. TypeScript no-emit passed after these changes. Full-vs-delta uses row counts (majority changes resync). Optional metadata only travels when changed, with explicit null for notice removal.

Durability boundary unchanged. Projection only samples file identity and calls the existing read methods. No journal reads are replaced for authorization, no writers, fsync, atomic rename, grant derivations or lease transactions changed. Stamps include device, inode, size, mtimeNs and ctimeNs. Cache test simulates replace/truncate/unlink and a failing source read, verifying no new version on failure until retry succeeds. Client preference saver advances its memo only on verified equality or completed RPC, retaining the existing failed-write suppression per transport and replacement retry.

## Verification

Node 24.18.0, direct shared binaries, no build in main checkout. Latest no-emit TypeScript exited 0. Combined Vitest run across 24 files had 518 passed and 2 failed (520 total). All client Fleet, cache, lease custody, ownership lineage, visit preferences, project service, Strigoi, persistence/native, fragment retry and dependency-rule checks passed. The two failures were the wire test above (sandbox listen EPERM only) and the existing file-size violation in src/broker/main.ts. Base and W4 main.ts are identical at 517 lines. W4 picker is now 475. Architecture baseline untouched. Host integration still needs the socket test and a separately scoped main.ts trim.

```sh
cd /Users/brandon/code/personal/cd-perf-w4-fleet-projection
export PATH=/Users/brandon/.local/share/mise/installs/node/24.18.0/bin:$PATH
tools=/Users/brandon/code/personal/cyberdeck/node_modules/.bin
rtk proxy "$tools/tsc" -p tsconfig.json --noEmit
rtk proxy "$tools/vitest" run --configLoader runner --no-cache --maxWorkers 3 tests/client/fleet*.test.ts tests/client/lease-custody.test.ts tests/broker/fleet*.test.ts tests/broker/strigoi-methods.test.ts tests/persistence/{fleet-preference-store,codex-native-agent-inventory,orchestrator-store}.test.ts tests/orchestration/thread-read-page.test.ts tests/architecture/{file-size,dependency-rule}.test.ts
```

## Matched final comparison

Use this comparison for integration. It supersedes the exploratory numbers above. Same final bench script, exact base emission then W4 emission in this worktree, sequential runs, no profiler for timing. Stable fixture files supply three real stat targets. All returned source data is synthetic and in memory, including empty native discovery and resident inspection. 600 threads, 576 exited, 595 subjects, 110×32. Sizes are JSON reply bytes only. Means are milliseconds after one warm-up per case. Times exclude process startup, socket I/O, terminal writes, git probes, provider costs and actual journal reads.

| Work | Samples | Base ms | W4 ms | Base bytes | W4 bytes |
|---|---:|---:|---:|---:|---:|
| Full reply | 1 | — | — | 745,360 | 745,297 |
| Warm unchanged broker poll | 75 | 9.532 | 0.087 | 134 | 71 |
| Two-second broker validation, unchanged | 40 | 10.464 | 6.007 | 134 | 71 |
| One changed row, broker | 75 | 18.830 | 0.169 | 1,483 | 1,216 |
| Client unchanged feed refresh only | 100 | 0.016 | 0.022 | — | — |
| Forced Live frame | 100 | 76.525 | 2.591 | — | — |
| Idle visual wake | 50 | 73.272 | 0.00054 | — | — |
| Client one-row refresh plus frame | 100 | 79.279 | 1.789 | — | — |
| Forced History frame | 50 | 88.607 | 3.098 | — | — |

The feed alone is slightly slower on this run. Main client savings come from skipping visual work and avoiding repeated classification. One-row refresh/frame median fell from 75.063 to 0.851 ms and p95 from 112.376 to 6.590 ms. Candidate CPU profile now shows periodic validation and frame preparation among top stacks. Host load varied during concurrent tracks. These measurements do not establish live CPU or RSS.

Local ignored results are in `/Users/brandon/code/personal/cd-perf-w4-fleet-projection/dist/` including w4-before.json, w4-after.json, base.cpuprofile, candidate.cpuprofile and whole.log. Base dist/base was emitted from 188968a before source edits with the same compiler flags. To repeat from the worktree with PATH/tools set above:

```sh
rtk proxy "$tools/tsc" -p tsconfig.json --outDir dist/candidate --sourceMap false --declaration false
rtk proxy node scripts/bench-fleet-performance.mjs dist/base --fleet-only
rtk proxy node scripts/bench-fleet-performance.mjs dist/candidate --fleet-only
```

## Remaining limits

- Only W4 paths edited. No store, native inventory, server, composition root, protocol or key handling edits. Existing binding and Strigoi journal paths provide independent invalidation hints. Source ports without paths, silent registry changes (such as other clients' renames) and missed signals can wait until periodic validation or explicit resync. Full-capability registry listeners are broker-lifetime and installed once on first use. Minimal list-only registries use conservative reconciliation.
- Warm unchanged work is constant in session count. Changed-row serialization and truth reads are per dirty ID. Snapshot isolation still costs one shallow array copy on changed batches. Full validation still enumerates all records and checks native inventory, metadata and runtime truth to catch edits and expiry. Structural changes and multi-revision lag can require full resync. No claim of constant-time fallback or real SQLite latency.
- Timer wakeups still service resize detection and mascot pulses. Compact frames skip normalization and painting on unchanged inputs. PR summaries sampled at most 500 ms apart on idle wakeups. Legacy 100 ms polling and diagnostics retained.
- No live broker activation, worker event CLI, Cyberdeck MCP or network operation. CLI would call worker.event.submit over the forbidden live broker socket (src/cli/full-program.ts). No runtime CPU sample or full host suite attempted.

## Commit blocked, changes left in place

First scoped git add failed before staging. Per brief rule 9, left dirty without lock removal, retry, commit or push. Exact error:

```text
fatal: Unable to create '/Users/brandon/code/personal/cyberdeck/.git/worktrees/cd-perf-w4-fleet-projection/index.lock': Operation not permitted
```

Branch still `perf/w4-fleet-projection` at 188968ac14a46e78457d92a3b885bcea58b429a0. Cached diff empty. For integration include the listed tracked changes, four new source/test files below, and this handoff. Exclude BRIEF.md and node_modules. The untracked handoff directory contains BRIEF.md and w4-fleet-projection.md only.

```text
$ git status --short
 M scripts/bench-fleet-performance.mjs
 M src/broker/fleet-projection.ts
 M src/client/fleet/current-sessions.ts
 M src/client/fleet/lifecycle-state.ts
 M src/client/fleet/list-rows.ts
 M src/client/fleet/normalize.ts
 M src/client/fleet/picker-handoff.ts
 M src/client/fleet/picker-orchestrator.ts
 M src/client/fleet/render-frame.ts
 M src/client/fleet/render-list.ts
 M src/client/fleet/render-tree.ts
 M src/client/fleet/runtime-frame.ts
 M src/client/fleet/runtime.ts
 M src/client/fleet/snapshot-feed.ts
 M src/client/fleet/visit-preferences.ts
 M src/client/fleet/visit-state.ts
 M tests/client/fleet-snapshot-feed.test.ts
?? handoffs/perf-20261212/
?? src/client/fleet/render-gate.ts
?? src/client/fleet/render-orchestrator.ts
?? tests/broker/fleet-projection-cache.test.ts
?? tests/client/fleet-render-cache.test.ts
$ git log --oneline -5
188968a WIP: journal read reductions and Strigoi evidence reads (operator's uncommitted work)
46d3953 Derive worker wall-clock usage and persist only deadline transitions
e8159df Offer Cursor orchestrator models from the installed agent listing.
6871966 Merge pull request #176 from Brandon1138/fix/managed-worker-fold-and-cursor
1f65dbf Keep Cursor activity and readiness logic within architecture limits
```
