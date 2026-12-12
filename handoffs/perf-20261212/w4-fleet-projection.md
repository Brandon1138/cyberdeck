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

## Fix round 1

Started from perf/w4-fleet-projection at b77b9fad2c2ed3113beaf4b102b72e9550a67578. Initial status only four untracked brief/review files. Read review, wave and track briefs, prior handoff, CLAUDE, BUGS standing constraints, PR #133 handoff and benchmark. Reproducing both handoff races, blocked inventory across feeds, lease expiry after unrelated invalidation, and ordinary binding conflict repair before changing production code. Tests and changes left dirty for orchestrator. Wave rule 3 bars the live socket used by worker.event.submit, so progress recorded here and in chat.

### Red run on b77b9fa

Added tests/broker/fleet-projection-races.test.ts first. All seven failed on untouched production code (dist/w4-red.log), no-emit TypeScript clean. Both real fsynced handoff schedules showed [new, old]. The second feed and retry both failed, 500 later action requests all ran, zero of ten stalled direct reads settled by their deadlines. The real feed showed active/non-adoptable at 2,000 ms and a repaired store still displayed the original name without canonical Strigoi identity. No commits or staging.

### 1. Atomic custody and 4. Strigoi identity

- `projects both members of a committed handoff across validation deadline` and `projects both members of a committed handoff before observer notification` now pass. Check validation again after async metadata. A dirty subject can prove an unchanged display cheaply. Any visible change requires one listSubjects() observation with a shared commit and lease clock, comparing the whole join and reprojecting changed rows only. Updated the cache count test to require no additional join on token rotation and one additional join for changed custody. Original retained generation stays [old, old], first delta contains both new controllers. Real disposable WorkerCoordinationStore append and ObservedWorkerCoordinationService exercise fsync-before-publication without writer changes.
- `restores canonical Strigoi identity immediately after an ordinary binding conflict is repaired` now passes. Reinspect on either journal stamp change, even with no previous resident. Real OrchestratorStore conflict and repair now match a fresh resync on the first warm read. Existing store validation, conflict filtering and atomic replacement detection remain authoritative.
- Focused Vitest run across races and cache, 5 passed (8 outside filter).

### 3. Independent validation

`checks expired custody at two seconds despite a warm poll at 1900ms` and extra `... a pending invalidation at 1950ms` both failed before this change. Broker now sends optional validateInMs relative to the authoritative custody check on each compact reply, independent of revision. Feed schedules against that remaining time and consumes pending invalidations at the deadline, keeping its delta base. Both tests now observe an orphaned/adoptable delta at 2,000 ms and exactly one next check at 4,000 ms. Legacy polling and older compact replies remain supported. Vitest feed, cache and races excluding the three pending load tests, 27 passed, 3 skipped by filter.

### 2. Bounded refreshes and native inventory

Confirmed src/persistence/codex-native-agent-inventory.ts is on the full validation path via CodexNativeAgentSources (src/broker/main.ts:482). Overlap after a timeout could overwrite its mutable notice and last-confirmed cache or reuse an in-flight decoder. Added `keeps a late binding miss from replacing a newer successful discovery notice` and `isolates overlapping rollout cursors and keeps newer last-confirmed native activity`. Both failed before the change (spurious unavailable notice and idle replacing working). Both now pass, native suite 10/10. Replace the cursor owner only on overlap, check it after binding/rollout awaits, close read-only SQLite immediately after the bounded query. No store edits.

- `lets a second feed refresh past a hung inventory and discards late results without a backlog` now passes. Deadline 2 s per generation, at most one coalesced follow-up behind it (under the 5 s client timeout). Generation checks gate async continuations and synchronous publication. Metadata is staged. First feed fails promptly, second succeeds twice, releasing old inventory adds no requests or revisions.
- `coalesces later action fences into one fresh validation and bounds waiting requests` now passes. At most 64 admitted readers across both batches. 500 later action requests share one new validation for admitted readers, after earlier data is fenced. `shares an authoritative validation among compatible readers` with 16 callers fell from 16 inventory calls to one.
- `bounds physical inventory work even across repeated client deadlines` and `keeps a hung project read counted when parallel binding validation fails` now pass. Count physical work until completion, including failed parallel reads' unsettled siblings. Two slots allow recovery past one unresolved port. When both stall, further reads fail fast until a slot frees. No forced I/O cancellation. First scoped run, 19 passed including all 10 projection races, wire test excluded by filter. TypeScript no-emit passed.

### Extra cadence coverage and integration gates

