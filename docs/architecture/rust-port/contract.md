# Cyberdeck broker socket contract

Frozen at `76bb3e59532efa948f55e40ec87649180625acf3`. The client boundary is a Unix
stream socket. [methods.json](methods.json) contains the client and server frame schemas,
121 RPC entries and their named output types. [storage.md](storage.md) describes the durable
side of the same operations. The two inventories share store names.

## Starting and stopping

`src/broker/app-paths.ts` chooses `/tmp/cyberdeck-<uid>.sock`, substituting `user`
when getuid is unavailable. HOME changes the state directory only. The stock TS executable
has no socket flag. Use the private launcher described below for parity.

The broker acquires the state directory lock before recovery. In `src/broker/server.ts`,
lstat the endpoint, reject a non-socket including a symlink, and probe an existing socket.
A successful connection means another listener. Only ECONNREFUSED and ENOENT indicate
staleness. A 500 ms timeout or another error fails startup. Listen and chmod 0600,
closing on failure. The CLI polls `broker.status` every 50 ms for up to 180 seconds.
The success result is `{healthy:true,pid,workers:{activeWorkers,maxConcurrentWorkers}}`.
Reply to `broker.shutdown` with `{shuttingDown:true}` before scheduling shutdown on the
next immediate. SIGINT and SIGTERM use the same shutdown path with a different journal
reason. Close admission, drain owned work, end sockets, allow 100 ms before forced socket
destruction, unlink the endpoint and release the lock.

## Wire and errors

Sources are `src/broker/protocol/{jsonl,frames}.ts` and the compatibility exports under
`src/protocol`. There is no greeting, authentication frame or protocol version negotiation.
A client can send a request immediately. Method namespaces and payload schema versions
carry their own compatibility checks.

Encode one compact JSON value followed by LF in UTF-8. Buffer bytes until 0x0a, decode
each complete line with Node UTF-8 replacement semantics and JSON.parse, skip zero-length
lines and keep an incomplete suffix until more bytes arrive. CR preceding LF is JSON
whitespace. A whitespace-only line is invalid. The codec has no explicit frame size cap.
Parse the client discriminated union before dispatch. Multiple frames may arrive together
and a UTF-8 character may span chunks.

```jsonl
{"type":"request","id":1,"method":"broker.status","params":{}}
{"type":"response","id":1,"ok":true,"result":{"healthy":true,"pid":100,"workers":{"activeWorkers":0,"maxConcurrentWorkers":null}}}
{"type":"request","id":2,"method":"bogus","params":{}}
{"type":"response","id":2,"ok":false,"error":{"code":"METHOD_NOT_FOUND","message":"Unknown method bogus"}}
{"type":"protocol-error","code":"INVALID_FRAME","message":"Watch clients are read-only"}
```

A connection gets a fresh internal UUID. Request ids are nonnegative JS safe integers.
The server dispatches without awaiting earlier requests. Match by id, keep outstanding ids
distinct and handle unsolicited frames between responses. Method strings are nonempty
and case-sensitive. Always send params. The handler may ignore them. An undefined success
value loses the `result` key in JSON.stringify, as for an absent `orchestrator.get`.
Preserve that distinction from null even though the declared response schema names result.

| Failure | Wire behavior |
| --- | --- |
| Malformed JSON or invalid client frame | Uncorrelated `protocol-error`, `INVALID_FRAME`, parser message. Continue with the next line. |
| Unknown method including inherited object keys | `response`, original id, `ok:false`, `METHOD_NOT_FOUND`, message `Unknown method <method>`. |
| Unavailable optional service | Usually `METHOD_NOT_FOUND` with a service-specific message. Activity ports can throw plain errors. |
| Invalid handler params | `INVALID_REQUEST` with the Zod issue message including paths. Do not disconnect. |
| Registry error or thrown string-valued code | Forward the code, including OS error names, and the Error message. |
| Other exceptions | `INTERNAL_ERROR`. Non-Error values use `Request failed` or `Protocol operation failed`. |

