# W3 catalog growth review

Review opened on branch `perf/w3-catalog-growth`. Comparing `perf/base-20261212` (188968ac14a46e78457d92a3b885bcea58b429a0) through HEAD (1495c95792c59be858d654bbfa63953dcf531dfb). Starting tree had only BRIEF.md and REVIEW-BRIEF.md untracked under this handoff directory.

Scope covers store replay, append, durability, compaction, retention, offline lock and evidence in W3 tests and handoff. Synthetic fixtures only. Combined host suite result belongs to orchestrator.

## Blocker 1 (proven) — An edit during append can break the next valid snapshot

`src/persistence/session-store.ts:242-244,269-276`, consumed at 168-173. The post-write stat becomes the version of every old digest. Setting `validated = false` only helps when something calls `read()`. The next writer takes the fast path anyway.

Reproduced with real file operations. Put A with instructions `prompt-one`. Inside B's append sync, after writeFile and before the final stat, overwrite A's instructions in place with equal-length `prompt-two` through a second descriptor and sync it. B succeeds. A fresh reader still loads both valid rows. On the original store, put the original A. It succeeds without restoring its prompt. Now rename A while keeping the original prompt. That also succeeds, writing a reference to the wrong digest. Fresh load fails with `Invalid session catalog record at line 3` caused by `Invalid session field reference`. Broker recovery now cannot load any session. No concurrent rename or second broker required.

Tests at `tests/persistence/session-store.test.ts:247-263` edit between operations. The corruption tests start with already-invalid rows. Neither covers a valid prefix edit hidden by another session's append. The handoff's rename caveat does not cover this case.

Fix sketch. Treat post-append metadata as insufficient proof for the next dedup or reference. Revalidate untrusted entries against committed bytes before use, e.g. track and verify relevant row and field offsets under a stable descriptor version, or fall back to validated replay. Add the B-sync interleaving and verify a fresh load after both A puts. Check storm cost before choosing full replay per write.

## Blocker 2 (proven) — Reopening loses the fsync fence on duplicate retirement receipts

`src/persistence/session-store.ts:157,171,224-234,323-326`. A freshly seeded digest proves readability only. A failed fsync or process exit after a complete write can leave a visible row in the OS cache. Restart loses `needsSync`. A duplicate can now acknowledge that row without any successful sync. Base put always synced.

Reproduced with a synced cancelled generation 1, exit -1, detached, attention stopped, pid and recoveryProcessGroup 4321. Appended its host-process-group-absent observation with FileHandle.sync forced to throw. The first put rejected. Left sync failing, opened another SessionStore, ran no-expiry startup retention, and passed the recovered record through SessionCatalog and SessionLifecycleController.residentRetirement. Result was `confirmed` with **zero** sync attempts. Retrying on the original instance attempted sync and rejected. This bypasses the explicit re-sync requirement at `src/orchestration/session/session-lifecycle-controller.ts:65-66`. Succession can proceed on a receipt that a subsequent power failure could lose. The probe proves missing sync, not physical power loss.

`tests/persistence/session-store-durability.test.ts:69-79` retries on one instance. The legacy dedup test only checks unchanged bytes and mtime. Fix sketch. Track whether this store has established durability for the loaded file version. Before the first duplicate acknowledgement on an untrusted version, sync file and directory, verify identity again, and propagate failure. Preserve zero-byte writes and the fast path for already synced versions. Test reopening after both failed append sync and failed rename directory sync.

## Major 1 (proven) — Automatic maintenance rejects already committed mutations

`src/persistence/session-store.ts:266-279,292-293`. After the row is synced and published, the mutation awaits a separate rewrite. A preflight failure for that rewrite rejects the original put or delete. A small append can fit when a replacement containing all live sessions cannot. The handoff flags post-commit errors but misses the impact on callers.

Reproduced over the real 64 MiB threshold with synthetic sessions and statfs reporting zero available blocks. `SessionLifecycleController.assignProject` rejected and rolled memory back to an unset project while a new store loaded `/new` (rollback at `src/orchestration/session/session-lifecycle-controller.ts:319-325`). In a separate run with over 64 MiB of valid snapshot history, controller.delete rejected after syncing the tombstone. The runtime stayed in the registry at lines 315-316 while a fresh store had no such id. Restoring space and renaming that visible thread resurrected it on disk. Controller probes used stub journal and cleanup collaborators.

