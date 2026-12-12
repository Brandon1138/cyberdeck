# W3 session catalog growth

Started on perf/w3-catalog-growth at 188968ac14a46e78457d92a3b885bcea58b429a0. Only untracked input was wave brief. Operator reports 9.2 GB / 390,610 rows, including unchanged snapshots and repeated large fields. All experiments will use temporary synthetic catalogs. No broker connection, live compaction, or main checkout edits.

## Source and design

Read CLAUDE.md and standing constraints. SessionCatalog.persist already clones, so use one persistence boundary for all callers. Orchestrator policy and Strigoi build instructions, Claude/Codex/Cursor consume them, Cursor checks launch args, lifecycle replaces launchRecord on resume, read model exposes it and Fleet omits both. Preserve full domain records. Plan independently hashed references to previous values on same session with inline values on first write/change/rewrite. This bounds replay memory to live records. Never resolve across tombstones. Keep legacy inline reader. Use queued mutations, validated streaming replay before rewriting, and broker's own SQLite BEGIN IMMEDIATE lock offline. Honor startup retention hold.

CLI event submission calls worker.event.submit via broker client (src/cli/full-program.ts). Brief forbids broker socket, so progress recorded here and in chat only.

## First implementation

New SessionStore uses explicit schemaVersion 2 with snapshot payload (old readers fail closed), v1 inline and unversioned reader, and independent SHA-256 references. Private temp rewrite checks statfs against output, syncs file, checks source identity, renames, syncs parent. Same queue guards reads, writes and maintenance. Initial store-only tsc passed and existing session-store tests passed 12/12 on Node 24.18.0. Added startup hook for high ratio without expiry and offline CLI requiring --state-dir. Testing failure paths next.

Second check passed tsc and 19/19 selected store tests. Covered legacy load and dedup, queued duplicates, delete/recreate, independent changes and clears, corrupted and cross-session references, external replacement / same-size edit / deletion, partial UTF-8 suffix, startup no-expiry vs retention hold, real SQLite contention, malformed offline input and committed-line counts. Production-floor 10k run started separately.

Production threshold storm passed in 96.19 s (one selected test, real filesystem sync, 10,000 sequential distinct previews, single live id, inode replaced, final size <= 64 MiB, recovered latest complete record). Six durability tests passed, including injected low space, sync and rename failures. Refining replay to hash each referenced value once per run and streaming output rows from the live projection.

## Architecture blocker

Gate run with storm excluded: 46 passed, 1 filtered, 1 failed. File-size ratchet reports src/broker/main.ts 517 and src/client/fleet/picker-orchestrator.ts 587, limit 500. Verified both counts via git show 188968a:<path> | wc -l and git diff --exit-code 188968a for both files and baseline. All three untouched. Outside W3 ownership (picker is W4). Dependency rule passed. Integration owner needs to resolve these base violations. No baseline increase.

## Synthetic measurements

Node 24.18.0, local temporary directories, real CLI via node --import tsx, no live data. Fixture of 575 unique orchestrator sessions, 40 generations per id, 20,480 ASCII prompt bytes, 3,200-byte launch argument and a changing preview. For equal-width previews, inline v1 measured 24,478 B per snapshot, first v2 24,498 B, subsequent changed v2 771 B (96.85% smaller than legacy), identical put 0 B.

Offline CLI reported 23,000 lines / 562,988,250 B before and 575 lines / 14,086,350 B after (97.5% smaller). Measured wall time of new SessionStore(root).load() with current reader on each side, three samples each, OS cache not flushed, other tests running. Before 2858.0, 2710.4, 2492.7 ms. After 388.0, 277.7, 538.5 ms. Median 2710.4 vs 388.0 ms (~7.0x). Deep strict equality of all 575 records checked after every load. These measure replay, not end-to-end broker startup.

Integration broker-recovery.test.ts ran against isolated temporary HOME and TMPDIR. Six cases reached listen EPERM (server.ts:65): queued follow-up, rendered follow-up, injected jobs, interrupted metadata/preview, lost generation + aged retirement, interrupted across second restart. Host rerun required. Expanded Strigoi test exposed that direct open bypassed its private append helper sync fault injection. Restored shared helper and revalidate on permission repair before using prepared references.

## Final design and durability evidence