For a one-way operation failure send the same mapped code and message in `protocol-error`
without an id. A domain refusal can also be a successful RPC. Inspect worker acknowledgements,
per-target lease outcomes, startMany elements, modal and handoff results. Preserve those
structured outcomes. The `errors` lists in the catalog name applicable handler and service
codes. The server forwards arbitrary downstream string codes, so the set is open.

## Streams and subscriptions

* `session.attach` acquires control and `session.watch` observes. Both return session
  and base64 replay data. `input` takes sessionId and base64 data, `resize` takes
  sessionId and positive integer cols and rows. These one-way operations require a
  control attachment on this connection. Otherwise return the watch error above.
  The RPCs `session.send` and `session.submit` instead reject watchers with
  `NOT_SESSION_CONTROLLER`. Node decodes data with Buffer.from(data, "base64").
* One-way `detach` takes sessionId, releases the registry lease and drops the map entry.
  Only explicit `session.detach` on a controller with a detach identity saves Fleet history.
  Push `output` with sessionId and base64 data, `session-ended` with integer exitCode,
  or `session-failed` with code and message. The latter two include sessionId.
  The schema also accepts `event` wrapping a BrokerEvent. This server has no general
  event subscription method.
* `fleet.subscribe` installs one listener per connection. Session updates and matching
  successful RPCs schedule a coalesced `{"type":"fleet-invalidated"}` after 100 ms.
  The RPC trigger is a session, fleet, orchestrator, agent or worker prefix and a
  case-insensitive suffix matching
  `start|startWithPrompt|startMany|stop|stopOne|forceStop|resume|delete|rename|pin|reorder|set|add|remove|reset|create|workerHandoff|control|enqueue|submit`.
  Drop the hint if destroyed or at least 64 KiB is queued. Clients still validate.
* `fleet.snapshot` stores a connection-local base. Version is epoch UUID plus colon
  plus increasing revision. Without a matching retained base return full, even if another
  socket supplied the version. An exact match returns unchanged. A change with an available
  matching last delta returns upsert, remove and optional order and metadata, otherwise
  full. See FleetProjectionReply in the catalog. validateInMs is the remaining validation
  delay, independent of revision. includeTiming adds handlerStartedAtMs and projectionMs.
  TS caps pending readers at 64 and source runs at two, with 2 s validation and refresh
  windows and 1.5 s native discovery wait.
* `local.worker.v1.*` requires schemaVersion 1. Snapshot and subscribe return a full
  telemetry snapshot. Subscribe first installs an idempotent listener. Push
  `local-worker-telemetry` with snapshot immediately when eligible, then the latest
  pending snapshot at a 100 ms cadence. Unsubscribe cancels pending delivery. Socket
  close removes both subscriptions and releases client attachments.

## Authority

The local socket relies on filesystem access. Operator RPCs and the methods exposed by
the narrower agent tooling are different surfaces. There is no bearer in ordinary local
requests. An actorSessionId is a lookup key. Check the current binding, grant subject,
scope, capability and applicable active generation or Strigoi incarnation. A stale
conversation or a shared family never substitutes for the current controller.

`src/domain/orchestrator.ts` makes controller derivation total for every accepted binding.
Prefix the bounded key with `orchestrator:`. Keys are fleet, workspace plus absolute cwd,
peer keys or a resident key. For keys exceeding 256 minus prefix length, retain a readable
prefix sized to leave room for `:sha256:` and 64 lowercase hex characters of SHA-256
over the original key. Match JS string length and slicing. A peer has its own controllerId
and its primary's familyId. Other bindings use the same id for both. scopeId is the bounded
key, scope kind is fleet or worktree with worktreePath. A bare conversation UUID cannot
be a controllerId.

