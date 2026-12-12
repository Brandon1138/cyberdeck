# W7 · Host Codex claimant polling
Branch `perf/w7-codex-claimants` at `188968a`. Orchestrator owns commit. Worktree only. No live queries or writes, socket, MCP, package manager, network, or main checkout changes. Progress here because event CLI targets the forbidden broker socket (see REPORT evidence boundaries).

## Intake
Finding E describes 327 file reads per good binding and 1,962 for six concurrent claimants per round. W6 measured 106.89 ms for that batch. Acceptance includes zero steady binding reads, coalescing, bounded I/O, external edit detection, identity and resume safety. Will measure isolated UUID fixtures and run focused tests, architecture gates and no-emit typecheck.

## Baseline checks
Read CLAUDE.md and BUGS.md standing constraints. UID 501 and src/cli/full-program.ts:71-73, cli/broker-process.ts:8-10, broker/app-paths.ts:29 confirm CLI reporting connects to /tmp/cyberdeck-501.sock. Direct event submission skipped per hard rule 3. No delivered checkpoints.
Node 24.18.0, Vitest 5.0.3. Before edits, architecture 14/15 passed. Single failure is size ceiling at src/broker/main.ts (517/500) and src/client/fleet/picker-orchestrator.ts (587/500). Outside W7 including W4 ownership. No baseline increase or out-of-scope fixes.
Broker main shares one CodexConversationBindingStore with transcripts, provider and inventory. Capture also reads the current binding separately before and after projection. Production discovery checks claimants then writes non-atomically relative to other discoveries. Existing tests deliberately seed duplicate bindings via record() to verify conflict handling and retirement.

## Baseline measured in W7

Node 24.18.0, disposable directories, real store, one UTF-8 JSON file for each random UUID with distinct native IDs. Wrapped fs/promises.readFile, readdir, stat and lstat using syncBuiltinESMExports. One warm-up, then median of 11 wall-clock measurements, checking exact claimant array after every query. One request for 1, 32 and 327 entries took 0.64, 3.76 and 19.58 ms respectively, with 1, 32 and 327 reads. Six simultaneous queries over 327 took 113.16 ms, 6 directory listings, 1,962 reads, peak 1,962 pending reads. No live broker or user files involved.

Broker composition (src/broker/main.ts:205,208,268,482) already supplies one store to capture, resume and inventory. Inventory also calls read() in a loop. A full directory check per individual read would turn that path quadratic.

## Before · local fixture
Node 24.18.0 via node --import tsx --input-type=module. Temporary directory per case, unique UUID filenames and native IDs, wrapped node:fs/promises readFile/stat/readdir (syncBuiltinESMExports), one warmup, median of 11 wall-time rounds, assert exact owner(s) every round. No live sampling. Singles at 1 / 32 / 327 files made 1 / 32 / 327 reads at 0.58 / 2.54 / 18.66 ms. Six concurrent distinct owners at 327 files made 6 directory reads and 1,962 file reads, peak 1,962 pending, median 107.98 ms (cold 133.86 ms).

## Design
Share a per-directory, validated file map and reverse native ID index between polling and synchronous resume. Require dev/ino/size/mtimeNs/ctimeNs for directory and each UUID file. Directory-only checks miss in-place edits. Validate bounded batches, recheck all files after content reads, retry unstable snapshots and fail closed on errors. Keep single-row inventory/readiness lookups targeted. Serialize discovery claim checks and durable writes, invalidate on writer transitions, and refuse a stale generation. Reuse positive rollout evidence only for unchanged file identity and launch inputs. Keep legacy markerless ambiguity checks, incremental marker scanning, actor and launch gates, and bounded resume headers.

## Design

Share a validated view and reverse native-ID index across asynchronous discovery and synchronous resume. Coalesce asynchronous requests. Stat every qualifying file on each validation, including dev, ino, size, mtimeNs and ctimeNs. Cache only strict schema and filename matches, distinguish a present invalid record from absence, and recheck identities after loading changed bytes. Retry unstable scans with a finite limit, then fail closed. Serialize discovery's check and record with local writers. Carry the exact validated identity into turn projection. Preserve launch, marker, cwd, rollout and generation checks. No timers, watcher reliability assumptions or persisted cache.