- `keeps the existing validation deadline when a warm reply spends time in transit` failed with 50 ms artificial reply delay. Retain the earlier pending deadline across warm replies. Feed plus real projection race suites 27/27 passed after this change.
- Direct Node 24.18.0 tools, tsc 7.0.2 no-emit and isolated worktree emit both exit 0. Vitest 5.0.3 across 27 files, 545 passed and 2 failed of 547. Includes all Fleet client, projection cache/races, ownership, custody, projects, Strigoi, observed coordination, preferences, native inventory, thread fragment retry and architecture checks. Dependency rule passed. Log in dist/w4-fix1-whole.log.
- Only sandbox failure: tests/broker/fleet-projection.test.ts, `coalesces updates for every session kind on the wire, retains full details and resyncs new connections`, disposable broker.sock at src/broker/server.ts:65, `listen EPERM`. Requires host run. No host suite or live acceptance.
- Only other failure: tests/architecture/file-size.test.ts, `rejects new monoliths and growth above recorded ceilings`, `src/broker/main.ts: 517 lines exceeds 500`. Both main.ts and size baseline have zero diff from 188968a. Outside W4 scope. Largest touched file src/broker/fleet-projection.ts is 411 lines. No key handling, broker handler, protocol request, writer, grant or lease changes.
- Exact commands (same PATH and tools variables as above):

```sh
rtk proxy "$tools/tsc" -p tsconfig.json --noEmit
rtk proxy "$tools/vitest" run --configLoader runner --no-cache --maxWorkers 2 tests/client/fleet*.test.ts tests/client/lease-custody.test.ts tests/broker/fleet*.test.ts tests/broker/{strigoi-methods,observed-worker-coordination}.test.ts tests/persistence/{fleet-preference-store,codex-native-agent-inventory,orchestrator-store,strigoi-store}.test.ts tests/orchestration/thread-read-page.test.ts tests/architecture/{file-size,dependency-rule}.test.ts
rtk proxy "$tools/tsc" -p tsconfig.json --outDir dist/w4-fix1 --sourceMap false --declaration false
```

- Final retry check `coalesces version-gap retries even when the previous validation deadline has elapsed` caught 100 invalid-version retries in 100 ms while testing the new timer. Ignore the old deadline when dropping its version, keeping the 100 ms resync coalesce. Now one retry. Strengthened the deadline handoff case to require full revalidation. Changed suites and dependency rule 57/57 passed, no-emit and isolated emit (dist/w4-final) exit 0.

### Performance evidence

Same 600 synthetic sessions, 595 subjects, three real stat targets, empty native discovery and no terminal/socket work as above. Verified the retained base and W4 builds by recompiling the projection, feed and native inventory from git show 188968a and b77b9fa with tsc 7.0.2 and comparing emitted JS byte for byte. Timings are local display measurements only. No live CPU, RSS or journal latency claim.

Five alternating W4/fix pairs before the final invalid-version timer guard (dist/w4-round1-{candidate,w4-fix1}-*.json) had substantial scheduling noise. Median of the five warm poll medians was 0.104 ms before and 0.088 ms after. Short run means ranged from 0.092 to 1.279 ms before and 0.140 to 0.543 ms after, with one-minute host load averages around 32–35. Increased samples for the matched comparison below without changing the tracked benchmark. First extended pair gave 0.168 ms before and 0.166 ms after for 5,000 warm polls with 0.076 ms post-fix median. Wake mean 0.00077 ms after. Current base rerun (dist/w4-round1-base.json) measured 17.127 ms warm, 87.058 ms idle wake. No wholesale optimization reversion.

Final paired results, dist/w4-final-long-{candidate,w4-final}.json. Means in milliseconds. Version length varies with iteration count. Same script and inputs per pair.

| Work | Samples | W4 before fixes | Fix round 1 | Bytes before | Bytes after |
|---|---:|---:|---:|---:|---:|
| Full snapshot | 1 | — | — | 745,297 | 745,317 |
| Warm unchanged | 5,000 | 0.0875 | 0.1026 | 71 | 91 |
| Timed validation | 150 | 3.710 | 3.703 | 71 | 91 |
| One changed row | 1,500 | 0.159 | 0.161 | 1,222 | 1,242 |
| Unchanged feed only | 100 | 0.014 | 0.014 | — | — |
| Forced Live frame | 100 | 0.782 | 0.780 | — | — |
| Idle visual wake | 5,000 | 0.00046 | 0.00059 | — | — |
| One-row refresh and frame | 100 | 0.956 | 0.873 | — | — |
| Forced History frame | 50 | 1.767 | 1.873 | — | — |

