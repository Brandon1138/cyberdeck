# H · Resident delivery

Branch `perf2/h-resident-delivery`, base `86dea657`. Uncommitted for orchestrator. Supplied REPORT.md unchanged.

## Changes

- `src/broker/strigoi-runtime.ts` and new `src/broker/strigoi-updates.ts` track active and transitioning identities from lifecycle and succession reads and writes. Unrelated registry updates no longer schedule reconciliation or delivery. Stable active runtime ignores unchanged execution, attachment, ownership, attention, composer, modal and turn evidence. Transition participants still wake on updates because launch and adoption evidence may be invisible in the catalog. Startup, timer recovery, dirty rerun and disposal stay in place.
- `src/orchestration/strigoi-delivery.ts`, `strigoi-succession.ts`, `instruction-delivery.ts` and `instruction-queue.ts` preserve pending target observation and remove watches on terminal queue writes. Resident scans use ordered unsettled rows, including a second look after edits. Revision reads current ID inside the existing writer. Explicit submit still checks historical message IDs for idempotency. FIFO and wake handling unchanged.
- Under `src/orchestration/`, `session/session-ports.ts`, `activity-instruction-store.ts` and `observed-instruction-repository.ts` expose optional store get by ID. Stores without selectors retain list fallback.
- New `tests/broker/strigoi-delivery-updates.test.ts` counts delivery and list calls, exercises modal changes and pending targets. `tests/orchestration/strigoi-succession-polling.test.ts` injects storage faults on the new selector and uses resident state changes to exercise blocked subscription retries.

## Measurement

Node 24.18.0. In-memory 1,000-row store, real runtime, delivery and queue, mock registry and authority. One unrelated worker update after startup, counters reset. With all completed, 1 flush and 3 global lists before, 0 and 0 after. With 5 submitted resident rows, 1 flush and 8 global lists before, 0 and 0 after. Baseline measured by running regression before production edits. No live broker measurements.

## Limits

Pending explicit targets conservatively trigger observation on any update until settlement. Transition participants can also cause redundant work. A material change not represented in runtime fields relies on queue boundary, receipt or explicit recovery signals. No live state, CLI, MCP, installation or commit.

## Verification

- Final `./node_modules/.bin/tsc -p tsconfig.json --noEmit` exited 0. `git diff --check` clean. Largest touched source 498 lines.
- Vitest 5.0.3 used `--no-cache --configLoader runner` to avoid writes to shared dependencies.
- Final focused run, 44/44 passed across seven files.

```sh
./node_modules/.bin/vitest run --no-cache --configLoader runner --maxWorkers=2 tests/broker/strigoi-runtime.test.ts tests/broker/strigoi-delivery-updates.test.ts tests/orchestration/instruction-queue.test.ts tests/orchestration/instruction-recovery.test.ts tests/orchestration/observed-instruction-repository.test.ts tests/orchestration/operator-instruction-withdrawal.test.ts tests/orchestration/strigoi-reconcile-wake.test.ts
```

- First wider run on intermediate edits, 157/178 passed. Failures included timeouts, an ordinary reply assertion and a storage injection missed by a bound selector. Fixed forwarding before cutoff. Final 3-file run of broker delivery updates, orchestration delivery and succession polling passed 41/43. Both failures were 10s timeouts (archived workflow wake and first journal EIO), no assertion failures.
- Wider rerun command, with the integration file's own 30s timeout still in effect

```sh
./node_modules/.bin/vitest run --no-cache --configLoader runner --testTimeout=60000 --hookTimeout=60000 --maxWorkers=3 tests/broker/strigoi-runtime.test.ts tests/broker/strigoi-delivery-updates.test.ts tests/orchestration/strigoi-delivery.test.ts tests/orchestration/strigoi-succession-polling.test.ts tests/orchestration/strigoi-succession.test.ts tests/orchestration/strigoi-succession-retry.test.ts tests/orchestration/strigoi-lifecycle-integration.test.ts tests/orchestration/strigoi-lifecycle.test.ts tests/orchestration/strigoi-reconcile-wake.test.ts tests/orchestration/instruction-queue.test.ts tests/orchestration/instruction-recovery.test.ts tests/orchestration/observed-instruction-repository.test.ts tests/orchestration/operator-instruction-withdrawal.test.ts tests/integration/strigoi-delivery.test.ts tests/integration/strigoi-delivery-retry.test.ts tests/persistence/instruction-store.test.ts
```
