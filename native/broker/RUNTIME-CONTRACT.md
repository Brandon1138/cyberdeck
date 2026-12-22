# Rust broker runtime integration

Import `crate::runtime::contract::*`. The runtime runs inside Tokio. `Task<'a,T>` is a
Send boxed future returning `Result<T, RegistryError>`. Use `Box::pin(async move { ... })`.
Keep the wire session record and nested evidence as ordered `Value` using `crate::jsjson`.
Absence and null have different meanings. Never persist raw launch specs or log plans.
The aliases, ports, launch types, typed observations and re-exports are in
[`src/runtime/contract.rs`](src/runtime/contract.rs). This is an in-process interface.

## Ownership

* **rt-prov-a/b** implement `ProviderSessionAdapter`. Build a `LaunchPlan` containing a
  `ProviderLaunchSpec` (executable, args excluding argv[0], cwd, final env with undefined
  entries omitted, default Pty, zero-based sensitive_arg_indexes) and ordered `LaunchFile`
  entries (absolute path, exact bytes including any LF, Unix mode). Keep settings in the
  spec or file body as TS does. `LaunchFile` accepts mode 0600 or 0700 only. Its parent
  must be a dedicated private directory because the atomic writer enforces directory
  permissions. Run provider preflight in prepare_launch, cleanup idempotently
  in cleanup_launch. Use initialize_session and submit_input_to_terminal for paced setup.
  The optional `validate_sandbox` check runs after executor selection and before workspace
  provisioning or resume detachment. Keep it free of side effects. Assembly awaits the
  optional `verify_launch` check on the new process after spawn and before returning a
  handle for adoption. A refusal requests termination and runs failed-launch cleanup.
  [Managed Claude Auto](../../docs/claude-auto.md) uses both checks and defers the prompt.
  Raw send bypasses prompt encoders. Override submit_input and submit_key together for
  provider-specific protocols. Codex default frames the paste exactly once before CSI 13 u.
* **rt-exec** implements `Executor` (session execution) and `WorkerExecutionPort` (resource
  lifecycle). Prepare first. Update the detached mutable launch draft's execution reference
  after each durable intent and ready write. Use the one-shot
  `activate.run(record, || backend.start(prepared, replay_bytes)).await` to wrap just the
  backend start, including its cancellation check, in launch admission. The hook sees the
  prepared reference. The guard releases before the running journal update. Only the host
  path uses `activate.host(record, launch)` with the configured session runtime factory.
  `HostExecutor` is the eager host factory and host passthrough.
  Orchestrators go directly to the factory. A container requires explicit execution support.
  `SessionRuntimeAdapter::create` returns the process handle. Only PTYs attest a recovery
  group. The launch coordinator owns stop and escalation policy.
* **rt-observe** uses `ReplayDigest` per generation, `ProviderTerminalActivity`,
  `ComposerObservation`, `ProviderWorkCycle` and `BoundedReplayTail`. A missing reliable
  current screen cannot establish input readiness. `TurnObservationPort` separates observation
  from serialized commit. The alias `WorkerTurnTranscriptPort` refers to this same port.
  `CaptureWorkerTurns` and `WorkerTurnObservation` mirror worker-turn-ports.ts
  including optional native status, activity evidence, exact readiness and empty bootstrap.
  Keep nativeReadiness and nativeBootstrap as {nativeSessionId, observedAt}. Preserve
  receiptData inside nativeActivityEvidence. Neither readiness nor rendering is a receipt.
* **rt-session** shares one `RegistryHandle` with rt-agents and rt-jobs. Supply persistence,
  observation and budget effects at composition. Implement lifecycle admission, reservations,
  workspace provisioning, waits, subscriptions and JSON RPC outside this library.
  Look up the live object by id and compare its generation after asynchronous work. A recovered
  record is never process ownership. Use `SessionLookupPort` for record snapshots.
* **rt-agents/jobs** attach listeners through `SessionUpdateBus`. Match `SessionUpdate`
  variants Session, ControllerReleased, DeliveryBoundary and InstructionState. Keep the
  returned subscription until disconnect. Session output invalidations coalesce over
  16 ms. Material updates and delivery boundaries are immediate. An invalidation means
  re-read state. Instruction transitions carry sessionId, instructionId, state, at and optional turn.

## Composition

1. Construct one `LiveRegistry::new(effects, replay_bytes, worker_stall_seconds)` per broker.
   Register each `Arc<dyn ProviderSessionAdapter>` with `register_adapter`.
   Create `SessionRuntimeAssembly::host(registry.clone())` and install the turn port and
   execution coordinator before recovery. `WorkspacePort` and `SessionLifecyclePort` are
   caller-owned. Lifecycle admission and reservation state stay with that coordinator.
2. Await `assembly.recover(stored)` once on original retained records before serving reads.
   Reuse the Phase 2 recovery projection exactly once. Native first-turn reconciliation must
   precede the lost-process rewrite. A negative turn-one receipt takes precedence over later
   successes. Check `RuntimeSession.recovery_failure` and retry recovery before resume.
3. Validate a new launch, ask the provider for a plan and call `spawn_prepared_launch`
   with a mutable draft. Never pass a record borrowed through a session lock across awaits.
   `LaunchHooks::acquire` returns the admission guard held through before_spawn and creation.
   Only a direct factory failure invokes creation_failed. The launch coordinator owns
   registration of execution ownership, PID, recovery group and redacted launch metadata.
   Pass the resulting record to `registry.insert(record, true)`, adopt the handle with
   `registry.adopt(id, handle)`, and await `assembly.register_session(&session)`.
   Call provider initialization and any deferred submission outside the launch guard.
   Call `finish_initialization(id, prompt_in_flight)` after that setup.