Performance wins survive. Final warm median 0.071 ms, p95 0.193 ms. Mean increased by 0.015 ms from W4 in this pair. Countdown costs 20 bytes in this fixture. Warm unchanged polls still serialize zero rows. Changed custody costs a complete coordination comparison to protect atomicity, with row serialization confined to changed entries. The benchmark changes a session preview, not custody. Unmodified short script also run on the final build (dist/w4-final.json), warm 0.400 ms mean, 0.108 ms median, 1.511 ms p95, idle wake 0.00145 ms mean. The short run was noisier.

```sh
set -e
for build in candidate w4-final; do
  rtk proxy echo "$build"
  rtk proxy uptime
  rtk proxy sed -e 's/"idlePoll", 75,/"idlePoll", 5000,/' -e 's/"validationPoll", 40,/"validationPoll", 150,/' -e 's/"oneRowPoll", 75,/"oneRowPoll", 1500,/' -e 's/"idleWake", 50,/"idleWake", 5000,/' scripts/bench-fleet-performance.mjs | rtk proxy node --input-type=module - dist/$build --fleet-only >dist/w4-final-long-$build.json
done
rtk proxy node scripts/bench-fleet-performance.mjs dist/w4-final --fleet-only >dist/w4-final.json
```

### Final disposition

Final rerun of the 27-file command above, dist/w4-final-whole.log, **546 passed, 2 failed of 548**. Same disposable socket EPERM and unchanged out-of-scope main.ts size violation. Direct no-emit TypeScript and dependency rule green. All four review findings covered and fixed in this worktree. No live socket, CLI event submission, Cyberdeck MCP, main checkout writes, network, staging, commit or push. Orchestrator owns the commit. Include tests/broker/fleet-projection-races.test.ts alongside the modified files. Exclude the four pre-existing untracked brief/review files and the node_modules symlink.

```text
$ git status --short
 M handoffs/perf-20261212/w4-fleet-projection.md
 M src/broker/fleet-projection.ts
 M src/client/fleet/snapshot-feed.ts
 M src/domain/fleet-projection.ts
 M src/persistence/codex-native-agent-inventory.ts
 M tests/broker/fleet-projection-cache.test.ts
 M tests/client/fleet-snapshot-feed.test.ts
 M tests/persistence/codex-native-agent-inventory.test.ts
?? handoffs/perf-20261212/BRIEF.md
?? handoffs/perf-20261212/FIX-BRIEF.md
?? handoffs/perf-20261212/REVIEW-BRIEF.md
?? handoffs/perf-20261212/review-w4-fleet-projection.md
?? tests/broker/fleet-projection-races.test.ts
$ git log --oneline -5
b77b9fa perf(fleet): revisioned projection cache and render gating; stop re-parsing previews per frame
188968a WIP: journal read reductions and Strigoi evidence reads (operator's uncommitted work)
46d3953 Derive worker wall-clock usage and persist only deadline transitions
e8159df Offer Cursor orchestrator models from the installed agent listing.
6871966 Merge pull request #176 from Brandon1138/fix/managed-worker-fold-and-cursor
```

## Fix round 2

Started on `perf/w4-fleet-projection` at 8f3f67f. Only change since reviewed 9619a23 is the review handoff. Initially four untracked briefs. One major, no blockers or minors. Reproduce the 600-session finite native delay through the in-process snapshot handler and runFleet before changing production. Keep the two-second observation limit, bounded physical work, fresh action reads, and single custody join. No staging or commit. Rule 3 of BRIEF.md excludes the live socket used by worker.event.submit (src/cli/full-program.ts and src/broker/app-paths.ts). Progress recorded here and in chat.

### Red on unchanged production code

Direct Node 24.18.0, Vitest 5.0.3. Projection startup, races and cache, 14 passed and 5 failed (dist/w4-fix2-red.log). No-emit TypeScript clean.

- `paints managed Fleet on every launch during sustained 2400ms native discovery` failed all three launches with `Fleet projection timed out`. All 1,800 delayed binding reads completed. Fresh connections 5,001 ms apart with real runFleet, fleet.snapshot handler, projection, CodexNativeAgentSources and CodexNativeAgentInventory. Fake time, synthetic transport, 24 present and 576 historical Codex workers, no database or rollout.
- `starts with current custody and a pending notice even when both project reads stall` failed on the first launch. This covers the brief's general slow-source requirement.
- `keeps only generation-matched native rows as unknown until discovery recovers` failed with a stale cached feed. Strengthened `lets a second feed refresh past a hung inventory and discards late results without a backlog` and `bounds physical inventory work even across repeated client deadlines` to require successful degraded reads as well as the original bounds. First feed failed and 0/10 stalled reads returned snapshots.

