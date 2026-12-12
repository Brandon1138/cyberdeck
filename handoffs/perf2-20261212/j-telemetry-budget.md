# J · Telemetry budget

Branch `perf2/j-telemetry-budget` at `86dea65753eb881148aa14ceb0a3102e04e94e7d`. Uncommitted for orchestrator.

## Files and behavior

- `src/observability/telemetry-budget.ts` (111 lines). Treat existing compact JSON snapshot as first line of one UTC day's ledger. Replay subsequent JSON strings as event IDs and nulls as anonymous admissions. Count each record once. Legacy used count remains authoritative even if some admissions had no ID. No migration rewrite.
- First successful admission of a new UTC day publishes a single-record snapshot using private temporary file, fsync, atomic rename, and parent directory fsync. Later admissions append one line with O_APPEND and fsync before returning true. Duplicate, sampled-out and capped calls write nothing. Startup replay is linear in one day's history, bounded by 100,000 admissions for state written by the broker.
- `tests/observability/telemetry-budget.test.ts` (126 lines). Covers restart, duplicate and anonymous accounting, legacy upgrade, UTC rollover, bounded bytes, permissions, failed append, torn tail, interrupted rollover and missing ledger.
- `handoffs/perf2-20261212/j-telemetry-budget.md` is this report. Existing untracked REPORT.md untouched.

## Fixture measurement

Node 24.18.0, fresh temporary directory per run, fixed 2026-12-12 UTC, cap 5,000, sample rate 1. Called admit with run ID "run" and 5,000 distinct UUIDs ending in zero-padded 12-digit counters starting at zero. Wrapped node:fs writeFileSync to sum Buffer.byteLength of actual payloads while forwarding writes to disk. Reopened and checked rejection of one more ID. Counts exclude filesystem metadata and physical write amplification.

| Logical payload | Original | Append ledger |
| --- | ---: | ---: |
| 1,000 admissions cumulative | 19,559,393 B | 39,039 B |
| 5,000 admissions cumulative | 487,801,393 B | 195,039 B |
| Largest single write | 195,041 B | 78 B |
| Final file | 195,041 B | 195,039 B |

About 2,501× fewer logical bytes. One 78-byte snapshot plus 4,999 records of 39 bytes each. First append to a legacy snapshot without newline also adds one separator. Test counts actual write payloads for 128 UUIDs to catch regressions even if final file size stays small.

Wall times varied under concurrent load. Original took 42.3 s. First append run took 37.6 s and final rerun took 72.1 s. Both append runs wrote identical byte counts. No latency improvement claimed.

## Verification

Node 24.18.0 via mise PATH. Used Vitest runner config loader and disabled cache to avoid writing in shared node_modules.

- `./node_modules/.bin/tsc -p tsconfig.json --noEmit` passed. `git diff --check` passed.
- `./node_modules/.bin/vitest run tests/observability/ --no-cache --configLoader runner --reporter=verbose` passed 17/17 across four files, including eight budget tests.
- Earlier wider run passed 53/54 before last two budget tests. `tests/persistence/activity-segments.test.ts:246` timed out at the default 10 s during byte-pressure test.
- Wider rerun with 30 s default timeout pending.

## Risks and scope

- Full synchronous rewrites removed. One synchronous file fsync per admission remains and can still block broker on slow storage. No exporter worker or group commit. No live broker, provider, or remote telemetry tests.
- Write errors still throw before export, caught by existing SentrySink. To avoid appending past a possible partial write, this instance refuses further exports until UTC day change or successful reopen. A malformed or torn ledger fails closed on startup and needs recovery. No automatic truncation. Same-day append refuses missing or length-changed files. Assumes one broker writer.
- Existing state path now contains multiple JSON lines after a second admission. Old binaries cannot parse a multi-record file and will disable optional telemetry on downgrade.
