# W6 · Cyberdeck resource audit · 2026-12-12

Read-only review of `188968ac14a46e78457d92a3b885bcea58b429a0` on `perf/w6-perf-audit`. Only this report changes. Rank reflects likely impact with long histories and concurrent workers. **Confirmed** means reachable code or sampled bytes. **Suspected** means impact requires a workload or lifetime measurement. No attribution of live CPU or RSS from source alone.

## Ranked findings

| Rank | Finding | Impact driver | Evidence | Effort |
| ---: | --- | --- | --- | --- |
| 1 | E · Host Codex poll | Six concurrent lookups × 327 bindings, 1,962 reads in 107 ms median | Fixture | M |
| 2 | H · Resident delivery | Unrelated output can trigger three full instruction lists even at rest | Fixture, conditional | M |
| 3 | B · Activity expiry | One row can force full suffix copy, offset rewrite and vacuum | Fixture | L |
| 4 | A · Restart projection | Replays historical sources, reintroduces expired records | Fixture | L |
| 5 | C · Coordination retention | Resident history and 2.12 GB of separate older files | Code + sample | L |
| 6 | D · Worker report channel | Two exhaustive traversals, 180 ms at 10k synthetic events | Fixture | S then M |
| 7 | F · Native inventory | Serial bindings, synchronous SQL, cursor growth | Code, heap risk suspected | M |
| 8 | J · Telemetry budget | Sampled 5,000 admissions, cumulative sync rewrites ~488 MB modeled | Code + sample | M |
| 9 | K · Intervention waits | Global sorts about 10 times/s per opt-in wait | Code, conditional | M |
| 10 | I · Container observations | Full native source and repeated activity scans | Code, conditional | L |
| 11 | G · Execution sweep | Deep copies even host-only history every second | Code + sample | S/M |
| 12 | R · Container retention | Provider homes occupy 805 MiB, recoverable space unknown | Code + sample | M |
| 13 | L · Update fan-out | Local telemetry computes snapshots before send throttle | Code, conditional | M |
| 14 | Q · Semantic turns | Serial ledger replacement and startup hydration | Code + sample | M |
| 15 | P · Broker inputs | Metadata I/O on every admitted input chunk | Code + sample | S/M |
| 16 | M · Terminal retention | Exited handles keep replay, slow clients can queue bytes | Code, pressure suspected | M |
| 17 | N · Scout output | Per-chunk replay copies and queued capture strings | Code, conditional | M |
| 18 | O · MCP and dashboard | Full lists per page, full workflow journals | Code + sample | M |
| 19 | T · Non-clock budgets | Fresh timestamps can cause writes despite unchanged usage | Code, conditional | M |
| 20 | S · Artifact inventory | 5,338 metadata entries, non-job references | Code + sample | M |
| 21 | V · Notification and session keys | Log and dedupe state outlive bounded payloads | Code, heap share unknown | M |
| 22 | W · Broker log | Stack repetition, low current footprint | Code + sample | S |
| 23 | U · App Server jobs | Timed durable leases and dispatch history | Code, low evidence of use | S/M |

**First changes to measure** — Share verified claimant scans (E), avoid global resident flushes on unrelated output (H), and use direct report lookup (D). These work independently of storage migration. For disk and startup, measure activity prefix rewrites and replay together (A/B), then split cold coordination evidence (C). Fixture timings below are observations of base code. No patch, live benchmark or predicted CPU/RSS delta.

## Evidence boundaries

Read `CLAUDE.md` and standing constraints in `BUGS.md`. Keep terminal protocol, peer identity, atomic handoffs and acknowledgement semantics intact. W1 owns journal projection/cache and Strigoi event reads, W2 retirement retries, W3 session catalog, W4 Fleet projection and render, W5 benchmarks. Paths below are relative to `src/` unless stated. All fixes are proposals. Suggested tests below are acceptance criteria for future fixes. Executed tests appear at the end. S = local, M = cross-component, L = protocol or storage migration.

Initial samples at ~18:32–18:35 EET via `wc` (logical bytes, newline counts), `du -sk` (allocated KiB), bounded `head -c` and `tail -c`, aggregate fields only. Active files can move between calls. No catalog content read. Different units and collection times explain differences from the brief. Reporting constraint: `cli/full-program.ts:71-73` uses `withClient` (`cli/broker-process.ts:8-10`), hence `broker/app-paths.ts:29,39` targets the expressly forbidden socket for UID 501. No CLI submission or MCP. Progress recorded here.

## Storage, startup and coordination

### A · Expired activity can return on restart · confirmed mechanism, suspected share of startup · L

- `broker/main.ts:203,226,303`, `persistence/worker-coordination-runtime.ts:35-39`, `broker/worker-coordination.ts:314-319`, `orchestration/activity-coordination-store.ts:19-35,43-82` run `await project(state)` on load, serially emitting all eligible historical audits, reports, transitions and per-member handoffs with fresh `observedAt`. Wall-clock budget observations with matching current declaration are skipped. The same projection runs on each new transaction.
- `persistence/agent-activity-store.ts:24,64-83,110-139` defaults to 30 days / 2 GiB including index. Deduplication uses **retained** source keys. Hits still do a hash, SQL lookup, individual open/read/parse/close and clone (`persistence/activity-journal.ts:38-57`). Eviction forgets keys. A later load can reinsert old evidence, pay fresh fsyncs, and evict more rows. `orchestration/activity-sink.ts:10-13` even forwards hits when enabled. O(all eligible coordination history) per startup after the activity index rebuild.
- Tail 512 KiB held 625 complete rows. 567 had occurred ≥30 days before observation, 567 were observed in 11:34 UTC on Dec 12, 416 were budget observations. Consistent with replay, not proof of duplicate exports or that all old events were previously captured. Journal 114,766,344 B / 140,344 lines, index 28,596 KiB.
- Fix in activity wrapper, store, index and sink above. Persist a recoverable projection watermark tied to verified authority ancestry plus durable gaps/retired keys. Advance only after fsynced capture or explicit durable loss accounting. Repair missing projections after crashes, never refresh expired observations or re-export duplicates. Test restart across prune, partial projection, journal replacement, pins and source-hash conflict. Do not skip solely by occurrence time.