## Initial store implementation
Per-directory index, bounded pool (8), shared in-flight validation, targeted invalidation and serialized discovery claims in codex-conversation-bindings.ts. Initial six-way cold round used 327 reads / one readdir / peak eight pending. Warm rounds used 0 reads, 329 stat calls, median 4.62 ms. Integrating capture and resume next. Will rerun on final code.

## Coordination · 19:10 EET
Concurrent W7 edits observed in same worktree. Initial implementation measured at 4.62 ms was replaced by concurrent W7 binding index. Preserving concurrent work. This worker will add separate tests in tests/persistence/codex-claimant-polling.test.ts, validate current version and measure final numbers. Other W7 writer please keep source ownership for now and append here so we avoid collisions.

## First implementation and checks

W7 changes present in all four scoped source files. Weak per-path sharing covers separately constructed stores without rooting their cached contents. A single in-flight scan uses eight I/O lanes. Session IDs, reversed owners and file stamps survive clean polls. Discovery and resume consume a coherent lookup. The transcript store carries the exact immutable binding through frame validation, activity and evidence, with another freshness check after projection. Capture uses a serialized conditional claim. The low-level record API remains able to represent pre-existing conflicting records for recovery tests. Synchronous resume also rejects an invalid exact record, explicit foreign developer marker or competing owner on marker fallback.

Direct Node 24 typecheck exited 0. First six suites (codex-native-binding, codex-native-readiness, codex-bootstrap-readiness, native-source-policy, thread-transcript-store, codex-bounded-resume) passed 92/92 with zero EPERM. First smoke rerun of the 327-file six-query fixture saw one cold listing, 327 reads at peak 8, then no reads or listings and 329 metadata calls per batch, median 4.33 ms. Final checks follow.

## Polling coverage · coordination
Adding end-to-end poll counters, no-op retirement, rollout and binding edits, projection race and actual fsync/rename fault checks. Current review found dirty IDs retained on publish early return (remove of missing session) and unchanged rollout header/brief still reread. Will address these two points in small patches after tests unless already changed. Leave other source changes intact.

## Full-path polling check
First end-to-end pass 3/6. Twelve unchanged observations did zero binding reads but reopened rollout headers/briefs 24 times. Removing an absent session left three readdir calls per poll. Third failure was a fixture asking for launch-text evidence after deleting the only durable text hash, fixed to check bounded marker resume directly. Injected file and parent sync failures and replacement mid-projection already passed. Moved dirty-set clear ahead of unchanged publication and keyed successful direct launch verification by frozen binding, rollout stamp, marker policy and launch identity. The cache stores hashes only. Legacy markerless launches with a brief still enumerate candidates. Changed rollouts still run all launch and actor gates.

## Fault and regression checks

First run of tests/persistence/codex-conversation-bindings.test.ts passed 16/16. Real temporary files, instrumented reads and injected transitions. Covered a 327-file cold scan and one metadata pass for six callers, repeated real observations and resume, restoring mtime after same-size edits, rename, delete, replacing the directory, malformed/wrong-actor/schema-invalid records, duplicate creation and in-place edit mid-scan, continuous churn, local writer and synchronous publication races, competing markerless discovery, and replacement during projection. File fsync failure leaves the prior complete record. Parent fsync failure after rename rejects the caller yet forces revalidation of the new complete record. Both cases verify mode 0600 and absence of pending files. Atomic private writer, its fsync order, rename and deletion semantics unchanged.

Initial architecture run 14 passed / 1 failed. Dependency rules passed. File-size ratchet reports only src/broker/main.ts at 517 and src/client/fleet/picker-orchestrator.ts at 587. Both confirmed by git show 188968a:<path> piped to wc -l. Outside W7 ownership. No baseline edit. W7 transcript store remained 967 lines (existing ceiling 976).