- SessionStore.put parses before enqueue, hashes normalized records and compares inside its queue. load seeds the index from validated data. Session tombstones clear both field contexts and digest. Changed fields are inline. Unchanged fields reference only the previous value for this id. Returning to a superseded value writes it again to keep streaming memory proportional to live records. SessionCatalog needed no edits.
- Both delete and put use openPrivateAppendFile, writeFile and fsync before publishing the digest. A new file also syncs its parent. A failed sync forces file and directory resync before allowing another dedup acknowledgement. session-store-durability.test.ts injects append failures, verifies retry sync and checks the order of file/directory sync calls.
- Startup without expiry checks >4x live inline size even below 64 MiB. A retention hold bypasses the startup hook. After an append the trigger is strictly greater than max(4x live inline v2 bytes, 64 MiB). Size uses UTF-8 bytes and standard UUID / millisecond ISO header width. Rewrites re-seed on next access. A queued interleaving test covers put, compact, put and caller mutation. The storm test forces a real rename with 7,000-character previews and checks reopened data.
- load always goes through ValidatedJournal's streaming projector with source stat checks. The write index compares dev, ino, size, mtimeNs and ctimeNs. Changes require replay before dedup. Automatic and offline compaction re-read validated records. Retention and rewrite check original identity before replacing the file. session-store.test.ts covers same-size edits, missing/replaced file, corruption, stale explicit rewrite, broken references and partial tail. Only newline-committed data counts. Rewriting drops any incomplete suffix before a new append.
- All rewrites preflight exact output space via statfs, use an exclusive private sibling temp file, write one live row at a time, fsync, rename and fsync the parent before success. Tests inject insufficient space, failed temp sync, rename and directory sync and verify rejection plus preservation of the old file before rename or resync after rename. No changes to ValidatedJournal, baseline or another track's code.

## Operational notes

With the broker stopped and the v2 reader available, from the checkout use `node --import tsx scripts/compact-session-catalog.ts --state-dir "$STATE_DIRECTORY"` with an explicit existing state directory. Script holds the same broker.lock.sqlite BEGIN IMMEDIATE transaction as src/broker/main.ts throughout streaming replay and publication. Test verifies actual lock contention and release after malformed input. Reports committed line counts and physical bytes. No live execution. A legacy-only broker cannot read v2. Keep a pre-upgrade backup if rollback is required. Compaction discards historical snapshots and tombstones. Replay and temporary output still need memory / disk for live records. The version guard assumes a sole broker writer or offline broker lock. Uncooperative external writes racing the final check and rename cannot be excluded. Post-append maintenance errors can surface after the original row became durable.

Expanded run before helper correction was 191 passed / 1 failed. The specific Strigoi catalog-visible-fsync test passed on rerun after restoring the helper. Final architecture pair 14 passed / 1 failed (13/13 dependency-rule and 1/2 file-size; same two unchanged base files).

## Git blocker

git add of the five code and test files failed before staging. Fatal error creating /Users/brandon/code/personal/cyberdeck/.git/worktrees/cd-perf-w3-catalog-growth/index.lock: Operation not permitted. Per brief rule 9 leaving changes dirty. No lock manipulation, commit or push. Include this handoff with the five files for host commit, exclude BRIEF.md and node_modules.

Separate-process CLI smoke checks passed on a new temporary directory. Missing arguments returned 1 and usage. Parent held the SQLite lock while a CLI child returned 1 and left catalog bytes intact. After release, child returned 0 and correctly reported one blank input row / 1 B and empty output / 0 B.

## Final validation

Node 24.18.0, direct /Users/brandon/code/personal/cyberdeck/node_modules/.bin/tsc -p tsconfig.json --noEmit passed. Direct vitest run --no-cache --configLoader runner --testTimeout=30000 passed **192/192** over six files in 113.72 s including the production-floor storm. Paths under tests/ were persistence/session-store.test.ts, persistence/session-store-durability.test.ts, orchestration/startup-thread-retention.test.ts, persistence/strigoi-sources.test.ts, broker/session-registry.test.ts and architecture/dependency-rule.test.ts. Counts overlap the architecture pair above. git diff --check passed. Full suite left to host per brief.

