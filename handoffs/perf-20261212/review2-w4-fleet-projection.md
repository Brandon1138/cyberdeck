# Fleet projection · final review

Reviewed perf/w4-fleet-projection at `9619a2392e1fbce99f4699e541da5b34e541e0bc` against parent `b77b9fad2c2ed3113beaf4b102b72e9550a67578`. Initial status showed only four untracked briefs. Scope includes all four previous findings and new major or blocking regressions in the fix.

## Review log

Read both handoffs and the wave constraints. Tested identical regression cases against each source revision in isolation, then checked publication, concurrency and cadence with disposable fixtures.

### Regression replay

Used Node 24.18.0 and direct Vitest 5.0.3 with `run --configLoader runner --no-cache --maxWorkers 1 --reporter=verbose --no-color`. Extracted parent src and HEAD's four changed test files via git archive under tests/review-scratch/parent. The relative imports resolved inside that tree. Ran the parent alone, both together, then HEAD alone excluding scratch. Parent passed 29/44. HEAD passed 44/44. The combined run had those same 15 parent failures and 73 passes.

- Both handoff schedules failed on parent. The deadline case hit its third-list-call assertion before testing the owners. The observer case returned [new, old]. The cache test saw only one listSubjects call instead of two.
- Parent failed all five queue and timeout cases. Both feeds and the retry failed, 500 later callers were admitted, zero of ten deadline reads settled in time, eight hung sibling calls ran, and sixteen compatible requests performed sixteen validations. Both inventory overlap cases failed with a stale notice or idle replacing working.
- Both expiry cases failed on parent, as did the warm transit and version-gap timing tests. The conflict repair case missed the canonical row. Every listed case passed on HEAD.

### Round 1 findings

Rebuilt six probes per revision from the real fixture setup in the race suite. Added owner, event order, call count, recovery timing and repaired-row observations, including checks past the first failed parent assertion. All 12 matched their expected revision-specific outcomes.

1. **Closed.** Both fsynced two-worker handoffs split on the parent and repaired one poll later. HEAD immediately returned [new, new] while the retained base stayed [old, old]. The deadline case performed three project reads. The other schedule recorded append, two reads of new custody, then notification. One synchronous listSubjects observation supplies all changed owners and uses one lease clock.
2. **Closed for the reported stall and backlog.** With only the first inventory call blocked, parent failed all three refreshes and inventory calls climbed from one to three after disposal. HEAD failed A, completed B and its retry, and stayed at three calls after release. Late completion did not advance the revision. The separate finite-latency case below checks the cost of the new cutoff.
3. **Closed.** With lease expiry at 110 ms and an unrelated warm poll at 1,900 ms, parent still showed active at 3,899 ms and changed at 3,900 ms. HEAD showed orphaned and adoptable at 2,000 ms, including with another invalidation pending at 1,950 ms. Next check occurred at 4,000 ms.
4. **Closed.** After removing only the ordinary binding conflict from a disposable OrchestratorStore, parent restored controller identity with the original name and no canonical flag. HEAD restored controller, Strigoi #1 and canonical status together on the first warm delta, equal to a fresh resync.

## New finding

### Major, proven — steady native discovery over two seconds prevents Fleet startup

`src/broker/fleet-projection.ts:34-38,51-69,193-199,345-346`, `src/persistence/codex-native-agent-inventory.ts:38-45`, `src/client/fleet/runtime.ts:36-38`

The new two-second refresh budget covers the whole projection, including optional native discovery. A valid initial read that previously fit inside the client's five-second window now fails outright. runFleet disposes the feed and throws before painting or installing its retry loop. Every launch fails while this latency persists, even with one reader, no hung I/O and both source slots free at launch.

**Reproduction.** Connected runFleet through the real fleet.snapshot handler to FleetProjection, CodexNativeAgentSources and CodexNativeAgentInventory in process. Used 600 ordinary Codex worker records, 24 present and 576 historical, a fresh connection per launch, non-TTY output spy, and a binding port returning undefined after 4 ms per session. The real discovery loop awaits these reads serially. No database or rollout is needed for this input. Registry, binding delay and transport are synthetic. No live storage latency was measured.

- Fake timers, three separate launches per revision with 5,001 ms between starts. Parent rendered once per launch at 2,400 ms. HEAD threw `Fleet projection timed out` at 2,000 ms on all three launches with zero writes. All 1,800 reads finished on each revision.
- Real timers with the same injected delay, one launch per revision. Parent painted at 3,180 ms. HEAD exited at 2,006 ms after 387 reads with zero writes. All 600 completed by 3,119 ms. No second client, overload rejection or abandoned earlier run was needed.

The new queue tests cover a single hung call followed by immediate successes, indefinite stalls, and bursts. None exercise repeated finite work between the broker and client deadlines. The benchmark uses empty native discovery.

**Smallest safe direction.** Separate the native discovery budget from managed snapshot availability. On slow discovery, publish current managed rows and coherent custody with an explicit native-unavailable notice and any generation-matched prior native rows marked unknown. Keep unfinished discovery charged to a bounded slot, fence late publication, and refresh after recovery. Preserve the existing reader cap and action fences. Include a sustained finite-delay launch test alongside the hung-source cases.

## Other checks

Reviewed all four production diffs, changed tests and both handoffs. Checked delayed promise completion, allSettled siblings, coalesced action resyncs, retained generations, timer cleanup, native overlap and the changed custody join. No additional major or blocking defect proven. No writer, fsync, rename, lease transfer, grant, key handling or fragment retry path changed. The read-only SQLite handle now closes before rollout awaits. No host suite, live Fleet session or durability fault injection.

Removed scratch trees, probes and logs. Direct `tsc -p tsconfig.json --noEmit` passed after cleanup. `git diff --check HEAD~1..HEAD` passed. No tracked changes or staging. Requested worker CLI progress submission failed with `connect EPERM /tmp/cyberdeck-501.sock`. No broker connection established. No Cyberdeck MCP calls.

```text
$ git status --short
?? handoffs/perf-20261212/BRIEF.md
?? handoffs/perf-20261212/FIX-BRIEF.md
?? handoffs/perf-20261212/REVIEW-BRIEF.md
?? handoffs/perf-20261212/REVIEW2-BRIEF.md
?? handoffs/perf-20261212/review2-w4-fleet-projection.md
$ git log --oneline -5
9619a23 fix(fleet): close review findings — atomic custody, bounded projection work, validation cadence
b77b9fa perf(fleet): revisioned projection cache and render gating; stop re-parsing previews per frame
188968a WIP: journal read reductions and Strigoi evidence reads (operator's uncommitted work)
46d3953 Derive worker wall-clock usage and persist only deadline transitions
e8159df Offer Cursor orchestrator models from the installed agent listing.
```

VERDICT: changes-required (0 blockers, 1 majors)
