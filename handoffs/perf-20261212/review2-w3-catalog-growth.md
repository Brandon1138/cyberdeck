# W3 catalog growth · final review

Review opened on perf/w3-catalog-growth at b61b74b64ae4676a5f09ed5b9fe82e68d7832f2e. Parent 1495c95792c59be858d654bbfa63953dcf531dfb. Initial status showed only four untracked briefs. Scope includes all five ranked findings from round 1 and regressions in the fix diff. Synthetic data only.

## Regression test comparison

Node 24.18.0, Vitest 5.0.3 invoked directly with --no-cache --configLoader runner --testTimeout=30000 --reporter=verbose and isolated HOME and TMPDIR. Extracted HEAD~1 src, scripts, package and configs via git archive under tests/review-scratch. Used byte-identical HEAD tests/persistence/session-store-durability.test.ts on both revisions (cmp against git show and the scratch copy). Parent 6 passed, all 13 added cases failed. First root run also discovered that nested parent copy, giving the same 13 failures there and 19 passes in the worktree file. Removed parent copy for standalone HEAD verification.

- Blocker 1 control failures included stale prompt, invalid references on lines 3 and 4, and acceptance of a changed inline source.
- Blocker 2 control returned confirmed after both failed syncs and accepted replacement during the first duplicate fence.
- Major 1 control rejected assignProject and delete at 1,049,682 and 533 required bytes respectively. Failed automatic rename left /new on disk.
- Major 2 control rejected startup at 9,488 required bytes and on injected ENOSPC creating the temp file.
- Both legacy mode cases failed in the control. HEAD passed both. This completes the required round-1 mode check.

## Independent reproduction at HEAD

Standalone Vitest rerun passed 19/19 durability cases and 7/7 startup retention cases. Separately rebuilt the original probes with Node and tsx, direct filesystem operations and scoped fs/promises hooks, real SessionRegistry and startup retention, stub journal and no live processes.

- **Blocker 1, original interleaving closed.** Synced an equal-width change of A from prompt-one to prompt-two while B was syncing. A new reader saw prompt-two. Both the original A put and a subsequent rename restored the expected complete records on fresh replay. Related gaps found below.
- **Blocker 2 closed.** Failed the receipt append fsync, then separately the directory fsync after replacing the catalog with the receipt. Each time, reopened through no-expiry startup. residentRetirement rejected on the same fault, attempting catalog sync in the first case and catalog then directory in the second. Restoring sync gave confirmed with one file and one directory sync total across retry and duplicate, unchanged bytes.
- **Major 1, original low-space cases closed.** Two 67,146,354-byte synthetic histories, zero available blocks. assignProject and delete each deferred automatic replacement, warned and committed. Registry matched fresh replay in both cases. See separate post-publication failure below.
- **Major 2 closed.** Six complete active snapshots, one available 4 KiB block and then zero blocks. Optional startup rewrite needed 9,558 bytes. Both runs warned, returned the live row and preserved the original bytes.
- **Round-1 permission repair closed.** Reopened 0755 directory and 0644 catalog, loaded, then persisted the same record. Observed 0700 and 0600 with identical bytes.

## Blocker 1 (proven) — Append can confirm retirement after detecting an edit to the very row being committed

`src/persistence/session-store.ts:213-221,391-412` and `src/orchestration/session/session-lifecycle-controller.ts:58-66`.

Seeded one cancelled generation-1 host session A, exit -1, pid and recovery process group 4321, instructions prompt-one. Recovered into SessionRegistry with a synthetic process-group-absent result. Called residentRetirement. Inside the append's sync hook, after writeFile and the first stat, used a second descriptor to change prompt-one to prompt-two in the inline row and synced that edit. The size stayed equal and mtimeNs changed. The real append sync completed. Retirement returned **confirmed**. A fresh reader rejected line 2 with `Invalid session field reference`. Broker recovery cannot load this catalog.

Two controls isolated the consequence. Moving the edit just before writeFile allowed a fresh reader to load the valid edited A immediately before the store appended the stale reference. The store then created the invalid second row and confirmed. In a separate sync-window run, changed just the new row's key from retirementObservation to retirementObservatioX. Retirement again confirmed. Fresh replay succeeded but A had no receipt.

The second stat detects drift during sync. Line 400 only discards the next writer's index. The current call still succeeds. The test at `tests/persistence/session-store-durability.test.ts:161` edits A during **B**'s append, so the current row has no dependency on the edited field. This finding concerns acknowledging a failed persistence contract even when the change was observable before acknowledgement. It does not require catching writes after the final check.

