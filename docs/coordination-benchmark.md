# Worker coordination storage benchmark

The [storage review](coordination-storage-review.md) describes the decision and gates.
This experiment measures the coordination store alone. It never binds a socket,
launches a provider, or opens a user-supplied state directory.

**SQLite merits a shadow trial.** At 337 MB, the current writer took
54.41 s to open and checkpoint. The prototype took 19.11 s with full semantic
replay and 1.52 s with indexed reads and lighter validation. Only the latter
avoids rebuilding the in-memory state. The prototype also used more disk space.
Keep v1 authoritative until the [release gates](coordination-storage-review.md#proposed-release-gates)
pass, including stronger integrity checks and qualification of the SQLite build.

## Measurements

One release run at each scale on 27 December 2026, using the pre-fix v1 code
at `cb3dd02` with the test instrumentation. The cloud host ran Linux 6.18.64
x86-64 on overlayfs with a four-CPU quota and 16 GiB memory limit. The Rust
1.101.0 library test binary used the default jemalloc feature, test allocation
counters and bundled SQLite 3.50.2. The seeds were 1,723 transactions
(4,000,502 bytes) and 144,835 transactions (337,000,616 bytes).

### Open and recovery

Times in milliseconds and peak RSS in MiB. Restart means a fresh store process.
The interrupted cases measure open, then the first admitted retry separately.
The final confirming read is outside those timers.

| Stage | 4 MB wall | CPU | RSS | 337 MB wall | CPU | RSS |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| JSONL startup | 273.3 | 271.1 | 24.6 | 54,407.6 | 54,110.1 | 140.2 |
| SQLite indexed open | 19.7 | 19.7 | 19.9 | 1,524.7 | 1,517.7 | 20.0 |
| SQLite full replay | 292.9 | 290.2 | 26.4 | 19,109.7 | 18,993.3 | 140.7 |
| SQLite import | 474.8 | 440.5 | 19.7 | 27,418.1 | 26,322.0 | 21.8 |
| JSONL interrupted startup | 1,067.8 | 1,050.3 | 23.5 | 25,316.0 | 25,084.5 | 142.0 |
| JSONL repair and retry | 29.3 | 23.1 | 23.7 | 1,052.7 | 881.0 | 142.0 |
| SQLite interrupted open | 13.9 | 13.9 | 19.2 | 1,136.6 | 1,134.9 | 19.2 |
| SQLite retry | 1.2 | 0.5 | 19.3 | 2.6 | 1.5 | 19.4 |
| SQLite checkpoint | 2.2 | 0.8 | 19.5 | 5.2 | 3.5 | 19.6 |

### Durable writes

Time and latency in milliseconds. There are 64 latency samples per row.

| Seed | Store | Wall | CPU | Peak MiB | Tx/s | p50 | p95 | Max |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 4 MB | JSONL | 428.7 | 360.1 | 26.6 | 149.29 | 5.435 | 12.938 | 22.560 |
| 4 MB | SQLite | 104.2 | 63.4 | 20.3 | 614.17 | 0.617 | 1.686 | 43.693 |
| 337 MB | JSONL | 13,519.7 | 11,700.2 | 140.2 | 4.73 | 182.209 | 411.868 | 823.804 |
| 337 MB | SQLite | 84.0 | 52.3 | 20.5 | 762.19 | 0.659 | 2.788 | 12.718 |

### Disk bytes

The active size is the main file at startup completion. Totals include all sibling
files in that store directory, including the JSONL archive or SQLite WAL and shared
memory. They exclude the input JSONL retained for a future SQLite rollback. Growth
is the change in directory size at the end of 64 writes, before process interruption.

| Seed | Store | Active | Initial total | Total after writes | Growth |
| --- | --- | ---: | ---: | ---: | ---: |
| 4 MB | JSONL | 4,000,502 | 4,000,502 | 4,149,158 | +148,656 |
| 4 MB | SQLite | 8,732,672 | 8,765,440 | 10,833,712 | +2,068,272 |
| 337 MB | JSONL | 196,612,465 | 533,613,081 | 533,762,153 | +149,072 |
| 337 MB | SQLite | 720,183,296 | 720,216,064 | 722,342,016 | +2,125,952 |

### Interpretation

- **Startup.** At 4 MB, full replay was slightly slower on SQLite. At 337 MB,
  v1 also scanned for checkpoint eligibility, wrote a candidate, replaced the
  active journal and replayed the smaller file. This trial cannot attribute the
  entire difference to the storage engine. Both full rebuilds peaked near 140 MiB.
- **Writes.** With individual selections, v1 can scan the entire prefix after
  each successful append. SQLite updated the affected keys and history together.
  A production service would add admission, more query indexes and delivery costs.
  Grouping existing v1 mutations under one selection would amortize validation.
- **Interruption.** All four crash cases preserved the receipt count and last
  acknowledged result, excluded the incomplete transaction, and accepted its retry.
  A v1 torn-tail repair invalidates the cached digest. Including the next
  confirming read and teardown, the 337 MB recovery child ran for 35.05 s on v1
  and 1.16 s on the indexed prototype.
- **Growth.** After the large retry and truncating checkpoint, the SQLite main
  file was 720,510,976 bytes, up 327,680 bytes for 65 new transactions. WAL reuse
  can shrink transient growth, but this design still stores envelopes and indexed
  copies. Retain the source and budget extra headroom for migration.
- **Limits.** The 4 MB JSONL restart took longer than its initial startup. One
  4 MB SQLite write took 43.7 ms despite a 1.7 ms p95. Each startup has only one
  observation, with no isolation from host scheduling or storage variance. These
  cloud measurements do not predict macOS/APFS latency, signed replacement success
  or reliability.

## Reproduce

Use a private local temporary filesystem with several GiB free. Commit `58cc9d9`
adds just the benchmark to `cb3dd02` for a pre-fix baseline. Run the same commands
at the branch tip to exercise the corrected writer. After a normal
`pnpm install --frozen-lockfile`, prefix the first test with `CD_BENCH_TS=1`
for the optional TypeScript cross-check.

```sh
cd native
export CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
cargo test --locked --release -p cyberdeck-broker --lib benchmark::sqlite::legacy_round_trip_and_retry
for bytes in 4000000 337000000; do
  CD_BENCH_BYTES=$bytes cargo test --locked --release -p cyberdeck-broker --lib \
    benchmark::compare_coordination_storage -- --ignored --nocapture
done
```

[The harness](../native/broker/src/store/coordination_write/benchmark.rs) generates
a deterministic v1 seed. It cycles through 127 worker IDs, starting with registrations,
then renewals at 10 ms synthetic intervals. Each transaction has a subject, an audit
and a distinct ownership receipt. Every eighth includes a closed progress event.
This adapts [the existing workload](../scripts/bench-state-fixtures.ts). The
distribution is synthetic. No pre-existing archive, session catalog, instructions,
lease decisions or activity delivery are timed.

Import, full replay, each store's startup and writes, and each recovery run in
separate processes. Synthetic data generation and process launch are
outside the timer. Filesystem caches stay warm. Both sides start with the same records
and issue the same 64 new transactions, serially, one durability barrier per mutation.
Latency uses nearest rank. CPU is user plus system from `getrusage`. Peak RSS is the
process high-water mark including setup and all preceding work in that child. Disk
sizes are logical lengths, excluding transient private projection files.

- **JSONL** runs the native `Writer::startup` and separate `Writer::locked` calls to
  `Journal::append`, including normal checkpoint policy, sidecar lock, validation,
  append, sync and close. A later selection can rehash a previously appended file.
- **SQLite** uses a [test-only prototype](../native/broker/src/store/coordination_write/benchmark/sqlite.rs).
  One connection uses WAL, `synchronous=FULL`, a versioned strict schema, foreign keys
  and `BEGIN IMMEDIATE`. It stores every transaction in order, preserves audit and receipt
  occurrences inside the original envelopes and upserts current keyed values in the same
  commit. Import validates complete records through the v1 decoder in one transaction
  and includes a truncating WAL checkpoint. Migration cost is separate from restart.
- **Indexed open** checks schema version, `quick_check`, foreign keys, receipt count and
  the last and next receipts. It omits semantic replay and does not establish that all
  projections are faithful. **Full replay** runs the structural checks, validates
  every historical envelope and transaction ID for uniqueness, and rebuilds the
  Rust reader and writer state. It counts
  distinct receipts as a sanity check for this one-receipt-per-row seed. It omits the
  JSONL checkpoint policy, byte digest, ownership publication and audit byte accounting.
  Neither SQLite variant implements the complete broker read APIs or authorization path.
  Production would need stronger checks than `quick_check` and explicit stored order
  instead of relying on the current rowids of the upserted keys.
- **Process interruption** follows 64 acknowledged writes. One child writes half of
  the next JSONL record without LF. The other flushes uncommitted database pages before
  SQL commit. Each exits without Rust destructors. A fresh process repeats startup,
  checks the committed receipt count and the last receipt, requires the interrupted
  receipt to be absent, retries once and verifies its presence. JSONL repairs on that
  admitted append. SQLite measures a separate truncating checkpoint afterward.
  This tests process loss only. It does not simulate power failure.

## Compatibility checks

The small round-trip test covers the TypeScript sparse fixture with a torn suffix and
the v1 checkpoint fixture with repeated receipt and audit IDs. Invalid complete input
aborts even schema creation. The importer refuses non-UTF-8 complete records because
lossy decoding could alter export bytes. The ordinary v1 reader decodes lossily.
Import leaves the original intact. Export matches every byte through the last LF.
Latest values match the v1 reader across all six keyed
collections, comparing event contents independently of sort order. An exact envelope
retry adds nothing. A conflicting new use of the mutation ID rolls back. After the
successful new write, the exported journal equals the original committed prefix plus
that one canonical line. With `CD_BENCH_TS=1`, both the Rust and TypeScript readers
reopened both exported files and returned equal state, including array order.
This checks a downgrade primitive. Live cutover fencing, full service replay semantics,
crash-safe authority selection and independent recovery remain release gates.