### B · Age expiry can rewrite almost all activity per append · confirmed path, frequency conditional · L

- `persistence/agent-activity-store.ts:44-52,65-80,110-140` serializes writes. Each fresh event checks synchronous index size and oldest timestamp, opens private file, writes, syncs, closes, then inserts. Byte pressure has headroom, age pressure can remove **one row**. `persistence/activity-journal.ts:59-71` copies remaining bytes, syncs temp, then store renames and syncs parent. `persistence/activity-disk-index.ts:82-93` runs `UPDATE activity SET offset=offset-?` and `VACUUM`. O(retained bytes + rows) per expiring prefix, even with ample space. First observed time in sample 2026-11-12 16:57:22Z, near 30-day edge. No measured rewrite count. On each open index is unlinked and rebuilt in one bulk transaction (:18-55), already avoiding per-row commits at startup.
- Fix in these files. Segment by sequence with segment-local offsets, tombstone exact expired prefix durably before reclaiming sealed segments. Respect pins and byte cap, avoid early expiration. Batch queued independent inserts behind one sync and index transaction, resolve only after durability, handle duplicate sources within batch. Test one expiry per append at 140k rows, ENOSPC, torn tails, restart before/after rename and exact dropped counts.

**A/B fixture proof.** Node 24.18.0, disposable directory, source classes via in-memory TypeScript loading. Used `activityCoordinationStore` with a synthetic one-report repository and real `AgentActivityStore`. Seeded 8,192 valid activity frames (6,174,675 B), first with observation 31 days old, remaining rows fresh. Default retention. One append changed inode, dropped exactly one row, retained 8,192 and left 6,173,806 B to copy. 272.7 ms versus 8.4 ms on next non-pruning append (one observation each, not a latency estimate). After close/open and two projection loads, original expired source key returned exactly once at sequence 8,195 with original occurrence time and fresh observation. This reproduces replay after expiry and on-disk write amplification independently of live state.

### C · Coordination history stays on heap and disk · confirmed · L

- `persistence/worker-coordination-store.ts:120-155,178-215,219-233,249-329` syncs per transaction. Load validates all 131,858 lines (334,647,696 B), even re-stringifies receipts/audits for size. `broker/worker-coordination.ts:285-293,314-328,2419-2438` retains all audits, receipts by mutation ID, events by ID (including superseded), checkpoints and handoffs. Queue limit 256 bounds active reports per worker only (:310,1533-1538). Memory scales with durable history, independent of W1. First line alone 3,337,433 B before LF, 2,000 receipts (1,999 budget-observe, ~2.50 MB serialized receipts), 563 subjects, 131 events. Sample illustrates historical weight, not current budget rate. RSS contribution unmeasured.
- Checkpoint threshold starts at 64 MiB (:112). At load, retained fraction ≥75% skips after doubling threshold. Append calls `maybeCheckpoint()` with default zero retained size. At threshold it can therefore run two more full passes under lock, write and sync temp, **then** reject savings <25%. Only successful replacement links previous inode as archive and syncs directory around rename. Hard link initially shares blocks, replacement leaves old file pinned. Intermediate snapshots can shrink, receipts/audits cannot under this policy. No automated expiry located. Separate sampled files under `orchestration/` total 2,120,972,586 logical bytes — backup-20260919 1,228,964,172, baabf921…archive 545,695,609, worker-coordination-audits-archive.jsonl 346,312,805. Only the UUID archive matches current checkpoint naming. No assumption that these are redundant or reclaimable.
- Fix in store + service above. Maintain a conservative lower bound on retained bytes across successful appends, invalidating on external change. Move cold facts to immutable verified segments with rebuildable keyed receipt, audit and event indexes. Preserve every transaction ID, response replay, hash conflicts, ordering and complete audit queries. Publish fsynced manifest by atomic rename and parent sync under lock. Inventory and verify independent recovery copies before any separately approved archival policy. Test duplicate IDs across segments, crash at each publication phase, corruption and same-size replacement. Coordinate with W1 on shared store.

### D · Report submission and attention pages scan global event history · confirmed · M

- `broker/worker-coordination.ts:1481-1538,2589-2593` spreads all events twice on ordinary accepted submissions (rate, then sequence/active checks). `projectEvents` (:1683-1716) copies and sorts candidates beyond cursor before filtering and slicing. O(E + C log C) per page with fixed filter sizes for E distinct events and C beyond cursor, even for one worker. `orchestration/worker-control-service.ts:438-446` scopes subjects first. `orchestration/orchestrator-attention-source.ts:49-91` can pay once plus up to 20 metadata pages of 50 **per held target per capture**, alongside serial ledger reads. `orchestration/worker-intervention-wait.ts:39-46` also uses this projection. 131 events in first sampled transaction alone. Total distinct E and call rates unknown.
- Fix primarily in service and attention source. Maintain worker sequence/rate and active indexes plus ordered current ordinals on replay and post-commit replacement. Seek from cursor, merge scoped streams, share metadata and display scans. Preserve global nextCursor on empty/mixed pages, intervention backlog, replay idempotency, supersession, lease filtering and read-without-ack. Compare every page to current implementation with sparse matches and moved ordinals.

