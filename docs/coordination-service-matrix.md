# Worker coordination service matrix

**The full service gate is open.** The [runner](../scripts/bench-coordination-service.py)
exercises real native broker processes and their Unix sockets using disposable
state. Its timer starts immediately before spawning the broker and stops when
`broker.status` returns healthy, zero active workers and that child's PID. Keep
this result separate from [storage-only measurements](coordination-qualification-benchmark.md)
and [supervised replacement](coordination-sqlite-runbook.md). Neither offline
activation nor time to a fresh resident response is part of this interval.

## Rehearse with small inputs

Run from the repository root with Python 3.11 or newer. Supply an absolute path
to a trusted **test build**. Never pass an installed executable. The runner
accepts no state directory, socket, provider, credentials or live log. It copies
the binary into a fresh private directory under `/tmp`, sets a private home and
an empty executable search path, and provides explicit state and socket paths.
Each launch uses an independent copy of a deterministic seed. No worker process
is started.

```sh
python3 scripts/test_coordination_service_matrix.py
logs=$(mktemp -d)
for start in normal checkpoint-due; do
  for cache in warm advisory; do
    python3 scripts/bench-coordination-service.py \
      --broker "${candidate:?set candidate to a native test binary}" \
      --smoke --cache "$cache" --start "$start" >"$logs/$start-$cache.jsonl" || exit 1
  done
done
```

Use only `warm` on macOS. Warm trials sequentially read the active fixture files
before launch. Linux `advisory` requests `POSIX_FADV_DONTNEED` for their clean
pages. The kernel can retain pages. Neither mode controls the executable cache
or system-wide cache. Both skip the historical archive and rollback source.
Fixtures are synced before the cache request.

### Observed smoke results

Linux x86-64, candidate SHA-256
`0f4ea5d5fb3a97edc38423408e08a5b245a83bdd857bf1c2f60ba12890b3eec5`.
Both paths used the same image. The normal seed was 769,693 bytes and the dense
seed 770,303 bytes. Each included a separate 128,436-byte completed instruction
log and 98,866-byte archive. All 16 launches, 64 fresh adoptions, 128 concurrent
reader replies, exact retries, refusal checks and offline comparisons passed.
The tiny dense seed cannot trigger a real 64 MiB checkpoint. A separate unit
test models projection of three renewal cycles and rejects a missing receipt.
The other unit test checks nearest-rank and missed-deadline accounting.

Raw readiness times in milliseconds, ordered by pair. Each pair starts with the
opposite build from its predecessor. These are smoke observations only.

| Seed | Cache | JSONL | SQLite | Misses / attempts |
| --- | --- | --- | --- | --- |
| Normal | Warm | 361.617, 528.136 | 494.236, 352.470 | 0 / 4 |
| Normal | Advisory | 368.333, 318.044 | 419.465, 372.536 | 0 / 4 |
| Dense | Warm | 327.971, 308.105 | 327.040, 347.743 | 0 / 4 |
| Dense | Advisory | 328.179, 505.892 | 400.093, 359.757 | 0 / 4 |

## Run one full comparison only after staging

The following is a **later qualification step**. First inspect the small runs,
verify available local disk and memory, isolate the host from builds and other
benchmarks, and review the exact build digests. Use the corrected JSONL broker
for `baseline` and a SQLite-capable candidate for `candidate`, built for the
same target with matched release settings. The full mode requires distinct
executables. It probes the candidate's selected-store version before setup.
A successful probe cannot establish provenance. Save the commit, flags, host,
filesystem and run log together.

```sh
python3 scripts/bench-coordination-service.py \
  --baseline "${baseline:?set baseline to the corrected v1 test build}" \
  --broker "${candidate:?set candidate to the candidate test build}" \
  --matrix 337mb --cache warm --start normal >"$logs/337mb-normal-warm.jsonl"
```