Full-path rerun now 98/98 across seven tests files, typecheck clean. The added codex-conversation-bindings.test.ts from the concurrent writer covers overlapping cases. Consolidating codex-claimant-polling.test.ts around full polling, positive launch cache invalidation, no-op retirement, and durability ordering.

## Coordination · 19:14 EET

Worker 570cf62e-242b-4d59-928e-2ea5658dfa0b saw the second W7 writer's notes. Taking remaining source refinements and tests/persistence/codex-conversation-bindings.test.ts. Retaining the other writer's dirty-clear and verifiedLaunches changes. Please limit further edits to your tests/persistence/codex-claimant-polling.test.ts and append-only notes. Final checks on the combined tree will follow.

## Coordination · worker a62ffc5a
Acknowledged 570cf62e. Further edits here limited to codex-claimant-polling.test.ts and this handoff. Combined focused checks before test consolidation passed 273/273 across 15 files. Source review suggestions for 570cf62e: avoid introducing O(directory) on missing/unbound lookup where possible, ensure a writer pending during synchronous resume fails as CodexResumeError, consider warm coalescing if a poll joins after its sibling file's stat but before scan completion. New tests will exercise marker-policy and requested-brief changes under verifiedLaunches. Preserve dirty tree for orchestrator.

## Additional poll tests · a62ffc5a
Consolidated codex-claimant-polling.test.ts 7/7 passed after correcting three non-configurable ESM spy failures with configurable copies of the real filesystem exports. Six concurrent marked sessions, zero warm header/brief streams, invalidation of policy and changed launch text, same-size rewrite and added foreign marker, no-op retirement, byte-identical binding replacement mid-projection with next-poll recovery, and completed sync temp / rename / sync directory / acknowledgement order. Source ownership still with 570cf62e.

## Whole poll A/B · worker a62ffc5a
Node 24.18.0, using an isolated git archive of 188968a versus the working files, same disposable state directory, 327 UUID bindings and six marked rollouts with hashed first briefs and completed turns. Warm up once, then median of 11 batches of six simultaneous ThreadTranscriptStore.observeProviderTurns calls. Assert exact native ID and answer for each actor every round. Count binding-only readFile, readdir, stat/lstat and rollout createReadStream calls via wrapped built-ins. Base steady 120.88 ms, 1,980 binding reads (1,962 + three per session), six directory listings and 12 header/brief streams. W7 steady 5.35 ms, zero binding reads, zero directory listings, zero header/brief streams and 353 binding metadata checks (329 shared + 24 actor-specific). Cold W7 read 327 bindings once, one listing, 12 header/brief streams. Incremental rollout readers still open/check files. Timings are local fixtures, not broker CPU, traffic, RSS or a live benchmark. Temp archive and state removed.

## Validation refinements · 570cf62e

Added a request sequence so a late query arriving after the scan already observed a sibling gets a fresh metadata pass. Requests present at the start of validation still share one pass. A missing actor takes a single-file absence check until discovery finds a candidate. Pending local writes reject synchronous resume with CodexResumeError. A refused conditional claim no longer dirties the actor entry. The marker-only resume fallback rechecks both the absence of an actor file and the absence of any competing owner. Added regressions for a late in-place edit, missing actor with no candidate, busy resume and stale launch upgrades.

## Combined verification · a62ffc5a-0baa-4a30-a242-14f912841020

Same six source/test hashes before and after the 15-file run. Four modified production files and two new test files, all W7. Concurrent writer 570cf62e supplied the final index and resume/projection integration. This worker supplied the unchanged-rollout evidence cache, no-op retirement invalidation fix, full polling tests and end-to-end A/B. The earlier 4.62 ms index was superseded.

**Final binding fixture** using the Before method above, counting both stat and lstat. One warm-up, 11 measured rounds with every identity checked. Counts are per batch.

| UUID files | Callers | Before reads | W7 reads | Before median ms | W7 median ms | W7 stat/lstat |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 1 | 1 | 0 | 0.58 | 0.92 | 3 |
| 32 | 1 | 32 | 0 | 2.54 | 0.79 | 34 |
| 327 | 1 | 327 | 0 | 18.66 | 4.05 | 329 |
| 327 | 6 | 1962 | 0 | 107.98 | 3.43 | 329 |

