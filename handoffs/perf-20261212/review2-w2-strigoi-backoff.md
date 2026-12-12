# W2 Strigoi backoff final review

Reviewing perf/w2-strigoi-backoff, 935a178b972a8425a829cf88c2d1808f0d060238..181fb74c75e41f5861268f268d97a84718cbcc1b. Intake showed four untracked briefs and no tracked changes. Scope covers all five prior findings, independent reproduction, differential regression tests and review of the fix.

## Differential checks

Direct tsc --noEmit passed. Ran HEAD tests unchanged with direct Vitest, --configLoader runner --no-cache --maxWorkers 1 --testTimeout 30000. Parent production source and configuration came from git archive under tests/review-scratch, paired with the three HEAD regression files and unchanged fixture. 11/24 passed on parent, 24/24 on HEAD. Broker runtime and reconcile wake added 6/6 green on HEAD.

- Retirement (four red cases). Parent acknowledged an exit after failed sync and skipped the first recovered put. HEAD rejects that sync and persists once after successful restart.
- First post-renewal read (one red). Parent surfaced “Resident journal unavailable or invalid”. HEAD schedules recovery. Invalid syntax still fails closed.
- Deadlines (five red). Parent lateness in seconds was 84 busy, 84.8 refused, 84 unknown, 48.8 native and 84 adoption. HEAD hit all five deadlines.
- Submit (two red). Parent missed adoption when the wake fired before the demand result and lost the immediate timer when it fired after. HEAD passed both orderings.
- Flush (one red). Parent made seven flush calls and reported seven errors. HEAD made one call and reported one hold before retry.


## Round 1 disposition

Six independent scratch cases rebuilt the five prior scenarios and passed on HEAD. These used real lifecycle timers under fake time, fixture sessions, temporary stores and injected faults.

1. **Closed.** Failed sync left a readable exit row through evidence startup. Two concurrent calls in a reconstructed SessionRegistry shared a second failing sync and both rejected. The permanent test separately demonstrates successful confirmation and reuse on another restart. This branch still depends on W3 for in-process recovery of the base store's rejected write queue.
2. **Closed.** Injected EIO at fs.open for records.jsonl after renewal. One diagnostic, no checkpoint through 799 ms, one checkpoint at 800 ms with no session updates. The wrapper now retains the cause.
3. **Not closed.** Steady unknown and native cases each passed one millisecond before and exactly at 120 s and 600 s respectively with one submission. Second checkpoint preflight still loses the deadline under changing readiness, proved below.
4. **Closed.** Held demand unresolved at 240 s backoff, raised demand and fired the immediate wake inside the outstanding poll. Returning false produced one adoption without advancing the clock. Permanent tests cover real submit and separate launch and storage fences.
5. **Closed for the reported storm.** A completed succession with real delivery and failing instruction list made one read through startup and five updates. One more read at 800 ms, successful recovery 1,600 ms later, one diagnostic total. New passive delivery regression below is distinct.

## Major, proven — second checkpoint readiness check loses the hold deadline

At src/orchestration/strigoi-succession.ts:206-213 and :393-396, the initial boundary check carries requestedAt + 120 s only when unsafe. If safe, a first checkpoint checks again in turn(). A non-modal refusal there returns false. The caller converts it into an ordinary wait at :144-145. The retry policy at src/orchestration/strigoi-succession-retry.ts:91 then has no deadline.

Used production StrigoiTurns.boundary with fixture readiness and idle truth, no latest packet, 80% jitter. Readiness stayed false through 101.6 s. At exactly 120 s the first readiness read returned true and the second false, then remained false. No checkpoint was sent. Reconcile at 120 s and 324.799 s still showed no hold. First awaiting-safe-boundary appeared at 324.8 s, **204.8 s late**. Both preflights await fresh readiness, which can change independently of the retry key. The permanent busy test returns the same answer and never reaches the second check.

Use the same requestedAt deadline and hold decision for a first checkpoint's second unsafe check, including when already due. Keep the final safety check and modal handling. Test the changing result on the actual deadline tick.


## Major, proven — skipped automatic flush strands work on the first resident

src/broker/strigoi-runtime.ts:34-38 consumes the pending subscription pass when storage is blocked. The retry timer calls lifecycle.reconcile alone at src/orchestration/strigoi-lifecycle.ts:403-410. An owned, live passive-start resident has no predecessor. It takes :253-265 through reconcileActive and clears the diagnostic at :161. It never reaches the successor flush in src/orchestration/strigoi-succession.ts:141. The queue therefore depends on another external event even after the fault clears.

Differential probe ran the same fixture on parent and HEAD with real StrigoiControl, StrigoiDelivery, started InstructionQueue, admission, stores, registry subscription and lifecycle timer. Stubbed the provider-facing submission result inside admission. Let startup settle, submit to the first resident and inject one resident journal readSelected EIO during delivery preparation. The instruction was durably queued before any provider call. Trigger a session update before the control timer fires and fail the binding journal read once with EIO. All subsequent storage operations succeed.

After the automatic retry and another 600 simulated seconds, HEAD reported no hold, two lifecycle passes, zero background flushes, zero provider attempts, zero pending fake timers and status queued. One unrelated session update rendered the same instruction. Parent rendered it with one flush and one attempt without that extra event. A separate queued provider refusal followed by just the binding read failure reproduced the same lost retry. The fixer's test first completes a renewal, so its timer goes through succession and flushes there.

Retain one pending delivery obligation when a broker flush is suppressed. After successful recovery, service it once through the serialized background pass, respecting disposal and storage backoff. Cover an active first incarnation with no further updates and retain the existing completed-succession storm test.

## Review limits

Inspected the full fix diff, retry and timer ownership, phase and admission checks, journal error propagation, delivery and retirement persistence. No other proven blocker or major. No new unbounded collection in the fix. Verification covers temporary files, injected faults and simulated time. No power cut, live broker, provider, full host suite or W3 integration run. CLI worker events use withClient for worker.event.submit at src/cli/full-program.ts:71-73. The track brief forbids that live socket, so progress stayed in this handoff and chat.


Scratch removed. Range whitespace check clean. Tracked tree and index unchanged.

```text
$ git status --short
?? handoffs/perf-20261212/BRIEF.md
?? handoffs/perf-20261212/FIX-BRIEF.md
?? handoffs/perf-20261212/REVIEW-BRIEF.md
?? handoffs/perf-20261212/REVIEW2-BRIEF.md
?? handoffs/perf-20261212/review2-w2-strigoi-backoff.md

$ git log --oneline -5
181fb74 fix(strigoi): close review findings — restart durability barrier, retry classification, hold deadlines
935a178 perf(strigoi): bounded succession retries and no-op retirement writes
188968a WIP: journal read reductions and Strigoi evidence reads (operator's uncommitted work)
46d3953 Derive worker wall-clock usage and persist only deadline transitions
e8159df Offer Cursor orchestrator models from the installed agent listing.
```

VERDICT: changes-required (0 blockers, 2 majors)