`src/broker/worker-coordination.ts` issues 32 random bytes as base64url. Store the SHA-256
token hash with lease identity, version and expiry. The shared in-process custodian keys
token and version by controllerId, a NUL and workerId. Losing the process loses credentials.
Recover through explicit acquisition or adoption. Fence operations by current controller,
lease state, expiry, version and token. Preserve immutable origin across transfers. Directed
operator handoff commits eligible ownership changes, receipt and delivery manifest atomically
or refuses the batch. A nudge can fail after commit. Replay one pending handoff at a time
until explicit acknowledgement. A preview grants nothing.

`src/broker/worker-event-channel.ts` validates the worker role and compact report input.
For an absent subject it registers the worker using the parent controller resolution or
fallback and caches the issued credential. An existing subject requires the current active,
unexpired credential. Missing custody yields `OWNERSHIP_LOST`. The broker supplies task,
sequence and lease version. Match retries by eventId and payload. A different payload
returns a rejected acknowledgement with `EVENT_ID_COLLISION`. Invalid semantics can
return `INVALID_EVENT`. DECISION_REQUEST requires interventionRequired and continuation
`awaiting-response`. Only CHECKPOINT takes checkpointCorrelationId and it is mandatory.

Event polls filter by thread-read grant before selecting worker or wave. Return up to
25 state summaries with stateTruncated on overflow. Independently page compact events
by ordinal, limiting summary to 320 characters, recommendation to 240, facts to eight,
and evidence and changed assumptions to three items each. String facts and list items
are bounded to 160. Truncation includes the final ellipsis. Notification nextCursor
advances over the whole selected page including records filtered out by the grant.
Attention acknowledgements consume only the ids covered by the matching receipt.
Agent thread and Scout reads remember cursor floors by actor and target (also artifact
for Scout). Advancing past a thread fragment requires the next afterCursor. Carry the
continuation digest and UTF-8 byte offset exactly across pages.

Container reporting uses a separate loopback HTTP gateway in `src/broker/worker-gateway.ts`.
The broker issues a distinct 32-byte lowercase hex bearer and keeps a digest scoped to worker,
execution and generation. Verify active execution and session, deny Origin, require POST
`/v1/report` with application/json, strict params, matching worker and explicit eventId,
and cap at 64 KiB. Authenticated GET `/v1/ready` checks liveness. This credential grants
reporting only. Keep both credential classes out of fixtures and client replies.

## Reading the inventory

`src/broker/server/methods.ts` combines six groups. Each entry has a handler location,
Zod expression, JSON Schema input, result expression, error codes, effects and a phase.
Each `params` and each wire schema is its own 2020-12 document with local references.
`ignored` means no parameter parse. Ordinary Zod objects strip extras. A strict object's
`additionalProperties:false` rejects them. Apply defaults for absent fields, including
`x-default` factories. `x-normalize` identifies trimming. Output entries in `resultTypes`
use Zod output shapes or TypeScript declarations for interface-only records. Result
expressions give the handler's outer shape. A question mark denotes an optional key.

`x-refinement` flags constraints beyond the JSON Schema projection. Match the named
TypeScript schema, especially these rules.

* Require absolute paths for cwd where marked, non-null projectRoot, image attachments,
  workspace paths, writable roots, job artifact files and managedHome. Worktree path
  is required unless provisioned by Cyberdeck. Git refs reject leading dash, whitespace,
  Git glob characters and double dots. Selected input paths must be relative with no
  backslash, NUL, empty component, dot, double dot or case-insensitive .git component.
  Job executor, when specified, must be host. Percent allocation cannot exceed 100.
* Worker or wave scope requires workerId or waveId respectively. Transfer needs
  newControllerSessionId. Only acquire and adopt allow preview. Redirect requires
  instruction, request_checkpoint requires correlationId and answer_modal needs both
  fingerprint and answer.
* Require distinct attention targets, a nonblank approval quote, an epoch with a receipt
  and no acknowledgeThrough alongside an epoch. Strigoi checkpoint prose and adoption
  account are bounded to 32768 UTF-8 bytes. Require a nonblank account and distinct
  handledSourceIds.