**Two exhaustive traversals before service-level validation. Confirmed by fixture. First change is S.**

- `broker/worker-event-channel.ts:87-128,283-312` serializes submissions. Even `findEvent(eventId)` builds `allEvents()` in pages of 100 before searching. New IDs repeat it for `nextSequence`. For E > 0, two times ceil(E/100) synchronous calls to D's projection before normal submission, each visiting E entries and sorting the suffix. At least quadratic total visits for fixed page size, plus repeated array allocations. Duplicate attempts still pay one traversal. This has no dependency on the separate events.jsonl.
- Node 24 fixture loaded actual service with in-memory synthetic ordered projections across 100 workers. Called actual channel lookup helpers for absent ID plus next sequence, checked both answers, counted `projectEvents` calls, excluded persistence and transport. One warm-up, median of seven pairs. 100 / 1,000 / 5,000 / 10,000 events took 0.09 / 1.89 / 43.98 / 180.28 ms with 2 / 20 / 100 / 200 projections. Scale points only, not inferred live event counts.
- Expose an immutable single-event lookup from service's existing map, and maintain per-worker sequence maximum during `recordEvent` on load/commit. Replace both channel traversals, retaining token checks, collision semantics and authoritative sequence validation. Then optimize D's remaining scans. Attention scheduling comes from `orchestration/orchestrator-attention-control.ts:82-87,451-468` on matching targets/actors and report changes, coalesced per controller.

## Native sources and session work

### E · Each bound host Codex poll can reread all bindings · confirmed · M

- `orchestration/session/worker-turn-engine.ts:55,113-122,186,1435-1473`, `orchestration/session/worker-turn-state.ts:216-236` and `orchestration/session/worker-turn-native-state.ts:224-227` arm 1,500 ms after prior reconciliation plus quiet and admission paths. Native read gated on active unsuppressed non-scout Codex/Claude and capture state. No continuous native polling of terminal history.
- Host Codex path `persistence/thread-transcript-store.ts:919-923,961`, `persistence/codex-conversation-discovery.ts:20-45,68-112` checks metadata, then `claimants` even for a good binding. `persistence/codex-conversation-bindings.ts:22-27,41-58` does readdir and unbounded `Promise.all` of read + JSON + schema per UUID file. Synchronous equivalent on resume (`providers/codex.ts:310`). Extra first-frame and first-brief reads (`persistence/thread-transcript-lines.ts:34-65,77-109`), candidate day scans for unresolved identity. Rollout offset cache (`persistence/jsonl-offset-reader.ts:20-31`) does not avoid claimant work. O(active bound sessions × binding files) per round. 327 immediate entries sampled in threads/codex-conversations, qualification of every entry unknown.
- **Fixture** — actual binding store, unique UUID JSON files under disposable temp, wrapped read counter, one warm-up then median of 11 wall-clock samples. Single claimant request for 1 / 32 / 327 files made 1 / 32 / 327 reads in 0.53 / 2.13 / 19.20 ms. Six concurrent requests against 327 made 1,962 reads, median 106.89 ms for batch. Identity answer checked each time. At six active bound workers and negligible reconcile time this models ~1,308 binding reads/s from timer alone, not measured live throughput.
- Fix in binding store and discovery. Coalesce concurrent validation, bound read concurrency, maintain reverse native ID index using per-file dev/ino/size/mtimeNs/ctimeNs and directory membership, recheck after read and on writer transitions. Directory mtime alone misses in-place edits. Fall back to exhaustive conflict validation on uncertainty. Test duplicate claims during scan, same-length rewrite, deletion, resume and stale-generation refusal.

### F · Native inventory rereads roots and closed children · confirmed cost, suspected retained memory · M

- W4 caller `broker/fleet-projection.ts:22`. Independently, `persistence/codex-native-agent-sources.ts:15-26` partitions up to two homes. `persistence/codex-native-agent-inventory.ts:24-56,79-96` awaits each Codex binding in series per home, opens read-only synchronous state_5.sqlite when owners exist (100 ms busy timeout), recursive UNION ALL depth 8, 500 roots, ORDER BY before LIMIT 2001. Caps returned rows, not intermediate fan-out. Even archived and closed accepted children await rollout observation. O(Codex sessions + reachable edges and ordering + selected children) per inventory call. No live SQLite read or query timing.
- `persistence/native-agent-activity.ts:9-25,40-45` opens/stats even unchanged paths, reads ≤4 MiB per pass. Map keyed by id:path has no ordinary eviction, partial strings can remain up to 4,194,304 characters each. Incomplete inventories merge prior workers for surviving roots, so 2,000 is not a lifetime bound. No demonstrated leak size.
- Fix in these inventory and activity files with E's binding store. Share validated binding view, coalesce concurrent discovery per home, offload sync query, cap concurrency, prune unreachable cursors after complete enumeration and bound total pending bytes. Rebuild evicted observations fail-closed. Test unavailable/incomplete carryover, exact parent edge and generation, rotation, incomplete UTF-8, changing closed child and last-confirmed truth.

### G · Idle execution sweep deep-copies all historical sessions · confirmed · S/M