`tests/persistence/session-store-durability.test.ts:80-91` injects low space into the explicit offline operation only. The storm test only exercises success. Fix sketch. Keep maintenance serialized but report recoverable pre-publication maintenance failures separately from the durable mutation, with bounded retry and a visible diagnostic. Alternatively preflight and perform a required rewrite before committing the mutation. Do not mask corruption, conflicting versions or ambiguous sync failures.

## Major 2 (proven) — Optional no-expiry compaction can prevent broker startup

`src/orchestration/startup-thread-retention.ts:39-41`, `src/persistence/session-store.ts:198-202,292-293`. With a valid, readable catalog above four times live size, no expiry, and insufficient room for the temp file, retainStartupThreads rejects instead of returning the already validated records. Broker startup awaits it before registry creation at `src/broker/main.ts:255-264`. This introduces a startup outage precisely when disk space is scarce. Base returned the records immediately.

Reproduced by injecting zero available blocks on a bloated catalog after successful replay. Startup rejected with `Insufficient disk space for session catalog (494 bytes required)`. Restoring statfs made the same input return one retained record. `tests/persistence/session-store.test.ts:275-285` covers startup success and evidence hold only. Fix sketch. Return a distinct deferred result for insufficient space before publication, warn and allow no-expiry startup with the validated projection. Keep offline failure explicit and propagate integrity, source-version and durability errors.

Second startup check used six complete snapshots of the same active session, no padding, and one 4096-byte block available. Startup rejected with `Insufficient disk space for session catalog (9488 bytes required)`. With free-space reporting restored it returned one record.

## Minor 1 (proven) — Identical puts skip legacy permission repair

`src/persistence/session-store.ts:171,254-260`. Base put always reached openPrivateAppendFile, which repairs private modes on upgrades. Seed a catalog, change sessions to 0755 and catalog.jsonl to 0644, reopen, load and put the same record. Observed modes remained 0755 and 0644. A changed put restored 0700 and 0600. Repeated identical persistence can leave broader modes indefinitely. A private enclosing state directory limits exposure.

`tests/persistence/session-store.test.ts:306` checks mode after replacement. The helper tests exercise repair directly. Neither checks the duplicate return path. Fix sketch. Check and repair unsafe modes when admitting an existing catalog for deduplication, then revalidate after ctime changes. Keep the zero-byte guarantee.

## Scope of retention evidence

`src/persistence/session-store.ts:189-193,303` compares the current index at rewrite time. The handoff's original-identity claim holds for a direct external replacement with no intervening index refresh. It does not bind retained records to a particular load. A synthetic cleanup callback that awaited a same-store put while retention was dropping an expired sibling reproduced loss of that update. The version check accepted the newer index with the older survivor array. The queue test at `tests/persistence/session-store.test.ts:310-321` covers compactCurrentCatalog, which reads its own projection. The production startup call precedes registry creation under the broker lock, and base compact already replaced the full caller-supplied set. No new live concurrent writer identified, so this is a limit on the evidence, excluded from regression counts. If shared with writers, pass the immutable load version through retention and reject a mismatch before replacing.

## Verification and limits

Reviewed the six changed files and traced their consumers against CLAUDE.md and BUGS.md standing constraints. No direct changes to lease authority, handoff, delivery, resync, or key handling. No new per-history cache identified. Projection and digest maps track latest live ids and clear on tombstones. Checked the broker's SQLite lock path and transaction. A synthetic held lock blocked the offline compactor. After release it reduced two rows / 10,068 bytes to one / 9,505 bytes with deep equality on reopen.

Used Node 24.18.0 with tsx and disposable worktree fixtures via stdin. All five ranked issues reproduced. No full-suite or benchmark rerun, live catalog access, or broker restart. Both requested CLI progress submissions failed with `connect EPERM /tmp/cyberdeck-501.sock`. No MCP fallback. Fixtures removed, tracked source and tests unchanged, git diff --check clean. Report left uncommitted.

```text
$ git status --short
?? handoffs/perf-20261212/BRIEF.md
?? handoffs/perf-20261212/REVIEW-BRIEF.md
?? handoffs/perf-20261212/review-w3-catalog-growth.md
$ git log --oneline -5
1495c95 perf(sessions): stop the session catalog from growing without bound
188968a WIP: journal read reductions and Strigoi evidence reads (operator's uncommitted work)
46d3953 Derive worker wall-clock usage and persist only deadline transitions
e8159df Offer Cursor orchestrator models from the installed agent listing.
6871966 Merge pull request #176 from Brandon1138/fix/managed-worker-fold-and-cursor
```

VERDICT: changes-required (2 blockers, 2 majors)
