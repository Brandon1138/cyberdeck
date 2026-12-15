# Broker state at 76bb3e59

[storage.json](storage.json) lists paths relative to the broker state root. Each file entry
names its writer, representation, version, write and sync behavior, retention and Phase 1 use.
The `store` values join to [methods.json](methods.json). The directory list covers parents
including per-session subtrees. In patterns, braces give alternatives, angle brackets give
substitutions, `**` includes runtime-owned descendants and `staging` is a transient sibling.
A null version means no explicit format version. SQLite sidecars follow SQLite's own lifetime.
Owners refer to the TypeScript tree at the frozen revision. In this document a bare persistence
module means `src/persistence/<module>.ts`.

## Phase 1 inputs

Resolve with `src/broker/app-paths.ts`. On Linux use an absolute `XDG_STATE_HOME` or
`$HOME/.local/state`, then append `cyberdeck`. Else use
`$HOME/Library/Application Support/Cyberdeck`. The socket is outside this tree.
Use an isolated copy for shadow reads. A fresh TS startup can create locks, initialize the
execution identity, repair or compact files, replay projections, run migrations, reconcile
sessions, expire history, generate notifications and append start/stop events.

| Inventory flag | What to implement or preserve |
| --- | --- |
| `read` | Read when present for the relevant query. Absence of optional history is normal. |
| `startup` | Recovery, exclusion, integrity and lifecycle effects visible to the state digest. |
| `false` | Retain opaque bytes if present. No ordinary Phase 1 read depends on this entry. |

Start session and Fleet views from catalog, preferences, bindings and resident overlay.
Worker events, telemetry and ownership require the coordination replay. Notifications need
per-controller policy, cursor, attention, settlement evidence and notice files. Thread pages
read semantic segments, with ledgers and provider bindings for turn evidence. Job and workflow
queries, execution health, activity pages, Scout reads and Strigoi evidence use their own
stores. Optional native provider homes and databases can supply observations outside this tree.
No inherited provider state is needed by the supplied fixtures. A Phase 1 shadow must never
acquire the live lock, migrate the original directory or launch a recovered worker.

## Writers and exclusion

* `private-files` creates directories recursively and enforces 0700 on the target. Private
  append opens with `a` and 0600, repairing permissions if needed. These are helper guarantees.
  External guest trees, SQLite's rebuilt index and existing intermediate parents have their
  own creation semantics.
* `atomic-private-file` creates `<path>.<uuid>.pending` exclusively with 0600, writes,
  syncs and closes, optionally verifies the old state, renames, syncs the parent directory
  and cleans up on failure. `syncPrivateFile` syncs file and parent. A failed directory
  sync can leave the new value visible. Confirm ambiguous writes before acknowledging retry.
  In the inventory `file` alone means no explicit directory sync. Rename alone gives no
  crash durability guarantee. Artifact staging uses a hidden UUID sibling with the same two
  syncs. Notice, Claude binding and Scout replacements differ as listed.
* `journal-exclusivity` opens a SQLite database and chmods 0600. A live `BEGIN IMMEDIATE`
  is ownership. SQLite busy or locked (5 or 6) means contention. The broker obtains
  `broker.lock.sqlite` before recovery and holds it through close. Coordination serializes
  in process and takes its separate `.lock.sqlite` around replay, evidence reads, append
  and checkpoint. Retry asynchronously every 10 ms for up to 120 s. Only SQLite should open
  and close a lock inode in its owner process. Another descriptor close can drop POSIX locks.
  Release by closing, leave the file in place. `binding-authority` additionally serializes
  reentrant work in process per canonical state path across bindings, resident and evidence.
* Use compact UTF-8 `JSON.stringify` order and one LF per JSONL row. JSON property order
  affects hashes and byte offsets. `complete-jsonl-lines` yields LF-committed rows only.
  `validated-journal` checks path and open descriptor identity including device, inode,
  size, nanosecond mtime and ctime, and validates raw bytes before reusing a prefix.
  Same-size replacement is significant. On ambiguity invalidate cached projections.
  Handle unterminated bytes per store. A valid partial JSON value alone never proves a commit.

## Catalog and history

`session-store` folds in first insertion order by session id. Every envelope has
`eventId` and `persistedAt`. Legacy snapshots have `record` and absent or 1
`schemaVersion`. Version 2 uses `snapshot`. Each of `providerInstructions` and
`launchRecord` is inline, absent (clear), or exactly `{sha256}` referencing the immediately
available value of that field for that session. Hash the JSON encoding including quotes.
A deletion (absent, 1 or 2) drops the reference base. Reject missing or mismatched references
and malformed committed rows. Only skip identical writes against confirmed bytes. Revalidate
before appending, repair a torn suffix via validated truncation or rewrite, and sync changes.

Compact on startup above four times live snapshot bytes. During append compare projected size
to the larger of 64 MiB and four times projected live bytes. Rewrite survivors as self-contained
v2 rows, sync, revalidate, rename and sync parent. Deferrable space/quota failures back off
60 s. A sync failure cannot be treated as a successful compact.
`src/domain/thread-retention.ts` and `src/orchestration/startup-thread-retention.ts`
default to seven days or newest 200 finished threads by `meaningfulUpdatedAt ?? updatedAt`.
Each bound can be disabled. Require non-null exit code and exited, failed or cancelled.
Preserve pins by default, ancestry of survivors and protected evidence. Skip unsafe deletion.
Retirement covers Scout files, native bindings and ledgers as well as compacting the catalog.