- `runtime/execution/broker-execution-runtime.ts:58-93,112-115` calls expiry every second even without container config, failed-acquisition sweep every 60 s, health lists twice. Recovery every 15 s only if unreachable at startup. In-flight guards already present. `orchestration/worker-execution-service.ts:49-54` filters *after* `store.list()`. `orchestration/activity-execution-store.ts:7` forwards to `persistence/worker-execution-store.ts:27-49,65-69` — full read once at open, latest per session retained, every list clones every record. O(distinct execution sessions) allocation per tick. 5,140,287 B / 9,205 lines. Last 512 KiB alone contained 303 distinct host sessions among 1,172 frames, so ≥303 needless clones per completed expiry pass if loaded.
- Fix in runtime, service, stores and `orchestration/session/execution-ports.ts`. Track eligible IDs by deadline, phase and executor on replay and after successful sync. Clone only candidates, recheck identity before stopping, preserve cleanup retries and shutdown drain. Test host-only history, clock jumps, generation change, timeout retry and retention of resumable environments.

### H · Unrelated output can flush resident instructions globally · confirmed conditional · M

- `broker/main.ts:500`, `broker/strigoi-production.ts:53-54,71`, `broker/strigoi-runtime.ts:24-42,51` subscribe to **all** session updates. One pass in flight, dirty bit reruns it while updates continue. Independent of W2 retry behavior. `orchestration/strigoi-delivery.ts:49-66` returns early without enabled active binding, during transition or on hold. Otherwise it calls `instructions.list()` twice even with no matching work. Each eligible revision re-lists globally to find one ID (`orchestration/instruction-queue.ts:354-358`). Resident-key flush can list globally again (:275-287). O((2 + eligible revisions + resident flushes) × latest instructions) per pass. Sample 64,229,409 B / 57,962 **frames**, not that many distinct instructions or bytes necessarily reread per call. Live eligibility unknown.
- Trigger from material resident lifecycle, pinned target delivery boundaries and instruction changes, preserving explicit startup/transition recovery and a dirty rerun for races. Use existing unsettled and ID selectors (`persistence/instruction-store.ts:47-64`, W1) through queue ports, revalidate current record under serialized writer. Keep second look after edits and FIFO. Test noisy unrelated worker, terminal/modal transitions, staged adoption, queued wakes and withdrawal racing delivery. Fix runtime, delivery and queue above.

**H fixture proof.** Actual StrigoiDelivery and InstructionQueue, mocked active resident, retention pins, registry and counting store with 1,000 latest rows, no disk. One flush with all completed made 3 unscoped list calls returning 3,000 rows total. With five submitted rows from pinned actor and no changed observations it made 8 calls returning 8,000 rows. Optimizing projection in W1 alone cannot remove those calls.

### I · Container observations restart at byte zero · confirmed, active load unknown · L

- `persistence/execution-transcript-store.ts:38-48,65-70,95-115` selects separate container path for turn polls, continuity, preview, model and budget reads. `runtime/activity/container-native-source.ts:125-152`, `runtime/activity/native-source-lines.ts:4-24` rebuild collections and decode from `position = 0` each time (512 MiB file limit, 1 MiB frames), including continuity callbacks. E's cadence applies to eligible active sessions, plus demand reads. O(file bytes) per observation. Provider-state disk totals below include other content and are not transcript sizes.
- `runtime/activity/turn-native-capture.ts:82-95,100-121,136-151` prevents simultaneous running captures for one turn, but absent instruction attribution scans session thread for prompts, and tool pairing starts from activity sequence zero in pages of 1,000 per attributed pass. O(session events + retained run activity), sharing serialized activity reads with appends. Completed passes also repair gaps.
- Fix in these files. Persist verified interval and durable pairing indexes, reuse incremental projections across consumers, fence by execution, generation, source identity and canonical receipt boundary. On edits, ambiguity or missing coverage replay from verified authority. Test split/oversize frames, replacement, cancellation, resume, prior invocation followed by later result and interrupted capture. Never loosen contained-source checks.

### J · Telemetry budget synchronously rewrites all admitted IDs · confirmed path and sampled usage · M

- `broker/main.ts:217-226`, `orchestration/activity-sink.ts:10-13`, `observability/sentry-sink.ts:51-58`, `observability/telemetry-budget.ts:10-34`. Enabled sink calls `budget.admit` inline. Unique sampled admissions through daily cap stringify `seen: [...this.seen]`, write, fsync and rename synchronously on broker thread. Duplicates in same UTC day and capped admissions skip rewrite. Sampled first 100 B of activity/telemetry-budget.json showed Dec 12, used 5,000. File 195,041 B. UUIDs (`domain/agent-activity.ts:10`) at ~39 B each imply ~488 MB cumulative logical writes and 5,000 synchronous fsyncs for 5,000 such admissions from empty with this implementation. O(N²) per day up to cap, not measured physical writes or confirmation telemetry remains enabled.
- Move budget accounting into serialized bounded exporter worker with compact append-only admission log, dedupe and recover day state before export. Batch sync before permitting sends. Keep private permissions, atomic rollover, parent sync and fail-closed caps. Test crash, duplicate replay, UTC rollover and slow disk without blocking broker. Touch sink, budget, activity-sink and `observability/bounded-export-queue.ts`.

## Update fan-out, streaming and request paths

### K · Intervention waits rescan subjects and events every 100 ms · confirmed opt-in · M

- `mcp/server.ts:994-995`, `orchestration/agent-control-service.ts:394,1020-1067,1167`, `limits.ts:21`. With settleOnIntervention true and unsettled targets, initial probe then each timed-out slice calls `projectWaitInterventions` (`orchestration/worker-intervention-wait.ts:34-54`). It calls `listSubjects()` then `projectEvents` from zero. `broker/worker-coordination.ts:337-339,1692-1708` projects every subject and sorts all events before worker filtering with `includes`. Up to 901 projections over a full 90 s default segment. Per waiting caller cost per probe O(subjects + E log E + E × targets), even in silence. Ordinary waits use one segment. Active wait count unknown.
- Subscribe to worker-specific report/settlement changes, read before and after registration, retain deadline, abort cleanup and unresolved initial projection. Leverage D indexes, revalidate grant before delivery and preserve lost-response replay. Fix agent control, intervention wait and `broker/observed-worker-coordination.ts`. Test arrivals during registration, resolutions, empty/expired segments, multiple waiters and abort.