```text
$ git status --short
 M src/orchestration/startup-thread-retention.ts
 M src/persistence/session-store.ts
 M tests/persistence/session-store.test.ts
?? handoffs/perf-20261212/
?? scripts/compact-session-catalog.ts
?? tests/persistence/session-store-durability.test.ts
$ git log --oneline -5
188968a WIP: journal read reductions and Strigoi evidence reads (operator's uncommitted work)
46d3953 Derive worker wall-clock usage and persist only deadline transitions
e8159df Offer Cursor orchestrator models from the installed agent listing.
6871966 Merge pull request #176 from Brandon1138/fix/managed-worker-fold-and-cursor
1f65dbf Keep Cursor activity and readiness logic within architecture limits
```

## Fix round 1

Started from 1495c95792c59be858d654bbfa63953dcf531dfb with four untracked inputs (BRIEF, FIX-BRIEF, REVIEW-BRIEF, review-w3-catalog-growth). Scope is W3 persistence and tests only. Read review, original rules, prior handoff, CLAUDE.md and standing constraints. First reproduce both blockers, both majors and mode repair on unchanged production code. W2 owns retirement caching. Retention with a concurrent same-store writer remains outside the startup lock assumption. No commits per fix brief. CLI worker events require the prohibited /tmp/cyberdeck-501.sock (src/cli/full-program.ts and src/broker/app-paths.ts), so reporting here and in chat.

Red run on unchanged production source, Node 24.18.0, direct Vitest with --no-cache --configLoader runner, isolated temporary HOME and TMPDIR. tests/persistence/session-store-durability.test.ts had 6 existing passes and 8 new failures. Typecheck passed.

- Blocker 1, `revalidates A before dedup and reference after a same-size edit during B sync` left prompt-two on disk and then failed on line 3 with `Invalid session field reference`.
- Blocker 2, `fences recovered retirement after failed %s` returned confirmed for both catalog and directory failures through real no-expiry retention and SessionRegistry. `rejects replacement during the first duplicate sync after restart` resolved without reaching the sync hook.
- Major 1, `keeps registry and disk aligned on low-space %s above 64 MiB` rejected both assignProject and delete at statfs (1049682 and 533 bytes required).
- Major 2, `defers optional no-expiry startup compaction on low space` rejected with 9488 bytes required for one live row among six complete snapshots.
- Minor 1, `repairs legacy modes on the first identical put without appending` left 0755 and 0644.

Blocker 2 and Minor 1 first green run, 7 passed / 7 filtered. SessionStore records a synced version separately from the replay index. Duplicate acknowledgement on a fresh version syncs the existing descriptor and directory and checks the path again. A successful retry leaves file bytes intact and subsequent puts issue no sync. New versions after append or rewrite carry durability only from the synced descriptor. Existing directory and file modes are repaired before first duplicate sync. File chmod invalidates ctime so the digest is checked by replay after repair.

Blocker 1 additional red checks, `detects a later row reassigned to A inside another write before its first stat` produced an invalid reference at line 4 and `checks earlier inline fields when the latest row contains references` wrongly acknowledged a corrupt source. All three blocker 1 probes now pass. Each live id keeps SHA-256 chain checkpoints for its latest row and the inline rows defining its fields. On first reuse after an append the store verifies those sources plus the suffix starting at the latest row under matching descriptor/path versions, then caches that check for this version only. Mismatch invokes full validated replay before deciding dedup or encoding references. This catches later reassigned ids and does not rely on a sync-time stat to catch edits hidden by writeFile. Store run excluding the storm and three low-space cases passed 33/33. Typecheck passed.

Majors 1 and 2, two more red probes. `keeps the original project on a failed automatic rename before publication` found /new on disk despite rollback. `defers ENOSPC creating a temp file but propagates source changes and sync errors at startup` failed to start. Store now calculates the post-mutation threshold before appending. When due it includes the new record or deletion in a single validated atomic replacement. No second operation can reject an already synced append. If space or quota runs out before publication, check the source version again, warn, suppress further optional attempts for 60 seconds and use the normal synced append for a mutation. No-expiry startup can return its validated records. Explicit retention, crash-tail cleanup and offline compact remain mandatory. Source changes, corruption and uncertain durability still reject. First green run passed 38/38 across both store files with storm excluded, including registry agreement on both mutations, one warning and one statfs for consecutive operations, startup deferral, and fault injection. Typecheck passed.

