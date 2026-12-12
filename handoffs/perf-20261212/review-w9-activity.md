# W9 activity storage review

Reviewed range `perf/base-20261212..HEAD` on `perf/w9-activity`, base `188968ac14a46e78457d92a3b885bcea58b429a0`, head `3e96baab09add6b84e4de33c8741e17a07f32362`. Scope covers audit A/B, five production files, three test files and implementer handoff. Review targets crash recovery, concurrent access, admission, deduplication and restart repair.

## Findings

### Blocker 1 · Proven · Cleanup deletes pinned evidence when the manifest omits segment zero

`src/persistence/activity-journal.ts:135-139,159-166,267-275`

At a 128 KiB cap, append two 743-byte rows for a pinned run, then a third to rotate. Close and remove the first sealed entry from the otherwise valid v2 manifest, leaving `active=3`, `sequence=2`, `through=0`. Reopen accepts sequence 3. Cleanup interprets the special file ID 0 as retired because 0 is no greater than the retirement cursor. It unlinked the nonempty `activity.jsonl` containing rows 1 and 2. Health showed one pin, one retained, zero drops and no degradation. This requires incomplete metadata, simulated by editing the manifest. No crash during an atomic rename is assumed. The handoff's fail-closed claim does not hold.

The missing-manifest test removes the entire file. The sealed-corruption test keeps the entry. Neither exercises an omitted entry. Require positive proof of completed migration or of retirement through the last sequence in the obsolete file before unlinking it. Persist cleanup intent in the same manifest transaction and reject unexplained nonempty files without modifying them.

### Major 1 · Proven · Recovery can certify a missing projection

`src/orchestration/activity-coordination-store.ts:48,57,129`, `src/persistence/agent-activity-store.ts:63,80,91-98`

Checkpoint audit A. Load authority [A, B] and return the validated skip for A. Replace the active file with an empty file and let an unrelated queued append observe `ACTIVITY_JOURNAL_CHANGED` before B runs. B's queued capture recovers the store, invalidating A's proof, then succeeds. The wrapper still saves the two-audit prefix against the new one-record capture hash. After close/open, load made **zero capture calls** and returned only B. A was neither retired nor repaired. Serialization of individual operations leaves this interleaving open.

Existing replacement tests edit before load. They miss recovery between getting the skip and saving it. Return a recorder generation with the skip, increment it on rebuild and accept a checkpoint only if that generation still matches. Restart reconciliation on a mismatch, including when the rebuild happens inside the queue.

### Major 2 · Proven · Concurrent edit poisons the next sealed segment

`src/persistence/activity-journal.ts:330-343,287,152-153`

At 128 KiB cap, append row 1. Between the pre-write stat and actual append of row 2, replace four payload bytes in row 1 in place with four different bytes. The post-write comparison checks the modified descriptor against the modified path and the expected length. It accepts both and caches the new stamp, while the running hash still covers the original bytes. Row 3 rotates the segment. Both appends resolved, health reported three retained and zero dropped, and the reader returned the edited payload. Reopen failed with `ACTIVITY_SEGMENT_CONFLICT`. The broker fallback disables recording.

Existing same-length test edits before the pre-write check. Rehash and compare the bounded active segment under stable identity before sealing it, and reject inconsistent reads using indexed frame digests or equivalent validation. Never publish a seal from a hash that disagrees with durable bytes.

### Major 3 · Proven · Changed authority can be checkpointed against stale activity

`src/persistence/activity-disk-index.ts:21-22,71-78`, `src/orchestration/activity-coordination-store.ts:51-56,89-94,129`

Replace an audit's operation from `renew` to `handoff` with the same audit ID, subject, session and actor. Both map to `worker.control`. Prefix verification noticed the change, but the proof omitted the operation. Replay accepted the duplicate, advanced the watermark and reported zero drops. Next load skipped all captures and activity still said `renew`. This contradicts the handoff's claim of verifying projection inputs against capture history. Authority itself was unchanged by projection.

Tests change report submission hash (included in the proof) or key. Include deterministic projected fields in versioned proofs for retained and retired rows, excluding fresh observation time. Refuse mismatches visibly and retain the prior checkpoint rather than overwriting immutable evidence.

### Major 4 · Proven · Missing session can leave health green at capacity

