# Integrated coordination store benchmark

**Keep JSONL as the default.** This is a Linux storage experiment. The
[release gates](coordination-storage-review.md#proposed-release-gates) require
matched service restarts, recovery and macOS evidence. See the
[offline runbook](coordination-sqlite-runbook.md) for authority and rollback rules.

## Scope

The small seed has 1,723 records (4,000,502 bytes). The large seed has 144,835
records (337,000,616 bytes). All modes use full validation. SQLite uses a rollback
journal with `DELETE`, `synchronous=EXTRA` and `fullfsync=ON`. Shadow retains JSONL
authority and mirrors the same commits into a separate database. Shadow overhead
was measured on the small seed only. At the large size, JSONL's first checkpoint
rewrites the committed bytes. An existing mirror then needs explicit comparison
and rebuilding. Counting the continued JSONL workload as successful mirroring
would misrepresent its cost.

The Linux x86-64 cloud worker used an overlay filesystem, a four-CPU quota and a
16 GiB memory limit. Builds and tests shared the host. The release test binary
used rustc 1.101.0, SQLite 3.50.2 and the default jemalloc feature. Node 24.18.0 ran
the TypeScript checks. Both sizes used the same intermediate integrated binary
(SHA-256 `a2e6c36cbc7afd85d7b043960752db86baa7ba5ac6648092e9f10eef2cd6b25c`).
Subsequent hardening included directory-only selector targets, a pre-transaction
rollback-journal check, and shadow revalidation after external changes. Repeat
the performance measurements on the release build. This run cannot establish
the final overhead of those checks or predict APFS latency.

## Engineering decision

- **Serial commits improved.** At 337 MB, integrated SQLite sustained 175.38
  transactions/s against 5.31 on JSONL, with p95 falling from 333.982 ms to
  11.510 ms. The mixed workload also shows where JSONL pays for validation.
  The first locked read after a commit took 174.632 ms at the median on
  JSONL. The second took 0.316 ms. Isolating just the mixed write would omit
  that cost.
- **Startup remains unresolved.** The first JSONL launch included compaction,
  archival and replay. Its two later startups were close to SQLite. The
  three-start median was 30.33 s on JSONL and 31.73 s on SQLite. At this
  sample count p95 and p99 are both the maximum. The apparent improvement
  in that maximum is dominated by the first checkpoint. Peak startup RSS
  increased from 142.4 to 143.7 MiB. The experiment does not demonstrate
  a twofold improvement with unchanged memory.
- **Budget for retained evidence.** The 337 MB activation took 51.90 s and
  reached at least 1.33 GB during migration. After 288 commits SQLite used
  1.87 times the JSONL disk total with rollback material included. Its
  incremental disk growth was about twice that of JSONL.
- **Small mixed writes missed the latency target.** SQLite completed 155.95
  mixed operations/s versus 102.98 with JSONL, yet its write p95 rose from
  24.025 ms to 47.002 ms. This exceeds the proposed 10% regression limit in
  this measurement. Repeat under isolated host conditions before inferring
  a stable ratio. During the 20 rounds, the active JSONL grew from 4.00 MB
  to 8.46 MB. Each mode received exactly the same additional 1,920 commits.
- **Shadow has a measurable cost.** On the small seed it reduced serial
  throughput from 44.31 to 31.32 transactions/s and increased startup p95
  from 1.82 to 3.71 s. Keep mirroring an explicit, bounded experiment.
- **Recovery comparisons are descriptive.** The large JSONL restart used
  41.64 s of CPU over 86.79 s of wall time under load. SQLite used 30.66 s of
  CPU over 30.85 s. The injected failures also differ by storage engine.
  A single observation cannot support a recovery service-level objective.
- **Full replay can be memory intensive.** During the untimed final comparison,
  the recovery process materialized every audit and receipt through
  `WorkerCoordinationStore::load`. Linux `/proc/<pid>/status` showed
  `VmHWM` above 1 GiB for both large cases. This separate observation is a
  lower bound. The startup and retry tables stop before that check. Prefer
  bounded, streaming validation for operational tools that need only counts
  or evidence.

These runs leave the scale gate open. It requires at least 20 alternating
service starts per mode at both 337 MB and 1 GiB with 229 MB of instructions,
a 546 MB archive, contending readers, recovery pressure and time to a healthy
socket. The larger storage run had three starts per mode and a separate
interrupted restart. Repeat on a controlled host with the full startup workload
before assessing latency budgets. Continue to require the existing integrity
checks and exact mutation and receipt semantics.

## Coordination startup in a fresh process

Times in milliseconds. CPU is the mean per start. RSS is the maximum observed in MiB.

| Seed | Mode | Starts | p50 | p95 | p99 | CPU | Peak RSS |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 4 MB | JSONL | 20 | 696.9 | 1,821.3 | 2,077.4 | 435.7 | 26.3 |
| 4 MB | SQLite | 20 | 880.8 | 2,127.8 | 3,488.0 | 509.6 | 29.5 |
| 4 MB | Shadow | 20 | 1,151.0 | 3,715.0 | 4,029.8 | 784.3 | 30.3 |
| 337 MB | JSONL | 3 | 30,327.9 | 83,966.9 | 83,966.9 | 45,652.9 | 142.4 |
| 337 MB | SQLite | 3 | 31,734.9 | 36,366.0 | 36,366.0 | 29,285.7 | 143.7 |

The three large starts took 83.97, 29.30 and 30.33 s on JSONL.
SQLite took 36.37, 26.37 and 31.73 s.

## Warm serial commits

Latencies in milliseconds. Wall and CPU totals in seconds, peak RSS in MiB.

| Seed | Mode | Commits | p50 | p95 | p99 | Tx/s | Wall | CPU | Peak RSS |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 4 MB | JSONL | 1,280 | 11.297 | 46.747 | 287.708 | 44.31 | 28.89 | 11.72 | 30.9 |
| 4 MB | SQLite | 1,280 | 7.061 | 37.684 | 145.198 | 71.20 | 17.98 | 4.71 | 32.7 |
| 4 MB | Shadow | 1,280 | 18.687 | 73.553 | 335.772 | 31.32 | 40.86 | 15.50 | 34.9 |
| 337 MB | JSONL | 192 | 156.013 | 333.982 | 714.598 | 5.31 | 36.19 | 32.42 | 143.0 |
| 337 MB | SQLite | 192 | 4.231 | 11.510 | 28.966 | 175.38 | 1.09 | 0.43 | 146.2 |

## Mixed reads and writes

Each group includes one write and two locked reads. Latency columns show
p50 / p95 / p99 in milliseconds. Wall and CPU totals in seconds, peak RSS in MiB.

| Seed | Mode | Ops | Write | First read | Warm read | Ops/s | Wall | CPU | Peak RSS |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 4 MB | JSONL | 1,920 | 2.675 / 24.025 / 79.183 | 7.934 / 35.011 / 271.463 | 0.367 / 4.563 / 33.171 | 102.98 | 18.64 | 8.90 | 30.9 |
| 4 MB | SQLite | 1,920 | 8.436 / 47.002 / 108.509 | 0.452 / 2.082 / 20.507 | 0.373 / 1.325 / 20.682 | 155.95 | 12.31 | 2.94 | 32.7 |
| 4 MB | Shadow | 1,920 | 8.988 / 46.354 / 231.100 | 7.705 / 34.323 / 237.645 | 0.310 / 4.488 / 40.955 | 82.60 | 23.25 | 9.96 | 34.9 |
| 337 MB | JSONL | 288 | 1.591 / 26.339 / 339.258 | 174.632 / 337.779 / 593.102 | 0.316 / 1.534 / 11.638 | 15.09 | 19.08 | 15.43 | 143.0 |
| 337 MB | SQLite | 288 | 3.374 / 14.205 / 35.877 | 0.344 / 0.938 / 3.003 | 0.252 / 0.738 / 1.322 | 507.06 | 0.57 | 0.28 | 146.2 |

## Interrupted restart and retry

All five cases recovered the last acknowledged result, excluded the interrupted
receipt and accepted the retry once. Every ordered collection matched across
stores after retry, with 3,644 transactions on the small seed and 145,124 on
the large seed. The final shadow verification and both historical fixture
round trips passed, including the TypeScript checks.

One observation per mode and size. Wall and CPU in milliseconds, peak RSS in MiB.

| Seed | Mode | Restart | Restart CPU | Retry | Retry CPU | Peak RSS |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| 4 MB | JSONL | 606.2 | 443.0 | 50.8 | 19.6 | 25.9 |
| 4 MB | SQLite | 991.7 | 590.8 | 6.2 | 2.4 | 30.8 |
| 4 MB | Shadow | 1,031.6 | 803.4 | 61.3 | 23.8 | 30.9 |
| 337 MB | JSONL | 86,790.1 | 41,641.6 | 636.0 | 258.8 | 142.2 |
| 337 MB | SQLite | 30,847.2 | 30,663.7 | 7.2 | 2.7 | 144.6 |

## Offline migration and disk use

One import per mode. Wall and CPU in seconds, peak RSS in MiB. All disk figures in logical bytes.

| Seed | Mode | Import | CPU | Peak RSS | Sampled migration peak | First startup | After writes | Growth |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 4 MB | JSONL | — | — | — | — | 4,000,502 | 8,460,182 | +4,459,680 |
| 4 MB | SQLite | 3.45 | 0.79 | 20.1 | 15,854,572 | 11,852,602 | 20,552,506 | +8,699,904 |
| 4 MB | Shadow | 1.03 | 0.47 | 19.8 | 11,853,046 | 11,852,602 | 25,012,186 | +13,159,584 |
| 337 MB | JSONL | — | — | — | — | 533,613,081 | 534,283,905 | +670,824 |
| 337 MB | SQLite | 51.90 | 46.33 | 23.4 | 1,332,311,888 | 995,309,804 | 996,624,620 | +1,314,816 |

## What the experiment measures

The [integrated harness](../native/broker/src/store/coordination_write/benchmark/integrated.rs)
runs the corrected JSONL writer and the candidate in the same release test binary.
The [earlier WAL prototype](coordination-benchmark.md) is a separate historical comparison.
No prototype code handles the operations measured here.

- Generate one deterministic JSONL seed and give each mode a private byte-for-byte copy.
  Rotate process order each round. Each mode continues from the same logical history,
  adding 96 commits per round. The first large JSONL start can checkpoint. Subsequent
  starts read the checkpointed active file. SQLite retains the full history plus the
  private input copy. Keep normal validation, checkpoint policy, file permissions,
  locking and durability settings enabled.
- Measure offline import and verification separately. Hold the broker lifetime lock in
  each workload process. Time coordination preparation and `Writer::startup`, including
  recovery, semantic replay and reader projection. Each start uses a fresh process.
  These measurements leave the filesystem cache intact. Exclude process launch,
  registry construction, session and instruction recovery, provider activity
  and socket readiness.
- Use the same [synthetic rows](../native/broker/src/store/coordination_write/benchmark.rs)
  as the earlier benchmark. Registrations and renewals cycle through 127 workers. Each
  row carries a subject update, audit and distinct receipt. Every eighth includes a closed
  progress event. Row generation is outside the timers. Each serial sample includes one
  `Writer::locked` selection and `Journal::append` with its own durability barrier.
  Each mixed triple makes one such commit and two separate locked reads. Both compare
  the subject and receipt with the normalized input. The first read may pay for prefix
  validation. The second has no intervening write. These measure the mutation decision
  state, without contention, RPCs, lease admission or delivery.
- Interrupt the final process before the next commit. For JSONL write half a record
  without LF. For SQLite flush dirty pages from the uncommitted transaction. Exit
  without Rust destructors. Require a fresh process to recover the exact receipt count,
  last acknowledged subject and result, and no interrupted receipt. Retry the same row
  once. Require the new count, subject and receipt. In shadow mode verify the database
  against every committed JSONL byte. Finally, outside the timers, use
  `WorkerCoordinationStore::load` to check every audit and receipt ID in order and
  compare digests of all seven ordered collections across modes. This tests process
  death. Device power loss remains untested.
- Wall time uses a monotonic clock. CPU is user plus system time from `getrusage`.
  Peak RSS is the process high-water mark including preceding stages. Disk totals sum
  regular files once per inode inside `orchestration`, including retained inputs,
  archives, generations, markers and journal locks. Exclude the harness seed, registry
  scratch files and broker lifetime lock. Migration high-water samples every 20 ms can
  miss short peaks. Reserve additional headroom for backups, exports and interrupted
  attempts. These figures do not measure allocated blocks.

## Reproduce

Run from a checkout with several GiB free on a private local filesystem. Install the
locked Node dependencies for the optional TypeScript checks. The benchmark uses
temporary synthetic roots. No running broker, operator credentials or providers
are needed.

```sh
pnpm install --frozen-lockfile
cd native
export CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
logs=$(mktemp -d)
CD_BENCH_TS=1 cargo test --locked --release -p cyberdeck-broker --lib \
  benchmark::integrated::compatibility::legacy_round_trip
CD_BENCH_BYTES=4000000 CD_BENCH_RUNS=20 CD_BENCH_SHADOW=1 \
  cargo test --locked --release -p cyberdeck-broker --lib \
  benchmark::integrated::compare_broker_storage -- --ignored --nocapture >"$logs/small" 2>&1
CD_BENCH_BYTES=337000000 CD_BENCH_RUNS=3 CD_BENCH_SHADOW=0 \
  cargo test --locked --release -p cyberdeck-broker --lib \
  benchmark::integrated::compare_broker_storage -- --ignored --nocapture >"$logs/large" 2>&1
python3 broker/src/store/coordination_write/benchmark/integrated/summarize.py \
  "$logs/small" "$logs/large"
```

For a separate Linux trial, request eviction of clean pages in each synthetic
store immediately before process launch. `POSIX_FADV_DONTNEED` is advisory.
It cannot establish that all pages were evicted. The harness skips symlinks,
leaves dirty crash evidence unsynced and never flushes system-wide caches.
An explicit advice error fails the test. Use the same byte, round and shadow
settings as the matched warm run.

```sh
CD_BENCH_EVICT=1 CD_BENCH_BYTES=337000000 CD_BENCH_RUNS=3 CD_BENCH_SHADOW=0 \
  cargo test --locked --release -p cyberdeck-broker --lib \
  benchmark::integrated::compare_broker_storage -- --ignored --nocapture >"$logs/evict" 2>&1
python3 broker/src/store/coordination_write/benchmark/integrated/summarize.py "$logs/evict"
```

Require the test commands to pass before interpreting results. Each
`BROKER_BENCH` JSON line on stderr contains raw ordered nanosecond samples
(`ns`), stage totals and the round. Pool samples by mode and stage and take
nearest rank, sorted index `ceil(p × count) - 1`. Mixed triples are in write,
first read, second read order. Throughput is operation count divided by summed
stage wall time, including loop overhead. Disk growth runs from first startup
through the last mixed triple, before interruption.

The [round-trip test](../native/broker/src/store/coordination_write/benchmark/integrated/compatibility.rs)
covers the TypeScript sparse fixture with a torn suffix and the checkpoint oracle
with repeated IDs and a deeply nested result. It checks rejection of corrupt
complete input, preservation of the original, equality of native state after
selection, a new committed transaction, refusal of a duplicate transaction,
byte-exact downgrade through that commit and a second migration cycle.
`CD_BENCH_TS=1` additionally requires the TypeScript store to refuse load,
evidence and append while SQLite is selected, then match native state after
downgrade, including array order.
