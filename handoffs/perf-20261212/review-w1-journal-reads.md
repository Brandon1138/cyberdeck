# W1 journal reads independent review

Review opened on perf/w1-journal-reads. Scope is git diff perf/base-20261212..HEAD, 188968ac14a46e78457d92a3b885bcea58b429a0 through 21d76534d239bfe74273cdf4b83d579dd15aec4c. Initial tracked tree clean. Read review instructions, track brief and implementation handoff. Focus on interleavings, persistence and projection equivalence. Full suite result reported by controller, not independently rerun.

## Initial checks

Reviewed all 20 changed paths including the new tests and implementation notes. Checked CLAUDE.md and BUGS.md standing constraints. Controller derivation, grants, handoff transaction construction and acknowledgement, terminal bindings and checkpoint policy are unchanged. The event join preserves projected event order. Target membership removal relies on validateContinuation enforcing immutable original targets. No separate unbounded history of lookups found. New indexes follow distinct subjects, binding keys, instruction IDs and archived session pins. Dirty journal reads still hash all bytes as disclosed.

Testing two uncovered boundaries with disposable fixtures, a rejected coordination close after fsync and edits during streamed resident repair. Worker CLI reporting failed with `connect EPERM /tmp/cyberdeck-501.sock`. No MCP fallback.

## Findings

### 1. Major, proven — rejected coordination close drops live evidence

`src/broker/worker-coordination.ts:309-318,2404-2411`, `src/persistence/strigoi-sources.ts:41-45`, `src/persistence/worker-coordination-store.ts:163-166`.

Register a previously unpinned worker owned by the active resident. The transaction reaches disk and sync succeeds, but close reports EIO. Publication rejects before recordSubject. A waiting reader sees a resolved wait because errors are swallowed, and subsequent readers have no indication that publication was ambiguous. Both trust the old map. The previous disk evidence path would see the registration.

**Reproduction.** Injected an error after real close on the coordination append descriptor. Registration rejected. Durable relevance returned true, live relevance false. Sending a turn through transcriptContinuity.event returned successfully with zero archived entries. Replaying that same turn with the disk-backed composition produced its thread entry. This proves missed immediate capture. Deletion still consults disk and a later full capture might recover the event.

**Test gap.** `tests/persistence/strigoi-sources-relevance.test.ts:88-90` rejects before doing any IO. Lines 143-163 delay successful publication only.

**Fix.** On ambiguous subject publication mark live evidence lookup unreliable before releasing waiters. Fall back to the existing validated durable evidence selector until recovery or reconciliation. Keep failed ownership mutations out of the service map. Exercise both a concurrent event and a later event after real write plus close failure.

### 2. Major, proven — tail repair can use a newer snapshot than the CAS validated

`src/persistence/strigoi-store.ts:66-69,81-86`, `src/persistence/validated-journal.ts:114,123-128`, `src/persistence/binding-authority.ts:36-40`.

CAS sees revision 1 plus a complete revision 2 JSON object missing its newline. While the quarantine file is being published, another writer completes that row and leaves a new partial tail. A same-authority read of the same store can reenter and refresh the cache to revision 2. repairTail takes the most recent cache version and torn length instead of the version matching the quarantine and expected revision. It copies revisions 1 and 2, discards the new unquarantined tail and appends the pending revision 2.

**Reproduction.** Used a second real store to generate the valid row. During quarantine under withBindingAuthority, appended a newline and a fresh torn tail, then awaited store.read() and observed revision 2. W1 returned CAS success, disk contained revisions `[1,2,2]`, next read threw `STRIGOI_CORRUPT_STATE`. Base's snapshot rewrite lost the competing row but remained readable at `[1,2]`. The duplicate and resulting resident hold are new. This requires an external edit plus a reentrant read. Independent queued callers alone do not bypass authority.

**Test gap.** `tests/persistence/validated-journal-fold.test.ts:138-144` edits the file without refreshing the cache. `tests/persistence/strigoi-store.test.ts:42-54` checks a static tail.

**Fix.** Return an immutable repair token with the selected tail, including validated version and committed byte boundary. Require that exact token throughout quarantine, prefix copy and installation. Abort and restart the entire revision check if it no longer matches.

### 3. Minor, proven — handoff overstates the repair guarantee

`handoffs/perf-20261212/w1-journal-reads.md:28`, `src/persistence/validated-journal.ts:165,179-182`, `src/persistence/atomic-private-file.ts:25-26`.

The last source check runs when the generator finishes. The temp file still needs to sync and close before rename. In a separate probe with no reentrant read, a writer completed and fsynced the missing newline on the original journal during temp sync. CAS succeeded and the replacement contained only activation and our mutation. The other completed mutation was gone. **Both base and W1 reproduce this window.** Severity applies to the new claim “A changed input aborts repair.” This is not a second W1 data-loss regression.

**Test gap.** The changed-input test edits before repair starts. It does not interleave with temp sync or rename.

**Fix.** Check the original token again after temp close immediately before rename. Document the remaining race with independent writers. A guarantee through rename requires cooperating writers sharing exclusion or an atomic conditional replacement. Add the temp-sync injection case.
