# K and L handoff

Branch `perf2/kl-waits-fanout` at `86dea657`. First local clock check 23:47:31 EET. Coding cutoff 23:48. Only this handoff added. No source or test edits, no commit. K remains open. L skipped because K remains unverified.

## Baseline and unchanged behavior

For one silent unsettled opt-in 90 s segment, 1 initial projection plus 900 timed-out 100 ms slices gives 901 calls each to listSubjects and projectEvents before and after. Ordinary waits and completed replay make zero intervention projections. Counts derived from source, no runtime scan measurement or performance improvement claimed.

## Verification

Node v24.18.0 on unchanged checkout.

- `./node_modules/.bin/tsc -p tsconfig.json --noEmit` passed, exit 0.
- `./node_modules/.bin/vitest run tests/orchestration/worker-report-projections.test.ts tests/orchestration/agent-control-service.test.ts tests/mcp/server.test.ts --no-cache --configLoader runner` passed 101/101 in 3 files.

## Remaining work

Start at src/orchestration/agent-control-service.ts:1020 and worker-intervention-wait.ts:34. At this HEAD src/broker/worker-coordination.ts:1664 delegates to src/broker/worker-event-index.ts:174. Check index cost before relying on a cursor. Preserve session alias remapping, unresolved filtering, 16-event truncation, completion priority and resumed waits. Add fake-clock scan counters for silence, unrelated events and targeted arrivals. Compare results with full projection, including resolution and alias changes. Existing tests cover replay, resume and both intervention kinds. No new equivalence or scan-count tests ran.
