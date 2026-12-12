# W1 · Journal reads

Started on `perf/w1-journal-reads` at `188968ac14a46e78457d92a3b885bcea58b429a0`. Initial status only untracked handoff directory. Read brief, CLAUDE.md and BUGS.md standing constraints. No changes to live state, main checkout, package setup, checkpoints, retention or coordination archives planned.

## Investigation

Wave profile attributes repeated full projection and deep copies to coordination evidence on thread events. Need to distinguish cached read cost, own append replay, and full replay after external changes. Measurements below will use disposable local fixtures. Scope includes minimal broker wiring for live relevance. Reporting must respect the brief's ban on the live socket.

## Baseline and decisions

- Source confirms legacy invalidation, whole-journal strings, repeated clones and thread-event fallback to a distinct WorkerCoordinationStore. The coordination store does **not** append through ValidatedJournal. Optimizing that class alone would leave the hot event path unchanged.
- Use incremental stream projectors and narrow readSelected snapshots. No shared Maps, Sets or escaping record references. Ordinary lists still require all returned rows. Keep legacy function/bytes/lines projectors and W3's catalog untouched.
- The existing race injects a same-length overwrite inside writeFile. Pre/post stats plus checking only the appended range miss it. Cache a streaming SHA-256 context on complete initial replay, extend expected bytes only across version-matched own writes with exact growth, and verify disk bytes once on the next read before folding the suffix. This avoids reparsing history while preserving prefix integrity. Dirty reads still cost O(file bytes) for hashing. Unchanged reads retain metadata checks. Coordination events bypass that path through live ownership.
- Node 24.18.0, direct Vitest with --configLoader native --no-cache to avoid shared dependency writes. **Before edits** architecture run 14 passed, 1 failed. File-size reported broker/main.ts 517/500 and client/fleet/picker-orchestrator.ts 587/500 (W4). No baseline change permitted.
- CLI worker.event.submit uses withClient on /tmp/cyberdeck-501.sock (UID 501). Brief forbids that connection and MCP. No broker progress event sent.

Disposable Node 24.18.0 single-process baseline from git archive 188968a. Median wall ms including fsync for writes. 20 setNvimLayout + read over 20,000 preference rows **32.652**. 10 put + get over 48,000 snapshots of one instruction (64,944,000 bytes) **157.571**. StrigoiSources.event with active resident, nonmatching session, stub repository/archive and actual coordination store/service. 101 warm calls at 16 KiB / 32 MiB **1.505 / 1.654**. 7 empty fsynced transactions each followed by an event at those sizes **11.681 / 396.577**. Fixtures use unique empty 1 KiB transactions. Synthetic timings include concurrent host load.

## First implementation checks

Streaming JournalFold and verified write candidates in place. Live service maintains session-to-subject IDs on recovery and only after successful store append. Relevance uses the canonical subject's current stored controller or immutable creator, including expired leases, without deriving a new controller identity. Full capture filters subjects and ordered events inside the disk projection, then joins via a map. Startup and deletion continue consulting disk. Minimal additional files include broker/worker-coordination.ts for the live index, broker/main.ts for attachment, and persistence/strigoi-evidence-runtime.ts for the durable deletion guard. Grouped imports and constructor arguments in oversized broker files to respect ceilings. Worker coordination store changes restricted to evidence reads.

Initial targeted tests passed 20/20 (unchanged validated journal, coordination checkpoint, new relevance cases including 0/32 MiB fixtures, transfers, failed writes, deletion and audit-only capture). Source archive passed 17/17 including 1,024 captures with byte verification and 1,024 chain parses, arbitrary prefix/rehashed prefix races and ambiguous fsync/close. No socket failures. Replaced the old source archive readFile counter with streamed byte and actual link parse counts. Source revision checks and pin queries select only booleans or session sets. Typecheck passed at this stage.

## Store conversions

- Converted instructions, Fleet preferences, resident records and ordinary bindings to streaming folds. Instruction indexes maintain original/effective target membership, unsettled state and first-seen order. Preferences select the requested field. Binding lookups select by key or session, clone a list only when requested, and share validation with Strigoi collision checks. Existing collision, revocation and legacy-resident behavior remains covered by orchestrator-store tests.
- Two supporting edits outside the initial list, both in persistence. Converted only the binding projection in binding-authority.ts to avoid two separate parsers. Queue and identity derivation untouched. Extracted a string-or-stream writer in atomic-private-file.ts so rare resident tail repairs can reuse existing private temp, fsync, rename, directory fsync and cleanup. Quarantine still stores exact base64 bytes. Repair aborts on detected changes. Independent writers can still race the final check and rename. No work on W2–W6 files.
- Typecheck clean. Seven store/relevance files 101/101 passed. Separate new fold suite 10/10 passed. Includes 36 records with exactly 36 line visits despite intervening reads, replacement, same-inode edits before and during writeFile, intervening growth, shrink, deletion, timestamp drift, torn boundary, failed fold, failed sync/close, changed repair input. No EPERM.
- First post-change medians (same fixture order and counts as baseline) preference write + read **20.230 ms**, instruction put + get **91.567 ms**, warm event **0.012 / 0.011 ms**, coordination write + event **32.328 / 27.797 ms**. Small-journal write + event was slower in this sample. Isolating event time from variable fsync cost below.