### First fix and wider checks

Split optional discovery from managed availability. An unfinished native read still owns one of two slots. A 500 ms wait returns pending status, filters retained rows through the existing root-generation check and marks presence and activity unknown. The Live view now shows this pending notice. The existing managed observation timeout and exhausted slots return a fresh synchronous registry and custody join with a pending notice. No new transport methods. All 19 projection checks passed including the five red cases above, TypeScript no-emit passed. First 28-file run 549 passed, 2 failed of 551. Existing failures were the disposable wire test (`listen EPERM`) and out-of-scope src/broker/main.ts (517 lines). Next check covers native results that finish after first paint under sustained latency.

### Recovery and independent availability

The first wait limit alone left steady finite discovery pending on every retry. `uses completed slow discovery only on a fresh compatible check and never across an action fence` reproduced this (missing child, dist/w4-fix2-recovery-red.log). Strengthening the project stall case to include a fast native child also failed before running sources independently (dist/w4-fix2-independent-red.log).

Final native wait 1,500 ms within the existing 2,000 ms refresh limit, leaving time for managed publication. One recent observation per projection may supply the next compatible validation within four seconds of its start. The completion itself only fills that observation and releases a slot. No direct publication. Fresh checks retake the registry, runtime, custody and root generations. Resyncs, newer reads, expiry and failed refreshes discard the previous observation. A late older read cannot replace its successor. Slow projects, bindings or Strigoi no longer block the other available data. Their pending notice transitions force full replies. Native pending and recovery use the existing notice delta and null clearing. Two physical native reads maximum, independently of the two metadata slots, 64-reader cap and one coalesced follow-up unchanged.

All 20 projection checks passed including both additional red cases. Source and tests stay under 500 lines. No persistence or authorization change. Existing atomic two-member handoff tests check the fsynced store before observer delivery and across a validation deadline. Existing stamp tests check external creation, same-size rename, truncation, deletion and failed journal validation. No writer, fsync, atomic replacement, key or fragment path edited.

### Wall clock and performance

Recompiled committed 8f3f67f via git archive under ignored dist/w4-fix2-head-src. Emitted src matched dist/w4-final/src byte for byte. Real timers with the same synthetic 600-worker, 4 ms serial binding delay, one non-TTY launch per build (dist/w4-fix2-wall.mjs and dist/w4-fix2-wall.jsonl). HEAD threw after 2,012 ms at 336 reads with no writes, all 600 done in 3,357 ms. Fixed Fleet painted once in 1,536 ms at 278 reads with 600 managed rows retained and visible pending status. All 600 reads finished in 3,107 ms. The output spy saw the first managed worker and the notice. This tests injected delays only. No live storage, terminal, broker or provider measurements.

Three paired long runs of the round 1 extended --fleet-only command on w4-fix2-head and w4-fix2 with order reversed for pair two. 600 sessions, 24 present, 595 subjects, empty synthetic native inventory, real fixture stat targets, no socket or terminal writes. Results in dist/w4-fix2-long-*.json. Median of three per-run means below in ms.

| Work | Samples per run | Round 1 | Round 2 |
|---|---:|---:|---:|
| Warm poll | 5,000 | 0.0783 | 0.0903 |
| Timed validation | 150 | 4.097 | 3.767 |
| One changed row | 1,500 | 0.108 | 0.152 |
| Unchanged feed | 100 | 0.0108 | 0.0113 |
| Forced Live frame | 100 | 0.820 | 1.311 |
| Idle wake | 5,000 | 0.00041 | 0.00053 |
| One-row refresh and frame | 100 | 0.958 | 1.239 |
| History frame | 50 | 2.064 | 2.005 |

Same bytes on each long pair, 745,317 full, 91 warm, 1,242 one-row delta. Median of warm medians 0.0658 ms before and 0.0670 ms after. Substantial scheduling noise, including a 1.239 ms first round 2 one-row poll mean versus 0.152 and 0.119 ms in the other two runs. No claim that every mean improved. Cache tests still require zero warm row serialization and a single serialized row for an update burst.

