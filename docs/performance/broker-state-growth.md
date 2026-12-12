# Broker state growth

Run from checkout root with Node 24.18.0 and repository dependencies installed. No build needed.
Each invocation generates fresh synthetic state under a private /tmp/cd-growth-* directory,
forks one measurement process, prints JSON to stdout and removes that directory on normal
completion or reported child failure. Reserve at least 1 GiB free for defaults, more for host
checkpoint maintenance. No state path or socket override is accepted.

```sh
node --import tsx scripts/bench-state-growth.ts --small
node --import tsx scripts/bench-state-growth.ts > /tmp/growth.after.json
# Host with Unix socket support only
node --import tsx scripts/bench-state-growth.ts --broker > /tmp/growth.host.json
```

| Flag | Default | --small |
| --- | ---: | ---: |
| --threads | 600 | 30 |
| --snapshots | 10000 | 100 |
| --coordination-mib | 300 | 2 |
| --instructions | 10000 | 100 |
| --bindings | 1000 | 20 |

Overrides take positive integers. Require snapshots >= threads >= 3. Two orchestrator records
and one record per worker precede repeated snapshots of the same exited worker. Each carries
20 KiB of provider instructions plus launch detail. The coordination target is a minimum,
rounded up to a whole transaction and at least one registration per worker. Renewals update
lease timestamps and audits. Roughly one in eight transactions carries a closed progress event.
All instructions are distinct and completed. Ordinary binding history repeats one fleet primary.

## What to compare

Keep both scripts identical across revisions. Use a clean checkout for each source revision,
copying these two scripts if absent. Record HEAD and any local changes. Match Node, host, flags,
fixture counts and bytes. Alternate runs at least three times per revision on a quiet machine,
compare medians across runs, and inspect raw samples for variance. The checked-in
[before run](broker-state-growth.before.json) is one base observation. No hard pass threshold.
Cold means first store read in this process. Files were just written and may be in the OS cache.

- **W1** Compare `validatedJournal.readAfterOwnAppendMs` separately from `appendMs`.
  Five InstructionStore.put/get pairs exercise the same ValidatedJournal through its public
  caller. Each get must return the new row. The TypeScript index is selected. Compare cold,
  warm and post-renewal times for readEvidence and Strigoi event separately. Each uses its
  own reader. The former sees its own write, the latter sees another store append.
  Checkpoint threshold is disabled on the measuring writer to keep history size fixed.
  Strigoi gets a real resident binding via CAS, then unpinned turns for an unrelated worker.
  This exercises the ownership check without timing archive capture.
- **W2** Unchanged persist cost estimates amplification per redundant retirement. Neither
  mode simulates a stuck retirement loop. Measure retry frequency separately in lifecycle tests.
- **W3** Compare SessionStore.load time and process high-water RSS through load (includes
  module startup, excludes generation), plus net catalog growth over ten identical calls
  after one priming persist. Net growth measures append amplification, not disk I/O if a
  rewrite occurs. A fresh reader checks the worker survived. For larger histories increase
  --snapshots with adequate disk and memory.
- **W4** Compare first full read and 25 unchanged reads following a warm-up, including
  serialized UTF-8 reply sizes. Timings exclude transport and final wire encoding.
  In-memory registry, truth, subject, binding and project stubs isolate projection work.

## Host and integration boundaries

Host mode replaces store timings with real runBroker startup through a healthy broker.status
reply from the same PID. Timing starts before broker module import, after shared harness imports.
Child receives isolated HOME, TMPDIR, XDG_STATE_HOME and minimal PATH. Both broker and client
receive an explicit private socket in the fixture. The host fixture has no active resident,
no queued instructions and no running providers. After 60 seconds with no benchmark requests,
report actual interval, process CPU (100% equals one core), RSS at ready and end, and process
peak RSS. Request broker.shutdown and wait for child exit before cleanup. Host mode was
typechecked only in the socket-restricted sandbox. Compare it only to other host runs.

Coupling lives in bench-state-fixtures.ts (historical snapshot and transaction envelopes,
public domain schemas and store paths) and bench-state-growth.ts (partial SessionCatalog
options/runtime and FleetProjection server options, retained version and reply shapes).
Batch writes are only for disposable history. Public readers validate it. Measured mutations
use production stores. If APIs or formats change, adapt those seams and rerun both revisions
with equivalent workloads. No private cache access or replacement durability logic.