| Phase | RPCs | Boundary |
| --- | ---: | --- |
| 1 | 45 | Reads without launching external processes, including client-local cursors, snapshots and subscriptions. |
| 2 | 36 | Durable broker mutations including ownership, notifications, workflows and resident intent. |
| 3 | 40 | Runtime, provider, PTY, Git, nvim, app-server and other process-dependent operations. |

`mutates` counts any possible write including volatile stores. `readPhase` and `readWhen`
identify mixed handlers. Phase 1 covers worker event polls without handoff acknowledgement
and notification pages without acknowledgements, attention receipts or settlement delivery
effects. It also exercises policy and grant queries, lease preview, missing reattach and
orchestrator targets and the early legacy inspection refusal. A stale reattach can clear
history and an existing orchestrator binding can resume a provider. The catalog notes
Phase 2 operations with downstream Phase 3 work. `external` lists potential calls, including
conditional cleanup, nudges or asynchronous dispatch. No RPC directly drives tmux in these
handlers. Fleet resolves the pane before nvim.bind. An optional Rust instruction-index
helper is disabled in this harness.

## Running parity

Use the repository's Node 24 toolchain from its root. The [runner guide](../../../scripts/broker-parity/README.md)
gives host commands, fixture conventions, digest coverage and interpretation. The golden
is a TS observation of both the wire and the post-exit state directory. A successful dry
run checks only scenario loading and deterministic fixture construction. A passing host
comparison is required for parity.

## Phase 2 writes and crash recovery

The [write scenarios](../../../test/fixtures/broker-parity/scenarios) exercise all 36
Phase 2 methods across 27 isolated cases. Each method has a refusal and a subsequent
Phase 1 read. Recording checks expected error codes, successful responses and selected
domain outcomes before accepting TS as the oracle. Comparison includes error prose,
ordered replies, pushes, post-shutdown files, directories and entry permission bits.
New references use the real workflow ID or attention epoch returned on this connection.
The [runner guide](../../../scripts/broker-parity/README.md) lists the verified hash
substitutions and the separate Phase 2 activity index checks.

Read after writing on the same connection to expose stale projections. Examples include
session display order, grant capabilities, workflow cancellation, policy and notification
counts, report delivery, lease release and worker event visibility. Some mutations have
limited public visibility. Check the stale detach twice to see it disappear, query the
caveman setting through its mixed handler and compare persisted pin state in the digest.
Activity reads and health alone cannot establish retention pinning.

The offline cases exercise terminal host session deletion, late job settlement without
dispatch, replay of an existing suspended renewal, and resume with an unresolved launch
reservation. Resume must preserve that reservation and converge to an ownership hold.
Fresh provider launches, container cleanup, report dispatch and composer nudges require
separate runtime tests. Three methods have refusal coverage only in this suite.

* `fleet.workerHandoff` requires a live bound recipient. Check both non-live and unbound
  recipients and read coordination and worker events.
* `agent.strigoi.renew` and `agent.strigoi.checkpoint` require mutation admission.
  Startup quiesces the active identity before listening. Reopening requires an owned
  runtime. Even checkpoint replay checks mutation admission first. Expect
  `STRIGOI_FROZEN`, then read the existing packet and inspect the resident. In contrast,
  `agent.strigoi.acknowledge` has recovery admission and can durably adopt that packet.

For the recovery gate, record and recheck TS, then compare Rust with the same TS oracle.
Each implementation restarts on its own private state after SIGKILL. Compare the
independent recovery read and final digest for both an intact acknowledged append and
a torn append retaining four bytes of the new row. The cases cover preferences, bindings,
notification policy, session catalog and workflow runs. The sent and file-growth cut
points can race with the writer. Keep those observations separate from the deterministic
gate. File durability and syscall ordering still require store-level tests.