4. On resume, serialize with the lifecycle owner's resuming flag, validate the stored
   sandbox through the provider, call `detach_for_resume`,
   retain its return value and freeze the old replay before any await. Begin turn settlement,
   call `stop_pending_instructions`, then drain turn settlement and `retire_inputs` before
   preparing a replacement. Restore the old handle on a barrier failure. Pass the old handle
   to `resume_session_runtime` for spawn rollback. Publish the new record and adopt only after
   successful spawn. Adoption resets process-local state and drops old attachments.
   For deletion, await `cleanup_launch_artifacts(record, "session-deleted")` while the durable
   identity still exists. Evidence refusals propagate. `remove` invalidates callbacks and
   timers. It does not kill a process.

## Session effects

`SessionEffects::apply` is the asynchronous storage and supervision boundary. It receives
owned values so callers never need a session lock across a write.

| Effect | Owner action |
| --- | --- |
| Persist | Store the ordered session snapshot and publish it through the Phase 2 committed record and invalidation path. |
| Event | Append the journal envelope with id, type, sessionId, occurredAt and data, in that order. |
| Transcript | Append sessionId, kind, source, text and data via the transcript writer. |
| Retire | Bank the exact broker-lifecycle cancellation observation at its ordinal via the serialized turn writer. Return success only for a durable acknowledgement. |
| SweepRetention | Run lifecycle retention after successful terminal persistence. |
| DropClaudeBinding, DropCodexBinding, DropTurnLedger, DiscardScoutReports | Remove the corresponding session-scoped artifact during deletion. |

`stage(stage, session, epoch)` runs outside the session lock. Compare `is_current(epoch)`
before applying awaited results. Obtain the session lock only to inspect or publish state.

| Stage | Required work |
| --- | --- |
| Capture | Await currently owned observations before reserving input. |
| Restore | Restore the ledger, targets and counts. Clear restore_required only on success. |
| Reconcile | Bank previously unseen exact receipts, refresh native readiness and update the delivery gate. Return false for pending evidence. |
| Drain | Finish older captures, commits and reserved ordinals before target retirement. |
| Terminal(exit) | Settle the exiting generation's last exact semantic turn before publishing its terminal record. |
| ScoutExit(exit) | Finish supervision against the exiting handle's replay. False means duplicate finalization. |
| RecoverScout | Recover the Scout report after the whole catalog is resident. |

Use `record_completion` for each sequential durable receipt. Supply the in-flight reservation
floor, capture and deferred ordinals, native activity and pending or poisoned commit state
from the turn engine. Call `registry.update(id)` when a material change can unblock delivery.
The synchronous callbacks observe_output, human_input, rendered, release_budget,
discard_screen_turns, finish_finalization and modal run with a session lock held. They must
not await, perform blocking IO or re-enter the session. Use observe_output for native
activity, preview, progress and Scout capture. The digest already contains the new chunk.
Recompute the trusted provider modal descriptor in modal from the current input frame.
No descriptor means no key. Install assert_may_consume for budget enforcement.

## Input and transport

Attach clients with `attach(id, client, mode, sink)` and return its replay snapshot.
Use `write` for raw input, `submit` for human prompts and `submit_instruction` for broker
delivery. `InstructionDelivery` is queued, rendered or undelivered. Only later observations
authorize further transitions. A controller refusal has `instruction_refused = true`.
Internal `WAKE_HELD` includes the hold reason in the message. An admission guard covers the
write and is reacquired for retries. Re-arm only with `verify_instruction_submission`.
No recovered instruction carries retry text. `answer_modal` takes a fingerprint and answer
id and resolves bytes exclusively through the static key table.

PTY writes admit one complete frame to a bounded 256-frame, 8 MiB queue. A full queue
returns SESSION_BUSY. `RuntimeEvent::Failed` reports a transport failure, never a receipt.
For headless Scout streams the replay floor is 1 MiB. `WorkerGateway` in runtime/gateway.rs
owns grants and validates ready/report requests. Container composition supplies the
`ReportChannel` and explicitly calls `Arc<WorkerGateway>::listen` to obtain the ephemeral
IPv4 loopback port. Call `revoke` on retirement and await `close` at shutdown. The listener
accepts one HTTP/1 request per connection, up to 16 simultaneous clients, 16 KiB for
headers and 64 KiB for the report. Header and request deadlines are 5 and 10 seconds.
The in-memory `handle` API shares the same route, binding checks, schema and dispatch.

## Ordering

`SessionRuntime::subscribe` atomically returns replay and a drop guard. Consume replay before
processing new events. A pipe may already have emitted all Scout output and exited when adopted.
The exit arrives after stream drain even for a late subscriber. Only the exact adopted handle
may mutate a session or publish its exit. `RuntimeEvent::Output(Bytes)` is shared zero-copy
between listeners. Sinks run inline, enqueue into bounded client queues and return immediately.
Do not invoke a sink synchronously from subscribe, write, resize or kill. Never call back
into a held session lock. A blocked client must be disconnected by its owner.

Run blocking store and filesystem calls off the reactor. The persistence owner serializes
operations, uses `store::files` for durability, and invalidates affected projections after
commit. Preserve input check and write as one synchronous operation after native reconciliation.
Close input before final settlement, publish the terminal record before reopening its fence,
then persist and sweep. Await cleanup for the old generation before preparing a replacement.