### L · Subscribers pay before send throttling · confirmed conditional · M

- `orchestration/session/session-registry-ports.ts:114`, `orchestration/session/session-update-bus.ts:58-60,77-94`. Ordinary output coalesces for 16 ms per session, material changes immediate. Listeners run per dirty session. `orchestration/local-worker-control-service.ts:80-95,176-185,231-243` skips without listeners. With even one local telemetry listener each publish clones **all** sessions, builds ID map, projects worker truth and budgets and schema-parses snapshot. `broker/server.ts:222-239` coalesces **afterward** to 100 ms per connection. At nominal 60 dirty flushes/s for one producer and brief's 575 sessions, ~34,500 session visits/s before worker filtering. Conditional model, no proof of subscriber. Separate from W4.
- Other fan-out: `orchestration/session/session-wait-coordinator.ts:57-83` loops each wait's targets on every update, removes listener on finish. `orchestration/orchestrator-session-liveness.ts:42-52` scans controller entries. `broker/orchestrator-notification-delivery.ts:67-74` resolves every updated ID via `orchestration/orchestrator-controller-directory.ts:34-36`, even workers. `orchestration/worker-control-service.ts:362-364,1269-1278,1443-1446` queues lifecycle checks behind control requests. Only mismatches reconcile. Additional O(listeners + controllers + wait targets) and potential queue buildup, not proof of actual lag.
- Coalesce latest-only telemetry invalidation **before** projecting, share one snapshot per delivery window with cursor accounting. Index wait targets and controller membership, coalesce redundant per-ID checks while retaining every death/resume, modal, budget and controller edge. Fix services above plus server, test burst with zero/one/many listeners, no stale final snapshot after unsubscribe, and short-lived transitions.

### M · Replay survives exit and slow consumers can grow socket queues · confirmed lifetime, suspected pressure · M

- `config.ts:40`, `orchestration/session/session-catalog.ts:128-131`, `domain/worker-profile.ts:8`. Default raw replay 128 KiB per launched runtime, scouts ≥1 MiB. `runtime/pty-process.ts:9,25-82,111-117` retains bounded 16 KiB blocks with partial-block overhead. `runtime/replay-digest.ts:41-73` adds two 32k character tails, 8,192 carry, 16k frame window. `orchestration/session/worker-turn-engine.ts:271-328` does activity, termination and composer checks per interpreted chunk, already incremental. Raw replay is lazy on normal output. No full-history scrape loop found.
- `orchestration/session/session-runtime-observer.ts:51-67,230-276` clears watchers and schedules cleanup but keeps sessionRuntime on normal exit. `orchestration/session/session-io-surface.ts:341` exposes its snapshot and `orchestration/session/session-lifecycle-controller.ts:185-195` freezes it on resume. A hundred saturated default PTYs retained this way imply 12.5 MiB raw alone. Recovered records need not have PTYs. No basis to multiply all 575 by this cap.
- Observer :70-95 fans bytes to attached clients on that session inline. `broker/server.ts:252-269,285-293` base64-encodes per recipient and ignores `socket.write` backpressure. O(output bytes × recipients), ~4/3 expansion before JSON. Suspected memory growth proportional to backlog for stalled readers, with no demonstrated slow attachment.
- Fix in observer, lifecycle, I/O surface and server. After generation-fenced finalization and completion barrier keep only required replay in a compact snapshot, release process callbacks and resources. Share encoded frame per session chunk, use explicit bounded per-client queue and visible slow-client disconnect/replay contract, never silent byte loss. Test byte parity, partial escape and UTF-8 input, terminal snapshots, stale exits, simultaneous controllers/watchers and stalled-reader isolation.

### N · Scout output repeatedly copies replay and queues snapshots · confirmed, pressure conditional · M

- `runtime/session-runtime-adapter.ts:11-13`, `runtime/pipe-process.ts:90-95` concatenate retained replay and chunk **before** slicing to cap. `orchestration/session/scout-session-supervisor.ts:164-166,427-454` evaluates `const text = replay()` per eligible chunk before chaining capture. `orchestration/session/session-runtime-observer.ts:74-87` supplies whole snapshot decode. O(chunks × replay window) at saturation and potentially O(queued chunks × window) pending strings. 1,000 chunks after 1 MiB saturation imply roughly 1 GiB of pipe concatenation alone. Terminal and cutoff gates help.
- `persistence/scout-report-store.ts:90-131,170-198,359-360` serializes captures, rescans report text and can rewrite partial results with sync. Trace stat/open/write per headless chunk until capped, no explicit trace sync there. `domain/worker-profile.ts:5-8` caps trace 8 MiB, report 96 KiB, evidence 512 KiB. 34,620 KiB across 16 sampled scout entries. No active scout load established.
- Fix pipe, supervisor and report store. Use bounded byte ring plus incremental frame parser with ordered, bounded capture queue. Batch trace writes, retain first valid report even if it scrolls off, flush at cutoff/exit and preserve truncation marker. Test split delimiters, invalid-to-complete, slow disk and resume.

### O · Thread pages clone all sessions, workflows replay both logs · confirmed · M