`src/persistence/agent-activity-store.ts:218-235`, `src/orchestration/activity-coordination-store.ts:65-80`

With a 65,536-byte cap, 59,376 journal bytes and 6,144 index bytes, replay an audit with no session mapping. Its 64-byte gap record cannot fit. The transaction rolls back before setting `writing`. Projection catches the refusal and properly withholds the watermark, but nothing records the failure. Health still reported `degraded: false, dropped: 0, uncertain: false`. There is no durable gap either. Missing attribution should visibly degrade capture even if the proof cannot fit.

Missing-session tests have spare space. Capacity tests use ordinary appends, which take a different error path. Maintain an explicit pending-gap health flag on failure, persist it in the manifest when possible and clear only after successful reconciliation. Retry without double-counting a keyed loss.

### Major 5 · Proven · Interrupted migration can strand the recorder

`src/persistence/activity-journal.ts:76,131-132,197-217,267-275`

Migrate 30 legacy rows at a 256 KiB cap and interrupt just before the final manifest rename. Six chunk files remain. Reopen with the default cap. Migration now produces a single chunk and publishes it. Cleanup encounters the other previously staged nonempty chunks beyond `through` and throws `ACTIVITY_UNEXPECTED_SEGMENT`. A second open failed identically because the new manifest already ended migration. This needs a changed retention setting between attempts. Production currently opens with defaults.

The rename test retries with identical options. Persist the original chunk target in the migration marker and reuse it until cleanup finishes, or isolate staged files per attempt and track their ownership before switching.

### Major 6 · Proven · Large migration can reuse a durable sequence

`src/persistence/activity-journal.ts:159-162,217`, `src/persistence/agent-activity-store.ts:118`

Start from a legacy journal truncated externally to complete rows 1–30, with a durable health checkpoint at sequence 31 and five drops. At 256 KiB cap this takes the multi-segment path. The switch saves scanned sequence 30 over checkpoint 31 **before** the truncation check and maximum calculation. Next append returned 31 again and a reader continuing after 31 saw nothing. The base preserves the higher checkpoint.

The migration test uses checkpoint 20 with 30 rows, testing the opposite direction. Compare the scanned high water with legacy metadata before committing the switch. Fail closed on unexplained truncation while retaining the original, or preserve the higher sequence and account for the missing evidence explicitly.

### Major 7 · Proven · Migration can delete the original after changing its bytes

`src/persistence/activity-journal.ts:179-185,196,205,217,270-275`

In a 30-row v1 fixture, change one payload string byte in the first chunk to invalid UTF-8 (0xff). JSON parsing accepts replacement characters. Migration records offsets, sizes and hashes of the raw input but writes chunks through a lossy UTF-8 string conversion. First open reported 30 rows, zero drops and removed the original. Second open failed with `ACTIVITY_SEGMENT_CONFLICT`. This requires damaged input. The migration itself makes recovery harder by deleting the only matching byte stream.

Tests corrupt a sealed file after migration and seed valid UTF-8 before migration. Decode strictly before staging or write original buffers byte-for-byte. Validate durable staged sizes and digests before switching authority and deleting the v1 source.

## Verification and limits

Node 24.18.0, direct Vitest 5.0.3 with `--configLoader runner --no-cache`. Eight disposable fault tests reproduced all eight outcomes with assertions, using real local files and SQLite, injected interleavings and synthetic coordination inputs. Removed scratch tests and fixtures. Existing `tests/persistence/agent-activity-store.test.ts`, `tests/persistence/activity-segments.test.ts` and `tests/orchestration/activity-coordination-store.test.ts` passed 32/32 in 85.81 s including the 140,000-row case. No full-suite, live broker, real power-loss or live performance claim.

Normal append waits for file sync before index commit and sink forwarding. Coordination mutation remains authoritative before projection. No additional lease, transfer, delivery, Strigoi liveness, terminal or unbounded in-process cache defect found in this diff. Permanent retired proofs consume disk budget as disclosed. The review concerns recorder evidence and recovery, not authority rollback.

No tracked edits or commit. CLI event submission uses the live broker socket excluded by BRIEF.md rule 3 (`src/cli/full-program.ts:71-73`, `src/cli/broker-process.ts:8-10`, `src/broker/app-paths.ts:29`). Progress recorded in chat and this file.

VERDICT: changes-required (1 blockers, 7 majors)