`thread-transcript-store` reads semantic segments oldest first, indexes cursors in memory
and rotates before exceeding the 16 MiB target. Ordinary appends are unsynced. Ledger
retirement writes and syncs a lifecycle fence before removal. `worker-ledger-store`
limits reads to 8 MiB with no-follow, compacts turn text to 6000 characters and quarantines
invalid or conflicting state before rebuilding. `threads/transcript.jsonl` is legacy,
subject to explicit offline prune. Do not mix it into the semantic stream.

## Orchestration and migrations

Bindings fold by key through reset tombstones. Resolve legacy peer keys, then overlay the
resident authority, rejecting conflicting session ownership. Instructions keep first-seen
order with the latest snapshot per id. Workflow runs and messages have separate append
histories. Preferences use last applicable event per key, including `/@nvim-layout` and
the `/@project-migration` completion marker. Absent project migration can trigger Git
discovery. Detaches clear by matching identity and session. The worker preference is box-wide.
Grant journals are keyed by exact canonical Git root.

One coordination transaction is one synced line. Emit schemaVersion 1, recordType,
transactionId, persistedAt, subjects, events, checkpoints, audits, liveness, handoffs and
receipts in that order. Empty collections are arrays. Refuse blank or malformed committed
rows, duplicate transaction ids and unsupported versions including nested records. Ignore
an unterminated suffix during replay. Latest keys are subject id, event id (return by ordinal),
worker plus checkpoint correlation, controller id, handoff id and mutation id respectively.
Keep every audit. No partial publication of a directed transfer or its receipt.

At 64 MiB the store considers a checkpoint and increases the next threshold by doubling.
Skip when retained audits and receipts alone reach 75%. Preserve transaction identities,
first and last keyed snapshots, audits and receipts. Sync the candidate and revalidate the
source. Install only below 75% of source size. Hard-link the original to a UUID archive,
sync the directory, rename the checkpoint and sync again. Failure of maintenance cannot undo
an acknowledged append. There is no automatic archive expiry.

`migrations/0001-worker-coordination` runs after recovery. Skip non-workers and subjects
already registered. Register each missing worker with mutation id
`0001-worker-coordination:<sessionId>`, actor `cyberdeck-migration`, original task,
thread, timestamps and inferred lifecycle. Resolve a stable controller from the parent's
durable binding, including peers. Preserve provenance for unresolved parents as
`legacy-unresolved` and orphan the lease. A parent UUID alone confers no authority.
The subject and mutation receipt supply idempotence, without a separate migration file.

Notification replay folds append, replace, acknowledge, deliver, drop, notice and policy
records. Coalescing and the 200 pending per controller limit bound the inbox view. Preserve
dedupe history even after delivery or drop. Repair an incomplete suffix before next append
and reload after uncertain writes. Attention uses a SHA-256 filename per controller and
verified atomic replace. Provider notice files are per session. The separate hook records
what it actually showed.

## Resident evidence and control plane

`strigoi-store` starts disabled at revision and incarnation zero. Verify strict records,
CAS revision increments, mutation identity and SHA-256 of `JSON.stringify({expected,next})`.
Validate incarnation advance and the committed successor packet. Preserve an incomplete
suffix as atomic base64 evidence before repair. Confirm journal and directory durability.
`evidence-safety.json` protects retained sessions and pending or complete deletions.
A missing initialized authority file is an integrity failure.

`strigoi-source-archive` validates the v1 sources array checksum. Immutable artifact
copies precede publication. To extend a baseline, sync it and its marker, atomically
initialize the empty journal, publish its marker and zero head, then advance the baseline
marker to 2. Chain from SHA-256 of `[]`. Each next hash covers the ordered object
`{previous,sources}`. Revalidate the chain and the old head after synced append before
atomic head replacement. Verify the durable head against the prefix. Retain valid extra
rows and re-sync on confirmation. Missing initialized bodies, torn rows and mismatched
heads fail closed. These pins grant no controller or delivery rights.

Control-plane job snapshots include the record, idempotency key and optional parent, usage
and report-back. Lease snapshots include worktree identity, canonical paths, access, owner,
fencing and renewal state. These leases are separate from worker ownership. Check schema
versions recursively and reject repeated event ids. Artifact content is addressed by
SHA-256 with metadata per artifact UUID. Verify descriptor, path, size and digest on read.
This also stores Strigoi packet versions 1 and 2, inventory and archived source copies.

## Activity and execution

`activity-journal` uses frames up to 256 KiB and a segment target bounded by 1 MiB and
one sixty-fourth of capacity. The v2 health manifest commits active and sealed segment
identity, lengths, checksums, retirement prefix and recovery markers. Migrate the legacy
sequence/dropped sidecar and oversized segment zero via verified staged copies. Save and
sync torn evidence before truncation. Publish retirement proofs and the manifest before
reclaiming exact verified segments. The retention budget defaults to 2 GiB including the
index and 30 days by observation time. Logical expiry advances a prefix, physical reclamation
waits for segment boundaries and pins can prevent eviction.

Rebuild the disposable SQLite index on every open. Validate sequence, location and frame
hash. Retired coordination commitments keep source and attribution fingerprints without the
local sequence and observation time. Verify the projection watermark against that chain.
A gap forces reconciliation. Native cursors advance by verified file identity and byte
offset. The telemetry budget resets on UTC day changes and deduplicates event ids.

The execution broker id is created once. Preserve uncommitted execution text before truncation
and reject malformed complete records. Container contexts, credentials, network evidence,
clone manifests, native bindings and provider homes have separate owners in the inventory.
Credentials are ephemeral and sensitive. Never seed from real credentials. Provider launch
scratch files under the system temp root, host provider homes, project worktrees and the
Fleet client's pasted images are outside the broker writer inventory.