- MCP server is request-driven (`mcp/server.ts:674-690,715-733,975`). On thread list, `broker/server/agent-methods.ts:93-94`, `orchestration/agent-control-service.ts:416-443`, `orchestration/session/session-catalog.ts:51-52` clone entire registry before scope filtering and slicing. Only page rows compute truth. Default 50 rows (`limits.ts:26`) means 12 passes and 6,900 record clones for 575 records if almost all visible. Successful non-exempt calls may add notification peek, one in flight per context, deadline 200 ms, 10-minute repeated hint debounce **after** RPC (`mcp/optional-notice.ts:9-26`). No unconditional full journal read on every MCP call.
- `orchestration/workflow-service.ts:74-110,187-188`, `persistence/workflow-store.ts:27-67`: list/get re-read all runs, changes/send also parse all messages before run/cursor filtering. Continuation holds can read messages once per relevant run. O(runs log + relevant runs × message log) there. Sample only 55,139 B runs and 103,759 B messages. Each append syncs.
- Fix via scope-safe registry selection before cloning and per-run verified projections in these services. Preserve total/ordering, capabilities and actor boundaries. Invalidate on external edits and reject malformed committed records. Test pagination, cross-workspace exclusions, duplicate IDs and torn tails. Optional hints can share a short-lived request without suppressing new cursors.
- Separate optional dashboard (`client/dashboard.ts:57-66,264-268`) requests five views including full session and job lists, then sleeps one second. `broker/server/session-methods.ts:67-71` returns full records. Prefer compact versioned status deltas. Ordinary attach uses pushed frames, timeout for input escape handling (`client/attach.ts:97-117,192`). `client/strigoi-watch.ts:11-29` waits one second between inspections while waiting for a replacement, suspends in attach. nvim binding is event-driven (`broker/nvim-binding-service.ts:59-75`), pane spawn polls at default 50 ms for up to 5 s (`nvim/pane.ts:47-50,221-239`). No continuous nvim polling found.

## Persistence, retention and remaining timers

### P · Per-input broker journal overhead and no rotation · confirmed · S/M

- `orchestration/session/session-io-surface.ts:132-146` journals each admitted write, including focus reports, after forwarding it. `orchestration/session/worker-turn-engine.ts:419,736,846` also records broker input. `orchestration/session/session-catalog.ts:160-171` sends these to `persistence/journal.ts:9-20`. Job events and startup/shutdown also append (`control-plane/job-control-plane.ts:803`, `broker/main.ts:455,499`). No production reader or rotation of events.jsonl found in src. No per-line fsync in Journal itself. Separate from worker report projections.
- `persistence/private-files.ts:5-17` does recursive mkdir, directory chmod unconditionally, open, fstat and conditional file chmod before write/close on each call. 88,597,492 B / 481,675 lines. 2,862 of 2,892 complete rows in 512 KiB tail were session.input. Cost scales with input chunks, disk with cumulative events, not per-request replay of this file.
- Fix journal and private-files. Serialize bounded per-path write batches with fresh descriptor and permission/identity checks per batch, no change to individual records or acknowledgement ordering. Rotate by size with durable closed segments, retain by explicit policy. Benchmark many single-byte writes, test external replacement, permission repair, short writes and focus/escape forwarding. Never weaken syncing in shared helper callers.

### Q · Semantic transcript writes repeat ledger replacement · confirmed · M

- `persistence/thread-transcript-store.ts:196-205,308-340,626-641,666-685,698-725`. One global write tail. Each semantic event awaits continuity, checks rotation, opens and closes private JSONL. No explicit sync per ordinary transcript line here. A new turn (including each in a multi-turn commit) or rendered instruction also writes ledger. Retirement explicitly syncs transcript and parent before deleting ledger. `persistence/worker-ledger-store.ts:60-67`, `persistence/atomic-private-file.ts:15-26` compact, validate, serialize retained receipts, sync temporary file, rename and sync directory. Cost per turn proportional to retained receipt bytes plus two syncs, independent of W1.
- Startup :186-193,518-528,601-623 scans retained semantic segments then serially hydrates associated ledgers. `persistence/thread-segment-index.ts:11-59` separately builds offsets on first page then uses incremental scans, binary search on ordered files, one positional read per selected row. Reads and changes share write tail (:507-516). Default 16 MiB plus three rotated segments (:48-49). Of 165,540 KiB in threads, **130,840 KiB is legacy transcript.jsonl**, outside this segment set. Active + rotated semantic files 7,132 + 16,384 KiB, ledger directory 9,556 KiB / 944 entries. No inference that all 944 are hydrated.
- Fix store, ledger and segment index above. Build disposable locations during validated replay. Group reads by contiguous ranges without sharing stale offsets. Batch only turns already inside one commit, preserve original receipt identity and crash recovery for every partial prefix, sync before ack and preserve binding authority order. Test rotation during read, index mismatch, disputed ledger, receipt retry and retirement. Legacy retention deserves separate operator review.

### R · Container homes outlast engine destruction · confirmed retention, reclaimability unknown · M

- `runtime/execution/broker-container-contexts.ts:31-35,62-75` creates per-worker provider state. `runtime/execution/orbstack-executor.ts:88,152-169` mounts it as writable home, manifests files, verifies collection, removes stopped container and releases credentials. Release leaves host state intact. `orchestration/session/session-lifecycle-controller.ts:270-278` calls `orchestration/worker-execution-service.ts:69-93` on deletion. Explicit retention of private clone is intentional. G's cleanup is restricted to failed unregistered acquisitions.
- 835,468 KiB allocated in containers. 823,928 KiB under provider-state across 12 entries, largest 264,784 KiB. Evidence 9,976 KiB, clones 1,496 KiB. O(cumulative home bytes), no proof any particular entry is abandoned. Active, resumable and evidentiary state may depend on it.
- Fix in contexts, executor and retirement service. Track verified home ownership and byte counts with terminal evidence, identify closed generations and classify resumable, pinned, unresolved and independently archived before operator review. Fail closed on ambiguous paths, mutable generations or missing evidence. Test interrupted retirement and reconstruction, never remove private clones or source credentials.