Fix the current operation's fence. Validate the just-written row and its referenced context under a stable descriptor and path version before success, including edits folded into the first post-write stat. On detected drift, replay and re-sync the verified intended result or reject. Never confirm a missing or unreplayable receipt. Prevent or safely recover a newly appended invalid reference without truncating unrelated edits.

## Blocker 2 (proven) — An intervening row can invalidate a receipt while both evidence checks pass

`src/persistence/session-store.ts:62-82,120-124,321-338,403-410`.

Wrote A inline with prompt-one, B inline with prompt-two, then A's retirement receipt referencing prompt-one. Loaded the registry from this valid catalog. Inside C's writeFile hook before its actual write, replaced only B's session UUID with A's equal-length UUID through a second descriptor and synced it. C appended normally. All external editing had stopped before the next request. The middle row now changes the prompt that line 3 must resolve against. Fresh replay fails on line 3. Yet residentRetirement for A generation 1 returned **confirmed** with zero sync calls. A separate direct-store run accepted both a duplicate and another rename after the same intervening edit.

The edit itself invalidated an existing reference. The store then treated that invalid receipt as recovered authority. The latest-to-tail check starts with a cached seed and never reads row 2. Checking the original inline row separately also skips row 2. Neither check proves that the inline value remained current when the receipt referenced it. The tests at `tests/persistence/session-store-durability.test.ts:183,199` cover reassignment *after* the latest row and changes *to* the inline source, respectively.

Verify continuity from the earliest required inline definition through the latest row and tail, or use equivalent validated replay before trusting the digest. A checkpoint seed alone cannot establish that an unchecked interval is intact. Measure the long-chain case before adopting a full suffix scan per hot write.

## Major 1 (proven by fault injection) — Cleanup failure rejects a fully published mutation

`src/persistence/session-store.ts:343-355,374-377,435-452` and `src/orchestration/session/session-lifecycle-controller.ts:315-325`.

With 67,146,354 bytes of valid history and two live records, injected EIO only at fs.rm of the old temp pathname. Real temp fsync, rename, directory fsync and published-version checks all completed before this hook. The finally block still calls rm after successful rename. Its rejection overrides the success result.

In one run assignProject rejected and rolled the project back to undefined in memory while fresh replay showed /new. In another run delete rejected, leaving two registry entries while fresh replay had one. Renaming the still-visible deleted session to resurrected put it back on disk. Neither run failed a durability barrier. This is separate from the acknowledged ambiguity of a failed directory sync. The probe simulated an API error, not a physical disk failure.

`tests/persistence/session-store-durability.test.ts:255,318` cover preflight space and pre-publication rename failures. Neither injects a post-commit cleanup failure. Track successful rename and only remove the pending name when it still belongs to this operation. Keep post-commit housekeeping errors separate from mutation status. Preserve errors from publication and durability checks.

## Scope and final state

Reviewed the fix diff and its callers. The added evidence map retains checkpoints for live ids and a tail, with a bounded read buffer. No new history-sized collection identified. The new retry gate is per store. The prior same-store retention caveat remains outside the startup ownership assumption. No live state or broker restart tests, physical power-loss simulation, benchmark rerun, cross-track integration or full host suite. Both requested progress events failed with `connect EPERM /tmp/cyberdeck-501.sock`. No MCP fallback. Scratch files removed. Tracked tree unchanged, git diff --check clean. Report left uncommitted.

```text
$ git status --short
?? handoffs/perf-20261212/BRIEF.md
?? handoffs/perf-20261212/FIX-BRIEF.md
?? handoffs/perf-20261212/REVIEW-BRIEF.md
?? handoffs/perf-20261212/REVIEW2-BRIEF.md
?? handoffs/perf-20261212/review2-w3-catalog-growth.md
$ git log --oneline -5
b61b74b fix(sessions): close review findings — dedup fsync fence, edit-during-append, maintenance isolation
1495c95 perf(sessions): stop the session catalog from growing without bound
188968a WIP: journal read reductions and Strigoi evidence reads (operator's uncommitted work)
46d3953 Derive worker wall-clock usage and persist only deadline transitions
e8159df Offer Cursor orchestrator models from the installed agent listing.
```

VERDICT: changes-required (2 blockers, 1 majors)