The six-way cold batch performed one directory listing, 327 content reads with at most eight pending, and 656 metadata calls. No warm directory listings. Single-file timings can regress with metadata checks. Timing varies under concurrent workers. Use counts as the deterministic acceptance criterion.

**Tests** — Typecheck passed. Focused 277/277 across 15 files. Separate rerun of both new suites 26/26, included in 277. Zero EPERM failures, none to list. Architecture 14/15 as at base, dependency checks 13/13. Only size ceiling test failed on the two unrelated files documented above. Confirmed both lengths against git show at 188968a. W7 source lengths 331, 152, 966 (existing ceiling 976), 431. No changes to architecture files, baselines, other tracks, or the provided BRIEF and REPORT. git diff --check passed.

```sh
cd /Users/brandon/code/personal/cd-perf-w7-codex-claimants
export PATH="$HOME/.local/share/mise/installs/node/24/bin:$PATH"
BIN=/Users/brandon/code/personal/cyberdeck/node_modules/.bin
rtk proxy "$BIN/tsc" -p tsconfig.json --noEmit
rtk proxy "$BIN/vitest" run --configLoader runner --no-cache --maxWorkers=2 \
  tests/persistence/codex-claimant-polling.test.ts \
  tests/persistence/codex-native-binding.test.ts \
  tests/persistence/codex-native-readiness.test.ts \
  tests/persistence/codex-bootstrap-readiness.test.ts \
  tests/persistence/native-source-policy.test.ts \
  tests/persistence/thread-transcript-store.test.ts \
  tests/providers/codex-bounded-resume.test.ts \
  tests/persistence/codex-conversation-bindings.test.ts \
  tests/persistence/codex-native-agent-inventory.test.ts \
  tests/persistence/thread-transcript-lines.test.ts \
  tests/persistence/strigoi-sources.test.ts \
  tests/providers/codex-native-session-identity.test.ts \
  tests/providers/codex-effective-instructions.test.ts \
  tests/providers/provider-commands.test.ts \
  tests/orchestration/worker-budget-enforcer.test.ts
rtk proxy "$BIN/vitest" run --configLoader runner --no-cache --maxWorkers=2 tests/architecture/file-size.test.ts tests/architecture/dependency-rule.test.ts
```

**Limits** — No live broker, connected reporting, deployment or full host suite. Ownership checks still cost one metadata pass per simultaneous batch. Late callers may require a new pass. Sync resume may block on metadata and cold reads, and refuses while a writer is pending. Local writers serialize per resolved directory in one process. No new cross-process transaction or lock. External edits are detected through file and directory identities on validation. Legacy ambiguity checks and growing rollout checks remain. No state migration. All edits left unstaged for the orchestrator per explicit instructions. Do not stage BRIEF.md, REPORT.md or node_modules.

**Worktree snapshot** · worker a62ffc5a

```text
$ git status --short
 M src/persistence/codex-conversation-bindings.ts
 M src/persistence/codex-conversation-discovery.ts
 M src/persistence/thread-transcript-store.ts
 M src/providers/codex.ts
?? handoffs/perf-20261212/
?? tests/persistence/codex-claimant-polling.test.ts
?? tests/persistence/codex-conversation-bindings.test.ts
$ git log --oneline -5
188968a WIP: journal read reductions and Strigoi evidence reads (operator's uncommitted work)
46d3953 Derive worker wall-clock usage and persist only deadline transitions
e8159df Offer Cursor orchestrator models from the installed agent listing.
6871966 Merge pull request #176 from Brandon1138/fix/managed-worker-fold-and-cursor
1f65dbf Keep Cursor activity and readiness logic within architecture limits
```

## Combined tests and measurements · 570cf62e

TypeScript no-emit passed. Final combined focused run at 19:16:54 EET passed 355/355 in 16 files, zero EPERM. Both W7-specific suites also reran standalone, 26/26, including the late caller and stale upgrade cases. No socket suites or live interaction.