## Additional proof and review

- A publication race exists between coordination fsync and completion of the broker's activity sink. Relevance waits only for an in-flight write touching a requested session and then checks published subjects. It never waits on the service's exclusive queue. Added post-fsync delay and withInstructionAuthority reentry test. Together with mailbox ordering, binding reset/rebind and preference selection tests, this focused run passed 9/9.
- Disposable 128 MiB V8 heap probe wrote 512 one-MiB newline records for one instruction. 536,870,912 bytes exceeds Node 24's 536,870,888 string limit. Cold get matched, own put + get observed completion, unsettled list empty.
- Two runs per checkout, order base / W1 / W1 / base, same fixtures as above. Measured event only after each of 11 fsynced transactions, excluding the write. Median ranges in ms. At 16 KiB base 4.549–9.986 vs W1 0.041–0.065. At 32 MiB base 256.015–257.341 vs W1 0.084–0.129. Preference write/read base 40.796–43.226 vs W1 12.845–15.696. Instruction put/get base 120.150–133.907 vs W1 73.811–80.423. The structural check (zero evidence reads) is more reliable than sub-ms timings. Measurements precede the in-flight write guard and narrower archive pin filter.
- Initial broader run passed 232/233, packet pagination hit the 10s default. Solo retry passed 3/5 with both 130-artifact tests timing out and one teardown ENOTEMPTY. Same unmodified packet suite with 60s timeout passed 5/5. No socket failures. W1 architecture rerun passed 14/15. Only inherited W4 picker size still fails on W1 alone. W4's parallel worktree already has a 475-line extraction, so avoid conflicting edits.

## Commit blocker

Attempted explicit W1-only git add on perf/w1-journal-reads. Git refused before staging.

```
fatal: Unable to create '/Users/brandon/code/personal/cyberdeck/.git/worktrees/cd-perf-w1-journal-reads/index.lock': Operation not permitted
```

Per hard rule 9, left the tree dirty. No lock removal, alternate index, commit or push. Include all three new tests and this handoff when staging on the host. Exclude BRIEF.md and node_modules.

## Final-source verification

- Node 24.18.0. Direct tsc -p tsconfig.json --noEmit exited 0. git diff --check clean. Original validated-journal.test.ts, W3 session-store.ts, W4 Fleet source and architecture baselines untouched in this worktree.
- Full-store microbenchmark on final code. Same active fixture with real composeStrigoiEvidence, resident store, empty archive, unrelated turn events and initialized service. Excludes initial replay, excludes transaction fsync, uses 25 warm events and 11 post-write events per size. Median milliseconds, base 188968a versus W1.

| Event | 16 KiB base | 16 KiB W1 | 32 MiB base | 32 MiB W1 |
| --- | ---: | ---: | ---: | ---: |
| Warm | 18.854 | 2.477 | 23.786 | 2.155 |
| After coordination append | 20.611 | 2.792 | 334.013 | 3.010 |

- Combined architecture check in a disposable copy passed 15/15. Used W1 src with W4's parallel worktree snapshot of src/client/fleet and the two fleet-projection.ts files at 18:47 local. The picker measured 475 lines, broker main 500, worker coordination 2,806/2,807. Sorted TypeScript source SHA-256 manifest digest `5e756745ca4fad2b52d1aa0a314818b4dba1ff7e7da875456529925c32db2b74`. This is a snapshot check only. No W4 file merged into W1.
- Temporary 19-file source and test patch (excludes handoff, brief and dependencies) at `/private/tmp/w1-journal-reads.sEzjbA60/w1-source.patch`, SHA-256 `7ee16d92f3e39ab6efc16a5fb9227d29ddf554d4b11de5570c8a89d06616ffb9`. Forward git apply --check --whitespace=error against disposable 188968a and reverse check against W1 both passed. Worktree is the persistent copy.