Retry and mode checks passed 19/19 in the durability file. Both low-space registry tests advance monotonic time by 61 seconds, restore free space and verify one temp sync, rename and directory sync with the next mutation, file size below 2 MiB and exact registry equality on reopen. Directory-only repair with a 0600 file also passed.

Fresh synthetic measurements on Node 24.18.0, temporary input only, caches warm or uncontrolled, concurrent tests. 575 orchestrators, 40 generations per id, 20480-byte ASCII instructions, 3200-byte launch argument, equal-width previews. Direct SessionStore and compactSessionCatalog (same lock and streaming path as CLI). Inline v1 24394 B, first v2 24414 B, changed v2 705 B (97.11% smaller), first duplicate on reopen 0 B, 1000 further duplicates 0 B in 559.6 ms. Compaction reduced 23000 rows / 561062000 B to 575 rows / 14038050 B (97.50% smaller). Fresh load times before 4963.6, 6480.7, 7445.8 ms and after 434.3, 632.4, 758.6 ms. Median 6480.7 vs 632.4 ms (10.25x). All six loads deep-equal to all 575 expected records. Wall times reflect current host load, fixture fields differ slightly from the original sample, no cross-run speed claim. This measures catalog replay only.

Architecture pair 14 passed, 1 failed. All 13 dependency checks passed. File-size ratchet still flags src/broker/main.ts (517) and src/client/fleet/picker-orchestrator.ts (587). git diff --exit-code 188968a on those two files and docs/architecture/file-size-baseline.json was clean. Outside W3 ownership. No baseline edit. Integration tests/integration/broker-recovery.test.ts 0/6 passed, all six blocked at src/broker/server.ts:65 with `listen EPERM` on isolated temporary sockets. Cases were queued follow-up, rendered follow-up, injected job recovery, interrupted metadata and preview, lost generation plus aged history, and interrupted across second restart. Host rerun required.

A separate range probe counted FileHandle.read bytes in a disposable Node process. For a 10926506 B catalog (500 legacy rows with multi-byte instructions, then another session with a 160000-character preview), first reuse of the earlier id read 202997 B including the later row across 64 KiB chunks. Immediate repeated duplicate read 0 B. Next hot update with referenced instructions read 22100 B. Reopen matched both records. Memory stays proportional to live sessions plus a bounded verification buffer. Verification cost for a cold id can include a long suffix. Evidence checks guard reuse of the relevant rows, not every unrelated historical row. Full replay validates the whole committed stream on load and before rewrites. A sole writer or offline broker lock is still assumed. This does not prevent an uncooperative process writing in the final check-to-write window, bind startup survivors to an immutable load under concurrent same-store writes, or simulate physical power loss. A failed directory fsync after publication remains an explicit ambiguous error. Deferral permits temporary growth above the floor until the next eligible operation with space.

Final validation on the fixed source, Node 24.18.0. Direct tsc -p tsconfig.json --noEmit passed. Direct Vitest run --no-cache --configLoader runner --testTimeout=30000 --reporter=verbose passed **205/205** in 261.06 s. Counts by file under tests/ were persistence/session-store.test.ts 21, persistence/session-store-durability.test.ts 19, orchestration/startup-thread-retention.test.ts 7, persistence/strigoi-sources.test.ts 38, broker/session-registry.test.ts 107, architecture/dependency-rule.test.ts 13 (overlap with architecture pair). SessionStore is 472 lines and the durability tests 339. No other track edited.

The 10000-update storm with real syncs passed in 256.33 s, inode replaced, final size within 64 MiB, latest complete record recovered. Longer than the earlier 96.19 s run. A separate same-host paired check alternated write order between 1495c95 SessionStore (temporary source copy with imports resolved to this tree) and fixed store. Each wrote the same initial record, 20 warmups and 200 measured distinct 7000-character preview updates with large instructions and launch data. Both files measured 1720957 B and reopened exactly. Original vs fixed median 19.50 vs 20.09 ms, p95 45.76 vs 57.25 ms, elapsed sum 4514.91 vs 5012.89 ms for measured puts. Extra verification has a cost. Single noisy paired sample, no latency improvement claimed. Zero-byte duplicates, smaller changed snapshots, compacted load reduction and storm size bound all survived.

git diff --check passed. Changes left dirty for orchestrator commit. Include only the three modified files below. Four untracked brief/review inputs unchanged. Full host suite and W2 integration remain with orchestrator.

