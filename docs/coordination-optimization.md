# Qualifying a history-preserving SQLite writer

**Retain corrected JSONL.** The broker must still default to the regular v1
file. No migration, selection, downgrade, automatic rollback, install or
service restart is proposed for operator state. The engineering screen and
[safety gates](coordination-storage-review.md#proposed-release-gates) are
independent of code review and CI. The [prior benchmark](coordination-qualification-benchmark.md),
[qualification report](coordination-sqlite-qualification.md) and PR #203's
results at `8768ee7` remain historical evidence. See the [new measurements](coordination-optimization/measurements.md)
and [raw observations](coordination-optimization/) for the follow-up.

## Decision against the predeclared gates

- **Ordinary starts fail.** On 337 MB with no checkpoint, warm SQLite
  startup took 13.10 and 13.56 s versus 13.08 and 13.87 s on v1. With
  advisory eviction it took 18.87 and 25.00 s versus 8.67 and 9.98 s.
  Integrity alone took 13.37 and 15.84 s in those two SQLite starts.
  No optimization confined to projection materialization could halve v1
  time there. Peak startup RSS fell to 48.8 MiB from 284.4 MiB across these
  cells. The CPU, storage and latency costs remain material.
- **Checkpoint-due starts improve.** On the dense 337 MB seed, warm SQLite
  startup p95 was 17.03 s versus 74.86 s on v1. With advisory eviction
  the corresponding values were 29.98 s and 67.27 s. This includes real
  v1 archival and compaction. The median of mixed checkpoint conditions
  would conceal the reason for the difference. SQLite retained
  797,595,884 bytes at startup, down 19.9% from the 995,309,804-byte
  previous SQL layout for that seed. The sampled migration high water
  fell from 1,332,311,888 to 1,134,597,968 bytes. JSONL retained 533,613,081 bytes
  including its archive. The rollback copy is part of the SQL total.
- **The durable tail fails.** SQL’s warm dense serial throughput was
  150.4 commits/s versus 7.0 for v1 and first-read p95 fell to 13.3 ms
  from 214.0 ms. Mixed write p95 rose to 47.205 ms from 5.576 ms in
  that cell. Small warm writes rose from 27.652 ms to 40.122 ms.
  Both exceed the allowed 10%. At the small size peak startup RSS also
  increased. Shared host load makes the precise ratios uncertain. The
  post-commit transaction consolidation did not establish a tail win.
  Measure dirty-page amplification and sync latency independently on a
  controlled filesystem before considering another change.
- **No production qualification.** Startup must be at most half the matched
  v1 p95 with no RSS increase and no more than 10% durable p95 or throughput
  regression. The [20-pair service matrix](coordination-service-matrix.md)
  was not advanced to 337 MB or 1 GiB. Those profiles with 229 MB of
  instructions, a 546 MB archive, contending readers and matched builds
  remain unrun. Interrupted recovery under that pressure needs its own
  rehearsal. Do not infer a service miss rate from the storage samples.
  Even 20 independent identical starts with zero misses admit a one-sided
  95% upper risk of about 13.9%.
- **Safety and recovery remain partial.** Preserve the previous release
  gates for startup holds, admission, durable repair, independent backup,
  every crash boundary, host power loss and the separately authorized
  signed physical macOS trial. No release or operational action follows
  from synthetic success.

## Why a fast snapshot alone cannot solve startup

A selected store has three independent costs.

1. The owner must resolve the guard and recover a hot rollback journal before
   continuity evidence can open the store. SQLite validates schema identity,
   page geometry, physical integrity, foreign keys and exact revision heads.
   The file stamp, inode, generation, connection data version and committed tip
   fence the snapshot. A restored stale file or a foreign replacement must
   never be interpreted as an empty history.
2. Every history envelope must still pass v1 decoding, nested schema checks,
   ordered transaction uniqueness, chain and import-boundary validation,
   ordinal checks and one-to-one occurrence checks. A syntactically valid
   mutation in a superseded row matters. A matching tip or stat cannot by
   itself show that an interior page remains intact.
3. The writer needs the latest ordered decision state. Its readers also
   need pending correlations, all audit entries and selected event fields.
   Rebuilding this state costs time even after the bytes are known good.

The 4 KiB baseline with advisory eviction took 59.161 s for the 337,000,616
byte dense seed in one diagnostic launch. Physical integrity consumed
36.447 s, foreign keys 0.470 s, heads 0.238 s, history 14.348 s and the visitor
7.645 s. An immediate scan during import spent 1.663 s in integrity checking
with pages already hot. Import has a different visitor. These observations
identify a cold-read cost and do not estimate production percentiles.

## Changes under test

- Fresh generations use 8 KiB pages. A typical dense seed line is slightly
  larger than half a 4 KiB page. Packing several lines per page reduces
  internal fragmentation, but increases the bytes journaled per dirty page.
  Existing 4 KiB stores keep their geometry. Schema version, validator, v1
  bytes, archive exclusion and private rollback copy remain unchanged. No
  automatic repack or `VACUUM` is supported. Rebuilding the DDL in a different
  order can correctly trip the exact schema check.
- One read transaction retains ownership of every SQLite cursor. At 4,096
  rows and above, up to three scoped workers do pure v1 decoding. At most
  one batch per worker and one filling batch hold up to 32 rows or 32 KiB
  of raw line and ID data each. Decoded allocations can be larger. Oversized
  records drain previous work and decode inline from the borrowed SQL row.
  Sequence, diagnostics, uniqueness, hash chaining, occurrence checks and
  callbacks run in order. Fewer available threads reduce parallelism. A
  failed scan cannot publish its partial projections.
- Reuse the verified transaction ID set. Fold the final subject, liveness
  and handoff snapshots once from the writer's insertion-ordered maps.
  Continue processing all order-dependent entries, audits and events in
  sequence. Keep the v1 replay cursor and checkpoint byte accounting on
  the JSONL path. A SQL commit still advances only an unpinned current
  projection. Contended readers can require a full refresh.
- Retain each mutation ID, final sequence and array position, and a SHA-256
  digest of its exact envelope. Read the result from the corresponding
  verified history row on demand. A missing expected head, mismatched
  position or bytes, or lookup error holds the batch and registry until
  restart. The matching lease or budget code still checks operation, request
  and response semantics. Absent keys come from the independently folded
  index. They cannot be inferred from a failed query. This saves large
  results in RAM but still costs space per distinct mutation and requires
  a read transaction and full envelope decode on retry.
- Use one post-commit read transaction for page geometry, data version and
  published tip. The pre-transaction and final path checks and durability
  barriers remain. All runs use bundled SQLite 3.50.2, rollback journal
  `DELETE`, `synchronous=EXTRA` and `fullfsync=ON`. Linux accepting the pragma
  does not establish macOS power-loss or latency behavior.

A persisted checkpoint could reduce projection cost after the full pass.
It would need an exact boundary, validator and projection versions, ordered
first and last positions, all deduplication keys, maximum ordinal, pending
correlations, audit history, and equivalence checks against the independently
validated prefix. Otherwise a valid-looking stale head could change a retry
or ownership decision. Incremental catch-up is safe within the current
fenced owner after acknowledged commits. A new process cannot inherit that
proof. Do not add a second on-disk authority or skip checks on startup. If
the storage gate remains closed, profile physical reads and contention on
the target filesystem before growing the schema or changing journal mode.

## Matched experimental design

The host is Linux x86-64 on overlay storage, four CPU quota, 16 GiB memory.
Builds and tests shared the host. CPU and wall time are both reported.
All state, keys, instructions and conversations are synthetic. Data from
the incident and real provider histories were never used as input.

Each paired storage start gets its own copy of the same synced seed. The
candidate imports offline before its startup timer. The order reverses
on every pair and the initial mode alternates across cache policies.
Both builds run the same writer, durability, real history, order, retry and
readback obligations for their respective formats. The SQL mixed read
includes verification of the on-demand receipt. Every start performs 64
serial durable writes followed by 32 write/read/read triples. The first
read selects current state following a write. The second has no intervening
write. These are ordered locked reads. The separate service harness races
RPC requests. Serial throughput counts commits, mixed throughput counts all
three operations. Disk reports logical bytes, including retained archive
and rollback material, once per inode. Migration high water is sampled at
20 ms intervals and is a lower bound.

- Small uses the original 4,000,502-byte 1,723-row fixture.
- Normal uses 337,004,197 bytes and 50,365 rows. Extra receipt result bytes
  keep this history above the existing 75% retained-content threshold.
  JSONL must preserve the inode.
- Due uses the original 337,000,616 bytes and 144,835 rows. JSONL must
  checkpoint and replace its inode. The first and last snapshots survive
  with all receipts, audits and transactions. SQLite retains the complete
  history and rollback material. These costs belong to this stratum only.

Warm means cache left intact after clone or import. Advisory requests
Linux `POSIX_FADV_DONTNEED` on the isolated fixture before each child.
No host cache is flushed and true physical coldness is unknown. Each last
pair also exits with a partial JSONL line or after dirty SQLite pages are
flushed before commit. A new process reconciles, retries and compares the
ordered full public replay digest across modes. The untimed final replay
can exceed 1 GiB of memory. RSS in the tables stops before that replay.

The storage screen contains 14 independent starts per mode, with
three pairs per small cell and two per large cell. Every start is listed.
No storage selection timed out or returned a hold. For reference, both
JSONL storage starts in each checkpoint-due cell exceeded 60 seconds.
No other storage start crossed 60 seconds. These durations end before
socket bind. They cannot establish actual service deadline compliance.
Nearest-rank p95 and p99 coincide with the maximum for these small cells.
Each recovery is a single observation per mode per cell. Raw samples are
in cell-specific NDJSON files. `attempt` starts a child, `scan` records SQL
phase durations in nanoseconds, and `measured` contains the stage clock
and ordered operation samples. Include all attempts when reanalyzing them.

The test-only `BROKER_PHASE_NS` measures elapsed segments on the connection
thread. History includes waiting for ordered decoder results, ID insertion,
hash and occurrence checks. Decoding can overlap projection work. Visitor
time measures the inline writer and reader fold. Final custody copying and
outer snapshot checks remain in the overall startup clock. No overlapping
worker CPU is added a second time. The first scan after activation belongs
to the corresponding new writer process. Independent readback scans are
also retained in the raw logs.

## Reproduce

From a clean clone with the locked dependencies, use two checkouts and
retain a copy of each executable. These commands create disposable worktrees
and operate only on synthetic test inputs. Use Linux for advisory runs.
Record the binaries and toolchain in the run log.

```sh
root=$PWD
scratch=$(mktemp -d)
git worktree add --detach "$scratch/baseline" 8768ee7a73f9b29f8e8aa85a290d699534dbc08f
export CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
build_fixture() (
  set -eu
  cd "$1/native"
  cargo test --locked --release -p cyberdeck-broker --lib --no-run \
    --message-format=json >"$scratch/$2.build"
  exe=$(python3 -c 'import json,sys
for line in sys.stdin:
    r=json.loads(line)
    if r.get("executable") and "lib" in r.get("target",{}).get("kind",[]):
        print(r["executable"])' <"$scratch/$2.build")
  cp "$exe" "$scratch/$2"
)
build_fixture "$scratch/baseline" baseline-test
build_fixture "$root" candidate-test
sha256sum "$scratch/"*-test
export CD_BENCH_JSONL_BIN="$scratch/baseline-test" CD_BENCH_PHASES=1
for cell in "small 0 jsonl 3" "small 1 sqlite 3" \
  "normal 0 jsonl 2" "normal 1 sqlite 2" "due 0 sqlite 2" "due 1 jsonl 2"
do
  set -- $cell
  log="$scratch/$1-$2.log"
  CD_BENCH_STRATUM=$1 CD_BENCH_EVICT=$2 CD_BENCH_FIRST=$3 CD_BENCH_RUNS=$4 \
    "$scratch/candidate-test" benchmark::integrated::pairs::compare_cloned_storage \
    --ignored --nocapture >"$log" 2>&1 || exit 1
  python3 native/broker/src/store/coordination_write/benchmark/integrated/summarize.py "$log"
done
"$scratch/candidate-test" scaled_sqlite_startup_disconnect_preserves_conversation \
  scaled_startup_liveness_survives_timestamp_drift --ignored --nocapture --test-threads=1
```

The original corrected JSONL measurement executable at `8768ee7` was
`64b1e2111537240852690aa98604a5f180c699024fb134c64bfed8f2bdf6eb76`.
The storage candidate executable was
`1b4d6e531c27bba9c546a48267235a86d53d4659c2188a90f6b3fb0411fa97ac`.
It contained the implementation and storage harness of `1b03930`.
Subsequent test-only decoder coverage and fixture synchronization did not
supply the storage samples. The [baseline diagnostic](coordination-optimization/baseline-profile.ndjson)
used the earlier growing trial with one round and only the phase probes
backported, executable
`c37183f4d0f4209c6e3b1731e99012cfb9fe5f17f80b2f053b1b8336efbf19c7`.
It is a cost breakdown, outside the matched data.

## Service and recovery evidence

The [service smoke data](coordination-optimization/smoke.ndjson) are from
distinct debug builds. The corrected JSONL executable was
`957d9184be0608533e34feb9d7c64b72dc82913f56de912672eb1fd679cd5aa1`
and the candidate
`d56ae36afe4bc802d32d6a79b882e29837c303e056e707e3195c35f93c877780`.
Use the [matrix command](coordination-service-matrix.md) with
`--smoke --baseline "$baseline" --broker "$candidate"`. All 16 launches
across both cache policies and both small shapes returned healthy with the
expected PID. All 64 adoptions, 128 concurrent event-page reads, retries,
refusals, startup corrections and final state checks passed. Zero of 16
exceeded the harness's 60 s screening deadline. With two starts per build
per cell, nearest-rank p95, p99 and worst coincide.

| Small shape | Cache | JSONL worst ms | SQLite worst ms |
|---|---|---:|---:|
| Normal | Warm | 5202.632 | 6368.928 |
| Normal | Advisory | 5918.973 | 5285.227 |
| Dense | Warm | 3564.884 | 2960.581 |
| Dense | Advisory | 3786.644 | 4334.492 |

These process measurements include competing builds. The tiny dense seed
is below the checkpoint threshold. Report it separately from the 337 MB
checkpoint-due storage case and from the older same-image smoke run.
A healthy socket, an in-process storage selection and a fresh synthetic PTY
reply are three different clocks. No clock includes a phone, a relay network
round trip or a real model.

### Launcher and continuity

The [private launcher procedure](coordination-sqlite-runbook.md#rehearse-on-a-private-fixture)
used ephemeral signing keys, a private installation and a scripted provider.
The previous SQL image was
`0f4ea5d5fb3a97edc38423408e08a5b245a83bdd857bf1c2f60ba12890b3eec5`.
The following wall times are complete CLI test cases in seconds. They include
setup and checks, so no service-start latency target applies. All attempts
are listed. A refused status check is an unsuccessful attempt even if a
later, separate rehearsal succeeds.

| Case | Observations in order |
| --- | --- |
| JSONL upgrade | 32.449 pass |
| Shadow | 35.294 pass |
| Incompatible image | 33.768 expected refusal |
| Definite failed launch | 36.143 compatible rollback |
| Selected upgrade | 23.502 status refused, 24.682 pass |
| Bystander policy | 31.912 status refused, 28.262 pass |
| Predecessor creates 4 KiB generation | 24.260 status refused, 19.958 pass in isolated harness, 27.195 pass with committed harness |

Eight of eleven attempts met the requested outcome. Three attempts failed
before proposal signing with status unavailable. The bystander scenario had
already completed a separate resident-initiated upgrade. All three concurrent
status CLI processes were observed near the 20 s limit in two failed
rehearsals. The relay masks the underlying probe error. Timing is plausible
and causation remains unresolved. No deadline, approval or refusal assertion
was relaxed. A separate paired PTY test passed. The 4 KiB rehearsal checked
the old header before launch and after shutdown and verified a legacy
startup only after byte-preserving downgrade. The queued unknown-delivery
hold and the prior acknowledgement survived.

The combined test applied the stacked changes to an isolated checkout of
`d0d7b2f0742830732d07ec711fabe613b1d29b2e` including #200. The combined
broker SHA-256 was
`60792e74f48a2240712c89635df95506db52309b0099134f28cb42763b067185`.
The combined-only harness retained in the earlier PR evidence exercised
`node --import tsx src/cli.ts strigoi reconnect` twice after private broker
exits. The second reused the operation and held an unfinished receipt.
Both checks returned fresh PTY output with one resident launch. Signed
maintenance and the queue checks passed on the same fixture. Neither
the reconnect implementation nor #202's branch changed in this pass.

### Independent recovery

The [backup rehearsal](coordination-backup-rehearsal.md) rebuilt an independent
authority from the pinned, complete v1 export plus fixture bindings.
All 15 transactions and 13 receipts (40,990 bytes) survived. A new mutation
and restart produced 14 receipts and 44,357 bytes with exact re-export.
Six invalid backups and five damaged selections were refused. This is a
quiescent export requiring an intact readable source. Pinning the expected
hashes in an independent test process is insufficient for a real disaster.
Require an independently durable record of the latest acknowledged cut and
a verified whole-state restore. Never copy a database over the pinned inode
or substitute its activation-time source.

### Scaled supervised outage

Both 337 MB synthetic outage regressions passed with release test executable
`3ac468d8ef0904803b09ed420f1e89312bfc7bd2d75c2b00a6de9a824c829ea0`.
Each observation includes a detached supervisor surviving a deliberate
broker gap, a different replacement broker PID, an unchanged session,
incarnation, generation and supervisor PID, one launch, one startup
disconnect receipt, replayed outage text and a fresh reply containing
the original fixture PID and both inputs over the replacement PTY socket.
Time begins immediately before replacement spawn. Listen means a successful
Unix socket connection. Fresh includes an independent pre-adoption boundary
check, adoption and attach. Setup, import, the deliberate outage and final
offline validation are outside both timers.

| Case | Seed bytes | Listen ms | Fresh output ms | Listen deadline misses |
|---|---:|---:|---:|---:|
| SQL selected before first launch | 337,006,137 | 4840.629 | 4848.770 | 0 / 1 |
| Corrected JSONL with forced timestamp drift | 337,007,569 | 8810.617 | 8815.700 | 0 / 1 |

For each case n=1, so all observed ranks equal that one observation. The
fixture enforces a 180 s listen timeout. Both were also below 60 s. These
are deliberately different fault paths and sparse large-result histories.
Do not compare their ratio to the matched storage gate. The SQL writer
records its own connected observation before shutdown. The JSONL harness
seeds a lost binding in the gap and forces a timestamp change after the
append. This demonstrates the specified fault path, without establishing
the cause of an operator's earlier failure.

### Test failures and corrections

An intermediate test read the active SQLite store after receiving fresh
output without taking the coordination lock. The workspace run and an
isolated reproduction both rejected the changed database. The fixture now
pins the selected generation and last sequence under the lock before
adoption, then checks the complete history after shutdown, including that
the sole disconnect was already present before adoption. The store still
rejects unstable readers. The first 4 KiB unit fixture used a vacuumed
database, which failed schema validation. Rebuilding the original DDL on
4 KiB pages and the separate real predecessor exercise passed.

There were two additional unscaled pre-detach `resident-busy` holds, one
in the initial workspace maintenance test and one in the release outage
fixture. Both passed on serial rerun with the original admission assertions.
Neither entered the measured replacement interval. Keep these observations
separate from the signed launcher status refusals and scaled tests. They
leave a scheduling risk under concurrent load. No busy refusal was
converted to successful detachment and no product timeout was extended.

The corrected offline workspace run passed 803 tests with 24 ignored.
A later focused run including the added SQL budget restart case passed 29,
with two ignored. On the isolated #200 stack the final focused run passed
53 with two ignored. The release retest passed seven with three ignored,
followed by the two explicit scaled tests above. The ignored counts include
manual benchmark and child entry points. Rustfmt and workspace Clippy with
warnings denied passed on Rust 1.97.1. The timed release harness used Rust
1.101.0. TypeScript type checking, 124 focused store, queue and maintenance tests,
15 relay tests and two Python matrix unit tests passed. These counts
overlap and should not be summed.

## Review follow-up on interrupted transactions

At `3ecc666` the original child exited after flushing dirty pages or after
commit. An additional exit before flushing, with a genuine 49,712-byte
journal starting in twelve zero bytes, reproduced a refusal on reopening
the unchanged main file. This is a SQLite candidate fault distinct from
the original JSONL publication failure. A writer now checks the private
journal and the VFS page images without opening another descriptor on
the database inode. Closing a separate descriptor could release process
locks. The [runbook](coordination-sqlite-runbook.md#failure-and-recovery)
covers exclusive validation and retaining an unsealed journal.

From `native/`, run the two regressions together.

```sh
cargo test --offline --locked -p cyberdeck-broker --lib -- \
  interrupted_commit_reopens_as_a_whole_transaction \
  selected_unflushed_append_recovers_only_under_ownership_and_retries_once
```

The first covers pre-flush exit, sealed rollback, spill with file growth,
lost commit response and damaged sidecars. The second checks separate
owned startup, verification and downgrade paths on newly interrupted
generations, including byte preservation, reader refusal and receipt
replay. These are process exits on the bundled Unix pager. They do not
simulate torn sectors or prove recovery after power loss. The benchmark
points above precede this change. No open with an unsealed journal is
included in those timing distributions.

## Warmed fleet cache regression

The paired mixed workload above reads event pages. A warmed
`fleet.workerCoordination` lookup has a separate cache path. At `2c3aee5`
that path could observe the temporary uncertainty flag between arming a
write and finishing publication, even when the commit succeeded. A writer
now holds the SQLite publication mutex until its receipt and projections
advance. On error the mutex releases with the uncertain state intact.
Readers wait on that mutex, then check the replay generation. They must
never take the outer pending lock while pinned to replay. The writer only
tries the replay slot without blocking. The fleet response carries the
generation selected with the actual custody view.

Run the deterministic paused-writer success and failure test and the
separate socket probe from the checkout root on an isolated test build.

```sh
cargo test --locked --manifest-path native/Cargo.toml -p cyberdeck-broker --lib -- \
  warmed_fleet_reader_waits_for_sql_publication_and_holds_on_failed_ack
cargo build --locked --manifest-path native/Cargo.toml -p cyberdeck-broker --bin cyberdeck-broker
python3 scripts/prove-coordination-cache.py --broker "$PWD/native/target/debug/cyberdeck-broker"
```

The socket probe uses four independent reader loops, fifty successful
adoptions, an exact retry and a conflicting request. The reader count
depends on scheduling. Every attempted fleet call must return a complete
page. A clean shutdown, export and receipt verification must also pass.
This is a correctness regression. The historical timing samples predate
the cache fix and cannot qualify the revised path for release.