Final combined W1 targeted run **237 passed, 0 failed across 24 files** (165.59 s). Includes unchanged external-edit suite, JSONL fold and store selections, source journal and evidence, resident CAS, coordination large journal, checkpoint, broker service and W3 session-store compatibility. Socket EPERM failures in these runs **none**. Full host suite and live broker measurements deferred to operator per brief. Final standalone architecture rerun **14 passed, 1 failed**, dependency rules green, only W4 picker 587/500 on base. Combined snapshot result above.

```sh
cd /Users/brandon/code/personal/cd-perf-w1-journal-reads
export PATH="/Users/brandon/.local/share/mise/installs/node/24.18.0/bin:$PATH"
/Users/brandon/code/personal/cyberdeck/node_modules/.bin/tsc -p tsconfig.json --noEmit
/Users/brandon/code/personal/cyberdeck/node_modules/.bin/vitest run --configLoader native --no-cache --testTimeout=60000 --maxWorkers=2 tests/persistence/{validated-journal,validated-journal-fold,journal-store-selections,worker-coordination-*,session-store,strigoi-*,instruction-store,instruction-target-index,fleet-preference-store,orchestrator-store}.test.ts tests/broker/{worker-coordination,worker-budget-coordination,observed-worker-coordination,worker-event-channel}.test.ts
/Users/brandon/code/personal/cyberdeck/node_modules/.bin/vitest run --configLoader native --no-cache tests/architecture/file-size.test.ts tests/architecture/dependency-rule.test.ts
```

## Remaining limits

- Verified own appends save historical parsing and clone work. First read after a batch still hashes the entire raw file, so bytes read per dirty batch scale with file size. Unchanged reads retain descriptor and path checks. Individual records, torn tails and the frozen v1 sources.json must still fit in memory.
- Live ownership reflects broker-published state. Independent edits to coordination data are revalidated on durable reads, including startup, full capture and deletion. Event relevance does not poll for out-of-process ownership changes. Real capture still pays for evidence safety, source publication and fsync. No production CPU, disk, recovery or lease claims.
- Integration requires host-side staging due to index.lock EPERM and the W4 picker extraction for standalone size compliance. All 19 code/test paths remain local. No push.

## Final git evidence

```text
$ git status --short
 M src/broker/main.ts
 M src/broker/worker-coordination.ts
 M src/persistence/atomic-private-file.ts
 M src/persistence/binding-authority.ts
 M src/persistence/complete-jsonl-lines.ts
 M src/persistence/fleet-preference-store.ts
 M src/persistence/instruction-store.ts
 M src/persistence/orchestrator-store.ts
 M src/persistence/strigoi-evidence-runtime.ts
 M src/persistence/strigoi-source-archive.ts
 M src/persistence/strigoi-source-journal.ts
 M src/persistence/strigoi-sources.ts
 M src/persistence/strigoi-store.ts
 M src/persistence/validated-journal.ts
 M src/persistence/worker-coordination-store.ts
 M tests/persistence/strigoi-source-journal.test.ts
?? handoffs/perf-20261212/
?? tests/persistence/journal-store-selections.test.ts
?? tests/persistence/strigoi-sources-relevance.test.ts
?? tests/persistence/validated-journal-fold.test.ts

$ git log --oneline -5
188968a WIP: journal read reductions and Strigoi evidence reads (operator's uncommitted work)
46d3953 Derive worker wall-clock usage and persist only deadline transitions
e8159df Offer Cursor orchestrator models from the installed agent listing.
6871966 Merge pull request #176 from Brandon1138/fix/managed-worker-fold-and-cursor
1f65dbf Keep Cursor activity and readiness logic within architecture limits
```

## Fix round 1

