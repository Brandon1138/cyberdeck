# SQLite qualification after the warmed-reader fix

**Keep corrected JSONL authoritative. The SQLite candidate fails the scale
screen.** These are synthetic Linux measurements against reviewed head
`b4d6f34323aba233bb8b4f83ee9b9f468702740e`, with code and harness at
`1ef3b2712785409aa1f75f29134279cb7b2d6b64`. This report supplements the
[prior pass](coordination-optimization.md) and leaves the [release gates](coordination-storage-review.md#proposed-release-gates)
unchanged. See the [computed tables](coordination-recheck/measurements.md)
for every storage gate by cell, ordered startup points, medians, nearest-rank
tails, CPU, RSS, growth and recovery. The [raw files and generator](coordination-recheck/)
are included.

## Decision

* **Warm ordinary startup fails.** At 337 MB, startup p95 is 5.95 s
  against a limit of 4.00 s. On advisory eviction the same comparison
  passes, with p95 falling to 6.02 s from the prior SQL build's 12.46 s.
  Warm SQL startup is essentially flat versus the previous 5.92 s.
  With a checkpoint due, startup p95 is 8.95 s warm and 10.05 s
  advisory, versus 47.28 and 42.39 s for v1. The prior SQL advisory
  p95 was 16.84 s. The benefit depends on cache and checkpoint state.
* **Mutation latency is mixed.** Small warm write p95 in the mixed workload
  is 8.714 ms versus 7.422 ms for v1, exceeding the 10% allowance. Its
  worst observation is 168.842 ms. Ordinary warm 337 MB p95 is 9.149 ms,
  below JSONL's 17.133 ms but above the prior SQL build's 5.220 ms.
  The warm checkpoint-due case improves from the prior build's 5.331 ms to
  3.014 ms. **Checkpoint-due advisory fails** at 4.697 ms versus
  1.831 ms for JSONL and 3.863 ms for prior SQL. JSONL does much more
  work on the subsequent read in this cell, with first-read p95 of
  157.018 ms versus 0.606 ms on the candidate. Throughput passes in
  every cell against JSONL. It cannot compensate for a failed tail.
* **Capacity is mixed.** At ordinary 337 MB, peak startup RSS is about
  49 MiB against 286 MiB for v1. Small fixtures use more RSS in both cache
  conditions. Checkpoint-due SQL retains 797,595,884 bytes versus
  533,613,081 for JSONL including its archive. Sampled import peak for
  that seed is 1,134,597,968 bytes. Neither SQL layout changed size.
* **Process and replay checks pass within the tested scope.** All 42
  storage starts, 18 interrupted restarts and exact retry comparisons
  completed. No storage start exceeded 60 s or returned a hold. Every comparison
  used the same synced input, required full validation and compared
  final public order after the interrupted append. The historical archive
  is never imported. See [process results](#independent-review-and-process-checks)
  for separate service and supervised tests.
* **Large service qualification unrun.** The storage prerequisite failed.
  The [20-pair service procedure](coordination-service-matrix.md#run-one-full-comparison-only-after-staging)
  at both sizes, both cache policies and both checkpoint states, including
  229 MB of instructions, a 546 MB archive, live RPC pressure and the
  separate large recovery rehearsal, is outstanding. Keep p95 socket
  budgets of 60 s and 120 s at 337 MB and 1 GiB. Count every hold and
  timeout. Twenty perfect independent, identically distributed starts
  would still allow about 13.9% one-sided 95% upper miss risk.

## Recommendation

Keep this opt-in for isolated engineering only. The evidence supports a
specific cold-read improvement. It does not justify a migration. The byte
chain, full v1 validation and independent receipt checks are the reason a
projection or trusted tip cannot simply replace replay. Before another
qualification attempt, profile decoder CPU and cross-thread allocation on
a controlled host, and measure rollback-journal dirty pages and sync tails
on the intended filesystem. An indexed immutable segment design would
still need full-history verification and an exact export path. Require
a separately tested schema and downgrade plan before changing that format.
A WAL change would introduce additional recovery and checkpoint behavior
without addressing the verified history cost. Keep the existing durability
settings and v1 default.

Only reopen the service matrix after the storage gates pass. Then complete
every outstanding transition interruption, independent restore and actual
power-loss test on disposable targets. CI cannot substitute for a signed
installed macOS trial. Only after separate authorization should Brandon
follow the [operator procedure](strigoi-maintenance-acceptance.md) with
the intended signed digest, one listener, preserved session and generation,
confirmed adoption, a fresh remote reply, unchanged obligations and no
duplicate provider. Exercise forced rollback only on disposable state.
Keep any ambiguous outcome held under its original request ID. No merge,
deployment or operator action is part of this pass.

## Where time and space went

On the ordinary 337 MB advisory runs, the old physical integrity phase
took 8.72 and 8.86 s. The new sequential count plus full integrity check
took 1.62 and 0.64 s. In the warm runs these same paired phase costs were
0.53 and 0.60 s previously versus 0.81 and 1.30 s now. The ordered table
walk helps when index probes would stall on reads. It also adds work to
a warm start. The two advisory JSONL startup observations themselves range
from 7.10 to 14.53 s. This short sequential comparison on shared Linux
storage cannot isolate every source of change. Do not infer a universal
speedup from the faster cold path.

At the slower warm candidate start, materialization took 1.95 of 5.95 s.
Even a free projection would leave about 4.00 s for the other work before
paying for snapshot verification and decoding. A faster projection alone
is a poor bet against a 4.00 s target. A restart still has to verify old
superseded rows, exact migration bytes and revision heads. The bounded
suffix instead avoids repeat work for a live contended reader. The scratch
probe in the contention test demonstrates reuse. The ordered storage
triples do not measure its latency under contention.

A separate one-round small trace of the SQLite **work/crash child** found
the following syscall counts. This includes initialization, 96 commits,
64 locked reads and the interrupted append. It excludes activation and the
later recovery process. These traces were outside the benchmark, and the
durations of traced calls should not be compared with untraced latency.

| Calls on the SQLite work thread | Previous | Candidate |
| --- | ---: | ---: |
| Selector opens | 1593 | 684 |
| All openat calls | 2223 | 1314 |
| pread64 calls | 4367 | 4788 |
| pwrite64 calls | 4912 | 4912 |
| pwrite64 bytes | 18937300 | 18937300 |
| fsync calls | 483 | 483 |

Repeat separately on each release test executable with the optional
previous-image override unset. Count the thread opening the SQLite
synthetic marker and performing the work, excluding child launchers,
activation and recovery. The fixture is entirely synthetic.

```sh
unset CD_BENCH_PREVIOUS_SQL_BIN CD_BENCH_JSONL_BIN
for image in previous-test candidate-test; do
  CD_BENCH_STRATUM=small CD_BENCH_EVICT=0 CD_BENCH_RUNS=1 CD_BENCH_FIRST=sqlite \
    strace -ff -qq -s 160 -e trace=pread64,pwrite64,fsync,fdatasync,unlink,fcntl,newfstatat,openat \
    -T -o "$scratch/$image.trace" "$scratch/$image" \
    benchmark::integrated::pairs::compare_cloned_storage --ignored --nocapture
done
```

The storage cost of keeping byte-exact source and independently queryable
history has not fallen. On the normal seed, each SQL build retains
772,204,265 bytes against 337,004,197 for v1. The sampled import high
water is 1,109,209,930 bytes. The next 96 transactions add 303,104 bytes
versus 223,296 for v1. An old source is not a current rollback image.
Deleting it or omitting older revisions to win a benchmark would violate
the recovery design. The common projection and decoder changes avoid
temporary allocations, yet peak startup memory on ordinary SQL is about
2 MiB above the previous build. At this size either SQL build is much
smaller in memory than v1. Small fixtures still pay fixed SQLite overhead.

## What changed and what still costs time

* Before checking physical integrity, walk the history table in key order
  with `count(*) FROM history NOT INDEXED`. Check that count against the tip
  before exposing even the first row to a visitor. This gives the kernel an
  opportunity to read ahead before the integrity checker probes the unique
  index. It costs an extra traversal on a hot database. Count **and** integrity
  time belong in every comparison. The scan stays inside the same read
  transaction on SQLite's descriptor. There is no second file handle that
  could release the process's POSIX locks.
* The history fold serializes borrowed fields in the original fixed order.
  Dynamic subtrees still use the JavaScript serializer. The shared v1 decoder
  caps preallocation at the smaller of input and schema sizes and
  uses byte length for pure ASCII. Both controls and the candidate use the
  same v1 rules, including unpaired surrogate and nested version handling.
* A writer now reuses the exact encoding inserted into history for the receipt
  digest and private projection. Shadow writes must still match the independent
  JSONL encoding. Each adjacent selector/version check resolves one generation
  under the SQL publication mutex. Binding, admission, start of commit, durable
  acknowledgement and final publication retain their own checks. Cache the
  statement for data version, never its value. Leave page count and page size
  as fresh queries.
* A concurrent page can pin a private history while a writer commits. The
  writer never waits on the page. It can leave up to 64 committed envelopes
  totaling at most 1 MiB of raw payload for the next reader. This is an
  in-process optimization only. A reader holds the publication fence, checks
  the bound generation and clean database stamp, verifies the exact contiguous
  range and per-row fingerprints, validates the wire schema, folds in order
  and rechecks before use. A pin, gap, overflow, failed fold or invalid envelope
  discards that shortcut. A changed database, unexpected journal, WAL or
  shared-memory file, or uncertain commit holds the read. Only opening under
  ownership can reconcile an interrupted transaction. No suffix survives
  a restart or replaces full validation.
* The versioned 8 KiB layout, support for existing 4 KiB generations, full
  import source, chain, revisions and receipt addresses remain intact. There
  is no change to the on-disk schema, SQLite dependency, rollback journal
  mode, synchronous EXTRA, fullfsync, file ownership, approvals or queue
  acknowledgement rules. Linux does not exercise macOS F_FULLFSYNC. No WAL,
  new compression codec or unverified startup snapshot is involved.

## How to reproduce the storage screen

Use Linux with the locked toolchain and dependencies, disposable directories
and enough space for three independent clones. Build both test executables
with the same flags. Run without other builds or benchmarks on the host.
The checked-in raw logs contain the actual child order, attempts, scans,
activation high water and ordered samples.

```sh
set -eu
root=$PWD
scratch=$(mktemp -d)
git worktree add --detach "$scratch/previous" b4d6f34323aba233bb8b4f83ee9b9f468702740e
export CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
build_fixture() (
  cd "$1/native"
  cargo test --locked --release -p cyberdeck-broker --lib --no-run \
    --message-format=json > "$scratch/$2.build"
  exe=$(python3 -c 'import json,sys
for line in sys.stdin:
    r=json.loads(line)
    if r.get("executable") and "lib" in r.get("target",{}).get("kind",[]):
        print(r["executable"])' < "$scratch/$2.build")
  cp "$exe" "$scratch/$2"
)
build_fixture "$scratch/previous" previous-test
build_fixture "$root" candidate-test
sha256sum "$scratch/"*-test
export CD_BENCH_PREVIOUS_SQL_BIN="$scratch/previous-test" CD_BENCH_PHASES=1
unset CD_BENCH_JSONL_BIN
for cell in "small 0 jsonl 3" "small 1 sqlite 3" \
  "normal 0 jsonl 2" "normal 1 sqlite 2" "due 0 sqlite 2" "due 1 jsonl 2"
do
  set -- $cell
  log="$scratch/$1-$2.txt"
  CD_BENCH_STRATUM=$1 CD_BENCH_EVICT=$2 CD_BENCH_FIRST=$3 CD_BENCH_RUNS=$4 \
    "$scratch/candidate-test" benchmark::integrated::pairs::compare_cloned_storage \
    --ignored --nocapture > "$log" 2>&1
  python3 native/broker/src/store/coordination_write/benchmark/integrated/summarize.py "$log"
done
python3 -B -m unittest discover -s native/broker/src/store/coordination_write/benchmark/integrated
python3 -B docs/coordination-recheck/report.py
```

The last command reproduces the tables from the six checked-in logs. The
previous executable writes `mode=sqlite` internally. Use the parent's
`BROKER_ARM` to distinguish it. The parser checks round, backend, stage,
sample count and completion of the final parent comparison. The table
generator also checks the pinned seed hash, trial order and per-child
cache request markers. A missing,
failed or partial comparison invalidates that cell. Retain all failed starts
and holds if any occur. They cannot be dropped or silently retried.

* Each arm uses a separate synced copy of the identical seed. Order reverses
  each round. JSONL always runs in the middle. The SQL builds exchange
  first and last place. This cannot eliminate host or position effects.
  JSONL and current SQLite use the **same** test binary so both
  include the shared decoder changes. The older SQL build is a diagnostic
  control. Activation is offline and charged separately. Warm leaves the
  fixture cache alone. Advisory requests POSIX_FADV_DONTNEED on clean fixture
  files before each child. Actual device coldness is unknown.
* The small seed has 1,723 rows in 4,000,502 bytes. Normal has 50,365 rows
  in 337,004,197 bytes with high receipt retention. Due has 144,835 rows in
  337,000,616 bytes. The runner verifies by inode that only the last shape
  requires JSONL compaction. SQL retains all history and a private rollback
  source. Disk is logical bytes once per inode, including those materials.
  Migration peak is sampled every 20 ms and may miss a transient maximum.
* Each fresh writer checks current custody, receipt count, missing and
  latest receipts and order, commits 64 serial changes, then performs
  32 durable write/read/read triples. Serial rates count commits. Mixed
  rates count all three operations. These ordered reads do not model
  simultaneous RPCs. Each final round interrupts JSONL on a partial line
  or SQLite after dirty pages are flushed before commit. Recovery, retry
  and full ordered public replay must agree across all three arms. Process
  peak RSS through mixed work excludes the separate final readback oracle.
* Phase clocks are elapsed time on the connection thread. History includes
  the ordered decoder wait, IDs, hash chain and occurrence checks. Decoders
  can work during the visitor. Materialization charges the inline projection
  visitor. Outer checks and final custody copies stay in total startup.
  CPU is process time. Distributions use nearest rank. The conventional
  median is shown separately for even samples. With two or three starts
  per cell the startup p95, p99 and worst coincide. One recovery per cell
  and build does not estimate a recovery percentile.

## Independent review and process checks

The first code review found two issues. A contended cache refresh could
miss a new sidecar that reopening the store would reject. A regression
failed at the expected read refusal before the fix. The committed stamp now
checks the private directory, database and all three sidecars under the SQL
mutex. The test passes with distinct revisions for lifecycle, event state,
pending checkpoint and handoff. It covers invalid wire data, changed order,
changed bytes, sequence gaps, failed acknowledgement, permissions, overflow
and pinned views. The second issue was possible attribution of both SQL
builds to one group. The parser separates the arms and checks completeness.
The reviewer rechecked both fixes at `1ef3b27` with no outstanding finding.

* **Linux workspace** — 810 passed, 0 failed, 24 ignored with TypeScript
  oracles enabled. During development, relinking the test executable while
  its older suite was running produced seven ENOENT self-spawn failures.
  The complete isolated repeat with the image fixed passed unchanged.
  Rustfmt and workspace Clippy with warnings denied passed on Rust 1.97.1.
  The two process-interruption tests also passed in an isolated user
  namespace mapping the test process to uid 0. All four parser and both
  service-accounting tests passed.
* **Signed synthetic CLI** — The actual maintenance runner passed default,
  shadow, activation, failed-launch rollback and incompatible predecessor
  scenarios. The predecessor created a 4 KiB generation and the replacement
  retained its geometry. The v1 binary refused the selected store. Verified
  downgrade preserved the acknowledged update and allowed legacy startup
  without another resident. The incompatible target was refused before
  shutdown. The forced failed launch restored the compatible image. Separate
  backup recovery restored 15 transactions and 13 receipts from 40,990 bytes
  into a new authority, then verified 14 receipts and 44,357 bytes after
  append and restart.
* **Combined #200** — Applied the stack to a disposable checkout of
  `d0d7b2f0742830732d07ec711fabe613b1d29b2e`. The focused registry, SQLite,
  contention and startup tests passed 58 with two ignored. The combined-only
  [reconnect harness](coordination-optimization.md) invoked
  `node --import tsx src/cli.ts strigoi reconnect` twice following separate
  simulated broker exits. It exercised a first reservation and a reused
  reservation with an unfinished receipt held. Both returned a fresh PTY
  reply, one resident launch, passive readiness and adoption not required.
  Signed maintenance passed on the combined checkout. This local application
  of the patch did not modify main or the separately reviewed #202.
* **Reader pressure** — Four warmed fleet readers completed 57 of 57
  requests during 50 successful lease changes, then verified the last
  retry. Scheduling determines the read count. This is a correctness check.

### Socket readiness and supervised interruption

[Raw service samples](coordination-recheck/) use independent small clones,
alternating build order, debug binaries and the real RPC surface. These
smokes overlapped some workspace tests. The normal and dense histories
were 769,693 and 770,303 bytes plus 128,436 bytes of instructions and a
98,866-byte archive. The dense smoke is below the checkpoint threshold.
In total 16 starts completed, with 64 adoptions and 128 concurrent reads.
There were zero failures, holds, timeouts or missed 60 s deadlines. The
table lists both successful health RPC times in run order. At n=2 the
larger value in each cell is nearest-rank p95 and worst.

| Shape | Cache | JSONL ms | SQLite ms | Misses |
| --- | --- | --- | --- | --- |
| Normal | Warm | 2973.009, 1253.319 | 1846.105, 2213.452 | 0/4 |
| Normal | Advisory | 969.510, 1725.915 | 1473.816, 1521.736 | 0/4 |
| Dense | Warm | 992.752, 1522.697 | 1784.499, 951.605 | 0/4 |
| Dense | Advisory | 980.544, 939.307 | 1021.497, 920.977 | 0/4 |

The release **outage** test separately starts the timer before spawning
the replacement. Listen means a successful socket connection. Fresh means
the first new PTY reply, including the pre-adoption check and attach. Each
case verified one launch, stable identity, generation and supervisor PID,
replayed gap output, a single disconnect receipt and both inputs in the
reply. The SQL generation was selected before the initial start. JSONL
exercised forced timestamp drift. Each is a different sparse workload with
n=1. The sole point equals all observed quantiles. Neither series measures
phone-to-reply time or belongs in the storage distribution.

| Case | Seed B | Listen ms | Fresh ms | Listen misses at 180 s |
| --- | ---: | ---: | ---: | ---: |
| SQLite | 337006137 | 2893.948 | 2897.372 | 0/1 |
| JSONL drift | 337007569 | 8626.742 | 8633.289 | 0/1 |

### Build identity and verification commands

Linux x86-64, overlay filesystem, four CPU quota, 16 GiB memory. Rust
1.101.0 release test artifacts used LTO off and 16 codegen units. The
synthetic debug service checks used distinct trusted local builds.

| Image | SHA-256 |
| --- | --- |
| b4d6f343 release tests | `cb93122d86a9cbfc272ed51c97834f115be54f0bfeae8cc8bcf3d4e6ea0bd8e7` |
| 1ef3b271 release tests | `5adfe55f033bf65ad298e9981978a0dfbd9138b0cae157e428e65f91d98a3d60` |
| Corrected v1 debug | `957d9184be0608533e34feb9d7c64b72dc82913f56de912672eb1fd679cd5aa1` |
| 4 KiB predecessor | `0f4ea5d5fb3a97edc38423408e08a5b245a83bdd857bf1c2f60ba12890b3eec5` |
| Candidate debug | `6815c09c7d00b85b23b1dd30d1ee8eedf68c81cf8c8ad0a27df298848971ab9b` |
| Combined debug | `ec2cef9443fa43272d975f7e4e4b5fab1d3fc7b89ba1c1095e9a3724b4a3f666` |

Use the isolated [runbook](coordination-sqlite-runbook.md) and synthetic
test images only. The following commands assume the previous build block,
Node 24, project dependencies and absolute paths to trusted fixture images
in `v1` and `prior4k`. The workspace test temp directory must be outside
any repository.

```sh
(cd native && CD_BENCH_TS=1 RUST_TEST_THREADS=1 cargo test --locked --workspace --no-fail-fast)
"$scratch/candidate-test" scaled_sqlite_startup_disconnect_preserves_conversation \
  scaled_startup_liveness_survives_timestamp_drift --ignored --nocapture --test-threads=1
(cd native && cargo build --locked -p cyberdeck-broker --bin cyberdeck-broker)
candidate=$PWD/native/target/debug/cyberdeck-broker
node --test scripts/prove-coordination-backup.mjs
python3 scripts/prove-coordination-cache.py --broker "$candidate"
python3 scripts/test_coordination_service_matrix.py
for cache in warm advisory; do
  for start in normal checkpoint-due; do
    python3 scripts/bench-coordination-service.py --smoke --baseline "$v1" \
      --broker "$candidate" --cache "$cache" --start "$start"
  done
done
export CYBERDECK_TEST_SIGNED_SOLO=1
node --test scripts/prove-strigoi-cli.mjs
for mode in shadow rollback; do
  CYBERDECK_TEST_COORDINATION_STORE="$mode" node --test scripts/prove-strigoi-cli.mjs
done
CYBERDECK_TEST_V1_BROKER="$v1" CYBERDECK_TEST_COORDINATION_STORE=incompatible \
  node --test scripts/prove-strigoi-cli.mjs
CYBERDECK_TEST_V1_BROKER="$v1" CYBERDECK_TEST_COORDINATION_STORE=activate \
  CYBERDECK_TEST_PREVIOUS_BROKER="$prior4k" CYBERDECK_TEST_PREVIOUS_4K=1 \
  node --test scripts/prove-strigoi-cli.mjs
```