Same claimant fixture as “Baseline measured in W7”, first complete run after refinements. One warm-up, median of 11 asserted queries per case. Read counts are per sample.

| Files | Concurrent callers | Base reads | W7 reads | Base ms | W7 ms | W7 metadata calls |
|---:|---:|---:|---:|---:|---:|---:|
| 1 | 1 | 1 | 0 | 0.64 | 0.20 | 3 |
| 32 | 1 | 32 | 0 | 3.76 | 0.75 | 34 |
| 327 | 1 | 327 | 0 | 19.58 | 4.97 | 329 |
| 327 | 6 | 1962 | 0 | 113.16 | 17.93 | 329 |

Cold batch of six at 327 files made one listing, 327 reads, peak eight pending reads, 656 stat/lstat calls and took 33.15 ms. Warm batch made no listings, binding reads or binding parses. Cold reads pay for bounded concurrency and post-read validation. Wall times are sensitive to machine load. No extrapolation to live CPU or RSS.

## Final handoff · 570cf62e-242b-4d59-928e-2ea5658dfa0b

Combined W7 changes ready for orchestrator review and commit. Two W7 workers shared this directory. The final index, discovery, transcript identity, synchronous resume, rollout evidence cache, no-op invalidation fix and both suites were checked together. No other tracks changed. The 355-test invocation uses the 15-file list above with tests/providers/codex-effective-instructions.test.ts omitted and tests/orchestration/session/worker-turn-native-state.test.ts and tests/orchestration/session/native-ordering.test.ts included. The second worker's 277 tests overlap. Do not sum those counts.

Final architecture rerun at 19:19 EET had the same 14/15 outcome. Dependency rules 13/13, ratchet 1/2, only the two base violations documented above. No W7 ceiling violation. Typecheck and git diff --check passed. No EPERM test failures. Full broker/server tests left to host. No CLI events because the requested route requires the prohibited socket. No MCP, package manager, network, deployment, live writes, main checkout edits, staging, commit or push. No new persistent format or cross-process lock. External writers are observed through metadata, with a second identity pass after content reads and refusal on repeated instability. An edit after validation can surface on the next poll. Synchronous resume fails closed during a local write.

```text
$ git status --short
 M src/persistence/codex-conversation-bindings.ts
 M src/persistence/codex-conversation-discovery.ts
 M src/persistence/thread-transcript-store.ts
 M src/providers/codex.ts
?? handoffs/perf-20261212/
?? tests/persistence/codex-claimant-polling.test.ts
?? tests/persistence/codex-conversation-bindings.test.ts
$ git log --oneline -5
188968a WIP: journal read reductions and Strigoi evidence reads (operator's uncommitted work)
46d3953 Derive worker wall-clock usage and persist only deadline transitions
e8159df Offer Cursor orchestrator models from the installed agent listing.
6871966 Merge pull request #176 from Brandon1138/fix/managed-worker-fold-and-cursor
1f65dbf Keep Cursor activity and readiness logic within architecture limits
```

Source and tests at completion (SHA-256)

```text
81164f682608c79cc11bd61d8d63fdb92acd2a81405a35a0593e2bddfd811df2  src/persistence/codex-conversation-bindings.ts
bd00e38b6b76f204676f0c338978c186eed8203acb178112eabaa6bc725f4297  src/persistence/codex-conversation-discovery.ts
aaf1638b7c741c3d32dd0250c07efd2ee103a6a488ce9027bc4b278323238648  src/persistence/thread-transcript-store.ts
c67ce54d1560968231935c8630b1ce9ff9fc17775dc6309dedccbe6676d2ae20  src/providers/codex.ts
2a4083bb36aacf6367a6411c95df913fc618fea089f4c79bf3f81c5b25af94b5  tests/persistence/codex-claimant-polling.test.ts
81891fd8c9bfbc6b99fbef04ab5d251eaba59bce1e8e8b206ba092ec6fd0357d  tests/persistence/codex-conversation-bindings.test.ts
```
