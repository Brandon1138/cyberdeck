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