Started on `perf/w1-journal-reads` at `21d76534d239bfe74273cdf4b83d579dd15aec4c`. Read both briefs, review, prior handoff, CLAUDE.md and standing constraints in BUGS.md. Baseline direct Node 24.18.0 typecheck passed. Preserving pre-existing untracked briefs, review and tests/review-scratch/ (reviewer's reproductions). Leave changes unstaged for orchestrator. Progress recorded here because CLI event submission uses the live broker socket forbidden by BRIEF.md. No MCP calls.

Three reviewer probes to reproduce before production edits. Require immediate capture after ambiguous publication, a revision conflict on reentrant refresh during quarantine, and preservation of the competing commit during temporary file sync.

**Regression run before any production edits**. Four cases failed as expected on 21d7653. Both captures had empty archives despite durable ownership. Both competing mutations incorrectly resolved with revision 2.

1. **Major | ambiguous coordination publication.** `captures a waiting turn after coordination close rejects a synced registration` and `captures a later turn after coordination close rejects a synced registration` each exercise a real append, fsync and close followed by EIO. The settled promise marks live evidence uncertain before releasing readers. Affected waiters and future lookups use the existing validated disk selector until service recovery. Registration still rejects, and no rejected mutation enters the service map. Separate unwritten failure test keeps the successful shared-session and transfer tests on the live path. Relevance suite **9/9 passed**, including both regression cases and zero coordination reads in healthy 0/32 MiB fixtures. After failure, durable reads cost more for the remaining lifetime of that service.

2. **Major | stale CAS during quarantine.** `rechecks the resident revision when a reentrant read refreshes the tail during quarantine`. Selection binds the torn bytes to the validated file version and committed byte boundary. Prefix streaming uses those values regardless of a later cache refresh. On a detected change, restart the full mutation check under binding authority (three attempts maximum). With this change alone, the reentry test and ten fold cases passed and only the temp-sync test still failed. Revision conflict preserved both the competing committed row and its new unquarantined suffix. Warm and reopened reads agree.
3. **Minor | repair installation window.** `preserves a resident commit synced during repair temp sync`. Added an optional check after temp fsync and close immediately before atomic rename. Revalidation uses the original version. Mismatch discards the pending file, and CAS rechecks the revision. Both cases verify original quarantine bytes, exact file contents, and no pending file. Fold, resident store and repair suites **23/23 passed**. Corrected the broad claim above. Last stat and rename are separate operations. Preventing an independent writer from changing the source in that gap requires shared exclusion or atomic conditional replacement. Host-owned, cooperating writers still use binding authority.

**Follow-up inspection**. Both `rechecks the selected revision at append open (torn tail: true/false)` cases initially resolved a stale CAS after a second valid row was synced while opening our append descriptor. Also, structuredClone removed the initial repair token freeze. All three checks failed before the follow-up change. A separate frozen snapshot now travels alongside the cloned selection. Reentrant refresh cannot substitute its token. Successful repair restarts validation on the new inode. Resident append checks opened descriptor, byte boundary and current path against the selected snapshot. Any mismatch before write retries the mutation. No retry on ambiguous I/O. External writers can still race the final stat and write system calls. Both journal suites plus both resident suites **32/32 passed**. Direct typecheck exited 0.

Performance check on disposable fixtures, Node 24.18.0, same two benchmark programs as W1. Fresh 188968a versus repaired W1 medians in ms. Full-store event after fsync (11 events, excluding write) at 16 KiB **10.021 vs 2.571**, at 32 MiB **291.705 vs 2.353**. Warm events (25) **9.402 vs 2.046** and **4.296 vs 2.121**. Preferences (20 writes with reads, 20,000 rows) **36.128 vs 10.520**. Instructions (10 puts with gets, 64,944,000 bytes) **152.386 vs 69.270**. Performance wins survive these fixes. Fixture timings include host load.

**Source journal review**. Three additional deterministic regressions reproduced before source archive changes, **3 failed**, then **3 passed**. No change to archive format, ownership, retention or coordination checkpoints.

- `detects an initialized empty journal disappearing at open` previously returned an empty list. Require a present file in the actual validated snapshot. An initialized missing body now reports STRIGOI_MISSING_PIN_INDEX.
- `does not append a stale source link after a competing link lands during open` previously appended an invalid link behind the competing valid row. Guard append with the snapshot associated with the selected chain head. Interference now rejects before writing and both valid links remain readable.
- `refuses to publish a source head if the journal changes during head sync` previously acknowledged a lost event. Bind the head to the checked journal snapshot, then recheck it after temporary head sync and close. A mismatch rejects and leaves the prior head readable. Only count and sha256 go to disk. The same final stat/rename limitation applies here. Initial creation also checks for an intervening journal before replacing the absent body.

**Restoration compatibility**. First broad run **246 passed, 1 failed across 25 files**. `isolates journal-missing archive state introduced after startup and recaptures after explicit repair` exposed a permission repair that changes ctime on append open. Reproduced separately with `revalidates a restored source journal after append open repairs its permissions` using mode 0644. The source journal now retries a pre-write mismatch once after fully revalidating the same chain count and digest. A changed chain still rejects without writing. Restored file returns to mode 0600. Both restore cases and the three source probes **5/5 passed**. Typecheck passed again.

### Final verification

- Self-review from 20:02 to 20:10 EET covered publication ordering, resident CAS, source-body selection, source appends and head installation. Ran the final nine race tests against a disposable 21d7653 source tree with only test changes applied, then against this worktree. **9 failed on original, 9 passed on final**. Permission restoration and pre-I/O rejection have separate coverage.
- Final direct `tsc -p tsconfig.json --noEmit` exited 0 on Node 24.18.0. Standalone architecture **14 passed, 1 failed**. Dependency rules pass. Only inherited failure is `src/client/fleet/picker-orchestrator.ts: 587 lines exceeds 500` in W4 scope. W1 worker-coordination.ts remains 2,806/2,807. Every other changed file is below 500 lines. No baseline edits.
- Both architecture suites **15/15 passed** in a disposable copy using final W1 source plus the committed W4 Fleet files from `b77b9fad2c2ed3113beaf4b102b72e9550a67578` (picker 475 lines). Sorted TypeScript source SHA-256 manifest digest `21bd595b77374f8538b07fb294675d5fe89cfe1d00833960845f9756a35f37d2`. No W4 changes in this worktree.
- Repeated the same benchmarks after the source archive changes. **Final 32 MiB post-append event median 1.823 ms vs 293.680 ms on 188968a**. 16 KiB post-append 2.627 vs 9.773 ms. Warm 16 KiB 2.406 vs 11.375 ms and 32 MiB 1.976 vs 9.879 ms. Preferences 14.038 vs 36.880 ms. Instructions 74.312 vs 126.881 ms. Measurements use disposable fixtures only. Healthy ownership stays in memory. Dirty incremental reads still hash all bytes.
- Temporary code/test patch at `/private/tmp/w1-repair.Ai9MdKGe/fix-round-1.patch`, SHA-256 `b2f54e944460d75858731a5e4553135b18d401e0f06dde792d6f6c2be2466151`. Forward apply check against 21d7653 and reverse check in W1 passed with whitespace errors disallowed. Includes the new `tests/persistence/strigoi-tail-repair.test.ts`. Worktree also includes this handoff. Leave reviewer scratch fixtures and untracked briefs/review out of the host commit. Scratch probes assert pre-fix behavior.
- Final targeted run **248 passed, 0 failed across 25 files** (113.45 s), including the unchanged external-edit suite, 1,024 captures with exactly 1,024 parsed links, large coordination journal, ownership, stores, and session compatibility. No socket EPERM failures in the targeted runs. Full host suite and live broker measurements remain outside this worker run. No staging, commit or push.

```sh
cd /Users/brandon/code/personal/cd-perf-w1-journal-reads
export PATH="/Users/brandon/.local/share/mise/installs/node/24.18.0/bin:$PATH"
/Users/brandon/code/personal/cyberdeck/node_modules/.bin/tsc -p tsconfig.json --noEmit
/Users/brandon/code/personal/cyberdeck/node_modules/.bin/vitest run --configLoader native --no-cache --testTimeout=60000 --maxWorkers=2 tests/persistence/{validated-journal,validated-journal-fold,journal-store-selections,worker-coordination-*,session-store,strigoi-*,instruction-store,instruction-target-index,fleet-preference-store,orchestrator-store}.test.ts tests/broker/{worker-coordination,worker-budget-coordination,observed-worker-coordination,worker-event-channel}.test.ts
/Users/brandon/code/personal/cyberdeck/node_modules/.bin/vitest run --configLoader native --no-cache --testTimeout=60000 --maxWorkers=2 tests/architecture/file-size.test.ts tests/architecture/dependency-rule.test.ts
```

### Fix round 1 git evidence

```text
$ git status --short
 M handoffs/perf-20261212/w1-journal-reads.md
 M src/broker/worker-coordination.ts
 M src/persistence/atomic-private-file.ts
 M src/persistence/strigoi-source-archive.ts
 M src/persistence/strigoi-source-journal.ts
 M src/persistence/strigoi-sources.ts
 M src/persistence/strigoi-store.ts
 M src/persistence/validated-journal.ts
 M tests/persistence/strigoi-source-journal.test.ts
 M tests/persistence/strigoi-sources-relevance.test.ts
 M tests/persistence/validated-journal-fold.test.ts
?? handoffs/perf-20261212/BRIEF.md
?? handoffs/perf-20261212/FIX-BRIEF.md
?? handoffs/perf-20261212/REVIEW-BRIEF.md
?? handoffs/perf-20261212/review-w1-journal-reads.md
?? tests/persistence/strigoi-tail-repair.test.ts
?? tests/review-scratch/

$ git log --oneline -5
21d7653 perf(persistence): fold own journal appends and stop per-event coordination replays
188968a WIP: journal read reductions and Strigoi evidence reads (operator's uncommitted work)
46d3953 Derive worker wall-clock usage and persist only deadline transitions
e8159df Offer Cursor orchestrator models from the installed agent listing.
6871966 Merge pull request #176 from Brandon1138/fix/managed-worker-fold-and-cursor
```