Each invocation selects **one** size, cache policy and history shape. A full
invocation runs 20 pairs, 20 fresh process starts per build in AB, BA order.
It does not silently retry failed samples. A separate invocation with
`--matrix 1gib` selects 1,073,741,824 bytes instead of 337,000,000. Each
full profile includes 229,000,000 bytes of instructions and a separate
546,000,000-byte historical archive. Generation stops on a complete record
at or above the target. New private copies, selection and downgrade are
repeated for each pair. Budget substantial time, space and I/O. A conservative
free-space check precedes generation. Host page-cache eviction is never required.

Keep `--start normal` and `--start checkpoint-due` separate for each cache
policy. The [generator](../scripts/coordination_service_fixture.py) cycles
through 127 historical workers with an audit and receipt per renewal and one
closed progress event per eight renewals. It derives rows and a single
nonresident binding from the checked-in synthetic TypeScript oracles. It also
seeds a connected observation for that absent controller, forcing one startup
disconnect with a receipt.

- **Normal** retains the first historical worker snapshots followed by sparse
  revisions, with most bytes in audits and receipts. Require the exact original
  committed prefix and no new archive.
- **Checkpoint due** repeats worker snapshots on every renewal. On the full
  JSONL profile require one new checkpoint archive holding the original bytes.
  Compare every active transaction against the expected first and last
  subject revisions, with all audit, event, receipt and transaction order intact.
  SQLite receives the identical dense input. It must export every original
  committed byte on downgrade. Checkpointing remains enabled in the broker.
- Both modes preserve the independent historical archive and the completed
  instruction log byte for byte. The broker must return no state or events for
  the archive-only worker. The seed contains no session catalog, live resident,
  real instructions or provider launch configuration.

## What a result means

Each measured launch sends 16 independent worker lease adoptions. Every adoption
races two event-page reads over separate Unix sockets, released from a common
barrier. Each read checks the worker and first closed event. The writer verifies
the new lease owner, worker and version, then retries the last acknowledged
mutation and requires the original outcome. The broker must reject an altered
operation under the same ID, an unbound actor and an offline verification
attempt while the broker owns the state. Clean shutdown must release the socket.
The runner verifies the startup correction and every reported adoption against
the persisted subject, audit and receipt, after native downgrade for SQLite.
There are four adoptions per launch in smoke mode.

The output includes image and input hashes, each raw readiness duration, read
and write samples, mixed workload wall time, selected and final logical file
sizes, and CPU and peak RSS from `wait4` for the whole broker process. Per-RPC
latency starts after connection and barrier release. Mixed throughput counts
durable adoptions per second including concurrent reads and client overhead.
Activation and downgrade times are separate. Do not combine strata or compare
two different builds against the same mutable root.

- Report p50, p95, p99 and maximum by nearest rank. With 20 starts p95 is
  observation 19. A launch without confirmed health counts as a missed deadline
  and sorts after all finite durations. A censored rank is `null`.
  `worstObservedMs` includes the elapsed lower bound for unsuccessful starts.
  Every attempted pair member remains in the summary. Later workload failures
  preserve their observed healthy time but block qualification. CPU, memory
  and RPC summaries use verified launches only.
- A full comparison returns nonzero if any attempt fails, the candidate's
  healthy p95 exceeds 60 s at 337 MB or 120 s at 1 GiB, peak RSS exceeds
  baseline, adoption p95 increases by more than 10%, or throughput falls below
  90% of baseline. Inspect all miss, timeout and hold counts even when p95
  passes. A missing final summary is an incomplete run. Smoke results have
  `thresholds: null` and never qualify a release.
- Twenty starts are an engineering screen. They cannot establish a 5% miss
  rate. Even with zero misses, an independent binomial model gives a one-sided
  95% upper bound near 14%. Shared-host timings may also be correlated. Keep
  the preselected sample count and disclose every miss.

The [remaining release gates](coordination-storage-review.md#proposed-release-gates)
include isolated coordination startup cost, crash and ambiguous delivery
recovery, signed supervision, adoption and platform tests. This runner uses
orderly shutdown between independent starts. A passing run cannot establish
power-loss recovery, full application parity or readiness to cut over.