```text
$ git status --short
 M handoffs/perf-20261212/w3-catalog-growth.md
 M src/persistence/session-store.ts
 M tests/persistence/session-store-durability.test.ts
?? handoffs/perf-20261212/BRIEF.md
?? handoffs/perf-20261212/FIX-BRIEF.md
?? handoffs/perf-20261212/REVIEW-BRIEF.md
?? handoffs/perf-20261212/review-w3-catalog-growth.md
$ git log --oneline -5
1495c95 perf(sessions): stop the session catalog from growing without bound
188968a WIP: journal read reductions and Strigoi evidence reads (operator's uncommitted work)
46d3953 Derive worker wall-clock usage and persist only deadline transitions
e8159df Offer Cursor orchestrator models from the installed agent listing.
6871966 Merge pull request #176 from Brandon1138/fix/managed-worker-fold-and-cursor
```

## Fix round 2

Started at 023a2372774bd8b1b0d9f7596e281ebc0f6130a1 on perf/w3-catalog-growth. Production source at b61b74b. Four untracked brief inputs. Read review2, original brief, prior handoff, CLAUDE.md and standing constraints. Reproducing two retirement blockers and one compaction cleanup major against unchanged source first. No minor listed. Node 24.18.0, isolated HOME and TMPDIR, synthetic data only. CLI event submit routes through withClient to /tmp/cyberdeck-501.sock (src/cli/full-program.ts, src/cli/runtime.ts, src/broker/app-paths.ts). Wave rule 3 forbids that connection. Reports here and in chat. No MCP, staging or commit.

Red run on unchanged production source using direct Vitest 5.0.3 with --no-cache --configLoader runner --testTimeout=30000 --reporter=verbose. tests/persistence/session-store-durability.test.ts had 19 existing passes and all 9 new cases failed.

- Blocker 1, `rejects retirement after an edit to its own append (%s)` returned confirmed for equal-width inline edits before write and during sync and for the receipt key edit during sync. Real registry with synthetic absent process group.
- Blocker 2, `rejects %s after reassignment between inline source and receipt` confirmed retirement and accepted duplicate and rename despite fresh replay rejecting line 3 in each case.
- Major 1, `keeps published %s successful when temp removal would fail` rejected both assignProject and delete with injected EIO on rm. `keeps publication and sync results independent of temp cleanup errors` lost the original rename error to the cleanup exception.

Major 1 green. All 10 selected cleanup / publication / sync cases passed (18 filtered). Mark rename success immediately. Remove only an unpublished temporary whose device and inode match the open file. Warn on cleanup errors separately, including close. A committed result, rename error or directory sync error survives cleanup intact.

Long-chain measurement before changing verification. Extracted the unchanged checkpoint and matches functions in temporary scratch. Checked from the inline definition through repeated valid v2 references with a 7000-byte preview. Median of five warm reads after one warm-up per length, same descriptor, SHA-256 chain and 64 KiB buffer. 32 updates / 270734 B took 0.62 ms, 128 / 1009646 B took 2.15 ms, 8000 / 61600430 B took 144.57 ms. Scanning back to the original inline row per update over the entire 10k run would be expensive. Plan continuous verification with periodic self-contained v2 rows.

Blockers 1 and 2 first green. All 48 selected cases in both store files passed, excluding only the storm. Direct tsc passed. Append now checks the synced row and its reference span under matching descriptor and path versions before acknowledgement. On a mismatched span, only a byte-identical owned last row at the expected file size can be retracted and synced. A changed row stays untouched. An observed sync-time change with intact evidence requires replay and re-sync. Reuse now checks the whole interval from the earliest required definition through the tail, including reassigned intervening rows. Dedup on a fresh replay still requires the existing file and directory sync. Checking extra boundary cases before final run.

Boundary checks. `keeps checking the preceding references during an inline refresh` failed on the initial round-2 patch. A pre-write edit to the source of eight prior references could be hidden when writing a self-contained snapshot. Append now checks from the preceding entry's earliest definition through the new row even on refresh. That test and `never retracts a concurrent suffix on failed append verification` passed (2/2). Re-embed unchanged fields after max(512 KiB, twice the projected live bytes) of intervening data. The second term avoids refreshing every id on a busy multi-session catalog. A verified append records the checked size for that entry, so the next hot put does not repeat the same check before writing.