### S · Artifact metadata grows independently of job ownership · confirmed mechanism, suspected overhead · M

- `persistence/artifact-store.ts:101-137,144-150,208,250-258` deduplicates content by SHA-256 but creates fresh metadata ID per write. 48,188 KiB total, including 21,352 KiB across 5,338 metadata entries, 26,836 KiB content. `persistence/strigoi-evidence-runtime.ts:25-26,117-123`, `persistence/strigoi-turn-evidence.ts:34-64` use the shared store for non-job evidence.
- `broker/main.ts:421-434`, `control-plane/runtime.ts:121-137,164-172`, `control-plane/reconciler.ts:145-164` enumerate IDs at startup and explicit reconciliation, building and retaining a finding per ID absent from settled job references. O(metadata entries + job references), no full content read for enumeration. A non-job reference can still be valid. Actual orphan count unknown.
- Fix reconciler and artifact store. Add authoritative cross-owner reference accounting and a rebuildable paged inventory. Keep unresolved IDs protected, verify digests on reads and preserve operator-visible findings. Test evidence-only artifacts, two descriptors sharing content and missing metadata. Never use job-only absence to authorize cleanup.

### T · Non-clock budget checks can keep emitting receipts · confirmed conditional · M

- `broker/worker-budget-enforcer.ts:25,122-140,217-222,240-288,313-337,364-375,431-466`. One startup subject sweep. Default one-second interval scans scheduled wall deadlines for time jumps, **not all historical workers**. Per-ID wall timers target thresholds. Non-clock active budgets retry at interval after completion. For host Codex, `persistence/thread-transcript-store.ts:459-482` resolves source again (E) before incremental telemetry. Terminal token fallback stamps fresh `observedAt` even for identical amount, changing mutation fingerprint. Exact telemetry can reuse stable observation time.
- `broker/worker-coordination.ts:466-479,493-548` checks replay, then even a new ignored observation persists audit and receipt. Cost up to roughly one new transaction per second per such worker plus activity projection, including unchanged counts if timestamp changes. Historical observations in A/C do not prove this fallback is occurring today. Work on enforcer and budget logic. Preserve generation baselines and freshness semantics by recording new counter evidence or required freshness transitions, separately scheduling stale deadlines. Test identical counters, stale telemetry, sleep, hard stops and retry.

### U · App Server worktree lease timer and lifetime state · confirmed conditional · S/M

- `broker/main.ts:165-170`, `app-server/dispatch-adapter.ts:136,162-176,215-230,394-420,576-589` grant workspace-write jobs a renewal timer at half TTL (15 s default, ~240 renewals/hour/job). No per-entry renewal-in-flight guard. `control-plane/worktree-lease-manager.ts:185-202` serializes and checks staleness then `persistence/lease-store.ts:56-86` appends synced control-plane/leases.jsonl. Startup reads entire file. Distinct from worker-coordination. No control-plane directory in sampled top-level listing, so low current priority.
- Running map clears, but `seen` job IDs survive settlement and message text accumulates in summaries until joined. O(lifetime dispatches + active job text). Use one in-flight renewal per job with deadline and fail-closed expiry, rebuildable durable ID lookup and bounded summary storage retaining complete artifact semantics. Test blocked disk, TTL expiry, duplicate dispatch after release and long output. Touch adapter, manager and lease store.

### V · Notification replay and long-lived keys · confirmed growth, memory share unknown · M

- `persistence/orchestrator-notification-log.ts:64-77`, `persistence/orchestrator-notification-store.ts:31-34,52-54,107-145,162-168,215-227` read/split entire log on load, sync per mutation. Pending 200 and acknowledged 100 payloads per controller are capped. Every record ID and historical dedupe key persists in memory despite payload eviction. 1,901,366 B / 2,834 lines plus separate 1,766,768 B pre-repair file. O(history) replay and key storage, no unconditional log replay per peek.
- `broker/orchestrator-notification-producer.ts:37,46-64,106-115,154-192,250-262` lists instructions and workers for startup catch-up, captures current truth and serializes per-update target sorting and settlement. Instruction states capped at 4,096. Target sets, truths and budget states can survive deleted workers. `orchestration/agent-control-service.ts:359-361,687-698,714-727,1089-1093,1146-1147` also keeps thread/scout cursor keys per actor-target/artifact with no eviction found. Wait tickets do have cleanup. `persistence/thread-transcript-store.ts:147-160,498,532-575,601-621,638-641,831-833` caps native projections at 256 and recent turns at 64/session, but retirement tombstones and provider budget cursors merit lifetime checks. Ordinary semantic ID insertion trims to 100k while ledger hydration adds directly.
- Fix in these stores/services. Rebuild durable dedupe and ID indexes without expiring replay defenses. Release derived state after definitive deletion and drained callbacks. Retain stale-cursor, fragment retry, terminal dedupe and retirement fences. Measure cardinalities before/after repeated create/delete and replay. No heap snapshot collected.

### W · Error bursts grow broker.log indefinitely · confirmed, low current footprint · S