**W4 performance wins survive.** Recompiled original 188968a under dist/w4-fix2-base and ran the unmodified short script sequentially against that build and round 2 (dist/w4-fix2-base.json and dist/w4-fix2-after-base.json). Warm mean 13.857 ms / 134 bytes before, 0.199 ms / 91 bytes after. One-row poll 25.949 ms / 1,483 bytes before, 0.161 ms / 1,236 bytes after. Validation 11.662 vs 3.701 ms. Client unchanged refresh 0.0179 vs 0.0162 ms, idle wake 84.481 vs 0.00043 ms, one-row refresh and frame 97.768 vs 2.196 ms. The short script uses shorter fixture version and preview strings.

### Verification and disposition

- Direct Node 24.18.0 tools. TypeScript no-emit and isolated emit passed. Focused startup, races, cache, current sessions, feed and dependency rule **67/67 passed** (dist/w4-fix2-green.log). Final wider run **550 passed, 2 failed of 552** across 28 files (dist/w4-fix2-whole.log). Same suite as round 1 plus the new startup file. Both failures unchanged.
- tests/broker/fleet-projection.test.ts, `coalesces updates for every session kind on the wire, retains full details and resyncs new connections`, disposable broker.sock at src/broker/server.ts:65, `listen EPERM`. Requires host run. No host suite, live state, activation, broker connection, worker CLI event, MCP or network.
- tests/architecture/file-size.test.ts, `rejects new monoliths and growth above recorded ceilings`, `src/broker/main.ts: 517 lines exceeds 500`. No diff from 188968a in that file or the baseline. Both outside W4. Largest touched file src/broker/fleet-projection.ts is 469 lines.
- Pending status covers slow asynchronous projection reads. It cannot preempt synchronous event-loop stalls. With both slots hung, that source stays pending until work settles. Unrelated errors, including validation failures and the existing 64-reader admission cap, still propagate. No new retry queue.
- Orchestrator owns commit. Include this handoff, the four changed source files, modified races suite and new tests/broker/fleet-projection-startup.test.ts. Exclude four pre-existing untracked briefs and node_modules. No staging, commit or push.

```sh
cd /Users/brandon/code/personal/cd-perf-w4-fleet-projection
export PATH=/Users/brandon/.local/share/mise/installs/node/24.18.0/bin:$PATH
tools=/Users/brandon/code/personal/cyberdeck/node_modules/.bin
rtk proxy "$tools/tsc" -p tsconfig.json --noEmit
rtk proxy "$tools/vitest" run --configLoader runner --no-cache --maxWorkers 1 --no-color tests/broker/fleet-projection-{races,startup,cache}.test.ts tests/client/{fleet-current-sessions,fleet-snapshot-feed}.test.ts tests/architecture/dependency-rule.test.ts
rtk proxy "$tools/vitest" run --configLoader runner --no-cache --maxWorkers 2 --no-color tests/client/fleet*.test.ts tests/client/lease-custody.test.ts tests/broker/fleet*.test.ts tests/broker/{strigoi-methods,observed-worker-coordination}.test.ts tests/persistence/{fleet-preference-store,codex-native-agent-inventory,orchestrator-store,strigoi-store}.test.ts tests/orchestration/thread-read-page.test.ts tests/architecture/{file-size,dependency-rule}.test.ts
rtk proxy "$tools/tsc" -p tsconfig.json --outDir dist/w4-fix2 --sourceMap false --declaration false
rtk proxy node dist/w4-fix2-wall.mjs w4-fix2-head w4-fix2
rtk proxy node scripts/bench-fleet-performance.mjs dist/w4-fix2-base --fleet-only
rtk proxy node scripts/bench-fleet-performance.mjs dist/w4-fix2 --fleet-only
```

```text
$ git status --short
 M handoffs/perf-20261212/w4-fleet-projection.md
 M src/broker/fleet-projection.ts
 M src/client/fleet/current-sessions.ts
 M src/client/fleet/state.ts
 M src/domain/fleet-projection.ts
 M tests/broker/fleet-projection-races.test.ts
?? handoffs/perf-20261212/BRIEF.md
?? handoffs/perf-20261212/FIX-BRIEF.md
?? handoffs/perf-20261212/REVIEW-BRIEF.md
?? handoffs/perf-20261212/REVIEW2-BRIEF.md
?? tests/broker/fleet-projection-startup.test.ts
$ git log --oneline -5
8f3f67f docs(perf): w4-fleet-projection round-2 review
9619a23 fix(fleet): close review findings — atomic custody, bounded projection work, validation cadence
b77b9fa perf(fleet): revisioned projection cache and render gating; stop re-parsing previews per frame
188968a WIP: journal read reductions and Strigoi evidence reads (operator's uncommitted work)
46d3953 Derive worker wall-clock usage and persist only deadline transitions
```