Architecture pair 14/15 passed. Dependency rule 13/13. File-size 1/2 with unchanged src/broker/main.ts (517) and src/client/fleet/picker-orchestrator.ts (587) over 500. git diff --exit-code 188968a on both and docs/architecture/file-size-baseline.json was clean. W3 store 500 lines. No baseline changes. Integration tests/integration/broker-recovery.test.ts 0/6, all blocked at src/broker/server.ts:65 by `listen EPERM` on isolated temporary sockets. Affected cases were queued follow-up, rendered follow-up, injected jobs, interrupted thread metadata/preview, lost generations with aged retirement, and interrupted across second restart. Host rerun required.

Synthetic performance wins survived. Node 24.18.0, direct SessionStore, isolated temporary fixture, equal-width previews, 20480-byte ASCII instructions and 3200-byte launch argument. Inline v1 measured 24428 B, initial v2 24430 B and changed v2 703 B (97.1% smaller than v1). First duplicate after reopen wrote 0 B. Next 1000 duplicates wrote 0 B in 309.1 ms. Offline compactSessionCatalog with the normal lock reduced 23000 rows / 561844000 B (575 orchestrators with 40 generations each) to 575 rows / 14047250 B, 97.5% smaller. Fresh loads before 11742.3, 9042.4, 5054.2 ms and after 431.3, 334.5, 680.2 ms. Median 9042.4 vs 431.3 ms (~21x). Every replay deep-equal to all 575 records. OS cache uncontrolled, concurrent tests. Catalog replay only, no cross-run or broker startup latency claim.

Long-chain follow-up using a temporary process and counting FileHandle.read bytes. Seeded an inline pair of large fields plus 8000 v2 reference rows with a 7000-byte preview (61600430 B), then made 130 distinct synced preview updates. The first update paid the previous chain cost once on this fixture, 61631854 B read in 381.3 ms including sync. Second read 39122 B. Maximum read over the remaining 129 puts was 593942 B, median wall time 22.05 ms. Immediate duplicate read 0 B. Two inline refreshes in 130 writes, 1048064 B total / 8062 B mean vs 31422 B inline legacy per update. Reopen deep-equal. Cold or interleaved writes can still read a large suffix, and the refresh interval scales with the live set.

Final validation. Direct /Users/brandon/code/personal/cyberdeck/node_modules/.bin/tsc -p tsconfig.json --noEmit passed. Same direct Vitest flags as red. 203/203 targeted cases passed across two runs, plus 13/13 dependency checks above. tests/persistence/session-store.test.ts passed 21/21 in 184.43 s. Real-sync 10000-update storm passed in 182.15 s with inode replacement, final size within 64 MiB and exact latest record on fresh replay. Second run passed 182/182 in 81.43 s. Counts under tests/ were persistence/session-store-durability.test.ts 30, orchestration/startup-thread-retention.test.ts 7, persistence/strigoi-sources.test.ts 38 and broker/session-registry.test.ts 107. All nine red probes now pass plus both extra guards. Restart tests still reject while file or directory sync fails, then sync once on retry with no extra bytes or sync on the next duplicate.

Limits remain the single broker writer or offline lock assumption and races after the final identity check. Retraction requires exactly the owned suffix. If a third party also extended or modified that suffix, verification rejects and preserves those bytes. Pre-existing external corruption still requires repair. No power-loss simulation, live run, full host suite or cross-track integration. git diff --check passed. Only the three modified files below belong in the orchestrator commit. Four untracked brief inputs left intact.

```text
$ git status --short
 M handoffs/perf-20261212/w3-catalog-growth.md
 M src/persistence/session-store.ts
 M tests/persistence/session-store-durability.test.ts
?? handoffs/perf-20261212/BRIEF.md
?? handoffs/perf-20261212/FIX-BRIEF.md
?? handoffs/perf-20261212/REVIEW-BRIEF.md
?? handoffs/perf-20261212/REVIEW2-BRIEF.md
$ git log --oneline -5
023a237 docs(perf): w3-catalog-growth round-2 review
b61b74b fix(sessions): close review findings — dedup fsync fence, edit-during-append, maintenance isolation
1495c95 perf(sessions): stop the session catalog from growing without bound
188968a WIP: journal read reductions and Strigoi evidence reads (operator's uncommitted work)
46d3953 Derive worker wall-clock usage and persist only deadline transitions
```