- `cli/broker-process.ts:102-116,124-148` directs detached stdout/stderr to private append-only descriptor, no rotation located. Startup failure uses `readFileSync(logPath).subarray(from)` before selecting last ten lines. O(total log bytes) memory on failure. `broker/main.ts:311,379` sends errors to console, `broker/orchestrator-notification-producer.ts:285` emits warnings. No unconditional console logging found per ordinary PTY chunk.
- 187,430 B sampled. Last 128 KiB contained 1,515 lines, 201 mentioning ENOSPC, 100 containing ENOSPC followed by colon and 1,008 stack frames. Not 201 distinct incidents. 303 session-store and 202 succession frames connect this burst to W2/W3. Rate-limit identical stack signatures, retain first/last and count with timestamps. Rotate private logs at safe launcher boundaries and use bounded positional tail read from current start offset. Test repeated failures, new failure signatures and startup diagnostics after rotation. Touch launcher and broker error sinks.

## Midpoint validation

Direct binaries with Node 24.18.0. `tsc -p tsconfig.json --noEmit` exited 0. Vitest 5.0.3 with `run --configLoader runner --no-cache --maxWorkers=2` — architecture 14 passed / 1 failed. Dependency rules green, size gate red. `git show 188968a:<path> | wc -l` confirmed both violations at base, `src/broker/main.ts` 517 and `src/client/fleet/picker-orchestrator.ts` 587 (limit 500). No baseline or source change permitted. Nine targeted files 102 passed / 0 failed. No EPERM in selected suites.

**Midpoint commit blocked.** `git add -- handoffs/perf-20261212/REPORT.md` returned `fatal: Unable to create '/Users/brandon/code/personal/cyberdeck/.git/worktrees/cd-perf-w6-perf-audit/index.lock': Operation not permitted`. Nothing staged. Following brief rule 9, leave report dirty. No lock manipulation or alternate index.

## Final evidence and handoff

At 18:47 EET, `wc -c` still matched first samples for events, activity, active coordination, instructions, worker executions, notification log and broker.log. Coordination tail 128 KiB contained 50 complete transactions ending at 16:31:31 UTC, including six renew audits and no budget observations in that window. These snapshots do not establish ongoing churn, worker count, CPU, RSS or layer-by-layer savings. Live state at `~/Library/Application Support/cyberdeck` sampled only. No live queries, deployment, full suite, network, process control, source edits, baseline edits or push. No durability behavior changed.

**Validation totals** — Typecheck passed. Architecture 14/15 passed (13 dependency and 1 size, one pre-existing size failure covering two files). Selected suites 250/250 passed across 18 files, zero EPERM test failures. Full broker/server suite reserved for host. No inferred socket failures counted. Synthetic fixtures A/B, D, E and H exercised base code in isolation. Fixes and post-fix measurements are outside W6.

Reproduction from this worktree using existing direct binaries, Node 24.18.0, Vitest 5.0.3. First targeted group 102 passed, second 148 passed.

```sh
export PATH="$HOME/.local/share/mise/installs/node/24/bin:$PATH"
node_modules/.bin/tsc -p tsconfig.json --noEmit
node_modules/.bin/vitest run --configLoader runner --no-cache --maxWorkers=2 \
  tests/architecture/file-size.test.ts tests/architecture/dependency-rule.test.ts
node_modules/.bin/vitest run --configLoader runner --no-cache --maxWorkers=2 \
  tests/orchestration/activity-coordination-store.test.ts \
  tests/orchestration/worker-budget-enforcer.test.ts \
  tests/persistence/codex-native-agent-inventory.test.ts \
  tests/persistence/worker-coordination-store.test.ts \
  tests/persistence/agent-activity-store.test.ts \
  tests/persistence/thread-segment-index.test.ts \
  tests/persistence/orchestrator-notification-store.test.ts \
  tests/persistence/thread-transcript-lines.test.ts \
  tests/persistence/thread-transcript-store.test.ts
node_modules/.bin/vitest run --configLoader runner --no-cache --maxWorkers=2 \
  tests/orchestration/local-worker-control-service.test.ts \
  tests/observability/telemetry-budget.test.ts \
  tests/orchestration/strigoi-delivery.test.ts \
  tests/persistence/artifact-store.test.ts \
  tests/persistence/scout-report-store.test.ts \
  tests/broker/worker-coordination.test.ts \
  tests/broker/worker-event-channel.test.ts \
  tests/runtime/replay-digest.test.ts \
  tests/runtime/activity/container-native-source.test.ts
```

**Branch handoff** — `perf/w6-perf-audit`, report only, `handoffs/perf-20261212/BRIEF.md` remains supplied and untracked. No source conflicts introduced. Coordinate future H with W1/W2 on instruction interfaces and resident gates, C with W1 on coordination storage and F with W4 on native inventory. Prioritize direct event lookup and shared claimant validation as independent testable changes.

Final pre-commit snapshot

```text
$ git status --short
?? handoffs/perf-20261212/
$ git log --oneline -5
188968a WIP: journal read reductions and Strigoi evidence reads (operator's uncommitted work)
46d3953 Derive worker wall-clock usage and persist only deadline transitions
e8159df Offer Cursor orchestrator models from the installed agent listing.
6871966 Merge pull request #176 from Brandon1138/fix/managed-worker-fold-and-cursor
1f65dbf Keep Cursor activity and readiness logic within architecture limits
$ git status --short --untracked-files=all
?? handoffs/perf-20261212/BRIEF.md
?? handoffs/perf-20261212/REPORT.md
```

**Final commit blocked.** Final report-only staging attempt returned the same index.lock permission error (exit 128). Both attempts stopped before commit. Report is untracked on disk, not included in branch history. No staged files. To integrate from a host with Git write access, run in this worktree only.

```sh
cd /Users/brandon/code/personal/cd-perf-w6-perf-audit
git add -- handoffs/perf-20261212/REPORT.md
git commit -m "docs(perf): rank W6 broker resource findings and fixture evidence" -- handoffs/perf-20261212/REPORT.md
```
